use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde_json::{Value, json};

use crate::aliases::{AliasMap, resolve};
use crate::graph::chunks::extract_chunks_for_stack;
use crate::graph::types::{ExtractedChunk, Stack};
use crate::intelligence::{DriftEntry, now_ms};
use crate::store::{Store, canonical_project_root};

const MAX_WALK_FILES: usize = 60_000;
const MAX_WALK_DEPTH: usize = 12;
const MAX_ANCHOR_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MOVED_SYMBOL_LINE_MARGIN: usize = 3;
const INDEX_MAX_LINES: usize = 200;
const INDEX_MAX_BYTES: usize = 25 * 1024;
const INDEX_TOKENS_WARN: usize = 1_500;
const INDEX_TOKENS_MIN_SAVING: usize = 500;
const INDEX_IDEAL_HOOK_CHARS: usize = 200;
const INDEX_LONG_HOOK_CHARS: usize = 400;

static REPO_REL_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[\s`(\x22'])((?:src|apps|packages|backend|frontend|crates|services|libs|tests|scripts|migrations|config|cmd|internal|pkg|server|client|web|api|docs)/[A-Za-z0-9_./-]+\.(?:rs|ts|tsx|js|jsx|mts|mjs|astro|py|go|sql|toml|yml|yaml|json|sh|css|html|md))\b",
    )
    .expect("valid repo path regex")
});

static PATH_LINE_ANCHOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[\s`(\x22'])((?:src|apps|packages|backend|frontend|crates|services|libs|tests|scripts|migrations|config|cmd|internal|pkg|server|client|web|api|docs)/[A-Za-z0-9_./-]+\.(?:rs|ts|tsx|js|jsx|mts|mjs|astro|py|go|sql|toml|yml|yaml|json|sh|css|html|md)):(\d+)(?:-(\d+))?\b",
    )
    .expect("valid path:line anchor regex")
});

static BACKTICK_SYMBOL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"`([A-Za-z_][A-Za-z0-9_:]{2,64})(?:\(\))?`")
        .expect("valid backtick symbol regex")
});

static COMMIT_SHA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b([0-9a-f]{7,10}|[0-9a-f]{40})\b").expect("valid commit sha regex")
});

static MD_REL_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[[^\]]+\]\(([^)\s#]+)(?:#[^)\s]*)?\)").expect("valid markdown link regex")
});

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".next",
    "dist",
    "build",
    ".venv",
    "__pycache__",
    ".turbo",
    ".cache",
];

pub fn extract_repo_paths(content: &str) -> Vec<String> {
    let mut paths = BTreeSet::new();
    let sample_end = content
        .char_indices()
        .take_while(|(idx, _)| *idx < 24_576)
        .last()
        .map(|(idx, ch)| idx + ch.len_utf8())
        .unwrap_or(0);
    for cap in REPO_REL_PATH.captures_iter(&content[..sample_end]) {
        let Some(m) = cap.get(1) else { continue };
        let raw = m.as_str().trim_matches(|c: char| c == '.' || c == '/');
        if raw.is_empty()
            || raw.len() > 160
            || raw.contains("..")
            || raw.contains('*')
            || raw.contains('{')
        {
            continue;
        }
        paths.insert(raw.to_owned());
    }
    paths.into_iter().collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineAnchor {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub symbols: Vec<String>,
}

pub fn extract_line_anchors(content: &str) -> Vec<LineAnchor> {
    let sample_end = content
        .char_indices()
        .take_while(|(idx, _)| *idx < 24_576)
        .last()
        .map(|(idx, ch)| idx + ch.len_utf8())
        .unwrap_or(0);
    let mut out = Vec::new();
    for line in content[..sample_end].lines() {
        let mut syms: Vec<String> = BACKTICK_SYMBOL_RE
            .captures_iter(line)
            .filter_map(|c| c.get(1).map(|m| m.as_str().to_owned()))
            .filter(|s| !s.contains('/') && !s.contains('.'))
            .collect();
        syms.sort();
        syms.dedup();
        for cap in PATH_LINE_ANCHOR.captures_iter(line) {
            let Some(p) = cap.get(1) else { continue };
            let raw = p.as_str().trim_matches(|c: char| c == '.' || c == '/');
            if raw.is_empty() || raw.len() > 160 || raw.contains("..") {
                continue;
            }
            let Ok(start_line) = cap[2].parse::<usize>() else {
                continue;
            };
            if start_line == 0 {
                continue;
            }
            let end_line = cap
                .get(3)
                .and_then(|m| m.as_str().parse::<usize>().ok())
                .filter(|&e| e >= start_line)
                .unwrap_or(start_line);
            out.push(LineAnchor {
                path: raw.to_owned(),
                start_line,
                end_line,
                symbols: syms.clone(),
            });
        }
    }
    out
}

/// Extracts probable git commit SHAs (7–10 or 40 lowercase hex chars containing both
/// digits and `a..=f`), ignoring URLs, `#hex` colors, `0x` literals, and explicit
/// non-commit markers.
pub fn extract_commit_hashes(content: &str) -> Vec<String> {
    let sample_end = content
        .char_indices()
        .take_while(|(idx, _)| *idx < 24_576)
        .last()
        .map(|(idx, ch)| idx + ch.len_utf8())
        .unwrap_or(0);
    let mut hashes = BTreeSet::new();
    for line in content[..sample_end].lines() {
        let lower_line = line.to_ascii_lowercase();
        if lower_line.contains("http://") || lower_line.contains("https://") {
            // Skip lines carrying URLs that frequently embed hex hashes or query tokens.
            continue;
        }
        // Only treat hex tokens as commit SHAs when the line looks commit-related or uses
        // standard git notation (`@<sha>`, `(<sha>)`, `commit`, `sha`, `head`, `merged`, `shipped`, `deployed`).
        let has_commit_cue = lower_line.contains("commit")
            || lower_line.contains("sha")
            || lower_line.contains("head")
            || lower_line.contains("merged")
            || lower_line.contains("shipped")
            || lower_line.contains("deployed")
            || lower_line.contains("reverted")
            || lower_line.contains("cherry-pick")
            || line.contains('@');
        if !has_commit_cue {
            continue;
        }
        for cap in COMMIT_SHA_RE.captures_iter(line) {
            let Some(m) = cap.get(1) else { continue };
            let token = m.as_str();
            let prev_ok = line[..m.start()]
                .chars()
                .next_back()
                .is_none_or(|c| {
                    c.is_whitespace() || matches!(c, '`' | '(' | '[' | '"' | '\'' | '@')
                });
            let next_ok = line[m.end()..]
                .chars()
                .next()
                .is_none_or(|c| {
                    c.is_whitespace()
                        || matches!(c, '`' | ')' | ']' | ',' | '.' | ';' | ':' | '"' | '\'')
                });
            if !prev_ok || !next_ok {
                continue;
            }
            let has_digit = token.bytes().any(|b| b.is_ascii_digit());
            let has_hex_alpha = token.bytes().any(|b| (b'a'..=b'f').contains(&b));
            if has_digit && has_hex_alpha {
                hashes.insert(token.to_owned());
            }
        }
    }
    hashes.into_iter().collect()
}

/// Verifies all candidate commit SHAs in a single `git cat-file --batch-check` call,
/// streaming stdin concurrently so large batches cannot deadlock the OS pipe buffer.
/// Returns `None` if git is unavailable or fails, so callers fail safe instead of
/// marking every cited SHA as missing.
pub fn existing_git_commits(repo: &Path, hashes: &[String]) -> Option<HashSet<String>> {
    if hashes.is_empty() {
        return Some(HashSet::new());
    }
    if !repo.join(".git").exists() {
        return None;
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch-check"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdin = child.stdin.take();
    let out = std::thread::scope(|s| {
        let writer = s.spawn(move || {
            if let Some(mut stdin) = stdin {
                for h in hashes {
                    if writeln!(stdin, "{h}^{{commit}}").is_err() {
                        return false;
                    }
                }
            }
            true
        });
        let output = child.wait_with_output();
        let wrote_ok = writer.join().unwrap_or(false);
        (output, wrote_ok)
    });
    let (Ok(out), true) = out else {
        return None;
    };
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    if lines.len() != hashes.len() {
        return None;
    }
    let mut found = HashSet::new();
    for (hash, line) in hashes.iter().zip(lines) {
        if line.split_whitespace().nth(1) == Some("commit") {
            found.insert(hash.clone());
        }
    }
    Some(found)
}

pub struct RepoFileIndex {
    root: std::path::PathBuf,
    exact: HashSet<String>,
    suffixes: HashMap<String, Option<String>>,
}

impl RepoFileIndex {
    pub fn contains_cited(&self, cited: &str) -> bool {
        let norm = cited.trim_start_matches("./");
        self.exact.contains(norm) || self.suffixes.contains_key(norm)
    }

    pub fn resolve_rel(&self, cited: &str) -> Option<&str> {
        let norm = cited.trim_start_matches("./");
        if let Some(full) = self.exact.get(norm) {
            return Some(full.as_str());
        }
        self.suffixes.get(norm).and_then(|v| v.as_deref())
    }
}

pub fn collect_repo_files(repo: &Path) -> Result<RepoFileIndex> {
    let canon = fs::canonicalize(repo)
        .with_context(|| format!("cannot resolve repository path {}", repo.display()))?;
    ensure!(canon.is_dir(), "repository path is not a directory");

    let mut files = Vec::new();
    if canon.join(".git").exists()
        && let Ok(out) = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["-c", "core.fsmonitor=false", "ls-files", "-z"])
            .output()
        && out.status.success()
    {
        for raw in out.stdout.split(|b| *b == 0) {
            if raw.is_empty() {
                continue;
            }
            if let Ok(s) = std::str::from_utf8(raw) {
                files.push(s.to_owned());
                if files.len() >= MAX_WALK_FILES {
                    break;
                }
            }
        }
    }

    if files.is_empty() {
        walk_dir_bounded(&canon, &canon, 0, &mut files)?;
    }

    let mut exact = HashSet::with_capacity(files.len());
    let mut suffixes: HashMap<String, Option<String>> = HashMap::with_capacity(files.len() * 2);
    let mut insert_suffix = |suffix: String, full: &str| {
        suffixes
            .entry(suffix)
            .and_modify(|slot| {
                if slot.as_deref() != Some(full) {
                    *slot = None;
                }
            })
            .or_insert_with(|| Some(full.to_owned()));
    };
    for f in files {
        let parts: Vec<&str> = f.split('/').collect();
        if parts.len() >= 2 {
            for start in 1..parts.len().saturating_sub(1) {
                insert_suffix(parts[start..].join("/"), &f);
            }
            insert_suffix(parts[parts.len() - 2..].join("/"), &f);
        }
        exact.insert(f);
    }
    Ok(RepoFileIndex {
        root: canon,
        exact,
        suffixes,
    })
}

fn stack_for_rel_path(rel: &str) -> Option<Stack> {
    if rel.ends_with(".rs") {
        Some(Stack::Axum)
    } else if rel.ends_with(".ts")
        || rel.ends_with(".tsx")
        || rel.ends_with(".js")
        || rel.ends_with(".jsx")
        || rel.ends_with(".mts")
        || rel.ends_with(".mjs")
    {
        Some(Stack::Hono)
    } else if rel.ends_with(".astro") {
        Some(Stack::Web)
    } else {
        None
    }
}

fn chunk_matches_symbol(chunk: &ExtractedChunk, symbol: &str) -> bool {
    if chunk.qualified_name == symbol {
        return true;
    }
    chunk
        .qualified_name
        .rsplit_once("::")
        .is_some_and(|(_, tail)| tail == symbol)
        || chunk
            .qualified_name
            .rsplit_once('.')
            .is_some_and(|(_, tail)| tail == symbol)
}

fn walk_dir_bounded(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<()> {
    if depth > MAX_WALK_DEPTH || out.len() >= MAX_WALK_FILES {
        return Ok(());
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_WALK_FILES {
            break;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if meta.is_dir() {
            if SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            walk_dir_bounded(root, &path, depth + 1, out)?;
        } else if meta.is_file()
            && let Ok(rel) = path.strip_prefix(root)
            && let Some(s) = rel.to_str()
        {
            out.push(s.replace('\\', "/"));
        }
    }
    Ok(())
}

pub fn audit_project_drift(
    store: &Store,
    project: &str,
    repo_path: &Path,
) -> Result<(BTreeMap<String, DriftEntry>, Value)> {
    let index = collect_repo_files(repo_path)?;
    let target_root = canonical_project_root(project);
    let mut checked = 0usize;
    let mut drifted_count = 0usize;
    let mut entries = BTreeMap::new();
    let ts = now_ms();

    struct PendingRecord {
        id: String,
        project: String,
        cited_paths: Vec<String>,
        line_anchors: Vec<LineAnchor>,
        commits: Vec<String>,
    }

    let mut pending = Vec::new();
    let mut all_commits: BTreeSet<String> = BTreeSet::new();
    for source_type in ["markdown", "iron"] {
        for rec in store.list_records(source_type, &[])? {
            let rec_root = canonical_project_root(&rec.project);
            if rec.project != project && rec_root != target_root {
                continue;
            }
            let sig = store.record_signal(&rec.id)?;
            if sig
                .as_ref()
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str)
                == Some("superseded")
            {
                continue;
            }
            let cited_paths = extract_repo_paths(&rec.content);
            let line_anchors = extract_line_anchors(&rec.content);
            let commits = if index.root.join(".git").exists() {
                extract_commit_hashes(&rec.content)
            } else {
                Vec::new()
            };
            if cited_paths.is_empty() && commits.is_empty() {
                continue;
            }
            for c in &commits {
                all_commits.insert(c.clone());
            }
            pending.push(PendingRecord {
                id: rec.id,
                project: rec.project,
                cited_paths,
                line_anchors,
                commits,
            });
        }
    }

    // Verify all cited commit SHAs for this repo in ONE `git cat-file --batch-check` call.
    let commit_list: Vec<String> = all_commits.into_iter().collect();
    let valid_commits = existing_git_commits(&index.root, &commit_list);

    // Cache file line count + parsed chunks per resolved repo file.
    let mut file_cache: HashMap<String, (usize, Vec<ExtractedChunk>)> = HashMap::new();

    for rec in pending {
        if !rec.cited_paths.is_empty() {
            checked += 1;
        }
        let mut verified = Vec::new();
        let mut missing = Vec::new();
        for p in rec.cited_paths {
            if index.contains_cited(&p) {
                verified.push(p);
            } else {
                missing.push(p);
            }
        }
        let missing_commits: Vec<String> = match &valid_commits {
            Some(valid) => rec
                .commits
                .into_iter()
                .filter(|sha| !valid.contains(sha))
                .collect(),
            None => Vec::new(),
        };

        let mut out_of_bounds_lines = Vec::new();
        let mut moved_symbols = Vec::new();
        for anchor in &rec.line_anchors {
            let Some(rel) = index.resolve_rel(&anchor.path) else {
                continue;
            };
            let rel_key = rel.to_owned();
            let (total_lines, chunks) = file_cache.entry(rel_key.clone()).or_insert_with(|| {
                let full = index.root.join(&rel_key);
                let Ok(meta) = fs::symlink_metadata(&full) else {
                    return (0, Vec::new());
                };
                if meta.file_type().is_symlink()
                    || !meta.is_file()
                    || meta.len() > MAX_ANCHOR_FILE_BYTES
                {
                    return (0, Vec::new());
                }
                let Ok(src) = fs::read_to_string(&full) else {
                    return (0, Vec::new());
                };
                let count = src.lines().count();
                let parsed = stack_for_rel_path(&rel_key)
                    .map(|stack| extract_chunks_for_stack(&rel_key, &src, stack, false))
                    .unwrap_or_default();
                (count, parsed)
            });
            if *total_lines == 0 {
                continue;
            }
            if anchor.start_line > *total_lines || anchor.end_line > *total_lines {
                let span = if anchor.end_line > anchor.start_line {
                    format!("{}-{}", anchor.start_line, anchor.end_line)
                } else {
                    anchor.start_line.to_string()
                };
                let msg = format!(
                    "{}:{} (file has {} lines)",
                    anchor.path, span, total_lines
                );
                if !out_of_bounds_lines.contains(&msg) {
                    out_of_bounds_lines.push(msg);
                }
                continue;
            }
            for sym in &anchor.symbols {
                let matches: Vec<&ExtractedChunk> = chunks
                    .iter()
                    .filter(|c| chunk_matches_symbol(c, sym))
                    .collect();
                if matches.is_empty() {
                    continue;
                }
                let still_in_range = matches.iter().any(|c| {
                    anchor.end_line + MOVED_SYMBOL_LINE_MARGIN >= c.start_line
                        && anchor.start_line <= c.end_line + MOVED_SYMBOL_LINE_MARGIN
                });
                if !still_in_range {
                    let now_at: Vec<String> =
                        matches.iter().map(|c| c.start_line.to_string()).collect();
                    let span = if anchor.end_line > anchor.start_line {
                        format!("{}-{}", anchor.start_line, anchor.end_line)
                    } else {
                        anchor.start_line.to_string()
                    };
                    let msg = format!(
                        "`{sym}` is no longer at {}:{}; now at line {}",
                        anchor.path,
                        span,
                        now_at.join(", ")
                    );
                    if !moved_symbols.contains(&msg) {
                        moved_symbols.push(msg);
                    }
                }
            }
        }

        let total = verified.len() + missing.len();
        let missing_ratio = if total == 0 {
            0.0
        } else {
            missing.len() as f64 / total as f64
        };
        let is_drifted = (!missing.is_empty() && missing_ratio >= 0.6)
            || !missing_commits.is_empty()
            || !out_of_bounds_lines.is_empty()
            || !moved_symbols.is_empty();
        if is_drifted {
            drifted_count += 1;
            entries.insert(
                rec.id.clone(),
                DriftEntry {
                    project: rec.project,
                    missing_paths: missing,
                    verified_paths: verified,
                    missing_ratio: (missing_ratio * 100.0).round() / 100.0,
                    drifted: true,
                    checked_at: ts,
                    missing_commits,
                    out_of_bounds_lines,
                    moved_symbols,
                },
            );
        }
    }

    let summary = json!({
        "project": project,
        "repo": repo_path.display().to_string(),
        "records_with_paths": checked,
        "commits_checked": commit_list.len(),
        "drifted_records": drifted_count,
    });
    Ok((entries, summary))
}

pub fn audit_repos_root(
    store: &Store,
    aliases: &AliasMap,
    repos_root: &Path,
) -> Result<(BTreeMap<String, DriftEntry>, Vec<Value>)> {
    let mut all_entries = BTreeMap::new();
    let mut summaries = Vec::new();
    if !repos_root.is_dir() {
        return Ok((all_entries, summaries));
    }

    let mut candidate_repos = Vec::new();
    for entry in fs::read_dir(repos_root)?.flatten() {
        let p = entry.path();
        if fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
            if p.join(".git").exists() {
                candidate_repos.push(p);
            } else if let Ok(sub) = fs::read_dir(&p) {
                for sub_entry in sub.flatten() {
                    let sp = sub_entry.path();
                    if fs::symlink_metadata(&sp)
                        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                        && sp.join(".git").exists()
                    {
                        candidate_repos.push(sp);
                    }
                }
            }
        }
    }

    // Prioritize canonical-named directories (name == resolved) before aliased dirs,
    // and sort deterministically by path so read_dir order never causes alias drift false positives.
    candidate_repos.sort_by(|a, b| {
        let a_name = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let b_name = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let a_canon = resolve(aliases, a_name) == a_name;
        let b_canon = resolve(aliases, b_name) == b_name;
        b_canon.cmp(&a_canon).then_with(|| a.cmp(b))
    });

    let mut audited_projects = HashSet::new();
    for repo in candidate_repos {
        let Some(name) = repo.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let resolved = resolve(aliases, name);
        if !audited_projects.insert(resolved.clone()) {
            continue;
        }
        if let Ok((entries, summary)) = audit_project_drift(store, &resolved, &repo) {
            if summary["records_with_paths"].as_u64().unwrap_or(0) > 0
                || summary["commits_checked"].as_u64().unwrap_or(0) > 0
            {
                summaries.push(summary);
            }
            all_entries.extend(entries);
        }
    }

    Ok((all_entries, summaries))
}

pub fn audit_and_save_drift(db: &Path, project: &str, repo: &Path) -> Result<Value> {
    ensure!(
        db != Path::new(":memory:"),
        "audit-drift requires a durable index path"
    );
    let _lock = crate::native::lock_native_writes(db)?;
    let alias_map = crate::aliases::load(db)?;
    let resolved = resolve(&alias_map, project);
    let target_root = canonical_project_root(&resolved);
    let store = Store::open(db, false)
        .context("cannot open Iron index; run memory import first")?;
    let (entries, summary) = audit_project_drift(&store, &resolved, repo)?;
    let mut state = crate::intelligence::load_state(db)?;
    state.drift.retain(|_, v| {
        v.project != resolved && canonical_project_root(&v.project) != target_root
    });
    state.drift.extend(entries);
    crate::intelligence::build_review_queue(&store, &mut state)?;
    crate::intelligence::save_state(db, &state)?;
    Ok(summary)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorIssue {
    pub severity: &'static str,
    pub rule: &'static str,
    pub path: String,
    pub message: String,
}

fn check_memory_index_file(path: &Path, content: &str, out: &mut Vec<DoctorIssue>) {
    let lines = content.lines().count();
    let bytes = content.len();
    let display = path.display().to_string();

    if lines > INDEX_MAX_LINES || bytes > INDEX_MAX_BYTES {
        out.push(DoctorIssue {
            severity: "danger",
            rule: "index_too_large",
            path: display.clone(),
            message: format!(
                "{lines} lines and {} KB exceeds startup ceiling ({INDEX_MAX_LINES} lines / {} KB)",
                bytes.div_ceil(1024),
                INDEX_MAX_BYTES / 1024
            ),
        });
    }

    let est_tokens = |chars: usize| chars * 2 / 7;
    let total_chars = content.chars().count();
    let compact_chars: usize = content
        .lines()
        .map(|l| l.chars().count().min(INDEX_IDEAL_HOOK_CHARS) + 1)
        .sum();
    if est_tokens(total_chars) > INDEX_TOKENS_WARN
        && est_tokens(total_chars.saturating_sub(compact_chars)) > INDEX_TOKENS_MIN_SAVING
    {
        out.push(DoctorIssue {
            severity: "warning",
            rule: "index_token_cost",
            path: display.clone(),
            message: format!(
                "~{} startup tokens per session; trimming hooks to {INDEX_IDEAL_HOOK_CHARS} chars saves ~{} tokens",
                est_tokens(total_chars),
                est_tokens(total_chars.saturating_sub(compact_chars))
            ),
        });
    }

    for (idx, line) in content.lines().enumerate() {
        let len = line.chars().count();
        if len > INDEX_LONG_HOOK_CHARS {
            out.push(DoctorIssue {
                severity: "warning",
                rule: "long_index_hook",
                path: display.clone(),
                message: format!(
                    "line {} is {len} chars (keep index hooks concise; move detail into topic file)",
                    idx + 1
                ),
            });
        }
    }

    if let Some(dir) = path.parent().filter(|d| d.is_dir()) {
        for cap in MD_REL_LINK_RE.captures_iter(content) {
            let target = &cap[1];
            if target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("file://")
                || target.starts_with("mailto:")
                || target.starts_with('#')
                || target.starts_with('/')
                || target.starts_with("~/")
            {
                continue;
            }
            let rel_path = target.split(['#', '?']).next().unwrap_or(target).trim();
            if rel_path.is_empty() {
                continue;
            }
            if !dir.join(rel_path).exists() {
                out.push(DoctorIssue {
                    severity: "danger",
                    rule: "broken_link",
                    path: display.clone(),
                    message: format!("broken relative link target `{target}`"),
                });
            }
        }
    }
}

fn collect_memory_md_files(dir: &Path, depth: usize, out: &mut Vec<std::path::PathBuf>) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if SKIP_DIRS.contains(&s.as_ref()) {
                continue;
            }
            collect_memory_md_files(&p, depth + 1, out);
        } else if meta.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.eq_ignore_ascii_case("MEMORY.md"))
        {
            out.push(p);
        }
    }
}

/// Audits `MEMORY.md` startup budgets/links and (optionally) git-verified repo drift.
pub fn run_doctor(
    db: &Path,
    claude_root: Option<&Path>,
    repos_root: Option<&Path>,
) -> Result<Value> {
    let mut issues = Vec::new();
    let mut checked_indexes = BTreeSet::new();

    let normalize_index_key = |p: &Path| -> String {
        fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .display()
            .to_string()
    };

    if let Some(root) = claude_root
        && root.is_dir()
    {
        let mut found = Vec::new();
        collect_memory_md_files(root, 0, &mut found);
        found.sort();
        for p in found {
            if let Ok(content) = fs::read_to_string(&p)
                && checked_indexes.insert(normalize_index_key(&p))
            {
                check_memory_index_file(&p, &content, &mut issues);
            }
        }
    }

    let alias_map = crate::aliases::load(db).unwrap_or_default();
    let (drift_entries, repo_audits) = if db.is_file() {
        let store = Store::open(db, false)?;
        for rec in store.list_records("markdown", &[])? {
            let p = Path::new(&rec.source_path);
            let is_memory_index = p
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("MEMORY.md"));
            if is_memory_index && checked_indexes.insert(normalize_index_key(p)) {
                check_memory_index_file(p, &rec.content, &mut issues);
            }
        }
        if let Some(root) = repos_root {
            audit_repos_root(&store, &alias_map, root)?
        } else {
            (BTreeMap::new(), Vec::new())
        }
    } else {
        (BTreeMap::new(), Vec::new())
    };

    for (rec_id, entry) in &drift_entries {
        for sha in &entry.missing_commits {
            issues.push(DoctorIssue {
                severity: "warning",
                rule: "missing_commit",
                path: rec_id.clone(),
                message: format!("cited commit `{sha}` does not exist in {}", entry.project),
            });
        }
        for line_err in &entry.out_of_bounds_lines {
            issues.push(DoctorIssue {
                severity: "warning",
                rule: "line_out_of_bounds",
                path: rec_id.clone(),
                message: line_err.clone(),
            });
        }
        for moved in &entry.moved_symbols {
            issues.push(DoctorIssue {
                severity: "warning",
                rule: "moved_symbol",
                path: rec_id.clone(),
                message: moved.clone(),
            });
        }
        if !entry.missing_paths.is_empty() && entry.missing_ratio >= 0.6 {
            issues.push(DoctorIssue {
                severity: "warning",
                rule: "missing_files",
                path: rec_id.clone(),
                message: format!(
                    "missing cited files in {}: {}",
                    entry.project,
                    entry.missing_paths.join(", ")
                ),
            });
        }
    }

    let danger = issues.iter().filter(|i| i.severity == "danger").count();
    let warning = issues.iter().filter(|i| i.severity == "warning").count();
    let issues_json: Vec<Value> = issues
        .into_iter()
        .map(|i| {
            json!({
                "severity": i.severity,
                "rule": i.rule,
                "path": i.path,
                "message": i.message,
            })
        })
        .collect();

    Ok(json!({
        "indexes_checked": checked_indexes.len(),
        "repos_audited": repo_audits,
        "summary": {
            "danger": danger,
            "warning": warning,
            "total": danger + warning,
        },
        "issues": issues_json,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ImportBatch, MemoryRecord};
    use tempfile::TempDir;

    #[test]
    fn drift_detector_flags_missing_cited_files_and_keeps_live_files_clean() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("acme-app");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/live_handler.rs"), "pub fn ok() {}\n").unwrap();

        let db = tmp.path().join("memory.db");
        let mut store = Store::open(&db, true).unwrap();
        store
            .apply(&ImportBatch {
                groups: vec!["seed".into()],
                records: vec![
                    MemoryRecord {
                        id: "rec_live".into(),
                        source_group: "seed".into(),
                        source_key: "live".into(),
                        source_type: "markdown".into(),
                        kind: "curated".into(),
                        project: "acme-app".into(),
                        title: "Live rule".into(),
                        content: "Always check `src/live_handler.rs` before deploying.".into(),
                        source_path: "/mem/live.md".into(),
                        updated_at: 1_700_000_000_000,
                        metadata: json!({}),
                    },
                    MemoryRecord {
                        id: "rec_stale".into(),
                        source_group: "seed".into(),
                        source_key: "stale".into(),
                        source_type: "iron".into(),
                        kind: "decision".into(),
                        project: "acme-app".into(),
                        title: "Deleted file rule".into(),
                        content: "Update `src/old_removed_worker.rs` and `src/legacy_queue.rs`.".into(),
                        source_path: "native://iron/stale".into(),
                        updated_at: 1_700_000_000_000,
                        metadata: json!({}),
                    },
                ],
                ..Default::default()
            })
            .unwrap();

        let (entries, summary) = audit_project_drift(&store, "acme-app", &repo).unwrap();
        assert_eq!(summary["records_with_paths"], 2);
        assert_eq!(summary["drifted_records"], 1);
        assert!(!entries.contains_key("rec_live"));
        let stale = entries.get("rec_stale").expect("stale entry");
        assert!(stale.drifted);
        assert_eq!(stale.missing_paths.len(), 2);
    }

    #[test]
    fn drift_verifies_git_commits_line_bounds_and_moved_symbols() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("demo");
        fs::create_dir_all(repo.join("src")).unwrap();
        // Put `process_payment` at lines 15..17 (after 14 blank/comment lines)
        let mut src = String::new();
        for i in 1..=14 {
            src.push_str(&format!("// padding line {i}\n"));
        }
        src.push_str("pub fn process_payment(amount: i64) -> i64 {\n    amount * 2\n}\n");
        fs::write(repo.join("src/billing.rs"), &src).unwrap();

        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t.local"]);
        git(&["config", "user.name", "t"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        let real_sha = git(&["rev-parse", "--short=8", "HEAD"]);

        let db = tmp.path().join("memory.db");
        let mut store = Store::open(&db, true).unwrap();
        store
            .apply(&ImportBatch {
                groups: vec!["seed".into()],
                records: vec![
                    MemoryRecord {
                        id: "rec_valid".into(),
                        source_group: "seed".into(),
                        source_key: "v".into(),
                        source_type: "markdown".into(),
                        kind: "curated".into(),
                        project: "demo".into(),
                        title: "Valid citation".into(),
                        content: format!(
                            "Shipped in commit {real_sha}: `process_payment` lives at src/billing.rs:15."
                        ),
                        source_path: "/mem/v.md".into(),
                        updated_at: 1_700_000_000_000,
                        metadata: json!({}),
                    },
                    MemoryRecord {
                        id: "rec_bad_sha_and_moved".into(),
                        source_group: "seed".into(),
                        source_key: "b".into(),
                        source_type: "iron".into(),
                        kind: "note".into(),
                        project: "demo".into(),
                        title: "Stale anchor & fake sha".into(),
                        content: "Merged in commit deadbeef99. See `process_payment` at src/billing.rs:3 and overflow at src/billing.rs:999.".into(),
                        source_path: "native://iron/b".into(),
                        updated_at: 1_700_000_000_000,
                        metadata: json!({}),
                    },
                ],
                ..Default::default()
            })
            .unwrap();

        let (entries, summary) = audit_project_drift(&store, "demo", &repo).unwrap();
        assert_eq!(summary["drifted_records"], 1);
        assert!(!entries.contains_key("rec_valid"), "valid record should stay clean");
        let bad = entries.get("rec_bad_sha_and_moved").expect("bad entry");
        assert!(bad.drifted);
        assert_eq!(bad.missing_commits, vec!["deadbeef99"]);
        assert_eq!(bad.out_of_bounds_lines.len(), 1);
        assert!(bad.out_of_bounds_lines[0].contains("src/billing.rs:999"));
        assert_eq!(bad.moved_symbols.len(), 1);
        assert!(bad.moved_symbols[0].contains("process_payment"));
        assert!(bad.moved_symbols[0].contains("line 15"));

        // Regression: adjacent space-separated SHAs on the same line are both extracted
        let extracted = extract_commit_hashes("Merged commits abc1234 def5678 and #facade9 12345678-abcd-1234");
        assert_eq!(extracted, vec!["abc1234", "def5678"]);

        // Regression: range end_line out-of-bounds is caught, while valid covering range stays clean
        store
            .apply(&ImportBatch {
                groups: vec!["seed_ranges".into()],
                records: vec![
                    MemoryRecord {
                        id: "rec_range_ok".into(),
                        source_group: "seed_ranges".into(),
                        source_key: "r1".into(),
                        source_type: "markdown".into(),
                        kind: "curated".into(),
                        project: "demo".into(),
                        title: "Covering range".into(),
                        content: "See `process_payment` in src/billing.rs:1-17.".into(),
                        source_path: "/mem/r1.md".into(),
                        updated_at: 1_700_000_000_000,
                        metadata: json!({}),
                    },
                    MemoryRecord {
                        id: "rec_range_oob".into(),
                        source_group: "seed_ranges".into(),
                        source_key: "r2".into(),
                        source_type: "markdown".into(),
                        kind: "curated".into(),
                        project: "demo".into(),
                        title: "Overflow range".into(),
                        content: "See `process_payment` in src/billing.rs:15-999.".into(),
                        source_path: "/mem/r2.md".into(),
                        updated_at: 1_700_000_000_000,
                        metadata: json!({}),
                    },
                ],
                ..Default::default()
            })
            .unwrap();
        let (range_entries, _) = audit_project_drift(&store, "demo", &repo).unwrap();
        assert!(
            !range_entries.contains_key("rec_range_ok"),
            "covering range 1-17 must not flag moved symbol: {:?}",
            range_entries.get("rec_range_ok")
        );
        let oob = range_entries.get("rec_range_oob").expect("oob range entry");
        assert!(oob.out_of_bounds_lines[0].contains("src/billing.rs:15-999"));

        // Regression: large batch (>3000 SHAs) must not pipe-deadlock `git cat-file --batch-check`
        let mut big_batch: Vec<String> = (0..3_000)
            .map(|i| format!("{i:08x}{i:08x}{i:08x}{i:08x}{i:08x}"))
            .collect();
        big_batch.push(real_sha.clone());
        let verified = existing_git_commits(&repo, &big_batch).expect("git batch-check ok");
        assert!(verified.contains(&real_sha));
        assert_eq!(verified.len(), 1);

        // Regression: non-git repo returns None (fails safe instead of empty set false-drift)
        let non_git = tmp.path().join("not_a_git_repo");
        fs::create_dir_all(&non_git).unwrap();
        assert!(existing_git_commits(&non_git, &[real_sha]).is_none());
    }

    #[test]
    fn memory_doctor_flags_oversized_index_long_hooks_and_broken_links() {
        let tmp = TempDir::new().unwrap();
        let claude = tmp.path().join("claude");
        let mem_dir = claude.join("memory/projects/demo");
        fs::create_dir_all(&mem_dir).unwrap();
        fs::write(mem_dir.join("exists.md"), "# Exists\n").unwrap();

        let mut index = String::new();
        index.push_str("- [Valid](exists.md) — ok\n");
        index.push_str("- [Missing](gone.md) — broken\n");
        index.push_str(&format!("- [Long](exists.md) — {}\n", "x".repeat(420)));
        for i in 0..205 {
            index.push_str(&format!("- Entry {i}: filler line\n"));
        }
        fs::write(mem_dir.join("MEMORY.md"), &index).unwrap();

        let db = tmp.path().join("memory.db");
        let report = run_doctor(&db, Some(&claude), None).unwrap();
        let issues = report["issues"].as_array().unwrap();
        let rules: Vec<&str> = issues.iter().filter_map(|v| v["rule"].as_str()).collect();
        assert!(rules.contains(&"index_too_large"), "rules={rules:?}");
        assert!(rules.contains(&"long_index_hook"), "rules={rules:?}");
        assert!(rules.contains(&"broken_link"), "rules={rules:?}");
        assert!(report["summary"]["danger"].as_u64().unwrap() >= 2);
    }
}
