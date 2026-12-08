use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataRoot {
    pub label: String,
    pub path: PathBuf,
}

#[derive(Debug, Deserialize)]
struct UserConfig {
    #[serde(default)]
    extra_roots: Vec<ExtraRootConfig>,
}

#[derive(Debug, Deserialize)]
struct ExtraRootConfig {
    label: Option<String>,
    path: String,
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn discover_roots(cli_extra_roots: &[String]) -> Vec<DataRoot> {
    let home = home_dir();
    let mut roots: Vec<DataRoot> = Vec::new();
    let mut seen_canonical: HashSet<PathBuf> = HashSet::new();

    let mut try_add = |label: String, path: PathBuf| {
        if !path.is_dir() {
            return;
        }
        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen_canonical.insert(canon.clone()) {
            roots.push(DataRoot { label, path: canon });
        }
    };

    // 1. t3code isolated antigravity-acp provider roots (supports multiple hashes)
    for pattern_rel in t3_glob_patterns() {
        let pattern = home.join(pattern_rel);
        if let Some(pat) = pattern.to_str()
            && let Ok(entries) = glob::glob(pat)
        {
            for entry in entries.flatten() {
                try_add("t3code".to_string(), entry);
            }
        }
    }

    // 2. Standard agy CLI / remote-control root
    try_add("agy-cli".to_string(), home.join(".gemini/antigravity-cli"));

    // 3. Antigravity App / IDE root
    try_add("antigravity".to_string(), home.join(".gemini/antigravity"));

    // 4. Orca ACP root (Linux + macOS paths)
    try_add(
        "orca".to_string(),
        home.join(".config/orca/antigravity-chat/antigravity-acp"),
    );
    #[cfg(target_os = "macos")]
    try_add(
        "orca".to_string(),
        home.join("Library/Application Support/orca/antigravity-chat/antigravity-acp"),
    );

    // 5. Dynamic discovery of running `agy` processes (Linux /proc, macOS ps)
    for (label, path) in discover_from_running_processes(&home) {
        try_add(label, path);
    }

    // 6. Optional user config: ~/.config/agystat/config.json
    let cfg_path = home.join(".config/agystat/config.json");
    if let Ok(content) = fs::read_to_string(&cfg_path)
        && let Ok(cfg) = serde_json::from_str::<UserConfig>(&content)
    {
        for item in cfg.extra_roots {
            let expanded = expand_tilde(&item.path, &home);
            let label = item
                .label
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| infer_label(&expanded));
            try_add(label, expanded);
        }
    }

    // 7. Environment variable AGYSTAT_EXTRA_ROOTS (colon-separated, optional label=path)
    if let Ok(env_roots) = std::env::var("AGYSTAT_EXTRA_ROOTS") {
        let sep = if cfg!(windows) { ';' } else { ':' };
        for raw in env_roots.split(sep).filter(|s| !s.trim().is_empty()) {
            let (label, path) = parse_extra_root_spec(raw, &home);
            try_add(label, path);
        }
    }

    // 8. CLI --extra-root flags
    for raw in cli_extra_roots {
        let (label, path) = parse_extra_root_spec(raw, &home);
        try_add(label, path);
    }

    roots
}

fn t3_glob_patterns() -> &'static [&'static str] {
    #[cfg(target_os = "macos")]
    {
        &[
            ".t3/userdata/providers/antigravity/*/antigravity-acp",
            "Library/Application Support/t3code/userdata/providers/antigravity/*/antigravity-acp",
            "Library/Application Support/T3 Code/userdata/providers/antigravity/*/antigravity-acp",
        ]
    }
    #[cfg(not(target_os = "macos"))]
    {
        &[".t3/userdata/providers/antigravity/*/antigravity-acp"]
    }
}

fn parse_extra_root_spec(raw: &str, home: &Path) -> (String, PathBuf) {
    if let Some((label, path_str)) = raw.split_once('=')
        && !label.is_empty()
        && !label.contains('/')
        && !label.contains('\\')
    {
        return (label.to_string(), expand_tilde(path_str, home));
    }
    let path = expand_tilde(raw, home);
    let label = infer_label(&path);
    (label, path)
}

fn expand_tilde(raw: &str, home: &Path) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else if raw == "~" {
        home.to_path_buf()
    } else {
        PathBuf::from(raw)
    }
}

pub fn infer_label(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.contains("/.t3/") || s.contains("/t3code/") || s.contains("/T3 Code/") {
        return "t3code".to_string();
    }
    if s.contains("/orca/") {
        return "orca".to_string();
    }
    if s.ends_with("/antigravity-cli") {
        return "agy-cli".to_string();
    }
    if s.ends_with("/antigravity") {
        return "antigravity".to_string();
    }

    // For unknown ACP clients (e.g. ~/.zed/antigravity-acp or ~/Library/Application Support/MyApp/.../antigravity-acp),
    // walk backwards skipping generic/hash segments to pick a meaningful app name.
    for comp in path.components().rev() {
        let Some(name) = comp.as_os_str().to_str() else {
            continue;
        };
        let cleaned = name.trim_start_matches('.');
        let lower = cleaned.to_ascii_lowercase();
        if cleaned.is_empty()
            || matches!(
                lower.as_str(),
                "antigravity-acp"
                    | "antigravity-cli"
                    | "antigravity-chat"
                    | "antigravity"
                    | "providers"
                    | "userdata"
                    | "data"
                    | "config"
                    | "application support"
                    | "library"
                    | "local"
                    | "share"
            )
            || is_hex_hash(cleaned)
        {
            continue;
        }
        return cleaned.to_string();
    }

    "custom".to_string()
}

fn is_hex_hash(s: &str) -> bool {
    s.len() >= 16 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn parse_agy_process_args(args: &[&str], home: &Path) -> Option<(String, PathBuf)> {
    let exe = *args.first()?;
    let is_agy = exe == "agy" || exe.ends_with("/agy") || exe.ends_with("\\agy.exe");
    if !is_agy {
        return None;
    }

    let mut gemini_dir: Option<&str> = None;
    let mut app_data_dir: Option<&str> = None;
    let mut i = 1;
    while i < args.len() {
        let arg = args[i];
        if let Some(val) = arg
            .strip_prefix("--gemini-dir=")
            .or_else(|| arg.strip_prefix("--gemini_dir="))
        {
            gemini_dir = Some(val);
        } else if (arg == "--gemini-dir" || arg == "--gemini_dir") && i + 1 < args.len() {
            gemini_dir = Some(args[i + 1]);
            i += 1;
        } else if let Some(val) = arg
            .strip_prefix("--app-data-dir=")
            .or_else(|| arg.strip_prefix("--app_data_dir="))
        {
            app_data_dir = Some(val);
        } else if (arg == "--app-data-dir" || arg == "--app_data_dir") && i + 1 < args.len() {
            app_data_dir = Some(args[i + 1]);
            i += 1;
        }
        i += 1;
    }

    if gemini_dir.is_none() && app_data_dir.is_none() {
        return None;
    }

    let base = match gemini_dir {
        Some(g) => {
            let p = PathBuf::from(g);
            if p.is_absolute() { p } else { home.join(p) }
        }
        None => home.join(".gemini"),
    };
    let app_dir = app_data_dir.unwrap_or("antigravity-cli");
    let full = {
        let p = PathBuf::from(app_dir);
        if p.is_absolute() { p } else { base.join(p) }
    };
    let label = infer_label(&full);
    Some((label, full))
}

/// Linux: scan `/proc/<pid>/cmdline` (same UID only, < 1ms, zero subprocesses).
#[cfg(target_os = "linux")]
fn discover_from_running_processes(home: &Path) -> Vec<(String, PathBuf)> {
    use std::os::unix::fs::MetadataExt;

    let mut found = Vec::new();
    let self_uid = fs::metadata("/proc/self").map(|m| m.uid()).ok();
    let Ok(proc_entries) = fs::read_dir("/proc") else {
        return found;
    };

    for entry in proc_entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Some(uid) = self_uid {
            match entry.metadata() {
                Ok(m) if m.uid() == uid => {}
                _ => continue,
            }
        }
        let cmdline_path = entry.path().join("cmdline");
        let Ok(raw) = fs::read(cmdline_path) else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let args: Vec<&str> = raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .filter_map(|s| std::str::from_utf8(s).ok())
            .collect();
        if let Some(hit) = parse_agy_process_args(&args, home) {
            found.push(hit);
        }
    }

    found
}

/// macOS: query running `agy` processes via `ps -ax -o args=`.
#[cfg(target_os = "macos")]
fn discover_from_running_processes(home: &Path) -> Vec<(String, PathBuf)> {
    use std::process::{Command, Stdio};

    let mut found = Vec::new();
    let Ok(out) = Command::new("ps")
        .args(["-ax", "-o", "args="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return found;
    };
    if !out.status.success() {
        return found;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if !line.contains("agy") {
            continue;
        }
        let args: Vec<&str> = line.split_whitespace().collect();
        if let Some(hit) = parse_agy_process_args(&args, home) {
            found.push(hit);
        }
    }
    found
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn discover_from_running_processes(_home: &Path) -> Vec<(String, PathBuf)> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_infer_label_unknown_acp_clients() {
        assert_eq!(
            infer_label(Path::new("/home/alice/.zed/antigravity-acp")),
            "zed"
        );
        assert_eq!(
            infer_label(Path::new(
                "/home/alice/.myapp/userdata/providers/antigravity/ac0a3dfd6dddb20962cecff6ee5fe65e/antigravity-acp"
            )),
            "myapp"
        );
        assert_eq!(
            infer_label(Path::new(
                "/Users/bob/Library/Application Support/t3code/userdata/providers/antigravity/1234/antigravity-acp"
            )),
            "t3code"
        );
        assert_eq!(
            infer_label(Path::new("/home/alice/.gemini/antigravity-cli")),
            "agy-cli"
        );
    }

    #[test]
    fn test_parse_agy_process_args() {
        let home = Path::new("/Users/alice");
        let args = [
            "/usr/local/bin/agy",
            "acp",
            "--gemini-dir",
            "/Users/alice/.cursor/antigravity",
            "--app-data-dir",
            "antigravity-acp",
        ];
        let (label, path) = parse_agy_process_args(&args, home).expect("should match");
        assert_eq!(label, "cursor");
        assert_eq!(
            path,
            PathBuf::from("/Users/alice/.cursor/antigravity/antigravity-acp")
        );
    }
}
