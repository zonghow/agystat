use crate::discovery::DataRoot;
use chrono::DateTime;
use memchr::{memchr, memmem};
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> (u64, i64) {
    use std::os::unix::fs::MetadataExt;
    let mtime_ns = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
    (meta.ino(), mtime_ns)
}

#[cfg(not(unix))]
fn file_identity(meta: &fs::Metadata) -> (u64, i64) {
    use std::time::UNIX_EPOCH;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    (0, mtime_ns)
}

#[derive(Debug, Clone)]
pub struct FileState {
    pub path: String,
    pub root_source: String,
    pub conversation_id: String,
    pub inode: u64,
    pub mtime_ns: i64,
    pub size: u64,
    pub byte_offset: u64,
    pub last_model: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TokenEvent {
    pub conversation_id: String,
    pub step_index: i64,
    pub root_source: String,
    pub ts_epoch: i64,
    pub model: String,
    pub step_type: String,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct ConversationMeta {
    pub conversation_id: String,
    pub root_source: String,
    pub title: String,
    pub project: String,
    pub workspace_uri: String,
    pub parent_conversation_id: String,
    pub last_modified_ts: i64,
}

#[derive(Debug, Clone)]
pub struct FileScanResult {
    pub new_state: FileState,
    pub reset_existing: bool,
    pub events: Vec<TokenEvent>,
}

#[derive(Debug, Clone, Default)]
pub struct ScanStats {
    pub roots_discovered: usize,
    pub files_total: usize,
    pub files_scanned: usize,
    pub bytes_read: u64,
    pub new_events: usize,
    pub meta_dbs_read: usize,
    pub elapsed_ms: f64,
}

pub struct ScanBatch {
    pub file_results: Vec<FileScanResult>,
    pub conv_metas: Vec<ConversationMeta>,
    pub summary_db_states: Vec<FileState>,
    pub stats: ScanStats,
}

#[derive(Debug, Deserialize)]
struct RawTranscriptLine<'a> {
    step_index: Option<i64>,
    #[serde(rename = "type")]
    step_type: Option<&'a str>,
    created_at: Option<&'a str>,
    model: Option<&'a str>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

struct DiscoveredFile {
    path: PathBuf,
    path_str: String,
    root_source: String,
    conversation_id: String,
    inode: u64,
    mtime_ns: i64,
    size: u64,
}

pub fn scan_roots(
    roots: &[DataRoot],
    prev_states: &HashMap<String, FileState>,
) -> ScanBatch {
    let t0 = Instant::now();
    let mut discovered: Vec<DiscoveredFile> = Vec::with_capacity(256);

    for root in roots {
        let brain_dir = root.path.join("brain");
        let Ok(entries) = fs::read_dir(&brain_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let conv_name = entry.file_name();
            let Some(conv_id) = conv_name.to_str() else {
                continue;
            };
            if conv_id.starts_with('.') {
                continue;
            }
            let transcript = entry
                .path()
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            let Ok(meta) = fs::metadata(&transcript) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let path_str = transcript.to_string_lossy().into_owned();
            let (inode, mtime_ns) = file_identity(&meta);
            discovered.push(DiscoveredFile {
                path: transcript,
                path_str,
                root_source: root.label.clone(),
                conversation_id: conv_id.to_string(),
                inode,
                mtime_ns,
                size: meta.len(),
            });
        }
    }

    let files_total = discovered.len();

    // Filter to only files whose (inode, size, mtime_ns) changed since last persisted scan
    let to_scan: Vec<(DiscoveredFile, Option<FileState>)> = discovered
        .into_iter()
        .filter_map(|df| {
            if let Some(prev) = prev_states.get(&df.path_str)
                && prev.inode == df.inode
                && prev.size == df.size
                && prev.mtime_ns == df.mtime_ns
            {
                return None;
            }
            let prev = prev_states.get(&df.path_str).cloned();
            Some((df, prev))
        })
        .collect();

    let files_scanned = to_scan.len();

    // Parallel SIMD-prefiltered incremental scan across all changed/new files
    let scanned: Vec<(FileScanResult, u64)> = to_scan
        .into_par_iter()
        .filter_map(|(df, prev)| scan_single_file(df, prev.as_ref()))
        .collect();

    let mut bytes_read = 0u64;
    let mut new_events = 0usize;
    let mut file_results = Vec::with_capacity(scanned.len());
    for (res, read_len) in scanned {
        bytes_read += read_len;
        new_events += res.events.len();
        file_results.push(res);
    }

    // Incrementally read conversation_summaries.db (watching both .db and .db-wal mtime/size)
    let mut conv_metas = Vec::new();
    let mut summary_db_states = Vec::new();
    let mut meta_dbs_read = 0usize;

    for root in roots {
        let db_path = root.path.join("conversation_summaries.db");
        let Ok(db_meta) = fs::metadata(&db_path) else {
            continue;
        };
        let wal_path = root.path.join("conversation_summaries.db-wal");
        let wal_meta = fs::metadata(&wal_path).ok();

        let (db_inode, db_mtime_ns) = file_identity(&db_meta);
        let wal_mtime_ns = wal_meta
            .as_ref()
            .map(|m| file_identity(m).1)
            .unwrap_or(0);
        let combined_mtime = db_mtime_ns.max(wal_mtime_ns);
        let combined_size = db_meta.len() + wal_meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let key = format!("__summary_db__:{}", db_path.to_string_lossy());

        if let Some(prev) = prev_states.get(&key)
            && prev.inode == db_inode
            && prev.mtime_ns == combined_mtime
            && prev.size == combined_size
        {
            continue;
        }

        if let Some(rows) = read_summary_db(&db_path, &root.label, &root.path) {
            meta_dbs_read += 1;
            conv_metas.extend(rows);
            summary_db_states.push(FileState {
                path: key,
                root_source: root.label.clone(),
                conversation_id: String::new(),
                inode: db_inode,
                mtime_ns: combined_mtime,
                size: combined_size,
                byte_offset: 0,
                last_model: None,
            });
        }
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    ScanBatch {
        file_results,
        conv_metas,
        summary_db_states,
        stats: ScanStats {
            roots_discovered: roots.len(),
            files_total,
            files_scanned,
            bytes_read,
            new_events,
            meta_dbs_read,
            elapsed_ms,
        },
    }
}

fn scan_single_file(df: DiscoveredFile, prev: Option<&FileState>) -> Option<(FileScanResult, u64)> {
    let mut file = File::open(&df.path).ok()?;

    let (start_offset, reset_existing, mut last_model) = match prev {
        Some(p) if p.inode == df.inode && df.size >= p.byte_offset => {
            (p.byte_offset, false, p.last_model.clone())
        }
        Some(_) => (0u64, true, None),
        None => (0u64, false, None),
    };

    let to_read = df.size.saturating_sub(start_offset);
    if to_read == 0 {
        return Some((
            FileScanResult {
                new_state: FileState {
                    path: df.path_str,
                    root_source: df.root_source,
                    conversation_id: df.conversation_id,
                    inode: df.inode,
                    mtime_ns: df.mtime_ns,
                    size: df.size,
                    byte_offset: start_offset,
                    last_model,
                },
                reset_existing,
                events: Vec::new(),
            },
            0,
        ));
    }

    if start_offset > 0 {
        file.seek(SeekFrom::Start(start_offset)).ok()?;
    }

    let mut buf = Vec::with_capacity(to_read.min(32 * 1024 * 1024) as usize + 64);
    file.read_to_end(&mut buf).ok()?;
    let read_len = buf.len() as u64;

    let token_finder = memmem::Finder::new(b"\"input_tokens\"");
    let mut events = Vec::new();
    let mut pos = 0usize;
    let mut consumed = 0usize;

    while pos < buf.len() {
        let Some(nl_rel) = memchr(b'\n', &buf[pos..]) else {
            // Incomplete trailing line currently being written; leave byte_offset before it
            break;
        };
        let line_end = pos + nl_rel;
        let line = trim_cr(&buf[pos..line_end]);
        pos = line_end + 1;
        consumed = pos;

        if line.is_empty() || token_finder.find(line).is_none() {
            continue;
        }

        if let Ok(parsed) = serde_json::from_slice::<RawTranscriptLine>(line)
            && let Some(input_tokens) = parsed.input_tokens
        {
            let step_index = parsed.step_index.unwrap_or(0);
            let step_type = parsed.step_type.unwrap_or("PLANNER_RESPONSE").to_string();
            let ts_epoch = parsed
                .created_at
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp())
                .unwrap_or(0);

            let model = match parsed.model.filter(|m| !m.is_empty()) {
                Some(m) => {
                    let s = m.to_string();
                    last_model = Some(s.clone());
                    s
                }
                None => last_model
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string()),
            };

            events.push(TokenEvent {
                conversation_id: df.conversation_id.clone(),
                step_index,
                root_source: df.root_source.clone(),
                ts_epoch,
                model,
                step_type,
                input_tokens,
                cache_read_tokens: parsed.cache_read_tokens.unwrap_or(0),
                output_tokens: parsed.output_tokens.unwrap_or(0),
            });
        }
    }

    let new_offset = start_offset + consumed as u64;

    Some((
        FileScanResult {
            new_state: FileState {
                path: df.path_str,
                root_source: df.root_source,
                conversation_id: df.conversation_id,
                inode: df.inode,
                mtime_ns: df.mtime_ns,
                size: df.size,
                byte_offset: new_offset,
                last_model,
            },
            reset_existing,
            events,
        },
        read_len,
    ))
}

#[inline]
fn trim_cr(s: &[u8]) -> &[u8] {
    match s.last() {
        Some(b'\r') => &s[..s.len() - 1],
        _ => s,
    }
}

fn read_summary_db(
    db_path: &Path,
    root_label: &str,
    root_dir: &Path,
) -> Option<Vec<ConversationMeta>> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags).ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(50));

    let mut stmt = conn
        .prepare(
            "SELECT conversation_id, title, workspace_uris, parent_conversation_id, last_modified_time
             FROM conversation_summaries",
        )
        .ok()?;

    let mut out = Vec::new();
    let rows = stmt
        .query_map([], |row| {
            let cid: String = row.get(0)?;
            let title: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
            let ws_raw: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            let parent: String = row.get::<_, Option<String>>(3)?.unwrap_or_default();
            let mtime_raw: String = row.get::<_, Option<String>>(4)?.unwrap_or_default();
            Ok((cid, title, ws_raw, parent, mtime_raw))
        })
        .ok()?;

    let brain_dir = root_dir.join("brain");
    for row in rows.flatten() {
        let (cid, title, ws_raw, parent, mtime_raw) = row;
        // Only attribute root_source if this root actually owns the conversation directory;
        // otherwise still keep metadata (title/workspace/parent) with empty root_source
        // so store won't overwrite the real owner root.
        let owned = brain_dir.join(&cid).is_dir();
        let (project, workspace_uri) = parse_workspace_uris(&ws_raw);
        let last_modified_ts = parse_summary_timestamp(&mtime_raw);
        out.push(ConversationMeta {
            conversation_id: cid,
            root_source: if owned {
                root_label.to_string()
            } else {
                String::new()
            },
            title,
            project,
            workspace_uri,
            parent_conversation_id: parent,
            last_modified_ts,
        });
    }

    Some(out)
}

fn parse_summary_timestamp(raw: &str) -> i64 {
    if raw.is_empty() || raw.starts_with("0001-") {
        return 0;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return dt.timestamp();
    }
    // Go sql datetime format: "2026-12-08 04:15:12.123456+00:00"
    let normalized = raw.replacen(' ', "T", 1);
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return dt.timestamp();
    }
    0
}

pub fn parse_workspace_uris(raw: &str) -> (String, String) {
    let uris: Vec<String> = serde_json::from_str(raw).unwrap_or_default();
    let first = match uris.first() {
        Some(u) if !u.is_empty() => u.clone(),
        _ => return ("(unknown)".to_string(), String::new()),
    };
    let clean = strip_file_uri(&first);
    let project = normalize_project_name(&clean);
    (project, clean)
}

fn strip_file_uri(uri: &str) -> String {
    let s = uri.strip_prefix("file://").unwrap_or(uri);
    percent_decode(s)
}

/// Full UTF-8 percent-decoding for file:// URIs (supports Chinese, spaces, special chars).
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    if !bytes.contains(&b'%') {
        return input.to_string();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn normalize_project_name(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "(unknown)".to_string();
    }

    // Pattern: .../.t3/worktrees/<project>/t3-...
    if let Some(idx) = trimmed.find("/.t3/worktrees/") {
        let rest = &trimmed[idx + "/.t3/worktrees/".len()..];
        if let Some(proj) = rest.split('/').next()
            && !proj.is_empty()
        {
            return proj.to_string();
        }
    }

    // Pattern: .../.local/share/opencode/worktree/<hash>/<project>
    if let Some(idx) = trimmed.find("/opencode/worktree/") {
        let rest = &trimmed[idx + "/opencode/worktree/".len()..];
        let mut parts = rest.split('/').filter(|p| !p.is_empty());
        let first = parts.next();
        let second = parts.next();
        if let Some(proj) = second.or(first) {
            return proj.to_string();
        }
    }

    // Pattern: .../.paseo/worktrees/<id>/<project>
    if let Some(idx) = trimmed.find("/.paseo/worktrees/") {
        let rest = &trimmed[idx + "/.paseo/worktrees/".len()..];
        let mut parts = rest.split('/').filter(|p| !p.is_empty());
        let first = parts.next();
        let second = parts.next();
        if let Some(proj) = second.or(first) {
            return proj.to_string();
        }
    }

    // Check if it is the user's home directory itself
    let home = crate::discovery::home_dir();
    let home_str = home.to_string_lossy();
    let canon_home = fs::canonicalize(&home)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if trimmed == home_str.trim_end_matches('/')
        || (!canon_home.is_empty() && trimmed == canon_home.trim_end_matches('/'))
    {
        return "~".to_string();
    }

    Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_t3_worktree() {
        let (proj, _) = parse_workspace_uris(
            r#"["file:///home/zonghao/.t3/worktrees/finder-workspace/t3-65b4e996-088e1df472805b"]"#,
        );
        assert_eq!(proj, "finder-workspace");
    }

    #[test]
    fn test_normalize_direct_dir() {
        let (proj, _) = parse_workspace_uris(r#"["file:///home/zonghao/finder-workspace"]"#);
        assert_eq!(proj, "finder-workspace");
    }

    #[test]
    fn test_percent_decode_cjk_and_spaces() {
        let (proj, uri) =
            parse_workspace_uris(r#"["file:///Users/alice/%E9%A1%B9%E7%9B%AE%20Demo"]"#);
        assert_eq!(proj, "项目 Demo");
        assert_eq!(uri, "/Users/alice/项目 Demo");
    }
}
