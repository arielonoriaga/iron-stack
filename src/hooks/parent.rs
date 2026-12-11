use std::collections::HashSet;

const MAX_ANCESTOR_HOPS: usize = 10;

const GENERIC_CLIENT_NAMES: &[&str] = &[
    "",
    "rmcp",
    "mcp-client",
    "mcp",
    "stdio",
    "client",
    "node",
    "nodejs",
    "python",
    "python3",
    "bun",
    "deno",
    "sh",
    "bash",
    "zsh",
    "ssh",
    "sshd",
];

fn has_token(haystack: &str, needle: &str) -> bool {
    let mut from = 0usize;
    while let Some(rel) = haystack[from..].find(needle) {
        let start = from + rel;
        let end = start + needle.len();
        let before_ok = start == 0
            || haystack[..start]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_alphanumeric());
        let after_ok = end == haystack.len()
            || haystack[end..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        from = end;
    }
    false
}

/// Classifies a process comm/cmdline string into a canonical agent family when recognizable.
/// Uses token boundaries so unrelated substrings like `sandboxed` never match `zed`.
pub fn classify_process_label(comm: &str, cmdline: &str) -> Option<&'static str> {
    let comm_l = comm.trim().to_ascii_lowercase();
    let argv0_base = cmdline
        .split_whitespace()
        .next()
        .and_then(|a| a.rsplit('/').next())
        .unwrap_or("")
        .to_ascii_lowercase();
    let cmd_l = cmdline.to_ascii_lowercase();

    if comm_l.contains("antigravity")
        || has_token(&cmd_l, "antigravity")
        || comm_l == "agy"
        || argv0_base == "agy"
        || has_token(&cmd_l, "agy")
    {
        return Some("antigravity");
    }
    if comm_l == "claude" || argv0_base == "claude" || has_token(&cmd_l, "claude") {
        return Some("claude");
    }
    if comm_l == "codex" || argv0_base == "codex" || has_token(&cmd_l, "codex") {
        return Some("codex");
    }
    if comm_l == "opencode" || argv0_base == "opencode" || has_token(&cmd_l, "opencode") {
        return Some("opencode");
    }
    if comm_l == "cursor" || argv0_base == "cursor" || has_token(&cmd_l, "cursor") {
        return Some("cursor");
    }
    if comm_l == "windsurf" || argv0_base == "windsurf" || has_token(&cmd_l, "windsurf") {
        return Some("windsurf");
    }
    if comm_l == "gemini" || argv0_base == "gemini" || has_token(&cmd_l, "gemini") {
        return Some("gemini");
    }
    if comm_l == "zed" || comm_l == "zed-editor" || argv0_base == "zed" || argv0_base == "zed-editor" {
        return Some("zed");
    }
    if comm_l == "code"
        || comm_l == "code-insiders"
        || has_token(&cmd_l, "vscode")
        || has_token(&cmd_l, "code-insiders")
    {
        return Some("vscode");
    }
    None
}

/// Returns `true` if the reported MCP `clientInfo.name` is missing or a generic runtime wrapper.
pub fn is_generic_client_name(name: Option<&str>) -> bool {
    let Some(raw) = name else {
        return true;
    };
    let lower = raw.trim().to_ascii_lowercase();
    GENERIC_CLIENT_NAMES.contains(&lower.as_str())
}

/// Parses parent PID from Linux `/proc/<pid>/stat` (safely handling process names containing spaces/parens).
pub fn parse_proc_stat_ppid(stat: &str) -> Option<u32> {
    let close_paren = stat.rfind(')')?;
    let after = stat.get(close_paren + 2..)?;
    // Fields after `) `: state (0), ppid (1)
    let ppid_str = after.split_whitespace().nth(1)?;
    ppid_str.parse::<u32>().ok().filter(|&p| p > 0)
}

#[cfg(target_os = "linux")]
fn read_proc_info(pid: u32) -> Option<(u32, String, String)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ppid = parse_proc_stat_ppid(&stat)?;
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .unwrap_or_default()
        .trim()
        .to_owned();
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| {
            bytes
                .into_iter()
                .map(|b| if b == 0 { b' ' } else { b })
                .collect::<Vec<_>>()
        })
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    Some((ppid, comm, cmdline))
}

#[cfg(not(target_os = "linux"))]
fn read_proc_info(_pid: u32) -> Option<(u32, String, String)> {
    None
}

fn is_ephemeral_shell(comm: &str) -> bool {
    matches!(
        comm.trim().to_ascii_lowercase().as_str(),
        "sh" | "bash" | "zsh" | "dash" | "fish" | "ash"
    )
}

/// Returns a stable host ancestor PID (walking past ephemeral shell wrappers like `sh`/`bash`)
/// for fallback session scoping when a hook payload omits `session_id`/`conversationId`.
pub fn fallback_session_pid() -> u32 {
    let self_pid = std::process::id();
    let mut visited = HashSet::new();
    visited.insert(self_pid);
    let Some((mut pid, _, _)) = read_proc_info(self_pid) else {
        #[cfg(unix)]
        {
            return std::os::unix::process::parent_id();
        }
        #[cfg(not(unix))]
        {
            return self_pid;
        }
    };
    let mut best = pid;
    for _ in 0..4 {
        if pid <= 1 || !visited.insert(pid) {
            break;
        }
        let Some((ppid, comm, _)) = read_proc_info(pid) else {
            break;
        };
        best = pid;
        if !is_ephemeral_shell(&comm) {
            return pid;
        }
        if ppid <= 1 {
            break;
        }
        pid = ppid;
    }
    best
}

/// Walks the process ancestor chain starting at our PARENT PID (never inspecting `iron`'s
/// own cmdline, up to 10 hops, cycle-guarded) to fingerprint the real host agent when
/// `clientInfo.name` is missing or generic.
pub fn detect_client_from_ancestors() -> Option<&'static str> {
    if let Ok(env_agent) = std::env::var("IRON_AGENT")
        && let Some(family) = classify_process_label(&env_agent, "")
    {
        return Some(family);
    }
    let self_pid = std::process::id();
    let mut visited = HashSet::new();
    visited.insert(self_pid);
    let (mut pid, _, _) = read_proc_info(self_pid)?;
    for _ in 0..MAX_ANCESTOR_HOPS {
        if pid <= 1 || !visited.insert(pid) {
            break;
        }
        let Some((ppid, comm, cmdline)) = read_proc_info(pid) else {
            break;
        };
        if let Some(family) = classify_process_label(&comm, &cmdline) {
            return Some(family);
        }
        pid = ppid;
    }
    None
}

/// Resolves the best available client label from `clientInfo.name`, falling back
/// to ancestor-PID fingerprinting when `clientInfo.name` is missing or generic.
pub fn resolve_client_name(reported: Option<&str>) -> String {
    if let Some(name) = reported
        && !is_generic_client_name(Some(name))
    {
        return name.trim().to_owned();
    }
    if let Some(detected) = detect_client_from_ancestors() {
        return detected.to_owned();
    }
    reported
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_ppid_even_with_spaces_and_parens_in_comm() {
        assert_eq!(
            parse_proc_stat_ppid("12345 (claude (code) helper) S 9876 9876 9876 0 -1"),
            Some(9876)
        );
        assert_eq!(parse_proc_stat_ppid("1 (systemd) S 0 1 1"), None);
    }

    #[test]
    fn classifies_host_agents_and_detects_generic_client_names() {
        assert_eq!(
            classify_process_label("node", "/usr/bin/node /home/u/.npm/bin/claude"),
            Some("claude")
        );
        assert_eq!(
            classify_process_label("agy", "/usr/local/bin/agy --stdio"),
            Some("antigravity")
        );
        assert_eq!(
            classify_process_label("codex", "/opt/codex/bin/codex"),
            Some("codex")
        );
        assert_eq!(classify_process_label("bash", "-bash"), None);
        // Substrings containing `zed` must NEVER misclassify as Zed editor
        assert_eq!(
            classify_process_label("node", "/usr/bin/node --sandboxed --authorized"),
            None
        );
        assert_eq!(classify_process_label("zed", "/usr/bin/zed"), Some("zed"));

        assert!(is_generic_client_name(Some("rmcp")));
        assert!(is_generic_client_name(Some("mcp-client")));
        assert!(is_generic_client_name(None));
        assert!(!is_generic_client_name(Some("claude-code")));
        assert_eq!(resolve_client_name(Some("claude-code")), "claude-code");
        assert_ne!(fallback_session_pid(), std::process::id());
    }
}
