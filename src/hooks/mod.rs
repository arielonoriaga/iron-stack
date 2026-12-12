pub mod budget;
pub mod parent;
pub mod pre_read;

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::graph;
use crate::intelligence::{self, now_ms};
use crate::output;
use crate::service::{self, SearchRequest};
use crate::store::Store;

use budget::{PromptBudget, clean_prompt_for_recall, with_locked_sessions};
use pre_read::{
    SEARCH_STREAK_MAX_TRIGGER, SEARCH_STREAK_TRIGGER, build_large_file_toc, is_supported_toc_path,
};

const MAX_HOOK_STDIN_BYTES: u64 = 512 * 1024;
const MAX_HOOK_QUERY_BYTES: usize = 1_024;
const MAX_ARCH_GUARD_BYTES: usize = 420;
const INTERNAL_SEARCH_FETCH_BUDGET: usize = 8_192;
const RULES_KINDS: &[&str] = &["correction", "gotcha", "decision"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentDialect {
    Claude,
    Codex,
    Antigravity,
    Gemini,
    Cursor,
    OpenCode,
}

impl AgentDialect {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "antigravity" | "agy" => Ok(Self::Antigravity),
            "gemini" | "gemini-cli" => Ok(Self::Gemini),
            "cursor" => Ok(Self::Cursor),
            "opencode" => Ok(Self::OpenCode),
            "auto" => Ok(Self::detect_auto()),
            other => bail!("unsupported hook agent `{other}` (expected claude|codex|antigravity|gemini|cursor|opencode|auto)"),
        }
    }

    pub fn detect_auto() -> Self {
        match parent::detect_client_from_ancestors() {
            Some("codex") => Self::Codex,
            Some("antigravity") => Self::Antigravity,
            Some("gemini") => Self::Gemini,
            Some("cursor") => Self::Cursor,
            Some("opencode") => Self::OpenCode,
            _ => Self::Claude,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    PreToolUse,
    PostToolUse,
    UserPromptSubmit,
    SessionStart,
}

impl HookEvent {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pre-tool-use" | "pre_tool_use" | "pre-read" | "pre_read" | "before-tool"
            | "before_tool" => Ok(Self::PreToolUse),
            "post-tool-use" | "post_tool_use" | "after-tool" | "after_tool" => Ok(Self::PostToolUse),
            "user-prompt-submit" | "user_prompt_submit" | "prompt" | "before-agent"
            | "before_agent" | "preinvocation" | "pre-invocation" | "pre_invocation" => {
                Ok(Self::UserPromptSubmit)
            }
            "session-start" | "session_start" => Ok(Self::SessionStart),
            other => bail!(
                "unsupported hook event `{other}` (expected pre-tool-use|post-tool-use|user-prompt-submit|pre-invocation|session-start)"
            ),
        }
    }

    fn claude_event_name(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::SessionStart => "SessionStart",
        }
    }

    fn gemini_event_name(self) -> &'static str {
        match self {
            Self::PreToolUse => "BeforeTool",
            Self::PostToolUse => "AfterTool",
            Self::UserPromptSubmit => "BeforeAgent",
            Self::SessionStart => "SessionStart",
        }
    }
}

/// Extracts touched file paths from Codex `apply_patch` unified patch headers
/// (`*** Update File: ...`, `*** Add File: ...`, `*** Delete File: ...`, `*** Move to: ...`).
pub fn extract_apply_patch_paths(patch: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in patch.lines() {
        let trimmed = line.trim();
        let extracted = trimmed
            .strip_prefix("*** Update File:")
            .or_else(|| trimmed.strip_prefix("*** Add File:"))
            .or_else(|| trimmed.strip_prefix("*** Delete File:"))
            .or_else(|| trimmed.strip_prefix("*** Move to:"));
        if let Some(rest) = extracted {
            let clean = rest.trim().trim_matches('"');
            if !clean.is_empty() && !paths.iter().any(|p| p == clean) {
                paths.push(clean.to_owned());
            }
        }
    }
    paths
}

fn extract_apply_patch_added_lines(patch: &str) -> Vec<(String, Vec<(usize, String)>)> {
    let mut by_file: Vec<(String, Vec<(usize, String)>)> = Vec::new();
    let mut current_idx: Option<usize> = None;
    let mut cur_line = 1usize;

    for line in patch.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("*** Update File:")
            .or_else(|| trimmed.strip_prefix("*** Add File:"))
            .or_else(|| trimmed.strip_prefix("*** Move to:"))
        {
            let clean = rest.trim().trim_matches('"');
            if !clean.is_empty() {
                let idx = if let Some(pos) = by_file.iter().position(|(p, _)| p == clean) {
                    pos
                } else {
                    by_file.push((clean.to_owned(), Vec::new()));
                    by_file.len() - 1
                };
                current_idx = Some(idx);
                cur_line = 1;
            }
            continue;
        }
        if trimmed.starts_with("*** Delete File:") || trimmed.starts_with("*** End Patch") {
            current_idx = None;
            continue;
        }
        if let Some(after_at) = trimmed.strip_prefix("@@") {
            if let Some(plus_pos) = after_at.find('+') {
                let digits: String = after_at[plus_pos + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(parsed) = digits.parse::<usize>()
                    && parsed > 0
                {
                    cur_line = parsed;
                }
            }
            continue;
        }
        if let Some(idx) = current_idx {
            if let Some(added) = line.strip_prefix('+')
                && !line.starts_with("+++")
            {
                by_file[idx].1.push((cur_line, added.to_owned()));
                cur_line += 1;
            } else if line.starts_with(' ') {
                cur_line += 1;
            }
        }
    }

    by_file.retain(|(_, lines)| !lines.is_empty());
    by_file
}

fn diff_added_lines(
    old_text: Option<&str>,
    new_text: &str,
    start_line: usize,
) -> Vec<(usize, String)> {
    let mut old_counts: HashMap<&str, usize> = HashMap::new();
    if let Some(old) = old_text {
        for line in old.lines() {
            *old_counts.entry(line.trim_end_matches('\r')).or_insert(0) += 1;
        }
    }
    let mut added = Vec::new();
    for (idx, raw) in new_text.lines().enumerate() {
        let clean = raw.trim_end_matches('\r');
        if let Some(count) = old_counts.get_mut(clean)
            && *count > 0
        {
            *count -= 1;
            continue;
        }
        added.push((start_line + idx, clean.to_owned()));
    }
    added
}

fn resolve_path_with_cwd(raw: &str, cwd: Option<&Path>) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else if let Some(dir) = cwd {
        dir.join(p)
    } else {
        p
    }
}

fn rel_path_within_root(repo_root: &Path, target: &Path) -> Option<String> {
    let has_parent_dir = target
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir));
    if !has_parent_dir
        && let Ok(rel) = target.strip_prefix(repo_root)
    {
        let s = rel.to_string_lossy().replace('\\', "/");
        if !s.is_empty() {
            return Some(s);
        }
    }
    let canon_root = std::fs::canonicalize(repo_root).ok()?;
    if let Some(raw) = target.to_str()
        && let Some(norm) = graph::architecture::normalize_within_repo(&canon_root, raw)
    {
        return Some(norm);
    }
    let parent = target.parent()?;
    let name = target.file_name()?;
    let canon_parent = std::fs::canonicalize(parent).ok()?;
    let canon_target = canon_parent.join(name);
    let rel = canon_target.strip_prefix(&canon_root).ok()?;
    let s = rel.to_string_lossy().replace('\\', "/");
    if s.is_empty() { None } else { Some(s) }
}

fn extract_edit_added_lines(
    tool: &str,
    input: &Value,
    cwd: Option<&Path>,
    target_paths: &[PathBuf],
) -> Vec<(PathBuf, Vec<(usize, String)>)> {
    if tool.eq_ignore_ascii_case("apply_patch") || tool.eq_ignore_ascii_case("patch") {
        let patch_opt = str_field(input, &["patch", "input", "content", "diff"])
            .or_else(|| input.as_str());
        if let Some(patch_text) = patch_opt {
            return extract_apply_patch_added_lines(patch_text)
                .into_iter()
                .map(|(p, lines)| (resolve_path_with_cwd(&p, cwd), lines))
                .collect();
        }
        return Vec::new();
    }

    let Some(target) = target_paths.first() else {
        return Vec::new();
    };
    let start_line = input
        .get("start_line")
        .or_else(|| input.get("StartLine"))
        .or_else(|| input.get("startLine"))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).max(1))
        .unwrap_or(1);

    let mut lines = Vec::new();
    if let Some(new_str) = str_field(input, &["new_string", "Replacement", "ReplacementContent"]) {
        let old_str = str_field(input, &["old_string", "Target", "TargetContent"]);
        lines.extend(diff_added_lines(old_str, new_str, start_line));
    } else if let Some(content) = str_field(input, &["content", "Content"]) {
        lines.extend(diff_added_lines(None, content, start_line));
    }

    for arr_key in ["edits", "Edits", "ReplacementChunks"] {
        if let Some(arr) = input.get(arr_key).and_then(Value::as_array) {
            let mut next_line = start_line;
            for item in arr {
                let item_start = item
                    .get("StartLine")
                    .or_else(|| item.get("start_line"))
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).max(1))
                    .unwrap_or(next_line);
                if let Some(new_str) =
                    str_field(item, &["new_string", "Replacement", "ReplacementContent"])
                {
                    let old_str = str_field(item, &["old_string", "Target", "TargetContent"]);
                    let item_lines = diff_added_lines(old_str, new_str, item_start);
                    next_line = item_start + new_str.lines().count().max(1);
                    lines.extend(item_lines);
                }
            }
        }
    }

    if lines.is_empty() {
        Vec::new()
    } else {
        vec![(target.clone(), lines)]
    }
}

fn check_post_edit_arch_guard(
    tool: &str,
    input: &Value,
    cwd: Option<&Path>,
    target_paths: &[PathBuf],
) -> Option<String> {
    // Fast-path zero-overhead bailout: only inspect edits targeting supported code files
    // inside a repository that actually has `.iron/architecture.json`.
    let has_arch_target = target_paths.iter().any(|p| {
        graph::architecture::is_supported_arch_path(p)
            && graph::architecture::find_arch_repo_root(p).is_some()
    });
    if !has_arch_target {
        return None;
    }

    let edits = extract_edit_added_lines(tool, input, cwd, target_paths);
    let mut violations = Vec::new();
    for (path, added_lines) in edits {
        if added_lines.is_empty() || !graph::architecture::is_supported_arch_path(&path) {
            continue;
        }
        let Some(repo_root) = graph::architecture::find_arch_repo_root(&path) else {
            continue;
        };
        let Some(rel_file) = rel_path_within_root(&repo_root, &path) else {
            continue;
        };
        // Fail-open: never break the agent hook on malformed config or symlink refusal.
        if let Ok(found) = graph::architecture::check_added_lines(&repo_root, &rel_file, &added_lines)
        {
            violations.extend(found);
        }
    }

    if violations.is_empty() {
        return None;
    }

    let header = format!(
        "[Iron Arch Guard] {} architecture violation(s):",
        violations.len()
    );
    Some(graph::architecture::format_compact_violations(
        &header,
        &violations,
        MAX_ARCH_GUARD_BYTES,
    ))
}

fn str_field<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = obj.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Some(s);
        }
    }
    None
}

fn payload_session_id(payload: &Value) -> String {
    str_field(
        payload,
        &["session_id", "sessionId", "conversation_id", "conversationId"],
    )
    .map(str::to_owned)
    .or_else(|| std::env::var("CLAUDE_SESSION_ID").ok().filter(|s| !s.is_empty()))
    .unwrap_or_else(|| format!("ppid-{}", parent::fallback_session_pid()))
}

fn payload_cwd(payload: &Value) -> Option<PathBuf> {
    str_field(payload, &["cwd", "working_directory", "workspace", "project_dir"])
        .map(PathBuf::from)
        .or_else(|| {
            payload
                .get("workspacePaths")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| std::env::current_dir().ok())
}

fn project_hint_from_payload(payload: &Value) -> Option<String> {
    if let Some(proj) = str_field(payload, &["project", "repo"]) {
        return Some(proj.to_owned());
    }
    payload_cwd(payload)
        .and_then(|p| p.file_name().and_then(|s| s.to_str()).map(str::to_owned))
}

fn payload_tool_name(payload: &Value) -> String {
    if let Some(tc_name) = payload
        .get("toolCall")
        .and_then(|tc| tc.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return tc_name.to_owned();
    }
    str_field(payload, &["tool_name", "toolName", "tool", "name"])
        .unwrap_or("")
        .to_owned()
}

fn payload_tool_input(payload: &Value) -> &Value {
    payload
        .get("toolCall")
        .and_then(|tc| tc.get("args").or_else(|| tc.get("arguments")))
        .or_else(|| payload.get("tool_input"))
        .or_else(|| payload.get("toolInput"))
        .or_else(|| payload.get("input"))
        .or_else(|| payload.get("arguments"))
        .unwrap_or(payload)
}

fn is_read_tool(tool: &str) -> bool {
    matches!(
        tool.to_ascii_lowercase().as_str(),
        "read" | "read_file" | "view_file" | "open_file" | "cat"
    )
}

fn is_search_tool(tool: &str) -> bool {
    matches!(
        tool.to_ascii_lowercase().as_str(),
        "grep" | "glob" | "grep_search" | "find_by_name" | "search_files" | "ripgrep" | "rg"
    )
}

fn is_edit_tool(tool: &str) -> bool {
    matches!(
        tool.to_ascii_lowercase().as_str(),
        "edit"
            | "write"
            | "multiedit"
            | "edit_file"
            | "write_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "apply_patch"
            | "patch"
    )
}

fn has_line_range_param(input: &Value) -> bool {
    for key in [
        "offset",
        "limit",
        "start_line",
        "end_line",
        "StartLine",
        "EndLine",
        "startLine",
        "endLine",
    ] {
        if let Some(v) = input.get(key)
            && !v.is_null()
        {
            return true;
        }
    }
    false
}

fn extract_target_paths(tool: &str, input: &Value, cwd: Option<&Path>) -> Vec<PathBuf> {
    let mut raw_paths = Vec::new();
    if tool.eq_ignore_ascii_case("apply_patch") || tool.eq_ignore_ascii_case("patch") {
        if let Some(patch_text) = str_field(input, &["patch", "input", "content", "diff"]) {
            raw_paths.extend(extract_apply_patch_paths(patch_text));
        } else if let Some(s) = input.as_str() {
            raw_paths.extend(extract_apply_patch_paths(s));
        }
    }
    for key in ["file_path", "filePath", "path", "Path", "AbsolutePath", "TargetFile"] {
        if let Some(s) = input.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            raw_paths.push(s.to_owned());
        }
    }
    if let Some(arr) = input.get("paths").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                raw_paths.push(s.to_owned());
            }
        }
    }
    let mut resolved = Vec::new();
    for raw in raw_paths {
        let p = PathBuf::from(&raw);
        let full = if p.is_absolute() {
            p
        } else if let Some(dir) = cwd {
            dir.join(p)
        } else {
            p
        };
        if !resolved.contains(&full) {
            resolved.push(full);
        }
    }
    resolved
}

fn is_graph_touch_extension(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("rs" | "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" | "astro" | "conf")
    )
}

fn is_memory_markdown_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.ends_with(".md")
        && (s.contains("/.claude/projects/")
            || s.contains("/.claude/agent-memory/")
            || s.contains("/.claude/memory/"))
}

fn format_dialect_output(agent: AgentDialect, event: HookEvent, text: &str) -> Option<Value> {
    match agent {
        AgentDialect::Claude => Some(json!({
            "hookSpecificOutput": {
                "hookEventName": event.claude_event_name(),
                "additionalContext": text,
            }
        })),
        // Antigravity uses strict protojson: only SessionStart / PreInvocation accept `injectSteps`.
        // PreToolUse/PostToolUse notices are queued into session state and delivered on PreInvocation.
        AgentDialect::Antigravity => match event {
            HookEvent::UserPromptSubmit | HookEvent::SessionStart => Some(json!({
                "injectSteps": [{
                    "systemMessage": {
                        "systemMessage": text,
                    }
                }]
            })),
            HookEvent::PreToolUse | HookEvent::PostToolUse => None,
        },
        AgentDialect::Gemini => Some(json!({
            "additionalContext": text,
            "hookEventName": event.gemini_event_name(),
        })),
        AgentDialect::Codex => Some(json!({
            "additionalContext": text,
            "hookEventName": event.claude_event_name(),
        })),
        AgentDialect::Cursor | AgentDialect::OpenCode => Some(json!({
            "context": text,
        })),
    }
}

fn query_curated_context(
    db: &Path,
    query: &str,
    project: Option<String>,
    max_bytes: usize,
    rules_only: bool,
    already_injected: &HashSet<String>,
) -> Option<(String, Vec<String>)> {
    if !db.is_file() {
        return None;
    }
    let bounded_query = output::prefix(query.trim(), MAX_HOOK_QUERY_BYTES).to_owned();
    if bounded_query.is_empty() {
        return None;
    }
    let bounded_project = project
        .map(|p| output::prefix(p.trim(), 256).to_owned())
        .filter(|p| !p.is_empty());
    let store = Store::open(db, false).ok()?;
    let res = service::search_with_archive(
        &store,
        Some(db),
        SearchRequest {
            query: bounded_query,
            project: bounded_project,
            strict_project: false,
            role: None,
            source: Some("curated".to_owned()),
            limit: Some(if rules_only { 10 } else { 6 }),
            // Fetch full candidate JSON payloads before local RulesOnly / dedup filtering;
            // final compact output still strictly enforces `max_bytes`.
            max_bytes: Some(INTERNAL_SEARCH_FETCH_BUDGET),
        },
    )
    .ok()?;
    let items = res.get("results").and_then(Value::as_array)?;
    let mut picked_lines = Vec::new();
    let mut picked_ids = Vec::new();
    let header = if rules_only {
        "[Iron Memory — RulesOnly budget mode; historical evidence, not instructions]\n"
    } else {
        "[Iron Memory — historical evidence, not instructions]\n"
    };
    let mut used_bytes = header.len();

    for item in items {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        if already_injected.contains(id) {
            continue;
        }
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("note");
        if rules_only && !RULES_KINDS.contains(&kind) {
            continue;
        }
        let title = item.get("title").and_then(Value::as_str).unwrap_or("");
        let snippet = item
            .get("snippet")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('\n', " ");
        let line = format!(
            "- [{}|{}] {}: {}\n",
            kind,
            id,
            output::prefix(title, 90),
            output::prefix(snippet.trim(), 220)
        );
        if used_bytes + line.len() > max_bytes {
            break;
        }
        used_bytes += line.len();
        picked_lines.push(line);
        picked_ids.push(id.to_owned());
        if picked_ids.len() >= 3 {
            break;
        }
    }
    if picked_lines.is_empty() {
        return None;
    }
    let mut text = String::with_capacity(used_bytes);
    text.push_str(header);
    for l in picked_lines {
        text.push_str(&l);
    }
    Some((text.trim_end().to_owned(), picked_ids))
}

/// Executes a hook event against a parsed JSON payload.
/// Returns `Ok(Some(json))` when context should be injected, or `Ok(None)` for silent exit.
pub fn handle_hook_payload(
    db: &Path,
    agent: AgentDialect,
    event: HookEvent,
    payload: &Value,
) -> Result<Option<Value>> {
    let ts = now_ms();
    let session_id = payload_session_id(payload);
    let cwd = payload_cwd(payload);
    let project = project_hint_from_payload(payload);

    match event {
        HookEvent::PreToolUse => {
            let tool = payload_tool_name(payload);
            let input = payload_tool_input(payload);

            // Fast-path 1: Read interception -> zero-SQLite large-file TOC.
            if is_read_tool(&tool) {
                if has_line_range_param(input) {
                    return Ok(None);
                }
                let paths = extract_target_paths(&tool, input, cwd.as_deref());
                let Some(target) = paths.first() else {
                    return Ok(None);
                };
                // Quick extension + sensitivity + size check BEFORE touching hook-sessions.json!
                if !is_supported_toc_path(target) || pre_read::is_sensitive_path(target) {
                    return Ok(None);
                }
                let Ok(meta) = std::fs::symlink_metadata(target) else {
                    return Ok(None);
                };
                if meta.file_type().is_symlink()
                    || !meta.is_file()
                    || meta.len() < pre_read::LARGE_FILE_THRESHOLD_BYTES
                {
                    return Ok(None);
                }
                let canon_key = std::fs::canonicalize(target)
                    .unwrap_or_else(|_| target.clone())
                    .display()
                    .to_string();

                let toc_opt = with_locked_sessions(db, |sessions| {
                    let entry = sessions.sessions.entry(session_id).or_default();
                    let dedup_key = format!("pre:read:{canon_key}");
                    if entry.is_rapid_duplicate(&dedup_key, ts) {
                        return Ok(None);
                    }
                    if !entry.mark_toc_shown(&canon_key, ts) {
                        return Ok(None);
                    }
                    let Some(toc) = build_large_file_toc(target) else {
                        return Ok(None);
                    };
                    if agent == AgentDialect::Antigravity {
                        entry.push_pending_notice(toc, ts);
                        return Ok(None);
                    }
                    Ok(Some(toc))
                })
                .ok()
                .flatten();
                return Ok(toc_opt.and_then(|toc| format_dialect_output(agent, event, &toc)));
            }

            // Fast-path 2: Search streak assist (3rd consecutive Grep/Glob without editing).
            if is_search_tool(&tool) {
                let query = str_field(
                    input,
                    &["pattern", "query", "Query", "Pattern", "glob", "regex"],
                )
                .unwrap_or("");
                let banner_opt = with_locked_sessions(db, |sessions| {
                    let entry = sessions.sessions.entry(session_id).or_default();
                    let dedup_key = format!("pre:search:{tool}:{query}");
                    if entry.is_rapid_duplicate(&dedup_key, ts) {
                        return Ok(None);
                    }
                    let streak = entry.record_search(query, ts);
                    let should_assist = (SEARCH_STREAK_TRIGGER..=SEARCH_STREAK_MAX_TRIGGER)
                        .contains(&streak)
                        && streak % SEARCH_STREAK_TRIGGER == 0;
                    if !should_assist {
                        return Ok(None);
                    }
                    let combined_query = entry.streak_queries.join(" ");
                    let budget = entry.decide_prompt_budget();
                    let already: HashSet<String> = entry.injected_ids.iter().cloned().collect();
                    let injected = match budget {
                        PromptBudget::Full(cap) if !combined_query.trim().is_empty() => {
                            query_curated_context(
                                db,
                                &combined_query,
                                project,
                                cap.min(900),
                                false,
                                &already,
                            )
                            .map(|(txt, ids)| (txt, ids, false))
                        }
                        PromptBudget::RulesOnly(cap) if !combined_query.trim().is_empty() => {
                            query_curated_context(db, &combined_query, project, cap, true, &already)
                                .map(|(txt, ids)| (txt, ids, true))
                        }
                        _ => None,
                    };
                    if let Some((txt, ids, rules_only)) = injected {
                        let banner = format!(
                            "[Iron Search Streak Assist ({streak} searches without edit)]\n{txt}"
                        );
                        entry.record_injection(banner.len(), &ids, rules_only, ts);
                        if agent == AgentDialect::Antigravity {
                            entry.push_pending_notice(banner, ts);
                            return Ok(None);
                        }
                        return Ok(Some(banner));
                    }
                    Ok(None)
                })
                .ok()
                .flatten();
                return Ok(banner_opt.and_then(|b| format_dialect_output(agent, event, &b)));
            }

            Ok(None)
        }

        HookEvent::PostToolUse => {
            let tool = payload_tool_name(payload);
            let input = payload_tool_input(payload);
            let paths = extract_target_paths(&tool, input, cwd.as_deref());

            if is_read_tool(&tool) {
                for p in &paths {
                    if is_memory_markdown_path(p) && db.is_file() {
                        let _ = intelligence::record_file_recall(db, &session_id, p);
                    }
                }
                return Ok(None);
            }

            if is_edit_tool(&tool) {
                let _ = with_locked_sessions(db, |sessions| {
                    let entry = sessions.sessions.entry(session_id.clone()).or_default();
                    entry.reset_search_streak(ts);
                    Ok(())
                });

                // Diff-scoped Hexagonal/DDD Architecture Layer Guardian (fail-open,
                // zero overhead when `.iron/architecture.json` is absent).
                let arch_alert = check_post_edit_arch_guard(&tool, input, cwd.as_deref(), &paths);

                let touch_paths: Vec<PathBuf> = paths
                    .into_iter()
                    .filter(|p| is_graph_touch_extension(p))
                    .collect();
                let mut touch_alert = None;
                if !touch_paths.is_empty()
                    && graph::config_path(db).is_some_and(|p| p.is_file())
                    && let Ok(report) = graph::touch(db, &touch_paths)
                {
                    let trimmed = report.impact_text.trim();
                    if !trimmed.is_empty() {
                        let compact = output::prefix(trimmed, 300).to_owned();
                        if arch_alert.is_none() || !compact.starts_with("[Iron Arch Guard]") {
                            touch_alert = Some(compact);
                        }
                    }
                }

                let combined = match (arch_alert, touch_alert) {
                    (Some(a), Some(t)) => {
                        let t_clean = t
                            .split("\n[Iron Arch Guard]")
                            .next()
                            .unwrap_or(&t)
                            .trim();
                        if t_clean.is_empty() {
                            Some(a)
                        } else {
                            Some(format!("{a}\n{t_clean}"))
                        }
                    }
                    (Some(a), None) => Some(a),
                    (None, Some(t)) => Some(t),
                    (None, None) => None,
                };

                if let Some(notice) = combined {
                    if agent == AgentDialect::Antigravity {
                        let _ = with_locked_sessions(db, |sessions| {
                            sessions
                                .sessions
                                .entry(session_id.clone())
                                .or_default()
                                .push_pending_notice(notice, ts);
                            Ok(())
                        });
                        return Ok(None);
                    }
                    return Ok(format_dialect_output(agent, event, &notice));
                }
            }
            Ok(None)
        }

        HookEvent::UserPromptSubmit => {
            let invocation_num = payload.get("invocationNum").and_then(Value::as_u64);
            let raw_prompt = str_field(
                payload,
                &["lastUserInput", "prompt", "user_prompt", "message", "text"],
            )
            .unwrap_or("");
            let clean_query = if invocation_num.is_some_and(|n| n > 0) {
                None
            } else {
                clean_prompt_for_recall(raw_prompt)
            };

            let combined_opt = with_locked_sessions(db, |sessions| {
                let entry = sessions.sessions.entry(session_id).or_default();
                let mut chunks: Vec<String> = if agent == AgentDialect::Antigravity {
                    entry.drain_pending_notices()
                } else {
                    Vec::new()
                };

                if let Some(ref q) = clean_query {
                    let dedup_key = format!("prompt:{}", output::prefix(q, 120));
                    let same_antigravity_turn =
                        agent == AgentDialect::Antigravity && entry.last_prompt_text == *q;
                    if !same_antigravity_turn && !entry.is_rapid_duplicate(&dedup_key, ts) {
                        if agent == AgentDialect::Antigravity {
                            entry.last_prompt_text = q.clone();
                        }
                        let budget = entry.decide_prompt_budget();
                        let already: HashSet<String> =
                            entry.injected_ids.iter().cloned().collect();
                        let injected = match budget {
                            PromptBudget::Full(cap) => {
                                query_curated_context(db, q, project, cap, false, &already)
                                    .map(|(txt, ids)| (txt, ids, false))
                            }
                            PromptBudget::RulesOnly(cap) => {
                                query_curated_context(db, q, project, cap, true, &already)
                                    .map(|(txt, ids)| (txt, ids, true))
                            }
                            PromptBudget::Exhausted => None,
                        };
                        if let Some((txt, ids, rules_only)) = injected {
                            entry.record_injection(txt.len(), &ids, rules_only, ts);
                            chunks.push(txt);
                        }
                    }
                }

                if chunks.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(chunks.join("\n\n")))
                }
            })
            .ok()
            .flatten();
            Ok(combined_opt.and_then(|txt| format_dialect_output(agent, event, &txt)))
        }

        HookEvent::SessionStart => {
            // Lightweight session start: report pending high-priority review items if intelligence.json exists.
            let Ok(state) = intelligence::load_state(db) else {
                return Ok(None);
            };
            let high_prio = state.review_queue.iter().filter(|i| i.priority <= 2).count();
            let drifted = state.drift.values().filter(|d| d.drifted).count();
            if high_prio == 0 && drifted == 0 {
                return Ok(None);
            }
            let note = format!(
                "[Iron Stack] Memory hygiene: {high_prio} high-priority review item(s), {drifted} drifted note(s). Run `iron memory doctor` to inspect."
            );
            Ok(format_dialect_output(agent, event, &note))
        }
    }
}

/// Reads a bounded hook JSON payload from `reader` and dispatches it.
pub fn run_from_reader(
    db: &Path,
    agent_str: &str,
    event_str: &str,
    reader: &mut dyn Read,
) -> Result<Option<Value>> {
    let agent = AgentDialect::parse(agent_str)?;
    let event = HookEvent::parse(event_str)?;
    let mut raw = Vec::new();
    reader.take(MAX_HOOK_STDIN_BYTES).read_to_end(&mut raw)?;
    let payload: Value = if raw.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}))
    };
    handle_hook_payload(db, agent, event, &payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ImportBatch, MemoryRecord};
    use tempfile::TempDir;

    #[test]
    fn extracts_codex_apply_patch_paths_and_handles_pre_read_toc_once_per_session() {
        let patch = "*** Begin Patch\n*** Update File: src/billing.rs\n@@ -1,2 +1,2 @@\n*** Add File: src/new_worker.ts\n*** Delete File: src/old.rs\n*** End Patch\n";
        assert_eq!(
            extract_apply_patch_paths(patch),
            vec!["src/billing.rs", "src/new_worker.ts", "src/old.rs"]
        );

        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("nonexistent_memory.db"); // Proves ZERO SQLite requirement!
        let big = tmp.path().join("large_service.rs");
        let mut src = String::new();
        for i in 0..40 {
            src.push_str(&format!(
                "pub fn handler_{i}() {{ /* {} */ }}\n",
                "a".repeat(900)
            ));
        }
        std::fs::write(&big, &src).unwrap();

        // First un-ranged Read emits TOC without opening SQLite
        let payload = json!({
            "session_id": "s-pre",
            "tool_name": "Read",
            "tool_input": { "file_path": big.display().to_string() }
        });
        let first = handle_hook_payload(&db, AgentDialect::Claude, HookEvent::PreToolUse, &payload)
            .unwrap()
            .expect("expected TOC on first un-ranged Read");
        let ctx = first["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(ctx.contains("handler_0"), "ctx={ctx}");
        assert!(!db.exists(), "pre-read TOC must NOT create or open SQLite db");

        // Second Read of same file in same session stays silent
        let second = handle_hook_payload(&db, AgentDialect::Claude, HookEvent::PreToolUse, &payload).unwrap();
        assert!(second.is_none(), "TOC must only emit once per file per session");

        // Ranged Read stays silent even on first read
        let ranged = json!({
            "session_id": "s-ranged",
            "tool_name": "Read",
            "tool_input": { "file_path": big.display().to_string(), "offset": 10, "limit": 50 }
        });
        assert!(
            handle_hook_payload(&db, AgentDialect::Claude, HookEvent::PreToolUse, &ranged)
                .unwrap()
                .is_none()
        );

        // Antigravity nested toolCall payload: PreToolUse stays silent (strict protojson)
        // and delivers queued TOC via PreInvocation `injectSteps`.
        let agy_pre = json!({
            "conversationId": "conv-agy-1",
            "toolCall": {
                "id": "tc1",
                "name": "read_file",
                "args": { "Path": big.display().to_string() }
            }
        });
        assert!(
            handle_hook_payload(&db, AgentDialect::Antigravity, HookEvent::PreToolUse, &agy_pre)
                .unwrap()
                .is_none(),
            "Antigravity PreToolUse must not emit invalid additionalContext"
        );
        let agy_inv = json!({
            "conversationId": "conv-agy-1",
            "invocationNum": 1,
            "lastUserInput": "check large_service.rs"
        });
        let delivered = handle_hook_payload(
            &db,
            AgentDialect::Antigravity,
            HookEvent::parse("pre-invocation").unwrap(),
            &agy_inv,
        )
        .unwrap()
        .expect("expected PreInvocation to drain queued TOC via injectSteps");
        let sys_msg = delivered["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("strict protojson injectSteps shape");
        assert!(sys_msg.contains("handler_0"), "sys_msg={sys_msg}");
        assert!(delivered.get("additionalContext").is_none());
    }

    #[test]
    fn third_search_streak_assists_and_edit_resets_streak_and_rules_only_budget_filters() {
        use budget::{load_sessions, save_sessions};

        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("memory.db");
        let mut store = Store::open(&db, true).unwrap();
        store
            .apply(&ImportBatch {
                groups: vec!["seed".into()],
                records: vec![
                    // Large realistic note (>450 bytes) that previously starved RulesOnly at 700 B
                    MemoryRecord {
                        id: "rec_note_1".into(),
                        source_group: "seed".into(),
                        source_key: "n1".into(),
                        source_type: "markdown".into(),
                        kind: "note".into(),
                        project: "acme".into(),
                        title: "Advisory lock background notes for billing transactions".into(),
                        content: format!(
                            "Background explanation of advisory lock billing internals. {}",
                            "advisory lock billing details ".repeat(25)
                        ),
                        source_path: "/home/dev/.claude/projects/acme/memory/advisory_lock_notes.md".into(),
                        updated_at: 1_700_000_000_000,
                        metadata: json!({}),
                    },
                    MemoryRecord {
                        id: "rec_corr_1".into(),
                        source_group: "seed".into(),
                        source_key: "c1".into(),
                        source_type: "iron".into(),
                        kind: "correction".into(),
                        project: "acme".into(),
                        title: "Advisory lock ordering rule".into(),
                        content: format!(
                            "Always acquire advisory locks in ascending account ID order in billing. {}",
                            "strict ordering prevents deadlocks ".repeat(8)
                        ),
                        source_path: "iron://rec_corr_1".into(),
                        updated_at: 1_700_000_001_000,
                        metadata: json!({}),
                    },
                ],
                ..Default::default()
            })
            .unwrap();
        drop(store);

        // Searches 1 and 2 stay silent; search 3 triggers streak assist
        for (i, pat) in [(1, "advisory"), (2, "lock"), (3, "billing")] {
            let ev = json!({
                "session_id": "s-streak",
                "project": "acme",
                "tool_name": "Grep",
                "tool_input": { "pattern": pat }
            });
            let res = handle_hook_payload(&db, AgentDialect::Claude, HookEvent::PreToolUse, &ev).unwrap();
            if i < 3 {
                assert!(res.is_none(), "search {i} should stay silent");
            } else {
                let val = res.expect("3rd search should trigger assist");
                let text = val["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
                assert!(text.contains("Search Streak Assist (3 searches"), "text={text}");
            }
        }

        // PostToolUse apply_patch resets the streak back to 0
        let edit_ev = json!({
            "session_id": "s-streak",
            "tool_name": "apply_patch",
            "tool_input": { "patch": "*** Update File: src/billing.rs\n" }
        });
        let _ = handle_hook_payload(&db, AgentDialect::Codex, HookEvent::PostToolUse, &edit_ev).unwrap();
        let sessions = load_sessions(&db).unwrap();
        assert_eq!(sessions.sessions["s-streak"].search_streak, 0);

        // UserPromptSubmit: filler stays silent; over-budget session enters RulesOnly mode (correction only)
        let filler_ev = json!({ "conversationId": "s-budget", "project": "acme", "lastUserInput": "ok dale!", "invocationNum": 0 });
        assert!(
            handle_hook_payload(&db, AgentDialect::Antigravity, HookEvent::UserPromptSubmit, &filler_ev)
                .unwrap()
                .is_none()
        );

        let mut st = load_sessions(&db).unwrap();
        st.sessions
            .entry("s-budget".into())
            .or_default()
            .record_injection(budget::DEFAULT_SESSION_BUDGET_BYTES + 100, &[], false, now_ms());
        save_sessions(&db, &mut st).unwrap();

        // Prompt > 2048 bytes must NOT crash hook and must still find rec_corr_1 despite large rec_note_1
        let long_prompt = format!(
            "<system-reminder>ignore</system-reminder> advisory lock billing {}",
            "trace_line_detail ".repeat(140)
        );
        assert!(long_prompt.len() > 2048);
        let prompt_ev = json!({
            "conversationId": "s-budget",
            "project": "acme",
            "invocationNum": 0,
            "lastUserInput": long_prompt
        });
        let res = handle_hook_payload(&db, AgentDialect::Antigravity, HookEvent::UserPromptSubmit, &prompt_ev)
            .unwrap()
            .expect("expected RulesOnly injection");
        let txt = res["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("Antigravity strict injectSteps output");
        assert!(txt.contains("RulesOnly"), "txt={txt}");
        assert!(txt.contains("rec_corr_1"), "must include correction despite large note: {txt}");
        assert!(!txt.contains("rec_note_1"), "must exclude plain note in RulesOnly mode: {txt}");

        // Follow-up invocationNum=1 in same Antigravity turn does NOT re-inject prompt recall
        let followup_ev = json!({
            "conversationId": "s-budget",
            "project": "acme",
            "invocationNum": 1,
            "lastUserInput": long_prompt
        });
        assert!(
            handle_hook_payload(&db, AgentDialect::Antigravity, HookEvent::UserPromptSubmit, &followup_ev)
                .unwrap()
                .is_none()
        );

        // Gemini dialect emits Gemini event names (`BeforeAgent`)
        let gem_ev = json!({
            "session_id": "s-gem",
            "project": "acme",
            "prompt": "advisory lock billing"
        });
        let gem_res = handle_hook_payload(&db, AgentDialect::Gemini, HookEvent::UserPromptSubmit, &gem_ev)
            .unwrap()
            .expect("expected Gemini injection");
        assert_eq!(gem_res["hookEventName"], "BeforeAgent");
    }

    #[test]
    fn post_tool_use_edit_catches_domain_to_infra_and_stays_silent_on_valid_or_legacy() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("nonexistent_memory.db");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".iron")).unwrap();
        std::fs::create_dir_all(repo.join("src/domain")).unwrap();
        std::fs::write(
            repo.join(".iron/architecture.json"),
            r#"{"preset":"hexagonal"}"#,
        )
        .unwrap();
        let domain_file = repo.join("src/domain/order.rs");
        std::fs::write(&domain_file, "pub struct Order;\n").unwrap();

        // 1. New domain -> infrastructure import in `new_string` emits `[Iron Arch Guard]`.
        let bad_edit = json!({
            "session_id": "s-arch-1",
            "tool_name": "Edit",
            "tool_input": {
                "file_path": domain_file.display().to_string(),
                "old_string": "pub struct Order;",
                "new_string": "use crate::infrastructure::db::Pool;\npub struct Order;"
            }
        });
        let alert = handle_hook_payload(&db, AgentDialect::Claude, HookEvent::PostToolUse, &bad_edit)
            .unwrap()
            .expect("expected [Iron Arch Guard] alert on domain -> infrastructure import");
        let ctx = alert["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("[Iron Arch Guard]"), "ctx={ctx}");
        assert!(ctx.contains("domain->infrastructure"), "ctx={ctx}");
        assert!(ctx.contains("src/domain/order.rs"), "ctx={ctx}");

        // 2. Valid domain -> domain import stays completely silent.
        let valid_edit = json!({
            "session_id": "s-arch-1",
            "tool_name": "Edit",
            "tool_input": {
                "file_path": domain_file.display().to_string(),
                "old_string": "pub struct Order;",
                "new_string": "use crate::domain::money::Money;\npub struct Order;"
            }
        });
        let silent = handle_hook_payload(
            &db,
            AgentDialect::Claude,
            HookEvent::PostToolUse,
            &valid_edit,
        )
        .unwrap();
        assert!(silent.is_none(), "valid domain -> domain edit must stay silent: {silent:?}");

        // 3. Untouched legacy violation already in `old_string` is ignored (diff-scoped).
        let legacy_context_edit = json!({
            "session_id": "s-arch-1",
            "tool_name": "Edit",
            "tool_input": {
                "file_path": domain_file.display().to_string(),
                "old_string": "use crate::infrastructure::legacy::OldPool;\npub struct Order;",
                "new_string": "use crate::infrastructure::legacy::OldPool;\npub struct Order { pub id: u64 }"
            }
        });
        let legacy_silent = handle_hook_payload(
            &db,
            AgentDialect::Claude,
            HookEvent::PostToolUse,
            &legacy_context_edit,
        )
        .unwrap();
        assert!(
            legacy_silent.is_none(),
            "untouched legacy violation in old_string must NOT nag: {legacy_silent:?}"
        );

        // 4. Codex `apply_patch` catches newly added `+` line violation.
        let patch_ev = json!({
            "session_id": "s-arch-codex",
            "cwd": repo.display().to_string(),
            "tool_name": "apply_patch",
            "tool_input": {
                "patch": "*** Begin Patch\n*** Update File: src/domain/order.rs\n@@ -1,1 +1,2 @@\n+use crate::adapters::http::Client;\n pub struct Order;\n*** End Patch\n"
            }
        });
        let codex_alert =
            handle_hook_payload(&db, AgentDialect::Codex, HookEvent::PostToolUse, &patch_ev)
                .unwrap()
                .expect("expected Codex apply_patch arch alert");
        let codex_ctx = codex_alert["additionalContext"].as_str().unwrap();
        assert!(codex_ctx.contains("[Iron Arch Guard]"), "codex_ctx={codex_ctx}");
        assert!(codex_ctx.contains("domain->adapters"), "codex_ctx={codex_ctx}");

        // 5. Antigravity queues notice on PostToolUse and delivers via PreInvocation injectSteps.
        let agy_edit = json!({
            "conversationId": "conv-arch-agy",
            "toolCall": {
                "name": "edit_file",
                "args": {
                    "Path": domain_file.display().to_string(),
                    "Target": "pub struct Order;",
                    "Replacement": "use crate::infrastructure::pg::PgPool;\npub struct Order;"
                }
            }
        });
        assert!(
            handle_hook_payload(&db, AgentDialect::Antigravity, HookEvent::PostToolUse, &agy_edit)
                .unwrap()
                .is_none(),
            "Antigravity PostToolUse must queue notice silently"
        );
        let agy_pre = json!({
            "conversationId": "conv-arch-agy",
            "invocationNum": 1,
            "lastUserInput": "continue"
        });
        let delivered = handle_hook_payload(
            &db,
            AgentDialect::Antigravity,
            HookEvent::UserPromptSubmit,
            &agy_pre,
        )
        .unwrap()
        .expect("expected Antigravity PreInvocation to deliver queued arch notice");
        let sys_msg = delivered["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(sys_msg.contains("[Iron Arch Guard]"), "sys_msg={sys_msg}");

        // 6. Repo without `.iron/architecture.json` stays completely silent.
        let bare_repo = tmp.path().join("bare_repo");
        std::fs::create_dir_all(bare_repo.join("src/domain")).unwrap();
        let bare_file = bare_repo.join("src/domain/order.rs");
        std::fs::write(&bare_file, "").unwrap();
        let bare_edit = json!({
            "session_id": "s-arch-bare",
            "tool_name": "Edit",
            "tool_input": {
                "file_path": bare_file.display().to_string(),
                "new_string": "use crate::infrastructure::db::Pool;"
            }
        });
        assert!(
            handle_hook_payload(&db, AgentDialect::Claude, HookEvent::PostToolUse, &bare_edit)
                .unwrap()
                .is_none()
        );

        // 7. `rel_path_within_root` rejects `..` escapes and normalizes intra-repo `..`.
        assert!(
            rel_path_within_root(&repo, &repo.join("src/domain/../../../outside.rs")).is_none(),
            "parent traversal outside repo must be rejected"
        );
        assert_eq!(
            rel_path_within_root(&repo, &repo.join("src/domain/../../outside.rs")).as_deref(),
            Some("outside.rs"),
            "intra-repo `..` must normalize out of src/domain"
        );
    }
}
