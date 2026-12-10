use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::chunks::extract_chunks_for_stack;
use super::scan::{rust_code_mask, ts_code_mask};
use super::types::Stack;

const MAX_TESTS: usize = 5;
const RELATIVE_SCORE_FLOOR: f64 = 0.30;
const MAX_WALK_FILES: usize = 40_000;
const MAX_WALK_DEPTH: usize = 10;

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

const COMMON_WORDS: &[&str] = &[
    "self", "super", "crate", "true", "false", "none", "some", "result", "option", "string",
    "vec", "new", "from", "into", "default", "clone", "copy", "debug", "error", "value",
    "data", "item", "index", "count", "name", "path", "file", "test", "tests", "assert",
    "expect", "describe", "before", "after", "async", "await", "return", "const", "export",
    "import", "function", "class", "interface", "type", "struct", "enum", "impl", "trait",
];

#[derive(Debug, Clone, PartialEq)]
pub struct SelectedTest {
    pub path: String,
    pub score: f64,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct TestSelection {
    pub repo_root: PathBuf,
    pub changed_files: Vec<String>,
    pub tests: Vec<SelectedTest>,
    pub inline_test_files: Vec<String>,
    pub diagnostics: Vec<String>,
    pub commands: Vec<String>,
}

/// Returns the Cargo integration test target name if `rel` is a Cargo integration test
/// (`tests/<name>.rs` or `tests/<name>/main.rs`), or `None` for helper modules like `tests/common/mod.rs`.
fn rust_integration_test_target(rel: &str) -> Option<String> {
    if !rel.ends_with(".rs") {
        return None;
    }
    let tail = rel
        .rsplit_once("/tests/")
        .map(|(_, after)| after)
        .or_else(|| rel.strip_prefix("tests/"))?;
    let parts: Vec<&str> = tail.split('/').collect();
    match parts.as_slice() {
        [file] => file.strip_suffix(".rs").filter(|s| !s.is_empty()).map(str::to_owned),
        [dir, "main.rs"] if !dir.is_empty() => Some((*dir).to_owned()),
        _ => None,
    }
}

fn is_test_file(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    let file = Path::new(&lower)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if lower.ends_with(".rs") && (lower.starts_with("tests/") || lower.contains("/tests/")) {
        return rust_integration_test_target(rel).is_some();
    }
    let in_tests_dir = lower.starts_with("tests/")
        || lower.contains("/tests/")
        || lower.starts_with("__tests__/")
        || lower.contains("/__tests__/");
    if in_tests_dir {
        return lower.ends_with(".ts")
            || lower.ends_with(".tsx")
            || lower.ends_with(".js")
            || lower.ends_with(".jsx")
            || lower.ends_with(".py")
            || lower.ends_with(".go");
    }
    file.ends_with("_test.rs")
        || file.ends_with(".test.ts")
        || file.ends_with(".test.tsx")
        || file.ends_with(".test.js")
        || file.ends_with(".test.jsx")
        || file.ends_with(".spec.ts")
        || file.ends_with(".spec.tsx")
        || file.ends_with(".spec.js")
        || file.ends_with(".spec.jsx")
        || (file.starts_with("test_") && file.ends_with(".py"))
        || file.ends_with("_test.py")
        || file.ends_with("_test.go")
}

fn is_diagnostic_file(rel: &str) -> bool {
    if is_test_file(rel) {
        return false;
    }
    let lower = rel.to_ascii_lowercase();
    let file = Path::new(&lower)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    file.starts_with("bench")
        || file.starts_with("diag")
        || file.starts_with("perf")
        || file.starts_with("stress")
        || file.starts_with("soak")
        || lower.contains("/benches/")
}

fn file_stem_normalized(rel: &str) -> String {
    let file = Path::new(rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let stem = file
        .strip_suffix(".test.tsx")
        .or_else(|| file.strip_suffix(".test.ts"))
        .or_else(|| file.strip_suffix(".test.jsx"))
        .or_else(|| file.strip_suffix(".test.js"))
        .or_else(|| file.strip_suffix(".spec.tsx"))
        .or_else(|| file.strip_suffix(".spec.ts"))
        .or_else(|| file.strip_suffix(".spec.jsx"))
        .or_else(|| file.strip_suffix(".spec.js"))
        .or_else(|| file.strip_suffix("_test.rs"))
        .or_else(|| file.strip_suffix("_test.py"))
        .or_else(|| file.strip_suffix("_test.go"))
        .or_else(|| file.strip_prefix("test_").and_then(|s| s.strip_suffix(".py")))
        .or_else(|| Path::new(file).file_stem().and_then(|s| s.to_str()))
        .unwrap_or(file);
    stem.to_ascii_lowercase()
}

fn stack_for_path(rel: &str) -> Option<Stack> {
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

fn extract_defined_symbols(rel: &str, src: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    if let Some(stack) = stack_for_path(rel) {
        for chunk in extract_chunks_for_stack(rel, src, stack, false) {
            let short = chunk
                .qualified_name
                .rsplit_once("::")
                .map(|(_, t)| t)
                .or_else(|| chunk.qualified_name.rsplit_once('.').map(|(_, t)| t))
                .unwrap_or(&chunk.qualified_name);
            if short.len() >= 3 && !COMMON_WORDS.contains(&short.to_ascii_lowercase().as_str()) {
                out.insert(short.to_owned());
            }
        }
    } else if rel.ends_with(".py") {
        for line in src.lines() {
            let trimmed = line.trim_start();
            let rest = trimmed
                .strip_prefix("def ")
                .or_else(|| trimmed.strip_prefix("async def "))
                .or_else(|| trimmed.strip_prefix("class "));
            if let Some(after) = rest {
                let name: String = after
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if name.len() >= 3 && !COMMON_WORDS.contains(&name.to_ascii_lowercase().as_str()) {
                    out.insert(name);
                }
            }
        }
    }
    out.into_iter().collect()
}

/// Extracts live code identifiers from a test file, masking comments/strings and
/// requiring call syntax (`foo(` / `foo!(`) for plain lowercase single-word names.
fn extract_referenced_idents(rel: &str, src: &str) -> HashSet<String> {
    let bytes = src.as_bytes();
    let mask = if rel.ends_with(".rs") {
        Some(rust_code_mask(src))
    } else if rel.ends_with(".ts")
        || rel.ends_with(".tsx")
        || rel.ends_with(".js")
        || rel.ends_with(".jsx")
        || rel.ends_with(".mts")
        || rel.ends_with(".mjs")
    {
        Some(ts_code_mask(src))
    } else {
        None
    };

    let mut out = HashSet::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let live = mask.as_ref().is_none_or(|m| m.get(i).copied().unwrap_or(false));
        let b = bytes[i];
        if live && (b.is_ascii_alphabetic() || b == b'_') {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &src[start..i];
            if word.len() < 3 || word.len() > 64 {
                continue;
            }
            let compound_or_type = word.trim_start_matches('_').contains('_')
                || word.bytes().any(|c| c.is_ascii_uppercase());
            let mut j = i;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            let is_call = j < bytes.len()
                && (bytes[j] == b'('
                    || (bytes[j] == b'!'
                        && matches!(bytes.get(j + 1), Some(b'(' | b'[' | b'{'))));
            if (compound_or_type || is_call)
                && !COMMON_WORDS.contains(&word.to_ascii_lowercase().as_str())
            {
                out.insert(word.to_owned());
            }
        } else {
            i += 1;
        }
    }
    out
}

fn list_repo_files(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    if root.join(".git").exists()
        && let Ok(out) = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "core.fsmonitor=false", "ls-files", "-z", "--cached", "--others", "--exclude-standard"])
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
        walk_bounded(root, root, 0, &mut files);
    }
    files
}

fn walk_bounded(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_WALK_DEPTH || out.len() >= MAX_WALK_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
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
            walk_bounded(root, &path, depth + 1, out);
        } else if meta.is_file()
            && let Ok(rel) = path.strip_prefix(root)
            && let Some(s) = rel.to_str()
        {
            out.push(s.replace('\\', "/"));
        }
    }
}

pub fn git_uncommitted_files(root: &Path) -> Result<Vec<String>> {
    let prefix = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--show-prefix"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim_end_matches(['\n', '\r']).to_owned())
        .unwrap_or_default();

    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "core.fsmonitor=false", "status", "--porcelain=v1", "-z", "-uall"])
        .output()
        .with_context(|| format!("failed to run git status in {}", root.display()))?;
    ensure!(out.status.success(), "git status failed in {}", root.display());
    let mut files = Vec::new();
    let mut iter = out.stdout.split(|b| *b == 0);
    while let Some(entry) = iter.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = &entry[..2];
        let path_bytes = &entry[3..];
        if (status[0] == b'R' || status[0] == b'C') && iter.next().is_none() {
            break;
        }
        if let Ok(path) = std::str::from_utf8(path_bytes)
            && !path.is_empty()
        {
            let scoped = if prefix.is_empty() {
                Some(path)
            } else {
                path.strip_prefix(&prefix)
            };
            if let Some(rel) = scoped
                && !rel.is_empty()
            {
                files.push(rel.to_owned());
            }
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn parse_toml_string_value(val: &str) -> Option<String> {
    let trimmed = val.trim();
    let quote = trimmed.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &trimmed[1..];
    let end = rest.find(quote)?;
    let inner = &rest[..end];
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_owned())
    }
}

fn find_cargo_package_name(repo_root: &Path, rel: &str) -> Option<String> {
    let mut cur = repo_root.join(rel).parent()?.to_path_buf();
    if !cur.starts_with(repo_root) {
        return None;
    }
    loop {
        let toml = cur.join("Cargo.toml");
        if toml.is_file()
            && let Ok(raw) = fs::read_to_string(&toml)
        {
            let mut in_pkg = false;
            for line in raw.lines() {
                let t = line.trim();
                if t.starts_with('[') {
                    in_pkg = t == "[package]";
                    continue;
                }
                if in_pkg
                    && let Some(rest) = t.strip_prefix("name")
                    && let Some(val) = rest.trim_start().strip_prefix('=')
                    && let Some(name) = parse_toml_string_value(val)
                {
                    return Some(name);
                }
            }
        }
        if cur == repo_root {
            break;
        }
        cur = cur.parent()?.to_path_buf();
        if !cur.starts_with(repo_root) {
            break;
        }
    }
    None
}

fn synthesize_commands(
    repo_root: &Path,
    tests: &[SelectedTest],
    inline_files: &[String],
) -> Vec<String> {
    let has_bun = repo_root.join("bun.lock").exists() || repo_root.join("bun.lockb").exists();
    let mut cmds = Vec::new();
    let mut seen = HashSet::new();

    for t in tests {
        let cmd = if t.path.ends_with(".rs") {
            let pkg = find_cargo_package_name(repo_root, &t.path);
            let pkg_flag = pkg.map(|p| format!("-p {p} ")).unwrap_or_default();
            if let Some(bin) = rust_integration_test_target(&t.path) {
                format!("cargo test {pkg_flag}--test {bin}")
            } else {
                let stem = file_stem_normalized(&t.path);
                format!("cargo test {pkg_flag}--lib {stem}")
            }
        } else if t.path.ends_with(".ts")
            || t.path.ends_with(".tsx")
            || t.path.ends_with(".js")
            || t.path.ends_with(".jsx")
        {
            if has_bun {
                format!("bun test {}", t.path)
            } else {
                format!("npx vitest run {}", t.path)
            }
        } else if t.path.ends_with(".py") {
            format!("pytest {}", t.path)
        } else if t.path.ends_with(".go") {
            let dir = Path::new(&t.path)
                .parent()
                .and_then(|p| p.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(".");
            format!("go test ./{dir}")
        } else {
            continue;
        };
        if seen.insert(cmd.clone()) {
            cmds.push(cmd);
        }
    }

    for f in inline_files {
        if f.ends_with(".rs") {
            let pkg = find_cargo_package_name(repo_root, f);
            let pkg_flag = pkg.map(|p| format!("-p {p} ")).unwrap_or_default();
            let mod_name = Path::new(f)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let cmd = if mod_name == "lib" || mod_name == "main" || mod_name == "mod" {
                format!("cargo test {pkg_flag}--lib")
            } else {
                format!("cargo test {pkg_flag}--lib {mod_name}")
            };
            if seen.insert(cmd.clone()) {
                cmds.push(cmd);
            }
        }
    }
    cmds
}

fn normalize_within_repo(canon_root: &Path, raw: &str) -> Option<String> {
    let p = Path::new(raw);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        canon_root.join(p)
    };
    if let Ok(canon) = fs::canonicalize(&candidate) {
        let rel = canon.strip_prefix(canon_root).ok()?;
        let s = rel.to_str()?.replace('\\', "/");
        return if s.is_empty() { None } else { Some(s) };
    }
    // Non-existent (e.g., deleted) path: lexically normalize without allowing escape outside canon_root.
    let mut stack: Vec<std::ffi::OsString> = Vec::new();
    for comp in candidate.components() {
        match comp {
            Component::Prefix(pre) => stack.push(pre.as_os_str().to_os_string()),
            Component::RootDir => {
                stack.clear();
                stack.push(comp.as_os_str().to_os_string());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.len() <= 1 {
                    return None;
                }
                stack.pop();
            }
            Component::Normal(seg) => stack.push(seg.to_os_string()),
        }
    }
    let normalized: PathBuf = stack.iter().collect();
    let rel = normalized.strip_prefix(canon_root).ok()?;
    let s = rel.to_str()?.replace('\\', "/");
    if s.is_empty() { None } else { Some(s) }
}

/// Selects the highest-signal test files affected by `changed_files` using
/// inverse test-frequency (`1/df`) over live code symbol references plus filename-stem matches.
pub fn select_affected_tests(repo_root: &Path, changed_files: &[String]) -> Result<TestSelection> {
    let canon_root = fs::canonicalize(repo_root)
        .with_context(|| format!("cannot resolve repo root {}", repo_root.display()))?;
    let all_files = list_repo_files(&canon_root);

    let mut test_files = Vec::new();
    let mut diagnostics = Vec::new();
    for f in &all_files {
        if is_diagnostic_file(f) {
            diagnostics.push(f.clone());
        } else if is_test_file(f) {
            test_files.push(f.clone());
        }
    }

    let mut changed_norm = Vec::new();
    for raw in changed_files {
        if let Some(rel) = normalize_within_repo(&canon_root, raw) {
            changed_norm.push(rel);
        }
    }
    changed_norm.sort();
    changed_norm.dedup();

    // Extract defined symbols + detect inline #[cfg(test)] in edited files.
    let mut inline_test_files = Vec::new();
    let mut changed_symbols: HashSet<String> = HashSet::new();
    let mut changed_stems: HashSet<String> = HashSet::new();
    let mut direct_tests: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for c in &changed_norm {
        if is_test_file(c) {
            direct_tests
                .entry(c.clone())
                .or_default()
                .push("(modified test)".to_owned());
            continue;
        }
        let stem = file_stem_normalized(c);
        if stem.len() >= 4 {
            changed_stems.insert(stem);
        }
        let full = canon_root.join(c);
        if let Ok(src) = fs::read_to_string(&full) {
            if c.ends_with(".rs") && src.contains("#[cfg(test)]") {
                inline_test_files.push(c.clone());
            }
            for sym in extract_defined_symbols(c, &src) {
                changed_symbols.insert(sym);
            }
        }
    }

    // Match test files against changed symbols and filename stems.
    let mut by_test: BTreeMap<String, Vec<String>> = direct_tests;
    for tf in &test_files {
        let tf_stem = file_stem_normalized(tf);
        for stem in &changed_stems {
            if tf_stem == *stem || (stem.len() >= 5 && tf_stem.contains(stem.as_str())) {
                let entry = by_test.entry(tf.clone()).or_default();
                let tag = format!("(filename:{stem})");
                if !entry.contains(&tag) {
                    entry.push(tag);
                }
            }
        }
        if changed_symbols.is_empty() {
            continue;
        }
        let full = canon_root.join(tf);
        if let Ok(src) = fs::read_to_string(&full) {
            let idents = extract_referenced_idents(tf, &src);
            for sym in &changed_symbols {
                if idents.contains(sym) {
                    let entry = by_test.entry(tf.clone()).or_default();
                    if !entry.contains(sym) {
                        entry.push(sym.clone());
                    }
                }
            }
        }
    }

    // Compute inverse test-frequency `1.0 / df` for each matched symbol reason.
    let mut df: HashMap<String, usize> = HashMap::new();
    for reasons in by_test.values() {
        for r in reasons {
            *df.entry(r.clone()).or_insert(0) += 1;
        }
    }

    let mut scored: Vec<SelectedTest> = by_test
        .into_iter()
        .map(|(path, mut reasons)| {
            let score: f64 = reasons
                .iter()
                .map(|r| {
                    if r.starts_with('(') {
                        2.0
                    } else {
                        1.0 / df.get(r.as_str()).copied().unwrap_or(1) as f64
                    }
                })
                .sum();
            reasons.sort_by(|a, b| {
                df.get(a.as_str())
                    .copied()
                    .unwrap_or(0)
                    .cmp(&df.get(b.as_str()).copied().unwrap_or(0))
                    .then_with(|| a.cmp(b))
            });
            SelectedTest {
                path,
                score: (score * 1000.0).round() / 1000.0,
                reasons,
            }
        })
        .collect();

    scored.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.path.cmp(&b.path))
    });
    if let Some(top) = scored.first().map(|t| t.score) {
        let floor = top * RELATIVE_SCORE_FLOOR;
        scored.retain(|t| t.score >= floor);
    }
    scored.truncate(MAX_TESTS);

    let commands = synthesize_commands(&canon_root, &scored, &inline_test_files);
    Ok(TestSelection {
        repo_root: canon_root,
        changed_files: changed_norm,
        tests: scored,
        inline_test_files,
        diagnostics,
        commands,
    })
}

pub fn format_test_selection_text(sel: &TestSelection) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Affected tests for {} ({} changed file(s)):\n",
        sel.repo_root.display(),
        sel.changed_files.len()
    ));
    if sel.tests.is_empty() && sel.inline_test_files.is_empty() {
        out.push_str("  (no matching test files found)\n");
        return out;
    }
    for t in &sel.tests {
        out.push_str(&format!(
            "  - {} [score={:.2}] via {}\n",
            t.path,
            t.score,
            t.reasons.iter().take(4).cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    for f in &sel.inline_test_files {
        out.push_str(&format!("  - {} (inline #[cfg(test)])\n", f));
    }
    if !sel.commands.is_empty() {
        out.push_str("Commands:\n");
        for c in &sel.commands {
            out.push_str(&format!("  {c}\n"));
        }
    }
    out
}

pub fn format_test_selection_json(sel: &TestSelection) -> Value {
    json!({
        "repo_root": sel.repo_root.display().to_string(),
        "changed_files": sel.changed_files,
        "tests": sel.tests.iter().map(|t| json!({
            "path": t.path,
            "score": t.score,
            "reasons": t.reasons,
        })).collect::<Vec<_>>(),
        "inline_test_files": sel.inline_test_files,
        "diagnostics": sel.diagnostics,
        "commands": sel.commands,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn affected_tests_ranks_specific_symbol_callers_over_noisy_and_ignores_comments() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(repo.join("tests")).unwrap();
        fs::create_dir_all(repo.join("benches")).unwrap();

        fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"acme-billing\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            repo.join("src/invoice_retry.rs"),
            "pub fn schedule_retry_backoff(n: u32) -> u32 { n * 2 }\n#[cfg(test)]\nmod tests {}\n",
        )
        .unwrap();
        // Specific integration test calling schedule_retry_backoff
        fs::write(
            repo.join("tests/invoice_retry_integration.rs"),
            "#[test]\nfn retries() { assert_eq!(schedule_retry_backoff(2), 4); }\n",
        )
        .unwrap();
        // Comment-only mention must NOT be selected!
        fs::write(
            repo.join("tests/unrelated_comment.rs"),
            "// mentions schedule_retry_backoff in a comment only\n#[test]\nfn other() {}\n",
        )
        .unwrap();
        // Diagnostic/benchmark file separated out
        fs::write(
            repo.join("benches/perf_retry.rs"),
            "fn bench() { schedule_retry_backoff(10); }\n",
        )
        .unwrap();

        let sel = select_affected_tests(repo, &["src/invoice_retry.rs".into()]).unwrap();
        assert_eq!(sel.tests.len(), 1, "tests={:?}", sel.tests);
        assert_eq!(sel.tests[0].path, "tests/invoice_retry_integration.rs");
        assert_eq!(sel.inline_test_files, vec!["src/invoice_retry.rs"]);
        assert_eq!(sel.diagnostics, vec!["benches/perf_retry.rs"]);
        assert!(
            sel.commands
                .iter()
                .any(|c| c == "cargo test -p acme-billing --test invoice_retry_integration"),
            "commands={:?}",
            sel.commands
        );
        assert!(
            sel.commands
                .iter()
                .any(|c| c == "cargo test -p acme-billing --lib invoice_retry"),
            "commands={:?}",
            sel.commands
        );
    }

    #[test]
    fn affected_tests_handles_git_subdirs_path_containment_helper_mods_and_toml_comments() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("ws");
        let pkg = workspace.join("crates/billing");
        fs::create_dir_all(pkg.join("src")).unwrap();
        fs::create_dir_all(pkg.join("tests/common")).unwrap();
        fs::create_dir_all(pkg.join("tests/e2e_suite")).unwrap();

        // Cargo.toml with inline comment on `name`
        fs::write(
            pkg.join("Cargo.toml"),
            "[package]\nname = \"ws-billing\" # package name comment\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            pkg.join("src/ledger.rs"),
            "pub fn settle_ledger_entry(v: i64) -> i64 { v + 1 }\n",
        )
        .unwrap();
        // Shared helper under tests/common/mod.rs must NOT be classified as a test target
        fs::write(
            pkg.join("tests/common/mod.rs"),
            "pub fn helper() { settle_ledger_entry(1); }\n",
        )
        .unwrap();
        // Cargo directory test target tests/e2e_suite/main.rs -> `--test e2e_suite`
        fs::write(
            pkg.join("tests/e2e_suite/main.rs"),
            "#[test]\nfn runs() { assert_eq!(settle_ledger_entry(1), 2); }\n",
        )
        .unwrap();

        // Outside file for path-traversal containment check
        let outside = tmp.path().join("outside_secret.rs");
        fs::write(&outside, "pub fn settle_ledger_entry() {}\n").unwrap();

        // Init git at workspace root, edit inside crates/billing/src/ledger.rs
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&workspace)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t.local"]);
        git(&["config", "user.name", "t"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);

        fs::write(
            pkg.join("src/ledger.rs"),
            "pub fn settle_ledger_entry(v: i64) -> i64 { v + 2 }\n",
        )
        .unwrap();

        // Subdirectory git status strips `crates/billing/` prefix
        let changed = git_uncommitted_files(&pkg).unwrap();
        assert_eq!(changed, vec!["src/ledger.rs"]);

        let sel = select_affected_tests(&pkg, &changed).unwrap();
        assert_eq!(sel.tests.len(), 1, "tests={:?}", sel.tests);
        assert_eq!(sel.tests[0].path, "tests/e2e_suite/main.rs");
        assert!(
            sel.commands
                .iter()
                .any(|c| c == "cargo test -p ws-billing --test e2e_suite"),
            "commands={:?}",
            sel.commands
        );

        // Path traversal / outside-repo files are rejected cleanly
        let escaped = select_affected_tests(
            &pkg,
            &[
                "../../../outside_secret.rs".into(),
                outside.display().to_string(),
            ],
        )
        .unwrap();
        assert!(escaped.changed_files.is_empty(), "escaped={:?}", escaped.changed_files);
        assert!(escaped.tests.is_empty());
    }
}
