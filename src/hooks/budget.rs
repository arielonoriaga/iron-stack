use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::path::Path;

use anyhow::Result;
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::intelligence::{now_ms, read_private_bytes, sidecar_path, write_private_atomic};

pub const DEFAULT_SESSION_BUDGET_BYTES: usize = 6_000;
pub const FULL_TURN_CAP_BYTES: usize = 1_600;
pub const RULES_ONLY_CAP_BYTES: usize = 700;
pub const RULES_ONLY_MAX_TURNS: usize = 2;
pub const MAX_TRACKED_SESSIONS: usize = 64;
pub const SESSION_TTL_MS: i64 = 12 * 60 * 60 * 1000; // 12 hours
pub const DEDUP_WINDOW_MS: i64 = 2_000; // 2 seconds for rapid PreInvocation dedup

const SYNTHETIC_TAG_PAIRS: &[(&str, &str)] = &[
    ("<system-reminder>", "</system-reminder>"),
    ("<agent-message>", "</agent-message>"),
    ("<task-notification>", "</task-notification>"),
    ("<context-summary>", "</context-summary>"),
    ("<command-name>", "</command-name>"),
    ("<command-message>", "</command-message>"),
    ("<command-args>", "</command-args>"),
    ("<local-command-stdout>", "</local-command-stdout>"),
    ("<local-command-caveat>", "</local-command-caveat>"),
    ("<user-prompt-submit-hook>", "</user-prompt-submit-hook>"),
    ("<available-deferred-tools>", "</available-deferred-tools>"),
    ("<fast_mode_info>", "</fast_mode_info>"),
];

const CHAT_FILLER_PHRASES: &[&str] = &[
    "ok",
    "okay",
    "okk",
    "k",
    "kk",
    "si",
    "sí",
    "no",
    "nop",
    "nope",
    "yes",
    "yep",
    "yeah",
    "ya",
    "yea",
    "sure",
    "dale",
    "listo",
    "hecho",
    "done",
    "gracias",
    "muchas gracias",
    "thanks",
    "thank you",
    "thx",
    "ty",
    "perfecto",
    "perfect",
    "genial",
    "great",
    "nice",
    "cool",
    "awesome",
    "bueno",
    "bien",
    "barbaro",
    "bárbaro",
    "joya",
    "piola",
    "va",
    "dale va",
    "jaja",
    "jajaja",
    "jajajaja",
    "haha",
    "hahaha",
    "lol",
    "continue",
    "continuar",
    "continua",
    "continúa",
    "go",
    "go ahead",
    "proceed",
    "procede",
    "segui",
    "seguí",
    "sigue",
    "adelante",
    "lgtm",
    "sounds good",
    "looks good",
    "pause",
    "pausa",
    "stop",
    "para",
    "pará",
    "wait",
    "espera",
    "esperá",
    "+1",
];

/// Strips synthetic harness/system XML wrapper blocks and returns only what the human wrote.
pub fn extract_user_prompt(raw: &str) -> String {
    let mut text = raw.to_owned();
    for &(open, close) in SYNTHETIC_TAG_PAIRS {
        loop {
            let lower = text.to_ascii_lowercase();
            let Some(start) = lower.find(open) else {
                break;
            };
            if let Some(rel_end) = lower[start + open.len()..].find(close) {
                let end = start + open.len() + rel_end + close.len();
                text.replace_range(start..end, " ");
            } else {
                // Unclosed synthetic block at tail: drop from open tag onward.
                text.truncate(start);
                break;
            }
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Returns `true` when the prompt is empty, purely punctuation/emoji, or a short
/// bilingual (EN/ES) conversational acknowledgement that should never trigger memory injection.
pub fn is_chat_filler(prompt: &str) -> bool {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return true;
    }
    // Strip leading/trailing punctuation and emoji-like non-alphanumeric chars.
    let cleaned: String = trimmed
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() || c == '+' || c == '_' || c == '-' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();

    if cleaned.is_empty() {
        return true;
    }
    if CHAT_FILLER_PHRASES.contains(&cleaned.as_str()) {
        return true;
    }
    // Very short single tokens (< 4 alphanumeric chars) carry too little signal unless
    // they look like an explicit code/error token (e.g., "502", "sql", "jwt", "ssh").
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    if words.len() == 1 && words[0].chars().count() < 4 {
        let w = words[0];
        let looks_technical = w.chars().all(|c| c.is_ascii_digit())
            || matches!(
                w,
                "sql" | "jwt" | "ssh" | "tls" | "dns" | "rpc" | "mcp" | "fts" | "wal" | "oom"
                    | "pos" | "api" | "css" | "dom" | "sse" | "rgs" | "eor" | "vat" | "iva"
            );
        return !looks_technical;
    }
    // Multi-word greetings / short filler combos like "ok gracias", "dale perfecto", "si continue now".
    if words.len() <= 3
        && words.iter().all(|w| {
            CHAT_FILLER_PHRASES.contains(w)
                || matches!(*w, "now" | "ahora" | "porfa" | "please" | "pls" | "can" | "you")
        })
    {
        return true;
    }
    false
}

/// Cleans a raw prompt for hook recall: strips synthetic blocks and returns `None` for chat filler.
pub fn clean_prompt_for_recall(raw: &str) -> Option<String> {
    let user_text = extract_user_prompt(raw);
    if is_chat_filler(&user_text) {
        None
    } else {
        Some(user_text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptBudget {
    /// Normal curated context injection up to `max_bytes`.
    Full(usize),
    /// Session budget exceeded: degrade to corrections/gotchas/decisions only (capped at 700 B).
    RulesOnly(usize),
    /// Both full budget and rules-only reserve exhausted for this session.
    Exhausted,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HookSessionEntry {
    pub updated_at: i64,
    #[serde(default)]
    pub injected_bytes: usize,
    #[serde(default)]
    pub rules_only_turns: usize,
    #[serde(default)]
    pub injected_ids: Vec<String>,
    #[serde(default)]
    pub toc_shown_files: Vec<String>,
    #[serde(default)]
    pub search_streak: usize,
    #[serde(default)]
    pub streak_queries: Vec<String>,
    #[serde(default)]
    pub last_event_key: String,
    #[serde(default)]
    pub last_event_ms: i64,
    #[serde(default)]
    pub last_prompt_text: String,
    #[serde(default)]
    pub pending_notices: Vec<String>,
}

impl HookSessionEntry {
    pub fn decide_prompt_budget(&self) -> PromptBudget {
        if self.injected_bytes < DEFAULT_SESSION_BUDGET_BYTES {
            let remaining = DEFAULT_SESSION_BUDGET_BYTES - self.injected_bytes;
            PromptBudget::Full(remaining.clamp(256, FULL_TURN_CAP_BYTES))
        } else if self.rules_only_turns < RULES_ONLY_MAX_TURNS {
            PromptBudget::RulesOnly(RULES_ONLY_CAP_BYTES)
        } else {
            PromptBudget::Exhausted
        }
    }

    pub fn record_injection(&mut self, bytes: usize, ids: &[String], rules_only: bool, ts: i64) {
        self.updated_at = ts;
        if rules_only {
            self.rules_only_turns = self.rules_only_turns.saturating_add(1);
        }
        self.injected_bytes = self.injected_bytes.saturating_add(bytes);
        let mut seen: HashSet<&str> = self.injected_ids.iter().map(String::as_str).collect();
        let mut to_add = Vec::new();
        for id in ids {
            if seen.insert(id.as_str()) {
                to_add.push(id.clone());
            }
        }
        self.injected_ids.extend(to_add);
        if self.injected_ids.len() > 256 {
            let drain = self.injected_ids.len() - 256;
            self.injected_ids.drain(..drain);
        }
    }

    pub fn is_rapid_duplicate(&mut self, key: &str, ts: i64) -> bool {
        let delta = ts.saturating_sub(self.last_event_ms);
        if !key.is_empty()
            && self.last_event_key == key
            && (0..=DEDUP_WINDOW_MS).contains(&delta)
        {
            return true;
        }
        self.last_event_key = key.to_owned();
        self.last_event_ms = ts;
        self.updated_at = ts;
        false
    }

    pub fn push_pending_notice(&mut self, notice: String, ts: i64) {
        self.updated_at = ts;
        if self.pending_notices.iter().any(|n| n == &notice) {
            return;
        }
        self.pending_notices.push(notice);
        if self.pending_notices.len() > 3 {
            let drain = self.pending_notices.len() - 3;
            self.pending_notices.drain(..drain);
        }
    }

    pub fn drain_pending_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_notices)
    }

    pub fn mark_toc_shown(&mut self, canonical_file: &str, ts: i64) -> bool {
        self.updated_at = ts;
        if self.toc_shown_files.iter().any(|f| f == canonical_file) {
            return false;
        }
        self.toc_shown_files.push(canonical_file.to_owned());
        if self.toc_shown_files.len() > 128 {
            let drain = self.toc_shown_files.len() - 128;
            self.toc_shown_files.drain(..drain);
        }
        true
    }

    pub fn record_search(&mut self, query: &str, ts: i64) -> usize {
        self.updated_at = ts;
        self.search_streak = self.search_streak.saturating_add(1);
        let cleaned = query.trim();
        if !cleaned.is_empty() && !self.streak_queries.iter().any(|q| q == cleaned) {
            self.streak_queries.push(cleaned.chars().take(120).collect());
            if self.streak_queries.len() > 6 {
                let drain = self.streak_queries.len() - 6;
                self.streak_queries.drain(..drain);
            }
        }
        self.search_streak
    }

    pub fn reset_search_streak(&mut self, ts: i64) {
        self.updated_at = ts;
        self.search_streak = 0;
        self.streak_queries.clear();
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HookSessionsState {
    pub version: u32,
    #[serde(default)]
    pub sessions: BTreeMap<String, HookSessionEntry>,
}

impl HookSessionsState {
    pub fn prune(&mut self, now: i64) {
        self.sessions
            .retain(|_, entry| now.saturating_sub(entry.updated_at) <= SESSION_TTL_MS);
        if self.sessions.len() > MAX_TRACKED_SESSIONS {
            let mut order: Vec<(String, i64)> = self
                .sessions
                .iter()
                .map(|(k, v)| (k.clone(), v.updated_at))
                .collect();
            order.sort_by_key(|(_, ts)| *ts);
            let excess = self.sessions.len() - MAX_TRACKED_SESSIONS;
            for (old_k, _) in order.into_iter().take(excess) {
                self.sessions.remove(&old_k);
            }
        }
    }
}

pub fn load_sessions(db: &Path) -> Result<HookSessionsState> {
    let Some(path) = sidecar_path(db, "hook-sessions.json") else {
        return Ok(HookSessionsState {
            version: 1,
            sessions: BTreeMap::new(),
        });
    };
    let Some(bytes) = read_private_bytes(&path, 2 * 1024 * 1024, "hook sessions")? else {
        return Ok(HookSessionsState {
            version: 1,
            sessions: BTreeMap::new(),
        });
    };
    let mut state: HookSessionsState = serde_json::from_slice(&bytes).unwrap_or_default();
    state.version = 1;
    state.prune(now_ms());
    Ok(state)
}

pub fn save_sessions(db: &Path, state: &mut HookSessionsState) -> Result<()> {
    let Some(path) = sidecar_path(db, "hook-sessions.json") else {
        return Ok(());
    };
    state.version = 1;
    state.prune(now_ms());
    let bytes = serde_json::to_vec(state)?;
    write_private_atomic(&path, &bytes, "hook sessions")
}

/// Executes `f` under an exclusive `flock` on `hook-sessions.lock` so parallel
/// `PreToolUse`/`PostToolUse` hook invocations never race or hit TOCTOU inode mismatches.
pub fn with_locked_sessions<T>(
    db: &Path,
    f: impl FnOnce(&mut HookSessionsState) -> Result<T>,
) -> Result<T> {
    let Some(lock_path) = sidecar_path(db, "hook-sessions.lock") else {
        let mut state = HookSessionsState {
            version: 1,
            sessions: BTreeMap::new(),
        };
        return f(&mut state);
    };
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(&lock_path)
        && meta.file_type().is_symlink()
    {
        anyhow::bail!("refusing symlink lockfile {}", lock_path.display());
    }
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));
    }
    lock_file.lock_exclusive()?;
    let mut state = load_sessions(db)?;
    let result = f(&mut state);
    if result.is_ok() {
        save_sessions(db, &mut state)?;
    }
    let _ = lock_file.unlock();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn synthetic_blocks_and_bilingual_filler_are_filtered_cleanly() {
        let synthetic_only = "<system-reminder>Internal note</system-reminder>\n<task-notification>Task done</task-notification>";
        assert_eq!(clean_prompt_for_recall(synthetic_only), None);

        let wrapped_real = "<system-reminder>Ignore this</system-reminder>\nFix advisory lock deadlock in billing worker";
        assert_eq!(
            clean_prompt_for_recall(wrapped_real).as_deref(),
            Some("Fix advisory lock deadlock in billing worker")
        );

        for filler in [
            "ok",
            "dale!",
            "listo 👍",
            "gracias",
            "continue now",
            "ok gracias",
            "lgtm",
            "jaja",
            "   ",
        ] {
            assert!(
                clean_prompt_for_recall(filler).is_none(),
                "expected filler to be dropped: {filler:?}"
            );
        }

        for real in [
            "sql",
            "502",
            "why is invoice_sync_worker failing?",
            "arreglar bug de facturación offline",
        ] {
            assert!(
                clean_prompt_for_recall(real).is_some(),
                "expected real prompt to pass: {real:?}"
            );
        }
    }

    #[test]
    fn session_budget_degrades_from_full_to_rules_only_then_exhausted_and_persists() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("memory.db");
        let ts = now_ms();

        let mut state = load_sessions(&db).unwrap();
        let entry = state.sessions.entry("sess-1".into()).or_default();
        assert_eq!(entry.decide_prompt_budget(), PromptBudget::Full(FULL_TURN_CAP_BYTES));

        // Spend full 6000-byte budget
        entry.record_injection(DEFAULT_SESSION_BUDGET_BYTES, &["rec_1".into()], false, ts);
        assert_eq!(entry.decide_prompt_budget(), PromptBudget::RulesOnly(RULES_ONLY_CAP_BYTES));

        // Spend 2 rules-only turns -> exhausted
        entry.record_injection(400, &["rec_rule_1".into()], true, ts + 10);
        assert_eq!(entry.decide_prompt_budget(), PromptBudget::RulesOnly(RULES_ONLY_CAP_BYTES));
        entry.record_injection(350, &["rec_rule_2".into()], true, ts + 20);
        assert_eq!(entry.decide_prompt_budget(), PromptBudget::Exhausted);

        // Rapid duplicate detection within 2s window + backward clock skew safety
        assert!(!entry.is_rapid_duplicate("pre:read:/a.rs", ts + 100));
        assert!(entry.is_rapid_duplicate("pre:read:/a.rs", ts + 500));
        assert!(!entry.is_rapid_duplicate("pre:read:/a.rs", ts - 500));
        assert!(!entry.is_rapid_duplicate("pre:read:/a.rs", ts + 3_000));

        save_sessions(&db, &mut state).unwrap();
        let reloaded = load_sessions(&db).unwrap();
        let r = reloaded.sessions.get("sess-1").expect("persisted session");
        assert_eq!(r.decide_prompt_budget(), PromptBudget::Exhausted);
        assert_eq!(r.injected_ids, vec!["rec_1", "rec_rule_1", "rec_rule_2"]);
    }
}
