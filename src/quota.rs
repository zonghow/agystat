use chrono::Local;
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaBucket {
    pub id: String,
    pub name: String,
    pub window: String,
    pub remaining_fraction: f64,
    pub reset_time: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaGroup {
    pub name: String,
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
    #[serde(default)]
    groups: Vec<QuotaGroup>,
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

    let env: AgyUsageEnvelope = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid quota JSON: {e}"))?;
    let groups = env
        .command
        .and_then(|c| c.data)
        .map(|d| d.groups)
        .unwrap_or_default();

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
