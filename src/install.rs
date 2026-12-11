use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};

use crate::intelligence::write_private_atomic;

const BACKUP_SUFFIX: &str = ".iron.bak";
const IRON_MCP_KEY: &str = "iron-memory";
const IRON_ANTIGRAVITY_HOOK_KEY: &str = "iron-stack";
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TargetAgent {
    Claude,
    Codex,
    Antigravity,
    Gemini,
    Cursor,
    OpenCode,
}

impl TargetAgent {
    pub const ALL: [Self; 6] = [
        Self::Claude,
        Self::Codex,
        Self::Antigravity,
        Self::Gemini,
        Self::Cursor,
        Self::OpenCode,
    ];

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "antigravity" | "agy" => Ok(Self::Antigravity),
            "gemini" | "gemini-cli" => Ok(Self::Gemini),
            "cursor" => Ok(Self::Cursor),
            "opencode" => Ok(Self::OpenCode),
            other => bail!(
                "unknown agent `{other}` (expected claude|codex|antigravity|gemini|cursor|opencode|all)"
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Gemini => "gemini",
            Self::Cursor => "cursor",
            Self::OpenCode => "opencode",
        }
    }

    pub fn is_detected_in(self, home: &Path) -> bool {
        match self {
            Self::Claude => home.join(".claude").is_dir() || home.join(".claude.json").is_file(),
            Self::Codex => home.join(".codex").is_dir(),
            Self::Antigravity => {
                home.join(".gemini/config").is_dir()
                    || home.join(".gemini/antigravity-cli").is_dir()
            }
            Self::Gemini => home.join(".gemini/settings.json").is_file(),
            Self::Cursor => home.join(".cursor").is_dir(),
            Self::OpenCode => home.join(".config/opencode").is_dir(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub home: PathBuf,
    pub binary: PathBuf,
    pub agents: Vec<TargetAgent>,
    pub with_hooks: bool,
    pub hooks_only: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct FileAction {
    pub agent: &'static str,
    pub path: String,
    pub status: &'static str,
    pub detail: String,
}

impl FileAction {
    fn to_json(&self) -> Value {
        json!({
            "agent": self.agent,
            "path": self.path,
            "status": self.status,
            "detail": self.detail,
        })
    }
}

/// Detects JSONC (`//` or `/*`) comments outside JSON string literals so we refuse
/// to mutate commented JSON files rather than silently stripping user comments.
pub fn contains_json_comments(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && (bytes[i + 1] == b'/' || bytes[i + 1] == b'*') {
            return true;
        }
        i += 1;
    }
    false
}

fn validate_binary_path(binary: &Path) -> Result<String> {
    let s = binary
        .to_str()
        .context("iron binary path must be valid UTF-8")?;
    ensure!(!s.is_empty(), "iron binary path cannot be empty");
    ensure!(
        !s.chars().any(|c| c.is_control()),
        "iron binary path cannot contain control characters"
    );
    Ok(s.to_owned())
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+'))
    {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn hook_command(bin: &str, agent: TargetAgent, event: &str) -> String {
    format!("{} hook {} {}", shell_quote(bin), agent.as_str(), event)
}

fn parse_first_shell_token(cmd: &str) -> Option<(String, &str)> {
    let trimmed = cmd.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    match bytes[0] {
        b'\'' => {
            let mut out = String::new();
            let mut i = 1usize;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if trimmed[i..].starts_with("'\\''") {
                        out.push('\'');
                        i += 4;
                        continue;
                    }
                    return Some((out, trimmed[i + 1..].trim_start()));
                }
                let ch = trimmed[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
            None
        }
        b'"' => {
            let mut out = String::new();
            let mut i = 1usize;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    let ch = trimmed[i + 1..].chars().next()?;
                    out.push(ch);
                    i += 1 + ch.len_utf8();
                    continue;
                }
                if bytes[i] == b'"' {
                    return Some((out, trimmed[i + 1..].trim_start()));
                }
                let ch = trimmed[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
            None
        }
        _ => {
            let end = trimmed
                .find(char::is_whitespace)
                .unwrap_or(trimmed.len());
            Some((trimmed[..end].to_owned(), trimmed[end..].trim_start()))
        }
    }
}

fn is_iron_hook_command(cmd: &str) -> bool {
    let Some((bin, rest)) = parse_first_shell_token(cmd) else {
        return false;
    };
    let stem = Path::new(&bin)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(stem.as_str(), "iron" | "iron-stack" | "iron-memory") {
        return false;
    }
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.first().copied() != Some("hook") {
        return false;
    }
    match parts.as_slice() {
        ["hook", ev] => crate::hooks::HookEvent::parse(ev).is_ok(),
        ["hook", agent, ev] => {
            crate::hooks::AgentDialect::parse(agent).is_ok()
                && crate::hooks::HookEvent::parse(ev).is_ok()
        }
        _ => false,
    }
}

fn backup_path_for(target: &Path) -> PathBuf {
    let mut os = target.as_os_str().to_os_string();
    os.push(BACKUP_SUFFIX);
    PathBuf::from(os)
}

fn ensure_not_symlink(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing to touch symbolic link {}",
            path.display()
        );
        ensure!(
            meta.is_file(),
            "expected regular file at {}",
            path.display()
        );
        ensure!(
            meta.len() <= MAX_CONFIG_BYTES,
            "config file {} exceeds {} bytes",
            path.display(),
            MAX_CONFIG_BYTES
        );
    }
    Ok(())
}

fn read_existing_text(path: &Path) -> Result<Option<String>> {
    ensure_not_symlink(path)?;
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("failed reading {}", path.display())),
    }
}

fn create_backup_once(path: &Path, original_bytes: &[u8]) -> Result<()> {
    let bak = backup_path_for(path);
    ensure_not_symlink(&bak)?;
    if !bak.exists() {
        write_private_atomic(&bak, original_bytes, "install backup")?;
    }
    Ok(())
}

fn write_config_preserving_backup(
    path: &Path,
    original: Option<&str>,
    new_content: &str,
    dry_run: bool,
) -> Result<&'static str> {
    if original == Some(new_content) {
        return Ok("unchanged");
    }
    if dry_run {
        return Ok(if original.is_some() {
            "would_update"
        } else {
            "would_create"
        });
    }
    if let Some(orig) = original {
        create_backup_once(path, orig.as_bytes())?;
    }
    write_private_atomic(path, new_content.as_bytes(), "agent config")?;
    Ok(if original.is_some() {
        "updated"
    } else {
        "created"
    })
}

fn load_json_object(path: &Path) -> Result<std::result::Result<(Option<String>, Value), &'static str>> {
    let Some(raw) = read_existing_text(path)? else {
        return Ok(Ok((None, json!({}))));
    };
    if raw.trim().is_empty() {
        return Ok(Ok((Some(raw), json!({}))));
    }
    if contains_json_comments(&raw) {
        return Ok(Err("skipped_comments"));
    }
    let val: Value = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    ensure!(
        val.is_object(),
        "expected JSON object at root of {}",
        path.display()
    );
    Ok(Ok((Some(raw), val)))
}

fn format_json_pretty(val: &Value) -> Result<String> {
    let mut s = serde_json::to_string_pretty(val)?;
    s.push('\n');
    Ok(s)
}

fn upsert_claude_hook_event(
    hooks_obj: &mut Map<String, Value>,
    event_name: &str,
    matcher: Option<&str>,
    cmd: &str,
) {
    let arr = hooks_obj
        .entry(event_name.to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !arr.is_array() {
        *arr = Value::Array(Vec::new());
    }
    let list = arr.as_array_mut().unwrap();
    // Already present?
    let exists = list.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(Value::as_array)
            .is_some_and(|hs| {
                hs.iter()
                    .any(|h| h.get("command").and_then(Value::as_str) == Some(cmd))
            })
    });
    if exists {
        return;
    }
    // Remove stale older iron hook commands for this same event before appending the current binary path.
    for entry in list.iter_mut() {
        if let Some(hs) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
            hs.retain(|h| {
                h.get("command")
                    .and_then(Value::as_str)
                    .is_none_or(|c| !is_iron_hook_command(c))
            });
        }
    }
    list.retain(|entry| {
        entry
            .get("hooks")
            .and_then(Value::as_array)
            .is_none_or(|hs| !hs.is_empty())
    });

    let mut new_entry = Map::new();
    if let Some(m) = matcher {
        new_entry.insert("matcher".to_owned(), Value::String(m.to_owned()));
    }
    new_entry.insert(
        "hooks".to_owned(),
        json!([{"type": "command", "command": cmd, "timeout": 5}]),
    );
    list.push(Value::Object(new_entry));
}

fn remove_claude_iron_hooks(root: &mut Value) -> bool {
    let Some(hooks_obj) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut removed_any = false;
    let mut empty_events = Vec::new();
    for (event_name, arr_val) in hooks_obj.iter_mut() {
        let Some(list) = arr_val.as_array_mut() else {
            continue;
        };
        let before = list.len();
        let mut removed_here = false;
        for entry in list.iter_mut() {
            if let Some(hs) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
                let h_before = hs.len();
                hs.retain(|h| {
                    h.get("command")
                        .and_then(Value::as_str)
                        .is_none_or(|c| !is_iron_hook_command(c))
                });
                if hs.len() != h_before {
                    removed_any = true;
                    removed_here = true;
                }
            }
        }
        list.retain(|entry| {
            entry
                .get("hooks")
                .and_then(Value::as_array)
                .is_none_or(|hs| !hs.is_empty())
        });
        if list.len() != before {
            removed_any = true;
            removed_here = true;
        }
        if removed_here && list.is_empty() {
            empty_events.push(event_name.clone());
        }
    }
    for ev in empty_events {
        hooks_obj.remove(&ev);
    }
    if removed_any
        && root
            .get("hooks")
            .and_then(Value::as_object)
            .is_some_and(Map::is_empty)
        && let Some(obj) = root.as_object_mut()
    {
        obj.remove("hooks");
    }
    removed_any
}

fn remove_mcp_key_and_prune_empty(root: &mut Value, container_key: &str) -> bool {
    let removed = root
        .get_mut(container_key)
        .and_then(Value::as_object_mut)
        .and_then(|m| m.remove(IRON_MCP_KEY))
        .is_some();
    if removed
        && root
            .get(container_key)
            .and_then(Value::as_object)
            .is_some_and(Map::is_empty)
        && let Some(obj) = root.as_object_mut()
    {
        obj.remove(container_key);
    }
    removed
}

fn toml_escape_basic(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Extracts the inner text of a single-bracket TOML table header `[...]` while ignoring
/// any trailing unquoted `# ...` inline comment.
fn parse_toml_table_header(trimmed: &str) -> Option<&str> {
    if !trimmed.starts_with('[') || trimmed.starts_with("[[") {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut i = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if q == b'"' && b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = Some(b),
            b']' => {
                let after = trimmed[i + 1..].trim();
                if after.is_empty() || after.starts_with('#') {
                    return Some(trimmed[1..i].trim());
                }
                return None;
            }
            b'#' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

fn split_toml_key_path(inner: &str) -> Vec<String> {
    let mut segs = Vec::new();
    let mut cur = String::new();
    let bytes = inner.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if q == b'"'
                && b == b'\\'
                && i + 1 < bytes.len()
                && let Some(ch) = inner[i + 1..].chars().next()
            {
                cur.push(ch);
                i += 1 + ch.len_utf8();
                continue;
            }
            if b == q {
                in_quote = None;
                i += 1;
                continue;
            }
            if let Some(ch) = inner[i..].chars().next() {
                cur.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => {
                in_quote = Some(b);
                i += 1;
            }
            b'.' => {
                segs.push(cur.trim().to_owned());
                cur.clear();
                i += 1;
            }
            _ => {
                if let Some(ch) = inner[i..].chars().next() {
                    cur.push(ch);
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
    }
    if !cur.trim().is_empty() {
        segs.push(cur.trim().to_owned());
    }
    segs
}

fn is_codex_iron_section_header(trimmed: &str) -> bool {
    let Some(inner) = parse_toml_table_header(trimmed) else {
        return false;
    };
    let segs = split_toml_key_path(inner);
    segs.len() >= 2 && segs[0] == "mcp_servers" && segs[1] == IRON_MCP_KEY
}

fn contains_codex_iron_section(raw: &str) -> bool {
    remove_codex_toml_section(raw) != normalize_toml_trailing(raw)
}

fn normalize_toml_trailing(raw: &str) -> String {
    let nl = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<&str> = raw.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        String::new()
    } else {
        let mut s = lines.join(nl);
        s.push_str(nl);
        s
    }
}

/// Surgically inserts or updates `[mcp_servers.iron-memory]` inside Codex's `config.toml`
/// without altering comments, key ordering, line endings, or any other TOML table.
pub fn upsert_codex_toml(raw: &str, bin: &str) -> String {
    let nl = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let block = format!(
        "[mcp_servers.iron-memory]{nl}command = {}{nl}args = [\"mcp\"]{nl}",
        toml_escape_basic(bin)
    );
    let mut out = remove_codex_toml_section(raw);
    if !out.is_empty() && !out.ends_with(nl) {
        out.push_str(nl);
    }
    let dbl = format!("{nl}{nl}");
    if !out.is_empty() && !out.ends_with(&dbl) {
        out.push_str(nl);
    }
    out.push_str(&block);
    out
}

/// Surgically removes `[mcp_servers.iron-memory]` (and any sub-tables) from Codex `config.toml`,
/// ignoring `#` comments and triple-quoted multiline TOML strings and preserving `\r\n` if present.
pub fn remove_codex_toml_section(raw: &str) -> String {
    let nl = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out_lines: Vec<&str> = Vec::new();
    let mut skipping = false;
    let mut in_multiline: Option<&str> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(delim) = in_multiline {
            if !skipping {
                out_lines.push(line);
            }
            if trimmed.contains(delim) {
                in_multiline = None;
            }
            continue;
        }
        if !trimmed.starts_with('#') {
            if parse_toml_table_header(trimmed).is_some() {
                if is_codex_iron_section_header(trimmed) {
                    skipping = true;
                    continue;
                } else {
                    skipping = false;
                }
            } else if trimmed.starts_with("[[") {
                skipping = false;
            }
        }
        if !skipping {
            out_lines.push(line);
        }
        if !trimmed.starts_with('#') {
            // Strip any trailing comment before counting triple-quoted multiline delimiters.
            let code_part = strip_toml_trailing_comment(trimmed);
            for delim in ["\"\"\"", "'''"] {
                let count = code_part.matches(delim).count();
                if count % 2 == 1 {
                    in_multiline = Some(delim);
                    break;
                }
            }
        }
    }
    while out_lines.last().is_some_and(|l| l.trim().is_empty()) {
        out_lines.pop();
    }
    if out_lines.is_empty() {
        String::new()
    } else {
        let mut s = out_lines.join(nl);
        s.push_str(nl);
        s
    }
}

fn strip_toml_trailing_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if q == b'"' && b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = Some(b),
            b'#' => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn mutate_json_file(
    agent: TargetAgent,
    path: &Path,
    dry_run: bool,
    detail: &str,
    mutator: impl FnOnce(&mut Value),
) -> Result<FileAction> {
    match load_json_object(path)? {
        Err(status) => Ok(FileAction {
            agent: agent.as_str(),
            path: path.display().to_string(),
            status,
            detail: "refused to mutate JSON file containing // or /* comments".to_owned(),
        }),
        Ok((orig, mut val)) => {
            let before = val.clone();
            mutator(&mut val);
            let status = if orig.is_some() && val == before {
                "unchanged"
            } else {
                let pretty = format_json_pretty(&val)?;
                write_config_preserving_backup(path, orig.as_deref(), &pretty, dry_run)?
            };
            Ok(FileAction {
                agent: agent.as_str(),
                path: path.display().to_string(),
                status,
                detail: detail.to_owned(),
            })
        }
    }
}

fn uninstall_json_file(
    agent: TargetAgent,
    path: &Path,
    dry_run: bool,
    mutator: impl FnOnce(&mut Value) -> bool,
) -> Result<Option<FileAction>> {
    let bak = backup_path_for(path);
    ensure_not_symlink(path)?;
    ensure_not_symlink(&bak)?;
    if !path.exists() {
        return Ok(None);
    }
    let orig_current = match load_json_object(path)? {
        Err(status) => {
            return Ok(Some(FileAction {
                agent: agent.as_str(),
                path: path.display().to_string(),
                status,
                detail: "refused to mutate JSON file containing // or /* comments".to_owned(),
            }));
        }
        Ok(pair) => pair,
    };
    let (Some(_raw), mut cleaned) = orig_current else {
        return Ok(None);
    };
    let changed = mutator(&mut cleaned);

    // If a byte-exact `.iron.bak` exists and matches the cleaned semantic JSON state
    // (treating empty `mcpServers`/`mcp`/`hooks` containers as equivalent when comparing),
    // restore the exact original bytes (preserving indentation/key order/trailing formatting).
    if bak.is_file() {
        let bak_bytes = fs::read(&bak)?;
        let bak_matches_cleaned = serde_json::from_slice::<Value>(&bak_bytes)
            .ok()
            .is_some_and(|bak_val| {
                let mut bak_norm = bak_val.clone();
                for k in ["mcpServers", "mcp", "hooks"] {
                    if bak_norm
                        .get(k)
                        .and_then(Value::as_object)
                        .is_some_and(Map::is_empty)
                        && let Some(obj) = bak_norm.as_object_mut()
                    {
                        obj.remove(k);
                    }
                }
                bak_val == cleaned || bak_norm == cleaned
            });
        if bak_matches_cleaned {
            if !dry_run {
                write_private_atomic(path, &bak_bytes, "agent config restore")?;
                let _ = fs::remove_file(&bak);
            }
            return Ok(Some(FileAction {
                agent: agent.as_str(),
                path: path.display().to_string(),
                status: if dry_run {
                    "would_restore_backup"
                } else {
                    "restored_backup"
                },
                detail: format!("restored byte-exact backup from {}", bak.display()),
            }));
        }
    }

    if !changed {
        return Ok(Some(FileAction {
            agent: agent.as_str(),
            path: path.display().to_string(),
            status: "unchanged",
            detail: "no iron-stack entries present".to_owned(),
        }));
    }
    if !dry_run {
        let pretty = format_json_pretty(&cleaned)?;
        write_private_atomic(path, pretty.as_bytes(), "agent config")?;
        if bak.is_file() {
            let _ = fs::remove_file(&bak);
        }
    }
    Ok(Some(FileAction {
        agent: agent.as_str(),
        path: path.display().to_string(),
        status: if dry_run {
            "would_remove"
        } else {
            "surgically_removed"
        },
        detail: "removed iron-stack entries while preserving post-install edits".to_owned(),
    }))
}

fn resolve_agents(home: &Path, explicit: &[TargetAgent]) -> Vec<TargetAgent> {
    if !explicit.is_empty() {
        let mut list = explicit.to_vec();
        list.sort();
        list.dedup();
        return list;
    }
    TargetAgent::ALL
        .into_iter()
        .filter(|a| a.is_detected_in(home))
        .collect()
}

pub fn run_install(opts: &InstallOptions) -> Result<Value> {
    let bin = validate_binary_path(&opts.binary)?;
    let agents = resolve_agents(&opts.home, &opts.agents);
    let install_mcp = !opts.hooks_only;
    let install_hooks = opts.with_hooks || opts.hooks_only;
    let mut actions = Vec::new();

    for agent in &agents {
        match agent {
            TargetAgent::Claude => {
                if install_mcp {
                    let mcp_path = opts.home.join(".claude.json");
                    actions.push(mutate_json_file(
                        *agent,
                        &mcp_path,
                        opts.dry_run,
                        "mcpServers.iron-memory",
                        |val| {
                            let root = val.as_object_mut().unwrap();
                            let servers = root
                                .entry("mcpServers".to_owned())
                                .or_insert_with(|| json!({}));
                            if !servers.is_object() {
                                *servers = json!({});
                            }
                            servers.as_object_mut().unwrap().insert(
                                IRON_MCP_KEY.to_owned(),
                                json!({"type": "stdio", "command": bin, "args": ["mcp"]}),
                            );
                        },
                    )?);
                }
                if install_hooks {
                    let settings = opts.home.join(".claude/settings.json");
                    actions.push(mutate_json_file(
                        *agent,
                        &settings,
                        opts.dry_run,
                        "hooks (PreToolUse, PostToolUse, UserPromptSubmit, SessionStart)",
                        |val| {
                            let root = val.as_object_mut().unwrap();
                            let hooks = root
                                .entry("hooks".to_owned())
                                .or_insert_with(|| json!({}));
                            if !hooks.is_object() {
                                *hooks = json!({});
                            }
                            let h = hooks.as_object_mut().unwrap();
                            upsert_claude_hook_event(
                                h,
                                "PreToolUse",
                                Some("Read|Grep|Glob"),
                                &hook_command(&bin, TargetAgent::Claude, "pre-tool-use"),
                            );
                            upsert_claude_hook_event(
                                h,
                                "PostToolUse",
                                Some("Read|Edit|Write|MultiEdit"),
                                &hook_command(&bin, TargetAgent::Claude, "post-tool-use"),
                            );
                            upsert_claude_hook_event(
                                h,
                                "UserPromptSubmit",
                                None,
                                &hook_command(&bin, TargetAgent::Claude, "user-prompt-submit"),
                            );
                            upsert_claude_hook_event(
                                h,
                                "SessionStart",
                                None,
                                &hook_command(&bin, TargetAgent::Claude, "session-start"),
                            );
                        },
                    )?);
                }
            }

            TargetAgent::Codex => {
                if install_mcp {
                    let toml_path = opts.home.join(".codex/config.toml");
                    let orig = read_existing_text(&toml_path)?;
                    let base = orig.as_deref().unwrap_or("");
                    let updated = upsert_codex_toml(base, &bin);
                    let status = write_config_preserving_backup(
                        &toml_path,
                        orig.as_deref(),
                        &updated,
                        opts.dry_run,
                    )?;
                    actions.push(FileAction {
                        agent: agent.as_str(),
                        path: toml_path.display().to_string(),
                        status,
                        detail: "[mcp_servers.iron-memory]".to_owned(),
                    });
                }
                if install_hooks {
                    let hooks_path = opts.home.join(".codex/hooks.json");
                    actions.push(mutate_json_file(
                        *agent,
                        &hooks_path,
                        opts.dry_run,
                        "hooks (PreToolUse, PostToolUse, UserPromptSubmit)",
                        |val| {
                            let root = val.as_object_mut().unwrap();
                            let hooks = root
                                .entry("hooks".to_owned())
                                .or_insert_with(|| json!({}));
                            if !hooks.is_object() {
                                *hooks = json!({});
                            }
                            let h = hooks.as_object_mut().unwrap();
                            upsert_claude_hook_event(
                                h,
                                "PreToolUse",
                                Some("Read|Grep|Glob"),
                                &hook_command(&bin, TargetAgent::Codex, "pre-tool-use"),
                            );
                            upsert_claude_hook_event(
                                h,
                                "PostToolUse",
                                Some("Read|Edit|Write|apply_patch"),
                                &hook_command(&bin, TargetAgent::Codex, "post-tool-use"),
                            );
                            upsert_claude_hook_event(
                                h,
                                "UserPromptSubmit",
                                None,
                                &hook_command(&bin, TargetAgent::Codex, "user-prompt-submit"),
                            );
                        },
                    )?);
                }
            }

            TargetAgent::Antigravity => {
                if install_mcp {
                    let mcp_path = opts.home.join(".gemini/config/mcp_config.json");
                    actions.push(mutate_json_file(
                        *agent,
                        &mcp_path,
                        opts.dry_run,
                        "mcpServers.iron-memory",
                        |val| {
                            let root = val.as_object_mut().unwrap();
                            let servers = root
                                .entry("mcpServers".to_owned())
                                .or_insert_with(|| json!({}));
                            if !servers.is_object() {
                                *servers = json!({});
                            }
                            servers.as_object_mut().unwrap().insert(
                                IRON_MCP_KEY.to_owned(),
                                json!({"command": bin, "args": ["mcp"]}),
                            );
                        },
                    )?);
                }
                if install_hooks {
                    let hooks_path = opts.home.join(".gemini/config/hooks.json");
                    actions.push(mutate_json_file(
                        *agent,
                        &hooks_path,
                        opts.dry_run,
                        "iron-stack (PreToolUse, PostToolUse, PreInvocation, SessionStart)",
                        |val| {
                            let root = val.as_object_mut().unwrap();
                            root.insert(
                                IRON_ANTIGRAVITY_HOOK_KEY.to_owned(),
                                json!({
                                    "PreToolUse": [{
                                        "matcher": "read_file|view_file|grep_search|find_by_name",
                                        "hooks": [{
                                            "type": "command",
                                            "command": hook_command(&bin, TargetAgent::Antigravity, "pre-tool-use"),
                                            "timeout": 5
                                        }]
                                    }],
                                    "PostToolUse": [{
                                        "matcher": "read_file|edit_file|write_file|replace_file_content|multi_replace_file_content",
                                        "hooks": [{
                                            "type": "command",
                                            "command": hook_command(&bin, TargetAgent::Antigravity, "post-tool-use"),
                                            "timeout": 5
                                        }]
                                    }],
                                    "PreInvocation": [{
                                        "type": "command",
                                        "command": hook_command(&bin, TargetAgent::Antigravity, "pre-invocation"),
                                        "timeout": 5
                                    }],
                                    "SessionStart": [{
                                        "type": "command",
                                        "command": hook_command(&bin, TargetAgent::Antigravity, "session-start"),
                                        "timeout": 5
                                    }]
                                }),
                            );
                        },
                    )?);
                }
            }

            TargetAgent::Gemini => {
                let settings = opts.home.join(".gemini/settings.json");
                let detail = match (install_mcp, install_hooks) {
                    (true, true) => "mcpServers.iron-memory + hooks (BeforeTool, AfterTool, BeforeAgent)",
                    (true, false) => "mcpServers.iron-memory",
                    (false, true) => "hooks (BeforeTool, AfterTool, BeforeAgent)",
                    (false, false) => "no-op",
                };
                actions.push(mutate_json_file(
                    *agent,
                    &settings,
                    opts.dry_run,
                    detail,
                    |val| {
                        let root = val.as_object_mut().unwrap();
                        if install_mcp {
                            let servers = root
                                .entry("mcpServers".to_owned())
                                .or_insert_with(|| json!({}));
                            if !servers.is_object() {
                                *servers = json!({});
                            }
                            servers.as_object_mut().unwrap().insert(
                                IRON_MCP_KEY.to_owned(),
                                json!({"command": bin, "args": ["mcp"]}),
                            );
                        }
                        if install_hooks {
                            let hooks = root
                                .entry("hooks".to_owned())
                                .or_insert_with(|| json!({}));
                            if !hooks.is_object() {
                                *hooks = json!({});
                            }
                            let h = hooks.as_object_mut().unwrap();
                            upsert_claude_hook_event(
                                h,
                                "BeforeTool",
                                Some("read_file|grep_search|glob"),
                                &hook_command(&bin, TargetAgent::Gemini, "pre-tool-use"),
                            );
                            upsert_claude_hook_event(
                                h,
                                "AfterTool",
                                Some("read_file|edit_file|write_file"),
                                &hook_command(&bin, TargetAgent::Gemini, "post-tool-use"),
                            );
                            upsert_claude_hook_event(
                                h,
                                "BeforeAgent",
                                None,
                                &hook_command(&bin, TargetAgent::Gemini, "user-prompt-submit"),
                            );
                        }
                    },
                )?);
            }

            TargetAgent::Cursor => {
                let mcp_path = opts.home.join(".cursor/mcp.json");
                if opts.hooks_only {
                    actions.push(FileAction {
                        agent: agent.as_str(),
                        path: mcp_path.display().to_string(),
                        status: "skipped_hooks_only",
                        detail: "cursor does not support lifecycle hooks; MCP config untouched"
                            .to_owned(),
                    });
                } else {
                    actions.push(mutate_json_file(
                        *agent,
                        &mcp_path,
                        opts.dry_run,
                        "mcpServers.iron-memory",
                        |val| {
                            let root = val.as_object_mut().unwrap();
                            let servers = root
                                .entry("mcpServers".to_owned())
                                .or_insert_with(|| json!({}));
                            if !servers.is_object() {
                                *servers = json!({});
                            }
                            servers.as_object_mut().unwrap().insert(
                                IRON_MCP_KEY.to_owned(),
                                json!({"command": bin, "args": ["mcp"]}),
                            );
                        },
                    )?);
                }
            }

            TargetAgent::OpenCode => {
                let cfg_path = opts.home.join(".config/opencode/opencode.json");
                if opts.hooks_only {
                    actions.push(FileAction {
                        agent: agent.as_str(),
                        path: cfg_path.display().to_string(),
                        status: "skipped_hooks_only",
                        detail: "opencode does not support lifecycle hooks; MCP config untouched"
                            .to_owned(),
                    });
                } else {
                    actions.push(mutate_json_file(
                        *agent,
                        &cfg_path,
                        opts.dry_run,
                        "mcp.iron-memory",
                        |val| {
                            let root = val.as_object_mut().unwrap();
                            let mcp = root.entry("mcp".to_owned()).or_insert_with(|| json!({}));
                            if !mcp.is_object() {
                                *mcp = json!({});
                            }
                            mcp.as_object_mut().unwrap().insert(
                                IRON_MCP_KEY.to_owned(),
                                json!({"type": "local", "command": [bin, "mcp"], "enabled": true}),
                            );
                        },
                    )?);
                }
            }
        }
    }

    Ok(json!({
        "dry_run": opts.dry_run,
        "hooks_only": opts.hooks_only,
        "binary": bin,
        "agents": agents.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
        "actions": actions.iter().map(FileAction::to_json).collect::<Vec<_>>(),
    }))
}

pub fn run_uninstall(opts: &InstallOptions) -> Result<Value> {
    let agents = resolve_agents(&opts.home, &opts.agents);
    let remove_mcp = !opts.hooks_only;
    let mut actions = Vec::new();

    for agent in &agents {
        match agent {
            TargetAgent::Claude => {
                if remove_mcp
                    && let Some(a) = uninstall_json_file(
                        *agent,
                        &opts.home.join(".claude.json"),
                        opts.dry_run,
                        |val| remove_mcp_key_and_prune_empty(val, "mcpServers"),
                    )?
                {
                    actions.push(a);
                }
                if let Some(a) = uninstall_json_file(
                    *agent,
                    &opts.home.join(".claude/settings.json"),
                    opts.dry_run,
                    remove_claude_iron_hooks,
                )? {
                    actions.push(a);
                }
            }

            TargetAgent::Codex => {
                if remove_mcp {
                    let toml_path = opts.home.join(".codex/config.toml");
                    let bak = backup_path_for(&toml_path);
                    ensure_not_symlink(&toml_path)?;
                    ensure_not_symlink(&bak)?;
                    if let Some(cur) = read_existing_text(&toml_path)? {
                        let cleaned = remove_codex_toml_section(&cur);
                        // Only restore `.iron.bak` if the backup itself did NOT already contain
                        // an older `[mcp_servers.iron-memory]` section (otherwise uninstall would re-add it!).
                        let bak_matches = bak.is_file()
                            && fs::read_to_string(&bak).ok().is_some_and(|b| {
                                !contains_codex_iron_section(&b)
                                    && remove_codex_toml_section(&b) == cleaned
                            });
                        if bak_matches {
                            let bak_bytes = fs::read(&bak)?;
                            if !opts.dry_run {
                                write_private_atomic(
                                    &toml_path,
                                    &bak_bytes,
                                    "codex config restore",
                                )?;
                                let _ = fs::remove_file(&bak);
                            }
                            actions.push(FileAction {
                                agent: agent.as_str(),
                                path: toml_path.display().to_string(),
                                status: if opts.dry_run {
                                    "would_restore_backup"
                                } else {
                                    "restored_backup"
                                },
                                detail: format!("restored byte-exact backup from {}", bak.display()),
                            });
                        } else if cleaned != normalize_toml_trailing(&cur) {
                            if !opts.dry_run {
                                write_private_atomic(
                                    &toml_path,
                                    cleaned.as_bytes(),
                                    "codex config",
                                )?;
                                if bak.is_file() {
                                    let _ = fs::remove_file(&bak);
                                }
                            }
                            actions.push(FileAction {
                                agent: agent.as_str(),
                                path: toml_path.display().to_string(),
                                status: if opts.dry_run {
                                    "would_remove"
                                } else {
                                    "surgically_removed"
                                },
                                detail: "removed [mcp_servers.iron-memory]".to_owned(),
                            });
                        } else {
                            actions.push(FileAction {
                                agent: agent.as_str(),
                                path: toml_path.display().to_string(),
                                status: "unchanged",
                                detail: "no [mcp_servers.iron-memory] section present".to_owned(),
                            });
                        }
                    }
                }
                if let Some(a) = uninstall_json_file(
                    *agent,
                    &opts.home.join(".codex/hooks.json"),
                    opts.dry_run,
                    remove_claude_iron_hooks,
                )? {
                    actions.push(a);
                }
            }

            TargetAgent::Antigravity => {
                if remove_mcp
                    && let Some(a) = uninstall_json_file(
                        *agent,
                        &opts.home.join(".gemini/config/mcp_config.json"),
                        opts.dry_run,
                        |val| remove_mcp_key_and_prune_empty(val, "mcpServers"),
                    )?
                {
                    actions.push(a);
                }
                if let Some(a) = uninstall_json_file(
                    *agent,
                    &opts.home.join(".gemini/config/hooks.json"),
                    opts.dry_run,
                    |val| {
                        val.as_object_mut()
                            .and_then(|m| m.remove(IRON_ANTIGRAVITY_HOOK_KEY))
                            .is_some()
                    },
                )? {
                    actions.push(a);
                }
            }

            TargetAgent::Gemini => {
                if let Some(a) = uninstall_json_file(
                    *agent,
                    &opts.home.join(".gemini/settings.json"),
                    opts.dry_run,
                    |val| {
                        let m = if remove_mcp {
                            remove_mcp_key_and_prune_empty(val, "mcpServers")
                        } else {
                            false
                        };
                        let h = remove_claude_iron_hooks(val);
                        m || h
                    },
                )? {
                    actions.push(a);
                }
            }

            TargetAgent::Cursor => {
                let mcp_path = opts.home.join(".cursor/mcp.json");
                if opts.hooks_only {
                    actions.push(FileAction {
                        agent: agent.as_str(),
                        path: mcp_path.display().to_string(),
                        status: "skipped_hooks_only",
                        detail: "cursor does not support lifecycle hooks; MCP config untouched"
                            .to_owned(),
                    });
                } else if let Some(a) =
                    uninstall_json_file(*agent, &mcp_path, opts.dry_run, |val| {
                        remove_mcp_key_and_prune_empty(val, "mcpServers")
                    })?
                {
                    actions.push(a);
                }
            }

            TargetAgent::OpenCode => {
                let cfg_path = opts.home.join(".config/opencode/opencode.json");
                if opts.hooks_only {
                    actions.push(FileAction {
                        agent: agent.as_str(),
                        path: cfg_path.display().to_string(),
                        status: "skipped_hooks_only",
                        detail: "opencode does not support lifecycle hooks; MCP config untouched"
                            .to_owned(),
                    });
                } else if let Some(a) =
                    uninstall_json_file(*agent, &cfg_path, opts.dry_run, |val| {
                        remove_mcp_key_and_prune_empty(val, "mcp")
                    })?
                {
                    actions.push(a);
                }
            }
        }
    }

    Ok(json!({
        "dry_run": opts.dry_run,
        "hooks_only": opts.hooks_only,
        "agents": agents.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
        "actions": actions.iter().map(FileAction::to_json).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn jsonc_comment_detector_ignores_urls_inside_strings_and_catches_real_comments() {
        assert!(!contains_json_comments(
            r#"{"url": "https://example.com/a/*b*/", "ok": true}"#
        ));
        assert!(contains_json_comments("{\n  // user comment\n  \"a\": 1\n}\n"));
        assert!(contains_json_comments("{\n  /* block */\n  \"a\": 1\n}\n"));
    }

    #[test]
    fn install_is_idempotent_preserves_jsonc_refuses_comments_and_uninstall_restores_byte_exact_bak() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        fs::create_dir_all(home.join(".cursor")).unwrap();
        fs::create_dir_all(home.join(".config/opencode")).unwrap();

        // Pre-existing configs with custom formatting to test byte-exact `.iron.bak` restore
        let claude_orig = "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\"other\": {\"command\": \"x\"}}\n}\n";
        fs::write(home.join(".claude.json"), claude_orig).unwrap();

        let codex_orig = "# Codex config comment\nmodel = \"o3\"\n\n[mcp_servers.other]\ncommand = \"other\"\n";
        fs::write(home.join(".codex/config.toml"), codex_orig).unwrap();

        let agy_hooks_orig = "{\n  \"journal-session-start\": {\"SessionStart\": []}\n}\n";
        fs::write(home.join(".gemini/config/hooks.json"), agy_hooks_orig).unwrap();

        // Commented JSONC file in Cursor -> MUST be refused without mutation
        let cursor_jsonc = "{\n  // keep my comment!\n  \"mcpServers\": {}\n}\n";
        fs::write(home.join(".cursor/mcp.json"), cursor_jsonc).unwrap();

        let opts = InstallOptions {
            home: home.to_path_buf(),
            binary: PathBuf::from("/usr/local/bin/iron"),
            agents: Vec::new(), // auto-detect
            with_hooks: true,
            hooks_only: false,
            dry_run: false,
        };

        let first = run_install(&opts).unwrap();
        let actions = first["actions"].as_array().unwrap();
        // Cursor JSONC refused and untouched
        assert!(actions.iter().any(|a| a["agent"] == "cursor" && a["status"] == "skipped_comments"));
        assert_eq!(fs::read_to_string(home.join(".cursor/mcp.json")).unwrap(), cursor_jsonc);

        // Codex comment preserved + [mcp_servers.iron-memory] added
        let codex_after = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(codex_after.contains("# Codex config comment"), "codex={codex_after}");
        assert!(codex_after.contains("[mcp_servers.iron-memory]"), "codex={codex_after}");

        // Antigravity hooks.json added `iron-stack` (including PreInvocation) alongside existing key
        let agy_after: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".gemini/config/hooks.json")).unwrap()).unwrap();
        assert!(agy_after.get("journal-session-start").is_some());
        assert!(agy_after["iron-stack"].get("PreInvocation").is_some());

        // Second install is 100% idempotent
        let second = run_install(&opts).unwrap();
        for a in second["actions"].as_array().unwrap() {
            let st = a["status"].as_str().unwrap();
            assert!(
                st == "unchanged" || st == "skipped_comments",
                "expected idempotent status, got {a}"
            );
        }

        // Uninstall restores byte-exact `.iron.bak` files!
        let un = run_uninstall(&opts).unwrap();
        let un_actions = un["actions"].as_array().unwrap();
        assert!(un_actions.iter().any(|a| a["agent"] == "claude" && a["status"] == "restored_backup"));
        assert!(un_actions.iter().any(|a| a["agent"] == "codex" && a["status"] == "restored_backup"));
        assert!(un_actions.iter().any(|a| a["agent"] == "antigravity" && a["status"] == "restored_backup"));
        assert_eq!(fs::read_to_string(home.join(".claude.json")).unwrap(), claude_orig);
        assert_eq!(fs::read_to_string(home.join(".codex/config.toml")).unwrap(), codex_orig);
        assert_eq!(fs::read_to_string(home.join(".gemini/config/hooks.json")).unwrap(), agy_hooks_orig);
        assert!(!home.join(".claude.json.iron.bak").exists());
    }

    #[test]
    fn install_uninstall_handles_toml_edge_cases_empty_json_containers_and_hook_matching() {
        // Hook command matcher: never matches `environ`, DOES match `iron-stack` and quoted paths
        assert!(!is_iron_hook_command("/usr/local/bin/environ hook claude pre-tool-use"));
        assert!(!is_iron_hook_command("my-iron hook claude pre-tool-use"));
        assert!(is_iron_hook_command("/usr/local/bin/iron-stack hook claude pre-tool-use"));
        assert!(is_iron_hook_command("'/opt/my dir/iron' hook antigravity pre-invocation"));

        // TOML edge cases: `# """` comment, inline header comment, single-quoted subtable, CRLF
        let gnarly_toml = concat!(
            "# Use \"\"\" for multiline strings\r\n",
            "model = \"o3\"\r\n",
            "\r\n",
            "[mcp_servers.iron-memory] # managed\r\n",
            "command = \"/old/iron\"\r\n",
            "args = [\"mcp\"]\r\n",
            "[mcp_servers.'iron-memory'.env]\r\n",
            "FOO = \"bar\"\r\n",
            "\r\n",
            "[mcp_servers.other]\r\n",
            "command = \"other\"\r\n",
        );
        let upserted = upsert_codex_toml(gnarly_toml, "/new/iron");
        assert_eq!(upserted.matches("[mcp_servers.iron-memory]").count(), 1, "upserted={upserted}");
        assert!(!upserted.contains("/old/iron"), "upserted={upserted}");
        assert!(!upserted.contains("FOO"), "subtable must be removed: {upserted}");
        assert!(upserted.contains("[mcp_servers.other]"), "other table preserved: {upserted}");
        assert!(upserted.contains("\r\n"), "CRLF preserved");

        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        fs::create_dir_all(home.join(".gemini")).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();

        // Gemini settings without `hooks` key -> uninstall must STILL restore byte-exact `.iron.bak`
        let gem_orig = "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\"other\": {\"command\": \"x\"}}\n}\n";
        fs::write(home.join(".gemini/settings.json"), gem_orig).unwrap();

        // Codex config ALREADY had an older `[mcp_servers.iron-memory]` -> uninstall must NOT restore old section!
        fs::write(home.join(".codex/config.toml"), gnarly_toml).unwrap();

        let opts = InstallOptions {
            home: home.to_path_buf(),
            binary: PathBuf::from("/usr/local/bin/iron-stack"),
            agents: vec![TargetAgent::Gemini, TargetAgent::Codex],
            with_hooks: true,
            hooks_only: false,
            dry_run: false,
        };
        run_install(&opts).unwrap();
        let un = run_uninstall(&opts).unwrap();
        let actions = un["actions"].as_array().unwrap();
        assert!(
            actions.iter().any(|a| a["agent"] == "gemini" && a["status"] == "restored_backup"),
            "actions={actions:?}"
        );
        assert_eq!(fs::read_to_string(home.join(".gemini/settings.json")).unwrap(), gem_orig);

        let codex_uninstalled = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(
            !codex_uninstalled.contains("iron-memory"),
            "uninstall must not re-introduce pre-existing iron-memory section: {codex_uninstalled}"
        );
        assert!(codex_uninstalled.contains("[mcp_servers.other]"));
    }

    #[test]
    fn hooks_only_preserves_custom_ssh_mcp_configs_across_install_and_uninstall() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        fs::create_dir_all(home.join(".cursor")).unwrap();
        fs::create_dir_all(home.join(".config/opencode")).unwrap();

        let claude_mcp_orig = "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"iron-memory\": {\"command\": \"/usr/bin/ssh\", \"args\": [\"desktop\", \"/home/exo/.local/bin/iron\", \"mcp\"]}\n  }\n}\n";
        fs::write(home.join(".claude.json"), claude_mcp_orig).unwrap();

        let claude_settings_orig = "{\n  \"permissions\": {\"allow\": [\"Read\"]}\n}\n";
        fs::write(home.join(".claude/settings.json"), claude_settings_orig).unwrap();

        let agy_mcp_orig = "{\n  \"mcpServers\": {\n    \"iron-memory\": {\n      \"command\": \"/usr/bin/ssh\",\n      \"args\": [\"desktop\", \"/home/exo/.local/bin/iron\", \"mcp\"]\n    }\n  }\n}\n";
        fs::write(home.join(".gemini/config/mcp_config.json"), agy_mcp_orig).unwrap();

        let gemini_settings_orig = "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"iron-memory\": {\n      \"command\": \"/usr/bin/ssh\",\n      \"args\": [\"desktop\", \"/home/exo/.local/bin/iron\", \"mcp\"]\n    }\n  }\n}\n";
        fs::write(home.join(".gemini/settings.json"), gemini_settings_orig).unwrap();

        let codex_toml_orig = "# Custom SSH hub MCP\n[mcp_servers.iron-memory]\ncommand = \"/usr/bin/ssh\"\nargs = [\"desktop\", \"/home/exo/.local/bin/iron\", \"mcp\"]\n";
        fs::write(home.join(".codex/config.toml"), codex_toml_orig).unwrap();

        let cursor_mcp_orig = "{\n  \"mcpServers\": {\"iron-memory\": {\"command\": \"/usr/bin/ssh\", \"args\": [\"desktop\", \"/home/exo/.local/bin/iron\", \"mcp\"]}}\n}\n";
        fs::write(home.join(".cursor/mcp.json"), cursor_mcp_orig).unwrap();

        let opencode_orig = "{\n  \"mcp\": {\"iron-memory\": {\"type\": \"local\", \"command\": [\"/usr/bin/ssh\", \"desktop\", \"/home/exo/.local/bin/iron\", \"mcp\"], \"enabled\": true}}\n}\n";
        fs::write(home.join(".config/opencode/opencode.json"), opencode_orig).unwrap();

        let opts = InstallOptions {
            home: home.to_path_buf(),
            binary: PathBuf::from("/usr/local/bin/iron"),
            agents: Vec::new(), // auto-detect all 6
            with_hooks: true,
            hooks_only: true,
            dry_run: false,
        };

        // 1) Install with hooks_only: true
        let inst = run_install(&opts).unwrap();
        assert_eq!(inst["hooks_only"], json!(true));
        let inst_actions = inst["actions"].as_array().unwrap();

        // Cursor & OpenCode have no hook support -> skipped_hooks_only, untouched
        assert!(
            inst_actions
                .iter()
                .any(|a| a["agent"] == "cursor" && a["status"] == "skipped_hooks_only"),
            "inst_actions={inst_actions:?}"
        );
        assert!(
            inst_actions
                .iter()
                .any(|a| a["agent"] == "opencode" && a["status"] == "skipped_hooks_only"),
            "inst_actions={inst_actions:?}"
        );

        // Standalone MCP configs MUST be 100% byte-identical and have NO backup created
        assert_eq!(fs::read_to_string(home.join(".claude.json")).unwrap(), claude_mcp_orig);
        assert!(!home.join(".claude.json.iron.bak").exists());
        assert_eq!(
            fs::read_to_string(home.join(".gemini/config/mcp_config.json")).unwrap(),
            agy_mcp_orig
        );
        assert!(!home.join(".gemini/config/mcp_config.json.iron.bak").exists());
        assert_eq!(fs::read_to_string(home.join(".codex/config.toml")).unwrap(), codex_toml_orig);
        assert!(!home.join(".codex/config.toml.iron.bak").exists());
        assert_eq!(fs::read_to_string(home.join(".cursor/mcp.json")).unwrap(), cursor_mcp_orig);
        assert!(!home.join(".cursor/mcp.json.iron.bak").exists());
        assert_eq!(
            fs::read_to_string(home.join(".config/opencode/opencode.json")).unwrap(),
            opencode_orig
        );
        assert!(!home.join(".config/opencode/opencode.json.iron.bak").exists());

        // Hooks MUST be installed for Claude, Codex, Antigravity, Gemini
        let claude_hooks: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        assert!(claude_hooks["hooks"]["PreToolUse"].is_array());
        assert!(claude_hooks["hooks"]["UserPromptSubmit"].is_array());
        assert_eq!(claude_hooks["permissions"]["allow"][0], json!("Read"));

        let codex_hooks: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".codex/hooks.json")).unwrap())
                .unwrap();
        assert!(codex_hooks["hooks"]["PreToolUse"].is_array());
        assert!(codex_hooks["hooks"]["PostToolUse"].is_array());
        assert!(codex_hooks["hooks"]["UserPromptSubmit"].is_array());

        let agy_hooks: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".gemini/config/hooks.json")).unwrap(),
        )
        .unwrap();
        assert!(agy_hooks["iron-stack"]["PreInvocation"].is_array());

        // Gemini shared settings.json: hooks added while custom SSH mcpServers.iron-memory stays exact
        let gem_after_install: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".gemini/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            gem_after_install["mcpServers"]["iron-memory"],
            json!({"command": "/usr/bin/ssh", "args": ["desktop", "/home/exo/.local/bin/iron", "mcp"]})
        );
        assert!(gem_after_install["hooks"]["BeforeTool"].is_array());
        assert!(gem_after_install["hooks"]["AfterTool"].is_array());
        assert!(gem_after_install["hooks"]["BeforeAgent"].is_array());

        // 2) Second hooks_only install is idempotent
        let inst2 = run_install(&opts).unwrap();
        for a in inst2["actions"].as_array().unwrap() {
            let st = a["status"].as_str().unwrap();
            assert!(
                st == "unchanged" || st == "skipped_hooks_only",
                "expected idempotent hooks-only install, got {a}"
            );
        }

        // 3) Uninstall with hooks_only: true
        let un = run_uninstall(&opts).unwrap();
        assert_eq!(un["hooks_only"], json!(true));
        let un_actions = un["actions"].as_array().unwrap();
        assert!(
            un_actions
                .iter()
                .any(|a| a["agent"] == "gemini" && a["status"] == "restored_backup"),
            "un_actions={un_actions:?}"
        );
        assert!(
            un_actions
                .iter()
                .any(|a| a["agent"] == "claude" && a["status"] == "restored_backup"),
            "un_actions={un_actions:?}"
        );
        assert!(
            un_actions
                .iter()
                .any(|a| a["agent"] == "cursor" && a["status"] == "skipped_hooks_only"),
            "un_actions={un_actions:?}"
        );
        assert!(
            un_actions
                .iter()
                .any(|a| a["agent"] == "opencode" && a["status"] == "skipped_hooks_only"),
            "un_actions={un_actions:?}"
        );

        // ALL MCP configs (including Gemini's shared settings.json!) are 100% byte-identical!
        assert_eq!(fs::read_to_string(home.join(".claude.json")).unwrap(), claude_mcp_orig);
        assert_eq!(
            fs::read_to_string(home.join(".gemini/config/mcp_config.json")).unwrap(),
            agy_mcp_orig
        );
        assert_eq!(
            fs::read_to_string(home.join(".gemini/settings.json")).unwrap(),
            gemini_settings_orig
        );
        assert_eq!(fs::read_to_string(home.join(".codex/config.toml")).unwrap(), codex_toml_orig);
        assert_eq!(fs::read_to_string(home.join(".cursor/mcp.json")).unwrap(), cursor_mcp_orig);
        assert_eq!(
            fs::read_to_string(home.join(".config/opencode/opencode.json")).unwrap(),
            opencode_orig
        );
        assert_eq!(
            fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
            claude_settings_orig
        );
        assert!(!home.join(".gemini/settings.json.iron.bak").exists());

        // Codex & Antigravity newly-created hook files have iron hooks stripped cleanly
        let codex_hooks_after: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".codex/hooks.json")).unwrap())
                .unwrap();
        assert!(codex_hooks_after.get("hooks").is_none());
        let agy_hooks_after: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".gemini/config/hooks.json")).unwrap(),
        )
        .unwrap();
        assert!(agy_hooks_after.get(IRON_ANTIGRAVITY_HOOK_KEY).is_none());
    }

    #[test]
    fn hooks_only_surgical_gemini_uninstall_keeps_custom_ssh_mcp_without_backup() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        fs::create_dir_all(home.join(".gemini")).unwrap();

        let gemini_orig = "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"iron-memory\": {\n      \"command\": \"/usr/bin/ssh\",\n      \"args\": [\"desktop\", \"/home/exo/.local/bin/iron\", \"mcp\"]\n    }\n  }\n}\n";
        fs::write(home.join(".gemini/settings.json"), gemini_orig).unwrap();

        let opts = InstallOptions {
            home: home.to_path_buf(),
            binary: PathBuf::from("/usr/local/bin/iron"),
            agents: vec![TargetAgent::Gemini],
            with_hooks: true,
            hooks_only: true,
            dry_run: false,
        };
        run_install(&opts).unwrap();

        // Simulate user editing settings.json post-install (so .iron.bak won't match cleaned)
        let mut edited: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".gemini/settings.json")).unwrap(),
        )
        .unwrap();
        edited["extraSetting"] = json!(true);
        fs::write(
            home.join(".gemini/settings.json"),
            format_json_pretty(&edited).unwrap(),
        )
        .unwrap();

        let un = run_uninstall(&opts).unwrap();
        let actions = un["actions"].as_array().unwrap();
        assert_eq!(actions[0]["status"], json!("surgically_removed"));

        let final_val: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".gemini/settings.json")).unwrap(),
        )
        .unwrap();
        assert!(final_val.get("hooks").is_none());
        assert_eq!(final_val["extraSetting"], json!(true));
        assert_eq!(
            final_val["mcpServers"]["iron-memory"],
            json!({"command": "/usr/bin/ssh", "args": ["desktop", "/home/exo/.local/bin/iron", "mcp"]})
        );
    }
}
