use chrono::Local;
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Instant;

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaBucket {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub window: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub remaining_fraction: f64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub reset_time: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaGroup {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub buckets: Vec<QuotaBucket>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuotaSnapshot {
    pub groups: Vec<QuotaGroup>,
    pub fetched_at: String,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone)]
pub enum QuotaState {
    Disabled,
    Loading,
    Ready(QuotaSnapshot),
    Error(String),
}

#[derive(Debug, Deserialize)]
struct AgyUsageEnvelope {
    command: Option<AgyCommand>,
}

#[derive(Debug, Deserialize)]
struct AgyCommand {
    data: Option<AgyQuotaData>,
}

#[derive(Debug, Deserialize)]
struct AgyQuotaData {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    groups: Vec<QuotaGroup>,
}

fn parse_quota_groups(bytes: &[u8]) -> Result<Vec<QuotaGroup>, String> {
    let env: AgyUsageEnvelope =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid quota JSON: {e}"))?;
    Ok(env
        .command
        .and_then(|c| c.data)
        .map(|d| d.groups)
        .unwrap_or_default())
}

pub fn fetch_quota_blocking() -> Result<QuotaSnapshot, String> {
    let t0 = Instant::now();
    let mut cmd = Command::new("agy");
    cmd.args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Prevent `agy` from probing terminal capabilities (OSC 11 / DA / XTVERSION),
        // whose responses would otherwise be read by agystat's TUI event loop as phantom keypresses.
        .env("TERM", "dumb")
        .env("NO_COLOR", "1")
        .env("CI", "1")
        .env_remove("COLORTERM")
        .env_remove("LC_TERMINAL")
        .env_remove("LC_TERMINAL_VERSION")
        .env_remove("ITERM_SESSION_ID");

    // Detach from the parent's controlling terminal (/dev/tty) at the OS level so the child
    // can never write escape queries to our TTY or alter termios, even if TERM=dumb is ignored.
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }

    // Detach from the parent console on Windows (CREATE_NO_WINDOW) while keeping pipes intact.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("failed to run `agy usage`: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            format!("`agy usage` exited with {}", output.status)
        } else {
            format!("`agy usage` failed: {}", truncate_err(msg))
        });
    }

    let groups = parse_quota_groups(&output.stdout)?;

    Ok(QuotaSnapshot {
        groups,
        fetched_at: Local::now().format("%H:%M:%S").to_string(),
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

fn truncate_err(s: &str) -> String {
    let first_line = s.lines().next().unwrap_or(s);
    if first_line.len() > 80 {
        format!("{}...", &first_line[..80])
    } else {
        first_line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_quota_allows_missing_or_null_reset_time() {
        let payload = br#"{
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.66,"reset_time":"2026-12-13T04:21:18Z"},
                                {"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":1,"reset_time":null}
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1}
                            ]
                        }
                    ]
                }
            }
        }"#;

        let groups = parse_quota_groups(payload).expect("should parse quota payload");
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].buckets[1].reset_time, "");
        assert_eq!(groups[1].buckets[0].remaining_fraction, 1.0);
        assert_eq!(groups[1].buckets[0].reset_time, "");
    }
}
