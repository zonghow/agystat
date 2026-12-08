use crate::discovery::home_dir;
use crate::scanner::{ConversationMeta, FileState, ScanBatch, TokenEvent};
use rusqlite::{Connection, Result, params};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: i32 = 1;

pub struct Store {
    conn: Connection,
}

#[derive(Debug, Default, Clone)]
pub struct Dataset {
    /// Keyed by (conversation_id, step_index) for exact deduplication and O(1) incremental upsert
    pub events: HashMap<(String, i64), TokenEvent>,
    pub conversations: HashMap<String, ConversationMeta>,
}

impl Dataset {
    pub fn apply_batch(&mut self, batch: &ScanBatch) {
        for fr in &batch.file_results {
            if fr.reset_existing {
                let cid = &fr.new_state.conversation_id;
                self.events.retain(|(k_cid, _), _| k_cid != cid);
            }
            for ev in &fr.events {
                self.events
                    .insert((ev.conversation_id.clone(), ev.step_index), ev.clone());
            }
        }
        for meta in &batch.conv_metas {
            self.merge_meta(meta);
        }
    }

    pub fn merge_meta(&mut self, incoming: &ConversationMeta) {
        self.conversations
            .entry(incoming.conversation_id.clone())
            .and_modify(|existing| {
                if !incoming.root_source.is_empty() {
                    existing.root_source = incoming.root_source.clone();
                }
                if !incoming.title.is_empty() {
                    existing.title = incoming.title.clone();
                }
                if !incoming.project.is_empty() && incoming.project != "(unknown)" {
                    existing.project = incoming.project.clone();
                }
                if !incoming.workspace_uri.is_empty() {
                    existing.workspace_uri = incoming.workspace_uri.clone();
                }
                if !incoming.parent_conversation_id.is_empty() {
                    existing.parent_conversation_id = incoming.parent_conversation_id.clone();
                }
                if incoming.last_modified_ts > existing.last_modified_ts {
                    existing.last_modified_ts = incoming.last_modified_ts;
                }
            })
            .or_insert_with(|| incoming.clone());
    }
}

pub fn default_cache_path() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        PathBuf::from(xdg).join("agystat").join("cache.sqlite")
    } else {
        home_dir()
            .join(".cache")
            .join("agystat")
            .join("cache.sqlite")
    }
}

impl Store {
    pub fn open(path: Option<&Path>) -> Result<Self> {
        let conn = match path {
            Some(p) => {
                if let Some(parent) = p.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                Connection::open(p)?
            }
            None => Connection::open_in_memory()?,
        };

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16000;",
        )?;

        let ver: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if ver != SCHEMA_VERSION {
            conn.execute_batch(
                "DROP TABLE IF EXISTS file_state;
                 DROP TABLE IF EXISTS events;
                 DROP TABLE IF EXISTS conversations;
                 CREATE TABLE file_state (
                     path TEXT PRIMARY KEY,
                     root_source TEXT NOT NULL,
                     conversation_id TEXT NOT NULL,
                     inode INTEGER NOT NULL,
                     mtime_ns INTEGER NOT NULL,
                     size INTEGER NOT NULL,
                     byte_offset INTEGER NOT NULL,
                     last_model TEXT
                 );
                 CREATE TABLE events (
                     conversation_id TEXT NOT NULL,
                     step_index INTEGER NOT NULL,
                     root_source TEXT NOT NULL,
                     ts_epoch INTEGER NOT NULL,
                     model TEXT NOT NULL,
                     step_type TEXT NOT NULL,
                     input_tokens INTEGER NOT NULL,
                     cache_read_tokens INTEGER NOT NULL,
                     output_tokens INTEGER NOT NULL,
                     PRIMARY KEY (conversation_id, step_index)
                 );
                 CREATE INDEX idx_events_ts ON events(ts_epoch);
                 CREATE TABLE conversations (
                     conversation_id TEXT PRIMARY KEY,
                     root_source TEXT NOT NULL DEFAULT '',
                     title TEXT NOT NULL DEFAULT '',
                     project TEXT NOT NULL DEFAULT '(unknown)',
                     workspace_uri TEXT NOT NULL DEFAULT '',
                     parent_conversation_id TEXT NOT NULL DEFAULT '',
                     last_modified_ts INTEGER NOT NULL DEFAULT 0
                 );",
            )?;
            conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        }

        Ok(Self { conn })
    }

    pub fn load_file_states(&self) -> Result<HashMap<String, FileState>> {
        let mut stmt = self.conn.prepare(
            "SELECT path, root_source, conversation_id, inode, mtime_ns, size, byte_offset, last_model
             FROM file_state",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(FileState {
                path: row.get(0)?,
                root_source: row.get(1)?,
                conversation_id: row.get(2)?,
                inode: row.get::<_, i64>(3)? as u64,
                mtime_ns: row.get(4)?,
                size: row.get::<_, i64>(5)? as u64,
                byte_offset: row.get::<_, i64>(6)? as u64,
                last_model: row.get(7)?,
            })
        })?;
        let mut map = HashMap::new();
        for r in rows.flatten() {
            map.insert(r.path.clone(), r);
        }
        Ok(map)
    }

    pub fn load_dataset(&self) -> Result<Dataset> {
        let mut ds = Dataset::default();

        {
            let mut stmt = self.conn.prepare(
                "SELECT conversation_id, step_index, root_source, ts_epoch, model, step_type,
                        input_tokens, cache_read_tokens, output_tokens
                 FROM events",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(TokenEvent {
                    conversation_id: row.get(0)?,
                    step_index: row.get(1)?,
                    root_source: row.get(2)?,
                    ts_epoch: row.get(3)?,
                    model: row.get(4)?,
                    step_type: row.get(5)?,
                    input_tokens: row.get::<_, i64>(6)? as u64,
                    cache_read_tokens: row.get::<_, i64>(7)? as u64,
                    output_tokens: row.get::<_, i64>(8)? as u64,
                })
            })?;
            for r in rows.flatten() {
                ds.events.insert((r.conversation_id.clone(), r.step_index), r);
            }
        }

        {
            let mut stmt = self.conn.prepare(
                "SELECT conversation_id, root_source, title, project, workspace_uri,
                        parent_conversation_id, last_modified_ts
                 FROM conversations",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(ConversationMeta {
                    conversation_id: row.get(0)?,
                    root_source: row.get(1)?,
                    title: row.get(2)?,
                    project: row.get(3)?,
                    workspace_uri: row.get(4)?,
                    parent_conversation_id: row.get(5)?,
                    last_modified_ts: row.get(6)?,
                })
            })?;
            for r in rows.flatten() {
                ds.conversations.insert(r.conversation_id.clone(), r);
            }
        }

        Ok(ds)
    }

    pub fn apply_batch(&mut self, batch: &ScanBatch) -> Result<()> {
        if batch.file_results.is_empty()
            && batch.conv_metas.is_empty()
            && batch.summary_db_states.is_empty()
        {
            return Ok(());
        }

        let tx = self.conn.transaction()?;
        {
            let mut del_events = tx.prepare_cached("DELETE FROM events WHERE conversation_id = ?1")?;
            let mut ins_event = tx.prepare_cached(
                "INSERT OR REPLACE INTO events
                 (conversation_id, step_index, root_source, ts_epoch, model, step_type,
                  input_tokens, cache_read_tokens, output_tokens)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            let mut ins_state = tx.prepare_cached(
                "INSERT OR REPLACE INTO file_state
                 (path, root_source, conversation_id, inode, mtime_ns, size, byte_offset, last_model)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;

            for fr in &batch.file_results {
                if fr.reset_existing {
                    del_events.execute(params![fr.new_state.conversation_id])?;
                }
                for ev in &fr.events {
                    ins_event.execute(params![
                        ev.conversation_id,
                        ev.step_index,
                        ev.root_source,
                        ev.ts_epoch,
                        ev.model,
                        ev.step_type,
                        ev.input_tokens as i64,
                        ev.cache_read_tokens as i64,
                        ev.output_tokens as i64,
                    ])?;
                }
                let s = &fr.new_state;
                ins_state.execute(params![
                    s.path,
                    s.root_source,
                    s.conversation_id,
                    s.inode as i64,
                    s.mtime_ns,
                    s.size as i64,
                    s.byte_offset as i64,
                    s.last_model,
                ])?;
            }

            let mut ins_meta = tx.prepare_cached(
                "INSERT INTO conversations
                 (conversation_id, root_source, title, project, workspace_uri,
                  parent_conversation_id, last_modified_ts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(conversation_id) DO UPDATE SET
                   root_source = CASE WHEN excluded.root_source != '' THEN excluded.root_source ELSE conversations.root_source END,
                   title = CASE WHEN excluded.title != '' THEN excluded.title ELSE conversations.title END,
                   project = CASE WHEN excluded.project != '' AND excluded.project != '(unknown)' THEN excluded.project ELSE conversations.project END,
                   workspace_uri = CASE WHEN excluded.workspace_uri != '' THEN excluded.workspace_uri ELSE conversations.workspace_uri END,
                   parent_conversation_id = CASE WHEN excluded.parent_conversation_id != '' THEN excluded.parent_conversation_id ELSE conversations.parent_conversation_id END,
                   last_modified_ts = MAX(conversations.last_modified_ts, excluded.last_modified_ts)",
            )?;

            for m in &batch.conv_metas {
                ins_meta.execute(params![
                    m.conversation_id,
                    m.root_source,
                    m.title,
                    m.project,
                    m.workspace_uri,
                    m.parent_conversation_id,
                    m.last_modified_ts,
                ])?;
            }

            for s in &batch.summary_db_states {
                ins_state.execute(params![
                    s.path,
                    s.root_source,
                    s.conversation_id,
                    s.inode as i64,
                    s.mtime_ns,
                    s.size as i64,
                    s.byte_offset as i64,
                    s.last_model,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
