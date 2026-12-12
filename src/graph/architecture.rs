use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::aliases::read_private_file;
use crate::output;

pub const ARCH_DIR_NAME: &str = ".iron";
pub const ARCH_CONFIG_FILE: &str = "architecture.json";
const MAX_ARCH_CONFIG_BYTES: u64 = 512 * 1024;
const MAX_SOURCE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_WALK_FILES: usize = 40_000;
const MAX_WALK_DEPTH: usize = 12;
const MAX_UPWARD_WALK_DEPTH: usize = 32;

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

static RUST_EXTERN_CRATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^\s*(?:pub(?:\s*\([^)]*\))?\s+)?extern\s+crate\s+([A-Za-z_][A-Za-z0-9_]*)\b",
    )
    .expect("valid rust extern crate regex")
});

static RUST_MOD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;")
        .expect("valid rust mod regex")
});

static RUST_PATH_ATTR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"#\[\s*path\s*=\s*"([^"]+)"\s*\]"#).expect("valid rust path attr regex")
});

static RUST_USE_START_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)(?:^|[;{}\]])\s*(?:pub(?:\s*\([^)]*\))?\s+)?use\s+")
        .expect("valid rust use start regex")
});

static JS_FROM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?ms)\b(?:import|export)\s+(?:type\s+)?[A-Za-z0-9_$,\s{}\*]+?\bfrom\s+["']([^"']+)["']"#)
        .expect("valid js from regex")
});

static JS_SIDE_EFFECT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^\s*import\s+["']([^"']+)["']"#).expect("valid js side-effect import regex")
});

static JS_REQUIRE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\brequire\s*\(\s*["']([^"']+)["']\s*\)"#).expect("valid js require regex")
});

static JS_DYNAMIC_IMPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\bimport\s*\(\s*["']([^"']+)["']\s*\)"#).expect("valid js dynamic import regex")
});

static JS_CONTINUATION_FROM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^\s*\}?\s*from\s+["']([^"']+)["']"#)
        .expect("valid js continuation from regex")
});

#[derive(Debug, Clone, Deserialize)]
struct RawArchConfig {
    #[serde(default)]
    preset: Option<String>,
    #[serde(default)]
    layers: Vec<RawLayerRule>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawLayerRule {
    name: String,
    #[serde(default)]
    paths: Option<Vec<String>>,
    #[serde(default)]
    forbid: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayerRule {
    pub name: String,
    pub paths: Vec<String>,
    pub forbid: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchConfig {
    pub preset: Option<String>,
    pub layers: Vec<LayerRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchViolation {
    pub file: String,
    pub line: usize,
    pub source_layer: String,
    pub target_layer: String,
    pub import_text: String,
    pub rule: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchReport {
    pub repo_root: PathBuf,
    pub config_present: bool,
    pub preset: Option<String>,
    pub diff_only: bool,
    pub checked_files: usize,
    pub violations: Vec<ArchViolation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceLang {
    Rust,
    JsTs,
    Python,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportKind {
    RustUse,
    RustMod,
    RustExternCrate,
    RustPathAttr,
    JsImport,
    PythonImport,
}

#[derive(Debug, Clone)]
struct ExtractedImport {
    line: usize,
    kind: ImportKind,
    target: String,
    import_text: String,
}

fn lang_for_path(rel: &str) -> Option<SourceLang> {
    let ext = Path::new(rel)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)?;
    match ext.as_str() {
        "rs" => Some(SourceLang::Rust),
        "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" | "cts" | "cjs" => Some(SourceLang::JsTs),
        "py" | "pyi" => Some(SourceLang::Python),
        _ => None,
    }
}

pub fn is_supported_arch_path(path: &Path) -> bool {
    path.to_str().and_then(lang_for_path).is_some()
}

/// Walks upward from `start` (file or directory) looking for a directory containing
/// `.iron/architecture.json`. Uses a single `symlink_metadata` check per ancestor so
/// repos without `.iron/architecture.json` incur near-zero overhead.
pub fn find_arch_repo_root(start: &Path) -> Option<PathBuf> {
    let initial = if start.is_dir() {
        start
    } else {
        start.parent()?
    };
    let mut cur = Some(initial);
    let mut depth = 0usize;
    while let Some(dir) = cur {
        if depth > MAX_UPWARD_WALK_DEPTH {
            break;
        }
        let candidate = dir.join(ARCH_DIR_NAME).join(ARCH_CONFIG_FILE);
        if fs::symlink_metadata(&candidate).is_ok() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
        depth += 1;
    }
    None
}

fn normalize_layer_name(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn normalize_path_pattern(raw: &str) -> Option<String> {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_owned();
    }
    while let Some(stripped) = s.strip_prefix('/') {
        s = stripped.to_owned();
    }
    if let Some(stripped) = s.strip_suffix("/**") {
        s = format!("{stripped}/");
    } else if let Some(stripped) = s.strip_suffix("/*") {
        s = format!("{stripped}/");
    }
    if s.is_empty() { None } else { Some(s) }
}

fn normalize_paths(paths: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for p in paths {
        if let Some(norm) = normalize_path_pattern(&p)
            && !out.contains(&norm)
        {
            out.push(norm);
        }
    }
    out
}

fn normalize_names(names: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for n in names {
        let norm = normalize_layer_name(&n);
        if !norm.is_empty() && !out.contains(&norm) {
            out.push(norm);
        }
    }
    out
}

fn preset_layers(preset: &str) -> Result<Vec<LayerRule>> {
    let norm = preset.trim().to_ascii_lowercase();
    match norm.as_str() {
        "hexagonal" | "ddd" | "clean" => Ok(vec![
            LayerRule {
                name: "domain".into(),
                paths: vec![
                    "src/domain/".into(),
                    "crates/domain/".into(),
                    "domain/".into(),
                    "packages/domain/".into(),
                    "app/domain/".into(),
                    "lib/domain/".into(),
                    "src/core/domain/".into(),
                ],
                forbid: vec![
                    "application".into(),
                    "infrastructure".into(),
                    "adapters".into(),
                    "presentation".into(),
                    "infra".into(),
                    "http".into(),
                    "db".into(),
                ],
            },
            LayerRule {
                name: "application".into(),
                paths: vec![
                    "src/application/".into(),
                    "crates/application/".into(),
                    "application/".into(),
                    "packages/application/".into(),
                    "app/application/".into(),
                    "src/app/".into(),
                    "src/use_cases/".into(),
                    "src/usecases/".into(),
                ],
                forbid: vec![
                    "infrastructure".into(),
                    "adapters".into(),
                    "presentation".into(),
                    "infra".into(),
                    "http".into(),
                ],
            },
            LayerRule {
                name: "infrastructure".into(),
                paths: vec![
                    "src/infrastructure/".into(),
                    "crates/infrastructure/".into(),
                    "infrastructure/".into(),
                    "packages/infrastructure/".into(),
                    "app/infrastructure/".into(),
                ],
                forbid: Vec::new(),
            },
            LayerRule {
                name: "infra".into(),
                paths: vec![
                    "src/infra/".into(),
                    "crates/infra/".into(),
                    "infra/".into(),
                    "packages/infra/".into(),
                    "app/infra/".into(),
                ],
                forbid: Vec::new(),
            },
            LayerRule {
                name: "adapters".into(),
                paths: vec![
                    "src/adapters/".into(),
                    "crates/adapters/".into(),
                    "adapters/".into(),
                    "packages/adapters/".into(),
                    "app/adapters/".into(),
                    "src/adapter/".into(),
                ],
                forbid: Vec::new(),
            },
            LayerRule {
                name: "presentation".into(),
                paths: vec![
                    "src/presentation/".into(),
                    "crates/presentation/".into(),
                    "presentation/".into(),
                    "packages/presentation/".into(),
                    "app/presentation/".into(),
                    "src/ui/".into(),
                    "src/web/".into(),
                ],
                forbid: Vec::new(),
            },
            LayerRule {
                name: "http".into(),
                paths: vec![
                    "src/http/".into(),
                    "crates/http/".into(),
                    "http/".into(),
                    "packages/http/".into(),
                    "app/http/".into(),
                    "src/routes/".into(),
                    "src/api/".into(),
                    "src/controllers/".into(),
                    "src/handlers/".into(),
                ],
                forbid: Vec::new(),
            },
            LayerRule {
                name: "db".into(),
                paths: vec![
                    "src/db/".into(),
                    "crates/db/".into(),
                    "db/".into(),
                    "packages/db/".into(),
                    "app/db/".into(),
                    "src/database/".into(),
                    "src/persistence/".into(),
                    "src/repositories/".into(),
                    "src/storage/".into(),
                ],
                forbid: Vec::new(),
            },
        ]),
        other => bail!(
            "unknown architecture preset `{other}` (expected hexagonal, ddd, or clean)"
        ),
    }
}

/// Loads and expands `<repo_root>/.iron/architecture.json`.
/// Returns `Ok(None)` when the file or `.iron` directory does not exist.
/// Refuses symlinks on `.iron` and `architecture.json` and enforces `<= 512 KiB`.
pub fn load_arch_config(repo_root: &Path) -> Result<Option<ArchConfig>> {
    let iron_dir = repo_root.join(ARCH_DIR_NAME);
    match fs::symlink_metadata(&iron_dir) {
        Ok(meta) => {
            ensure!(
                !meta.file_type().is_symlink(),
                "refusing symlink architecture directory: {}",
                iron_dir.display()
            );
            ensure!(
                meta.is_dir(),
                "architecture config parent is not a directory: {}",
                iron_dir.display()
            );
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| {
                format!("cannot inspect architecture directory {}", iron_dir.display())
            });
        }
    }

    let cfg_path = iron_dir.join(ARCH_CONFIG_FILE);
    match fs::symlink_metadata(&cfg_path) {
        Ok(meta) => {
            ensure!(
                !meta.file_type().is_symlink() && meta.is_file(),
                "architecture config must be a regular non-symlink file: {}",
                cfg_path.display()
            );
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("cannot inspect architecture config {}", cfg_path.display()));
        }
    }

    let raw = read_private_file(&cfg_path, "architecture config", MAX_ARCH_CONFIG_BYTES)?;
    let parsed: RawArchConfig = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in architecture config {}", cfg_path.display()))?;

    let preset_norm = parsed
        .preset
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let mut layers = match preset_norm.as_deref() {
        Some(p) => preset_layers(p)?,
        None => Vec::new(),
    };

    for custom in parsed.layers {
        let name = normalize_layer_name(&custom.name);
        if name.is_empty() {
            continue;
        }
        if let Some(existing) = layers.iter_mut().find(|l| l.name == name) {
            if let Some(paths) = custom.paths {
                existing.paths = normalize_paths(paths);
            }
            if let Some(forbid) = custom.forbid {
                existing.forbid = normalize_names(forbid);
            }
        } else {
            layers.push(LayerRule {
                name,
                paths: normalize_paths(custom.paths.unwrap_or_default()),
                forbid: normalize_names(custom.forbid.unwrap_or_default()),
            });
        }
    }

    Ok(Some(ArchConfig {
        preset: preset_norm,
        layers,
    }))
}

impl ArchConfig {
    /// Classifies a normalized repo-relative path into its owning layer.
    /// Root-anchored prefix matches outrank nested segment matches; longer patterns win ties.
    fn classify_path<'a>(&'a self, rel_path: &str) -> Option<&'a LayerRule> {
        let norm = normalize_rel_path(rel_path);
        if norm.is_empty() {
            return None;
        }
        let mut best: Option<(u8, usize, &'a LayerRule)> = None;
        for layer in &self.layers {
            for pat in &layer.paths {
                if let Some((prio, score_len)) = match_path_pattern(&norm, pat) {
                    let is_better = match best {
                        None => true,
                        Some((bp, bl, _)) => prio > bp || (prio == bp && score_len > bl),
                    };
                    if is_better {
                        best = Some((prio, score_len, layer));
                    }
                }
            }
        }
        best.map(|(_, _, l)| l)
    }

    /// Maps derived external crate/package names (e.g. `crates/acme-infra/` -> `acme_infra`,
    /// or layer name `infrastructure` -> `infrastructure`) to layer names.
    fn layer_by_module_alias(&self, seg: &str) -> Option<&str> {
        let lower = seg.trim().to_ascii_lowercase();
        let lower_us = lower.replace('-', "_");
        if lower.is_empty() {
            return None;
        }
        for layer in &self.layers {
            if layer.name == lower || layer.name.replace('-', "_") == lower_us {
                return Some(layer.name.as_str());
            }
            for pat in &layer.paths {
                let trimmed = pat.trim_end_matches('/');
                if let Some(last) = trimmed.rsplit('/').next() {
                    let last_lower = last.to_ascii_lowercase();
                    if last_lower == lower || last_lower.replace('-', "_") == lower_us {
                        return Some(layer.name.as_str());
                    }
                }
            }
        }
        None
    }
}

fn normalize_rel_path(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_owned();
    }
    while let Some(stripped) = s.strip_prefix('/') {
        s = stripped.to_owned();
    }
    s
}

/// Matches a normalized repo-relative path against a normalized pattern.
/// Returns `Some((priority, pattern_len))` where priority 2 = root-anchored, 1 = nested.
fn match_path_pattern(norm_rel: &str, pat: &str) -> Option<(u8, usize)> {
    if pat.contains('*') {
        if wildcard_segment_prefix_match(norm_rel, pat) {
            return Some((2, pat.len()));
        }
        return None;
    }
    let dir_prefix = if pat.ends_with('/') {
        pat.to_owned()
    } else {
        format!("{pat}/")
    };
    let bare = pat.trim_end_matches('/');
    if norm_rel == bare || norm_rel.starts_with(&dir_prefix) {
        return Some((2, dir_prefix.len()));
    }
    let nested = format!("/{dir_prefix}");
    if norm_rel.contains(&nested) || norm_rel.ends_with(&format!("/{bare}")) {
        return Some((1, dir_prefix.len()));
    }
    None
}

fn wildcard_segment_prefix_match(rel: &str, pat: &str) -> bool {
    let pat_segs: Vec<&str> = pat.trim_end_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let rel_segs: Vec<&str> = rel.trim_end_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    if rel_segs.len() < pat_segs.len() {
        return false;
    }
    for (p, r) in pat_segs.iter().zip(rel_segs.iter()) {
        if *p != "*" && *p != "**" && p != r {
            return false;
        }
    }
    true
}

/// Strips `//` and `/* ... */` comments while preserving `\n` positions.
/// When `is_rust` is true, supports nested block comments and avoids treating Rust lifetimes `'a`
/// as multi-char strings. When `blank_strings` is true, replaces string literal interiors
/// (except `\n`) with spaces so code-like text inside strings cannot match `use`/`mod`.
fn strip_c_style_comments(src: &str, is_rust: bool, blank_strings: bool) -> String {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut block_depth = 0usize;
    let mut in_line_comment = false;
    let mut quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
                out.push(b'\n');
            } else {
                out.push(b' ');
            }
            i += 1;
            continue;
        }

        if block_depth > 0 {
            if is_rust && b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_depth += 1;
                out.extend_from_slice(b"  ");
                i += 2;
                continue;
            }
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_depth -= 1;
                out.extend_from_slice(b"  ");
                i += 2;
                continue;
            }
            out.push(if b == b'\n' { b'\n' } else { b' ' });
            i += 1;
            continue;
        }

        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                if blank_strings {
                    out.push(b' ');
                    out.push(if bytes[i + 1] == b'\n' { b'\n' } else { b' ' });
                } else {
                    out.push(b);
                    out.push(bytes[i + 1]);
                }
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
                out.push(b);
            } else if blank_strings {
                out.push(if b == b'\n' { b'\n' } else { b' ' });
            } else {
                out.push(b);
            }
            i += 1;
            continue;
        }

        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            in_line_comment = true;
            out.extend_from_slice(b"  ");
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block_depth = 1;
            out.extend_from_slice(b"  ");
            i += 2;
            continue;
        }

        if is_rust && b == b'r' {
            // Handle Rust raw strings: r"...", r#"..."#
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] == b'#' {
                j += 1;
            }
            if bytes.get(j) == Some(&b'"') {
                let hashes = j - (i + 1);
                out.extend_from_slice(&bytes[i..=j]);
                i = j + 1;
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        let mut h = 0usize;
                        while h < hashes && bytes.get(i + 1 + h) == Some(&b'#') {
                            h += 1;
                        }
                        if h == hashes {
                            out.push(b'"');
                            out.extend(std::iter::repeat_n(b'#', hashes));
                            i += 1 + hashes;
                            break;
                        }
                    }
                    if blank_strings {
                        out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                    } else {
                        out.push(bytes[i]);
                    }
                    i += 1;
                }
                continue;
            }
        }

        if b == b'"' || (!is_rust && (b == b'\'' || b == b'`')) {
            quote = Some(b);
            out.push(b);
            i += 1;
            continue;
        }

        if is_rust && b == b'\'' {
            // Rust char literal: '\'' or '\n' or 'a', NOT a lifetime like 'a
            if bytes.get(i + 1) == Some(&b'\\') {
                if let Some(end) = (i + 2..bytes.len().min(i + 10)).find(|&k| bytes[k] == b'\'') {
                    out.extend_from_slice(&bytes[i..=end]);
                    i = end + 1;
                    continue;
                }
            } else if i + 2 < bytes.len() && bytes[i + 2] == b'\'' && bytes[i + 1] != b'\n' {
                out.extend_from_slice(&bytes[i..=i + 2]);
                i += 3;
                continue;
            }
        }

        out.push(b);
        i += 1;
    }

    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Strips Python `#` comments and blanks string literal / docstring interiors while
/// preserving exact 1:1 byte alignment and `\n` positions.
fn strip_python_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut in_comment = false;
    let mut quote: Option<(u8, bool)> = None; // (quote_byte, is_triple)

    while i < bytes.len() {
        let b = bytes[i];
        if in_comment {
            if b == b'\n' {
                in_comment = false;
                out.push(b'\n');
            } else {
                out.push(b' ');
            }
            i += 1;
            continue;
        }

        if let Some((q, triple)) = quote {
            if triple {
                if b == q && bytes.get(i + 1) == Some(&q) && bytes.get(i + 2) == Some(&q) {
                    out.extend_from_slice(&[q, q, q]);
                    quote = None;
                    i += 3;
                    continue;
                }
                if b == b'\\' && i + 1 < bytes.len() {
                    out.push(b' ');
                    out.push(if bytes[i + 1] == b'\n' { b'\n' } else { b' ' });
                    i += 2;
                    continue;
                }
                out.push(if b == b'\n' { b'\n' } else { b' ' });
                i += 1;
                continue;
            } else {
                if b == b'\\' && i + 1 < bytes.len() {
                    out.push(b' ');
                    out.push(if bytes[i + 1] == b'\n' { b'\n' } else { b' ' });
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                    out.push(b);
                } else if b == b'\n' {
                    quote = None;
                    out.push(b'\n');
                } else {
                    out.push(b' ');
                }
                i += 1;
                continue;
            }
        }

        if b == b'#' {
            in_comment = true;
            out.push(b' ');
            i += 1;
            continue;
        }

        if b == b'\'' || b == b'"' {
            if bytes.get(i + 1) == Some(&b) && bytes.get(i + 2) == Some(&b) {
                quote = Some((b, true));
                out.extend_from_slice(&[b, b, b]);
                i += 3;
            } else {
                quote = Some((b, false));
                out.push(b);
                i += 1;
            }
            continue;
        }

        out.push(b);
        i += 1;
    }

    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

struct LineMapper {
    starts: Vec<usize>,
    raw_lines: Vec<String>,
    orig_line_nos: Vec<usize>,
}

impl LineMapper {
    fn from_full_source(src: &str) -> Self {
        let mut starts = vec![0usize];
        for (i, b) in src.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i + 1);
            }
        }
        let raw_lines: Vec<String> = src.lines().map(str::to_owned).collect();
        let orig_line_nos = (1..=raw_lines.len().max(1)).collect();
        Self {
            starts,
            raw_lines,
            orig_line_nos,
        }
    }

    fn from_added_lines(added: &[(usize, String)], is_c_style: bool) -> (String, Self) {
        let mut text = String::new();
        let mut starts = Vec::new();
        let mut raw_lines = Vec::new();
        let mut orig_line_nos = Vec::new();
        let mut prev_line: Option<usize> = None;

        for (line_no, raw) in added {
            if let Some(prev) = prev_line
                && *line_no > prev + 1
            {
                // Insert a blank separator between non-adjacent diff hunks so multiline
                // constructs or block comments do not accidentally fuse across hunks.
                starts.push(text.len());
                raw_lines.push(String::new());
                orig_line_nos.push(0);
                text.push('\n');
            }
            starts.push(text.len());
            raw_lines.push(raw.clone());
            orig_line_nos.push(*line_no);
            // In C-style languages (Rust/TS/JS), an isolated diff line starting with `* `
            // or `*/` is a block-comment continuation and never a valid import statement.
            let trimmed = raw.trim_start();
            if is_c_style
                && (trimmed.starts_with("* ")
                    || trimmed == "*"
                    || trimmed.starts_with("*/"))
            {
                text.push_str(&" ".repeat(raw.len()));
            } else {
                text.push_str(raw);
            }
            text.push('\n');
            prev_line = Some(*line_no);
        }

        (
            text,
            Self {
                starts,
                raw_lines,
                orig_line_nos,
            },
        )
    }

    fn line_idx_at(&self, byte_pos: usize) -> usize {
        match self.starts.binary_search(&byte_pos) {
            Ok(idx) => idx,
            Err(idx) => idx.saturating_sub(1),
        }
    }

    fn line_no_at(&self, byte_pos: usize) -> usize {
        let idx = self.line_idx_at(byte_pos);
        self.orig_line_nos.get(idx).copied().unwrap_or(idx + 1)
    }

    fn raw_line_at(&self, byte_pos: usize) -> String {
        let idx = self.line_idx_at(byte_pos);
        self.raw_lines
            .get(idx)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    }
}

fn extract_imports(lang: SourceLang, src: &str, mapper: &LineMapper) -> Vec<ExtractedImport> {
    match lang {
        SourceLang::Rust => extract_rust_imports(src, mapper),
        SourceLang::JsTs => extract_js_imports(src, mapper),
        SourceLang::Python => extract_python_imports(src, mapper),
    }
}

fn extract_rust_imports(src: &str, mapper: &LineMapper) -> Vec<ExtractedImport> {
    let cleaned_with_strings = strip_c_style_comments(src, true, false);
    let cleaned = strip_c_style_comments(src, true, true);
    let mut out = Vec::new();

    for cap in RUST_EXTERN_CRATE_RE.captures_iter(&cleaned) {
        let m = cap.get(1).unwrap();
        let line = mapper.line_no_at(m.start());
        if line == 0 {
            continue;
        }
        out.push(ExtractedImport {
            line,
            kind: ImportKind::RustExternCrate,
            target: m.as_str().to_owned(),
            import_text: mapper.raw_line_at(m.start()),
        });
    }

    for cap in RUST_MOD_RE.captures_iter(&cleaned) {
        let m = cap.get(1).unwrap();
        let line = mapper.line_no_at(m.start());
        if line == 0 {
            continue;
        }
        out.push(ExtractedImport {
            line,
            kind: ImportKind::RustMod,
            target: m.as_str().to_owned(),
            import_text: mapper.raw_line_at(m.start()),
        });
    }

    // Match `#[path = "..."]` against the string-blanked buffer so attributes inside
    // string or raw-string literals never match, then slice the real path from the
    // 1:1 byte-aligned `cleaned_with_strings` buffer.
    for cap in RUST_PATH_ATTR_RE.captures_iter(&cleaned) {
        let m = cap.get(1).unwrap();
        let line = mapper.line_no_at(m.start());
        if line == 0 {
            continue;
        }
        let Some(raw_target) = cleaned_with_strings.get(m.start()..m.end()) else {
            continue;
        };
        let target = raw_target.trim().to_owned();
        if target.is_empty() {
            continue;
        }
        out.push(ExtractedImport {
            line,
            kind: ImportKind::RustPathAttr,
            target,
            import_text: mapper.raw_line_at(m.start()),
        });
    }

    for m in RUST_USE_START_RE.find_iter(&cleaned) {
        let start = m.end();
        let rest = &cleaned[start..];
        let end_rel = find_rust_use_terminator(rest);
        let tree_slice = &rest[..end_rel];
        expand_rust_use_tree("", tree_slice, start, mapper, &mut out);
    }

    out
}

fn find_rust_use_terminator(rest: &str) -> usize {
    let mut brace_depth = 0usize;
    for (idx, b) in rest.bytes().enumerate() {
        match b {
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b';' if brace_depth == 0 => return idx,
            _ => {}
        }
    }
    // Truncated snippet without trailing `;`: stop at first newline when brace_depth == 0.
    rest.find('\n').unwrap_or(rest.len())
}

fn expand_rust_use_tree(
    prefix: &str,
    slice: &str,
    base_offset: usize,
    mapper: &LineMapper,
    out: &mut Vec<ExtractedImport>,
) {
    let lead = slice.len() - slice.trim_start().len();
    let trimmed = slice.trim();
    if trimmed.is_empty() {
        return;
    }
    let abs_start = base_offset + lead;

    // Split top-level comma-separated entries (depth 0).
    let mut items = Vec::new();
    let mut depth = 0usize;
    let mut part_start = 0usize;
    for (i, b) in trimmed.bytes().enumerate() {
        match b {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                items.push((part_start, &trimmed[part_start..i]));
                part_start = i + 1;
            }
            _ => {}
        }
    }
    items.push((part_start, &trimmed[part_start..]));

    for (rel_off, raw_item) in items {
        let item_lead = raw_item.len() - raw_item.trim_start().len();
        let item = raw_item.trim();
        if item.is_empty() {
            continue;
        }
        let item_abs = abs_start + rel_off + item_lead;

        if let Some(open) = item.find('{') {
            let head = item[..open].trim().trim_end_matches("::");
            let close = item.rfind('}').unwrap_or(item.len());
            let inner = &item[open + 1..close];
            let next_prefix = join_rust_path(prefix, head);
            expand_rust_use_tree(&next_prefix, inner, item_abs + open + 1, mapper, out);
        } else {
            // Strip `as Alias`
            let path_only = item
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches(';');
            if path_only.is_empty() {
                continue;
            }
            let full = if path_only == "self" {
                prefix.to_owned()
            } else {
                join_rust_path(prefix, path_only)
            };
            if full.is_empty() {
                continue;
            }
            let line = mapper.line_no_at(item_abs);
            if line == 0 {
                continue;
            }
            out.push(ExtractedImport {
                line,
                kind: ImportKind::RustUse,
                target: full,
                import_text: mapper.raw_line_at(item_abs),
            });
        }
    }
}

fn join_rust_path(prefix: &str, segment: &str) -> String {
    let p = prefix.trim().trim_matches(':');
    let s = segment.trim().trim_start_matches("::");
    match (p.is_empty(), s.is_empty()) {
        (true, true) => String::new(),
        (true, false) => s.to_owned(),
        (false, true) => p.to_owned(),
        (false, false) => format!("{p}::{s}"),
    }
}

fn extract_js_imports(src: &str, mapper: &LineMapper) -> Vec<ExtractedImport> {
    let cleaned_with_strings = strip_c_style_comments(src, false, false);
    let cleaned_no_strings = strip_c_style_comments(src, false, true);
    debug_assert_eq!(cleaned_with_strings.len(), cleaned_no_strings.len());
    let mut out = Vec::new();
    let mut seen: HashSet<(usize, String)> = HashSet::new();

    for re in [
        &*JS_FROM_RE,
        &*JS_SIDE_EFFECT_RE,
        &*JS_REQUIRE_RE,
        &*JS_DYNAMIC_IMPORT_RE,
        &*JS_CONTINUATION_FROM_RE,
    ] {
        // Detect import/export/require syntax on the string-blanked buffer so code-like
        // examples inside quotes or template literals never match, then slice the actual
        // specifier from the 1:1 byte-aligned `cleaned_with_strings` buffer.
        for cap in re.captures_iter(&cleaned_no_strings) {
            let m = cap.get(1).unwrap();
            let line = mapper.line_no_at(m.start());
            if line == 0 {
                continue;
            }
            let Some(raw_target) = cleaned_with_strings.get(m.start()..m.end()) else {
                continue;
            };
            let target = raw_target.trim().to_owned();
            if target.is_empty() || !seen.insert((line, target.clone())) {
                continue;
            }
            out.push(ExtractedImport {
                line,
                kind: ImportKind::JsImport,
                target,
                import_text: mapper.raw_line_at(m.start()),
            });
        }
    }

    out.sort_by_key(|imp| (imp.line, imp.target.clone()));
    out
}

fn extract_python_imports(src: &str, mapper: &LineMapper) -> Vec<ExtractedImport> {
    let cleaned = strip_python_comments(src);
    let mut out = Vec::new();
    let mut offset = 0usize;

    for raw_line in cleaned.split('\n') {
        let line_start = offset;
        offset += raw_line.len() + 1;
        let line = mapper.line_no_at(line_start);
        if line == 0 {
            continue;
        }
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let import_text = mapper.raw_line_at(line_start);

        if let Some(rest) = trimmed.strip_prefix("from ") {
            if let Some((mod_part, imp_part)) = rest.split_once(" import ") {
                let module = mod_part.trim();
                let dots = module.bytes().take_while(|&b| b == b'.').count();
                let mod_tail = &module[dots..];
                if !mod_tail.is_empty() {
                    out.push(ExtractedImport {
                        line,
                        kind: ImportKind::PythonImport,
                        target: module.to_owned(),
                        import_text,
                    });
                } else if dots > 0 {
                    // Relative import of the form `from .. import infrastructure, adapters`
                    let cleaned_names = imp_part.trim().trim_start_matches('(').trim_end_matches(')');
                    for piece in cleaned_names.split(',') {
                        let name = piece.split_whitespace().next().unwrap_or("").trim();
                        if !name.is_empty() && name != "*" {
                            out.push(ExtractedImport {
                                line,
                                kind: ImportKind::PythonImport,
                                target: format!("{}{name}", ".".repeat(dots)),
                                import_text: import_text.clone(),
                            });
                        }
                    }
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("import ") {
            for piece in rest.split(',') {
                let mod_name = piece.split_whitespace().next().unwrap_or("").trim();
                if !mod_name.is_empty() {
                    out.push(ExtractedImport {
                        line,
                        kind: ImportKind::PythonImport,
                        target: mod_name.to_owned(),
                        import_text: import_text.clone(),
                    });
                }
            }
        }
    }

    out
}

fn lexically_resolve_relative(base_dir: &str, rel_spec: &str) -> String {
    let mut segs: Vec<&str> = base_dir
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let normalized = rel_spec.replace('\\', "/");
    for part in normalized.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    segs.join("/")
}

fn rust_crate_src_root(rel_file: &str) -> String {
    if let Some(pos) = rel_file.rfind("/src/") {
        return rel_file[..pos + 4].to_owned();
    }
    if rel_file.starts_with("src/") {
        return "src".to_owned();
    }
    String::new()
}

fn rust_module_segments(rel_file: &str) -> Vec<String> {
    let norm = normalize_rel_path(rel_file);
    let mut segs: Vec<String> = norm.split('/').filter(|s| !s.is_empty()).map(str::to_owned).collect();
    let Some(file) = segs.pop() else {
        return Vec::new();
    };
    let stem = file.strip_suffix(".rs").unwrap_or(&file);
    if stem != "mod" && stem != "lib" && stem != "main" {
        segs.push(stem.to_owned());
    }
    segs
}

fn resolve_target_layer(
    config: &ArchConfig,
    source_layer: &LayerRule,
    rel_file: &str,
    imp: &ExtractedImport,
) -> Option<String> {
    let parent_dir = Path::new(rel_file)
        .parent()
        .and_then(|p| p.to_str())
        .unwrap_or("");
    let mut candidate_paths: Vec<String> = Vec::new();
    let mut module_segments: Vec<String> = Vec::new();

    match imp.kind {
        ImportKind::RustUse => {
            let clean = imp.target.trim().trim_start_matches("::");
            let segs: Vec<&str> = clean.split("::").filter(|s| !s.is_empty()).collect();
            if segs.is_empty() {
                return None;
            }
            match segs[0] {
                "crate" => {
                    let src_root = rust_crate_src_root(rel_file);
                    let tail = segs[1..].join("/");
                    if !tail.is_empty() {
                        if !src_root.is_empty() {
                            candidate_paths.push(format!("{src_root}/{tail}"));
                        }
                        candidate_paths.push(tail);
                    }
                    module_segments.extend(segs[1..].iter().map(|s| (*s).to_owned()));
                }
                "super" | "self" => {
                    let mut base = rust_module_segments(rel_file);
                    let mut idx = 0usize;
                    while idx < segs.len() {
                        match segs[idx] {
                            "self" => {}
                            "super" => {
                                base.pop();
                            }
                            _ => break,
                        }
                        idx += 1;
                    }
                    for s in &segs[idx..] {
                        base.push((*s).to_owned());
                    }
                    if !base.is_empty() {
                        candidate_paths.push(base.join("/"));
                    }
                    module_segments.extend(segs[idx..].iter().map(|s| (*s).to_owned()));
                }
                first => {
                    // External or workspace crate import, e.g. `use infra::db::Pool;`
                    candidate_paths.push(segs.join("/"));
                    candidate_paths.push(format!("crates/{}", segs.join("/")));
                    module_segments.push(first.to_owned());
                }
            }
        }
        ImportKind::RustMod => {
            let mut base = rust_module_segments(rel_file);
            base.push(imp.target.clone());
            candidate_paths.push(base.join("/"));
            module_segments.push(imp.target.clone());
        }
        ImportKind::RustExternCrate => {
            candidate_paths.push(format!("crates/{}/", imp.target));
            module_segments.push(imp.target.clone());
        }
        ImportKind::RustPathAttr => {
            let resolved = lexically_resolve_relative(parent_dir, &imp.target);
            if !resolved.is_empty() {
                candidate_paths.push(resolved);
            }
        }
        ImportKind::JsImport => {
            let spec = imp
                .target
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .trim();
            if spec.is_empty() {
                return None;
            }
            if spec.starts_with("./") || spec.starts_with("../") {
                let resolved = lexically_resolve_relative(parent_dir, spec);
                if !resolved.is_empty() {
                    candidate_paths.push(resolved);
                }
            } else if let Some(rest) = spec
                .strip_prefix("@/")
                .or_else(|| spec.strip_prefix("~/"))
                .or_else(|| spec.strip_prefix('#'))
            {
                let rest = rest.trim_start_matches('/');
                if !rest.is_empty() {
                    let src_root = rust_crate_src_root(rel_file);
                    if !src_root.is_empty() {
                        candidate_paths.push(format!("{src_root}/{rest}"));
                    }
                    candidate_paths.push(format!("src/{rest}"));
                    candidate_paths.push(rest.to_owned());
                    module_segments.extend(rest.split('/').map(str::to_owned));
                }
            } else {
                let clean = spec.strip_prefix("node:").unwrap_or(spec);
                candidate_paths.push(clean.to_owned());
                for seg in clean.split('/') {
                    let s = seg.trim_start_matches('@');
                    if !s.is_empty() {
                        module_segments.push(s.to_owned());
                    }
                }
            }
        }
        ImportKind::PythonImport => {
            let dots = imp.target.bytes().take_while(|&b| b == b'.').count();
            let tail = &imp.target[dots..];
            if dots > 0 {
                let mut base: Vec<&str> = parent_dir
                    .split('/')
                    .filter(|s| !s.is_empty() && *s != ".")
                    .collect();
                let pops = dots.saturating_sub(1);
                for _ in 0..pops {
                    base.pop();
                }
                for seg in tail.split('.').filter(|s| !s.is_empty()) {
                    base.push(seg);
                    module_segments.push(seg.to_owned());
                }
                if !base.is_empty() {
                    candidate_paths.push(base.join("/"));
                }
            } else {
                let slash = tail.replace('.', "/");
                if !slash.is_empty() {
                    if let Some((first_root, _)) = rel_file.split_once('/')
                        && matches!(first_root, "src" | "app" | "lib" | "packages")
                    {
                        candidate_paths.push(format!("{first_root}/{slash}"));
                    }
                    candidate_paths.push(slash);
                }
                for seg in tail.split('.').filter(|s| !s.is_empty()) {
                    module_segments.push(seg.to_owned());
                }
            }
        }
    }

    // 1. Authoritative classification via configured layer paths.
    for cand in &candidate_paths {
        if let Some(layer) = config.classify_path(cand) {
            return Some(layer.name.clone());
        }
        let with_slash = format!("{}/", cand.trim_end_matches('/'));
        if let Some(layer) = config.classify_path(&with_slash) {
            return Some(layer.name.clone());
        }
    }

    // 2. Fallback: match module/crate segments against defined layer aliases or forbidden names.
    for seg in &module_segments {
        if let Some(layer_name) = config.layer_by_module_alias(seg) {
            return Some(layer_name.to_owned());
        }
        let lower = seg.to_ascii_lowercase();
        let lower_us = lower.replace('-', "_");
        for forbidden in &source_layer.forbid {
            if *forbidden == lower || forbidden.replace('-', "_") == lower_us {
                return Some(forbidden.clone());
            }
        }
    }

    None
}

fn evaluate_imports(
    config: &ArchConfig,
    rel_file: &str,
    imports: Vec<ExtractedImport>,
    line_filter: Option<&HashSet<usize>>,
) -> Vec<ArchViolation> {
    let norm_rel = normalize_rel_path(rel_file);
    let Some(source_layer) = config.classify_path(&norm_rel) else {
        return Vec::new();
    };
    if source_layer.forbid.is_empty() {
        return Vec::new();
    }

    let mut violations = Vec::new();
    let mut seen: HashSet<(usize, String, String)> = HashSet::new();

    for imp in imports {
        if let Some(allowed_lines) = line_filter
            && !allowed_lines.contains(&imp.line)
        {
            continue;
        }
        let Some(target_layer) = resolve_target_layer(config, source_layer, &norm_rel, &imp) else {
            continue;
        };
        if target_layer == source_layer.name {
            continue;
        }
        if source_layer.forbid.iter().any(|f| f == &target_layer) {
            let key = (imp.line, target_layer.clone(), imp.import_text.clone());
            if seen.insert(key) {
                let rule = format!("{} forbids {}", source_layer.name, target_layer);
                violations.push(ArchViolation {
                    file: norm_rel.clone(),
                    line: imp.line,
                    source_layer: source_layer.name.clone(),
                    target_layer,
                    import_text: imp.import_text,
                    rule,
                });
            }
        }
    }

    violations
}

/// Checks ONLY explicitly provided newly added `(line_number, line_text)` entries
/// for `rel_file` against `<repo_root>/.iron/architecture.json`.
/// Silent no-op (`Ok(vec![])`) when `.iron/architecture.json` is absent.
pub fn check_added_lines(
    repo_root: &Path,
    rel_file: &str,
    added_lines: &[(usize, String)],
) -> Result<Vec<ArchViolation>> {
    if added_lines.is_empty() {
        return Ok(Vec::new());
    }
    let Some(config) = load_arch_config(repo_root)? else {
        return Ok(Vec::new());
    };
    let norm_rel = normalize_rel_path(rel_file);
    let Some(lang) = lang_for_path(&norm_rel) else {
        return Ok(Vec::new());
    };
    let is_c_style = matches!(lang, SourceLang::Rust | SourceLang::JsTs);
    let (synth_src, mapper) = LineMapper::from_added_lines(added_lines, is_c_style);
    let imports = extract_imports(lang, &synth_src, &mapper);
    let mut violations = evaluate_imports(&config, &norm_rel, imports, None);
    sort_and_dedup_violations(&mut violations);
    Ok(violations)
}

fn sort_and_dedup_violations(violations: &mut Vec<ArchViolation>) {
    violations.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.target_layer.cmp(&b.target_layer))
            .then_with(|| a.import_text.cmp(&b.import_text))
    });
    violations.dedup_by(|a, b| {
        a.file == b.file
            && a.line == b.line
            && a.source_layer == b.source_layer
            && a.target_layer == b.target_layer
            && a.import_text == b.import_text
    });
}

pub(crate) fn normalize_within_repo(canon_root: &Path, raw: &str) -> Option<String> {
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

fn read_repo_source_bounded(repo_root: &Path, rel_file: &str) -> Option<String> {
    let full = repo_root.join(rel_file);
    let meta = fs::symlink_metadata(&full).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_SOURCE_FILE_BYTES {
        return None;
    }
    fs::read_to_string(&full).ok()
}

fn list_repo_files(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    if root.join(".git").exists()
        && let Ok(out) = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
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

fn git_show_prefix(repo_root: &Path) -> String {
    Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--show-prefix"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim_end_matches(['\n', '\r']).to_owned())
        .unwrap_or_default()
}

fn git_has_head(repo_root: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--verify", "HEAD"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn git_untracked_files(repo_root: &Path) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotepath=false",
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
        ])
        .output()
    else {
        return set;
    };
    if !out.status.success() {
        return set;
    }
    // `git -C <repo_root> ls-files` already emits paths relative to `<repo_root>`.
    for raw in out.stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        if let Ok(path) = std::str::from_utf8(raw)
            && !path.is_empty()
        {
            set.insert(path.to_owned());
        }
    }
    set
}

fn parse_unified_diff_added_lines(
    diff_text: &str,
    prefix: &str,
    out: &mut BTreeMap<String, Vec<(usize, String)>>,
) {
    let mut current_file: Option<String> = None;
    let mut cur_line = 0usize;

    for line in diff_text.lines() {
        if let Some(rest) = line.strip_prefix("+++ ") {
            if rest == "/dev/null" {
                current_file = None;
            } else {
                let raw = rest.strip_prefix("b/").unwrap_or(rest).trim();
                let scoped = if prefix.is_empty() {
                    Some(raw)
                } else {
                    raw.strip_prefix(prefix)
                };
                current_file = scoped.filter(|s| !s.is_empty()).map(str::to_owned);
            }
            cur_line = 0;
            continue;
        }
        if line.starts_with("--- ") || line.starts_with("diff --git ") {
            continue;
        }
        if let Some(after_at) = line.strip_prefix("@@ ") {
            if let Some(plus_pos) = after_at.find('+') {
                let num_part = &after_at[plus_pos + 1..];
                let digits: String = num_part.chars().take_while(|c| c.is_ascii_digit()).collect();
                cur_line = digits.parse::<usize>().unwrap_or(1);
            }
            continue;
        }
        if let Some(ref file) = current_file {
            if let Some(added) = line.strip_prefix('+') {
                if cur_line > 0 {
                    out.entry(file.clone())
                        .or_default()
                        .push((cur_line, added.to_owned()));
                    cur_line += 1;
                }
            } else if line.starts_with(' ') && cur_line > 0 {
                cur_line += 1;
            }
        }
    }
}

fn run_git_diff_added(
    repo_root: &Path,
    prefix: &str,
    extra_args: &[&str],
    files: &[String],
    out: &mut BTreeMap<String, Vec<(usize, String)>>,
) {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_root).args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.quotepath=false",
        "-c",
        "diff.relative=false",
        "-c",
        "diff.noprefix=false",
        "diff",
        "-U0",
        "--no-color",
    ]);
    cmd.args(extra_args);
    if !files.is_empty() {
        cmd.arg("--");
        for f in files {
            cmd.arg(f);
        }
    }
    if let Ok(output) = cmd.output()
        && output.status.success()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        parse_unified_diff_added_lines(&text, prefix, out);
    }
}

/// Checks a repository for hexagonal/DDD architecture layer violations.
///
/// - When `<repo_root>/.iron/architecture.json` is absent: silent zero-config no-op
///   (`config_present: false`, 0 violations).
/// - When `diff_only == true`: inspects ONLY newly added lines from `git diff -U0`
///   (plus full contents of untracked new files), never nagging on untouched legacy lines.
/// - When `diff_only == false`: scans full file contents of `files` (or all repo files if empty).
pub fn check_repo_arch(
    repo_root: &Path,
    files: &[String],
    diff_only: bool,
) -> Result<ArchReport> {
    let canon_root = fs::canonicalize(repo_root)
        .with_context(|| format!("cannot resolve repo root {}", repo_root.display()))?;
    let Some(config) = load_arch_config(&canon_root)? else {
        return Ok(ArchReport {
            repo_root: canon_root,
            config_present: false,
            preset: None,
            diff_only,
            checked_files: 0,
            violations: Vec::new(),
        });
    };

    let mut norm_files = Vec::new();
    for raw in files {
        if let Some(rel) = normalize_within_repo(&canon_root, raw) {
            norm_files.push(rel);
        }
    }
    norm_files.sort();
    norm_files.dedup();

    let mut violations = Vec::new();
    let mut checked_files = 0usize;

    if diff_only {
        let prefix = git_show_prefix(&canon_root);
        let untracked = git_untracked_files(&canon_root);
        let mut added_by_file: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();

        if git_has_head(&canon_root) {
            run_git_diff_added(&canon_root, &prefix, &["HEAD"], &norm_files, &mut added_by_file);
        } else {
            run_git_diff_added(
                &canon_root,
                &prefix,
                &["--cached"],
                &norm_files,
                &mut added_by_file,
            );
            run_git_diff_added(&canon_root, &prefix, &[], &norm_files, &mut added_by_file);
        }

        // Determine candidate files: either explicitly passed or from diff + untracked.
        let mut candidate_set: BTreeSet<String> = if norm_files.is_empty() {
            let mut s: BTreeSet<String> = added_by_file.keys().cloned().collect();
            s.extend(untracked.iter().cloned());
            s
        } else {
            norm_files.iter().cloned().collect()
        };

        // Keep only files that have diff additions or are brand-new untracked files.
        candidate_set.retain(|f| added_by_file.contains_key(f) || untracked.contains(f));

        for rel in candidate_set {
            let Some(lang) = lang_for_path(&rel) else {
                continue;
            };
            if config
                .classify_path(&rel)
                .is_none_or(|l| l.forbid.is_empty())
            {
                continue;
            }
            checked_files += 1;

            if untracked.contains(&rel) && !added_by_file.contains_key(&rel) {
                if let Some(src) = read_repo_source_bounded(&canon_root, &rel) {
                    let mapper = LineMapper::from_full_source(&src);
                    let imports = extract_imports(lang, &src, &mapper);
                    violations.extend(evaluate_imports(&config, &rel, imports, None));
                }
            } else if let Some(added) = added_by_file.get(&rel) {
                let line_set: HashSet<usize> = added.iter().map(|(l, _)| *l).collect();
                if let Some(src) = read_repo_source_bounded(&canon_root, &rel) {
                    let mapper = LineMapper::from_full_source(&src);
                    let imports = extract_imports(lang, &src, &mapper);
                    violations.extend(evaluate_imports(&config, &rel, imports, Some(&line_set)));
                } else {
                    let is_c_style = matches!(lang, SourceLang::Rust | SourceLang::JsTs);
                    let (synth, mapper) = LineMapper::from_added_lines(added, is_c_style);
                    let imports = extract_imports(lang, &synth, &mapper);
                    violations.extend(evaluate_imports(&config, &rel, imports, None));
                }
            }
        }
    } else {
        let scan_files = if norm_files.is_empty() {
            list_repo_files(&canon_root)
        } else {
            norm_files
        };
        for rel in scan_files {
            let Some(lang) = lang_for_path(&rel) else {
                continue;
            };
            if config
                .classify_path(&rel)
                .is_none_or(|l| l.forbid.is_empty())
            {
                continue;
            }
            let Some(src) = read_repo_source_bounded(&canon_root, &rel) else {
                continue;
            };
            checked_files += 1;
            let mapper = LineMapper::from_full_source(&src);
            let imports = extract_imports(lang, &src, &mapper);
            violations.extend(evaluate_imports(&config, &rel, imports, None));
        }
    }

    sort_and_dedup_violations(&mut violations);
    Ok(ArchReport {
        repo_root: canon_root,
        config_present: true,
        preset: config.preset,
        diff_only,
        checked_files,
        violations,
    })
}

pub fn format_arch_text(report: &ArchReport) -> String {
    if !report.config_present {
        return String::new();
    }
    let mode = if report.diff_only { "diff" } else { "full" };
    if report.violations.is_empty() {
        return format!(
            "Architecture check OK for {} ({} file(s) checked, mode={mode}, 0 violations).\n",
            report.repo_root.display(),
            report.checked_files
        );
    }
    let mut out = format!(
        "Architecture violations in {} ({} violation(s), {} file(s) checked, mode={mode}):\n",
        report.repo_root.display(),
        report.violations.len(),
        report.checked_files
    );
    for v in &report.violations {
        out.push_str(&format!(
            "  - {}:{} [{} -> {}] `{}` ({})\n",
            v.file, v.line, v.source_layer, v.target_layer, v.import_text, v.rule
        ));
    }
    out
}

pub fn format_arch_json(report: &ArchReport) -> Value {
    json!({
        "repo_root": report.repo_root.display().to_string(),
        "config_present": report.config_present,
        "preset": report.preset,
        "diff_only": report.diff_only,
        "checked_files": report.checked_files,
        "violation_count": report.violations.len(),
        "violations": report.violations,
    })
}

/// Formats violations compactly for hook alerts (`[Iron Arch Guard]`) or `graph::touch`,
/// strictly enforcing `max_bytes` on UTF-8 boundaries.
pub fn format_compact_violations(
    header: &str,
    violations: &[ArchViolation],
    max_bytes: usize,
) -> String {
    if violations.is_empty() || max_bytes == 0 {
        return String::new();
    }
    let mut lines: Vec<String> = Vec::new();
    if !header.is_empty() {
        lines.push(header.to_owned());
    }
    for v in violations {
        let compact_imp = output::prefix(v.import_text.trim(), 72);
        lines.push(format!(
            "- {}:{} [{}->{}] `{}` ({})",
            v.file, v.line, v.source_layer, v.target_layer, compact_imp, v.rule
        ));
    }

    let mut out = String::new();
    let mut included = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        let sep = if out.is_empty() { "" } else { "\n" };
        let remaining_after = lines.len().saturating_sub(idx + 1);
        let more_reserve = if remaining_after > 0 { 16 } else { 0 };
        if out.len() + sep.len() + line.len() + more_reserve <= max_bytes {
            out.push_str(sep);
            out.push_str(line);
            included += 1;
        } else {
            if out.is_empty() {
                out.push_str(output::prefix(line, max_bytes));
            } else {
                let omitted = lines.len().saturating_sub(included);
                if omitted > 0 {
                    let suffix = format!("\n+{omitted} more");
                    if out.len() + suffix.len() <= max_bytes {
                        out.push_str(&suffix);
                    }
                }
            }
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_arch_config(repo: &Path, json_text: &str) {
        let dir = repo.join(".iron");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("architecture.json"), json_text).unwrap();
    }

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn silent_noop_when_config_absent() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("src/domain")).unwrap();
        fs::write(
            tmp.path().join("src/domain/order.rs"),
            "use crate::infrastructure::db::Pool;\n",
        )
        .unwrap();

        let report = check_repo_arch(tmp.path(), &[], false).unwrap();
        assert!(!report.config_present);
        assert_eq!(report.checked_files, 0);
        assert!(report.violations.is_empty());
        assert_eq!(format_arch_text(&report), "");

        let added = check_added_lines(
            tmp.path(),
            "src/domain/order.rs",
            &[(1, "use crate::infrastructure::db::Pool;".into())],
        )
        .unwrap();
        assert!(added.is_empty());
        assert!(find_arch_repo_root(&tmp.path().join("src/domain/order.rs")).is_none());
    }

    #[test]
    fn refuses_symlink_config_and_symlink_iron_dir() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // Case 1: symlinked architecture.json
            let tmp = TempDir::new().unwrap();
            let outside = tmp.path().join("real.json");
            fs::write(&outside, r#"{"preset":"hexagonal"}"#).unwrap();
            let repo = tmp.path().join("repo1");
            fs::create_dir_all(repo.join(".iron")).unwrap();
            symlink(&outside, repo.join(".iron/architecture.json")).unwrap();
            let err = load_arch_config(&repo).unwrap_err();
            assert!(
                err.to_string().contains("symlink"),
                "expected symlink error, got: {err}"
            );

            // Case 2: symlinked .iron directory
            let tmp2 = TempDir::new().unwrap();
            let real_dir = tmp2.path().join("real_iron");
            fs::create_dir_all(&real_dir).unwrap();
            fs::write(real_dir.join("architecture.json"), r#"{"preset":"hexagonal"}"#).unwrap();
            let repo2 = tmp2.path().join("repo2");
            fs::create_dir_all(&repo2).unwrap();
            symlink(&real_dir, repo2.join(".iron")).unwrap();
            let err2 = load_arch_config(&repo2).unwrap_err();
            assert!(
                err2.to_string().contains("symlink"),
                "expected symlink dir error, got: {err2}"
            );
        }
    }

    #[test]
    fn hexagonal_preset_and_custom_layer_override() {
        let tmp = TempDir::new().unwrap();
        write_arch_config(
            tmp.path(),
            r#"{
                "preset": "hexagonal",
                "layers": [
                    { "name": "domain", "paths": ["src/domain/", "crates/core-domain/"], "forbid": ["infrastructure", "adapters", "http"] },
                    { "name": "telemetry", "paths": ["src/telemetry/"], "forbid": ["domain"] }
                ]
            }"#,
        );

        let cfg = load_arch_config(tmp.path()).unwrap().unwrap();
        assert_eq!(cfg.preset.as_deref(), Some("hexagonal"));
        let dom = cfg.layers.iter().find(|l| l.name == "domain").unwrap();
        assert!(dom.paths.contains(&"crates/core-domain/".to_owned()));
        assert_eq!(dom.forbid, vec!["infrastructure", "adapters", "http"]);

        // Application layer preserved from preset!
        let app = cfg.layers.iter().find(|l| l.name == "application").unwrap();
        assert!(app.forbid.contains(&"infrastructure".to_owned()));

        // Custom telemetry layer added
        let violations = check_added_lines(
            tmp.path(),
            "src/telemetry/metrics.rs",
            &[(2, "use crate::domain::Order;".into())],
        )
        .unwrap();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].source_layer, "telemetry");
        assert_eq!(violations[0].target_layer, "domain");
    }

    #[test]
    fn detects_rust_ts_python_imports_and_ignores_comments() {
        let tmp = TempDir::new().unwrap();
        write_arch_config(tmp.path(), r#"{"preset": "hexagonal"}"#);

        // Rust: crate::, super::super::, external crate `infra::`, extern crate, mod, plus comments
        let rust_lines = vec![
            (1, "// use crate::infrastructure::CommentedOut;".into()),
            (2, "/* use crate::adapters::BlockCommented; */".into()),
            (3, "use crate::domain::money::Money;".into()),
            (4, "use crate::infrastructure::db::Pool;".into()),
            (5, "use super::super::adapters::stripe;".into()),
            (6, "use infra::http_client::Client;".into()),
            (7, "extern crate db;".into()),
            (8, "use std::collections::HashMap;".into()),
        ];
        let rust_v = check_added_lines(tmp.path(), "src/domain/order.rs", &rust_lines).unwrap();
        let rust_targets: Vec<(usize, &str)> = rust_v
            .iter()
            .map(|v| (v.line, v.target_layer.as_str()))
            .collect();
        assert_eq!(
            rust_targets,
            vec![
                (4, "infrastructure"),
                (5, "adapters"),
                (6, "infra"),
                (7, "db"),
            ],
            "rust_v={rust_v:?}"
        );

        // TypeScript/JS: relative ../../infrastructure/db, export from, require, comments
        let ts_lines = vec![
            (1, "// import { x } from '../../infrastructure/ignored';".into()),
            (2, "/* export * from '../adapters/ignored'; */".into()),
            (3, "import { Money } from './money';".into()),
            (4, "import { pool } from '../../infrastructure/db';".into()),
            (5, "export { router } from '../../adapters/http';".into()),
            (6, "const repo = require('../../db/orders');".into()),
        ];
        let ts_v =
            check_added_lines(tmp.path(), "src/domain/entities/order.ts", &ts_lines).unwrap();
        let ts_targets: Vec<(usize, &str)> = ts_v
            .iter()
            .map(|v| (v.line, v.target_layer.as_str()))
            .collect();
        assert_eq!(
            ts_targets,
            vec![(4, "infrastructure"), (5, "adapters"), (6, "db")],
            "ts_v={ts_v:?}"
        );

        // Python: dotted imports, relative imports, `#` comments
        let py_lines = vec![
            (1, "# from infrastructure.db import Pool".into()),
            (2, "from domain.money import Money".into()),
            (3, "import infrastructure.postgres as pg".into()),
            (4, "from ..adapters.http import Router".into()),
            (5, "from .. import presentation".into()),
        ];
        let py_v = check_added_lines(tmp.path(), "src/domain/order.py", &py_lines).unwrap();
        let py_targets: Vec<(usize, &str)> = py_v
            .iter()
            .map(|v| (v.line, v.target_layer.as_str()))
            .collect();
        assert_eq!(
            py_targets,
            vec![(3, "infrastructure"), (4, "adapters"), (5, "presentation")],
            "py_v={py_v:?}"
        );
    }

    #[test]
    fn diff_only_ignores_untouched_legacy_violations_and_catches_newly_added_ones() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        fs::create_dir_all(repo.join("src/domain")).unwrap();
        write_arch_config(repo, r#"{"preset": "ddd"}"#);

        // Commit a file with a pre-existing legacy domain -> infrastructure violation on line 1.
        fs::write(
            repo.join("src/domain/order.rs"),
            "use crate::infrastructure::legacy_db::OldPool;\n\npub fn order_id() -> u64 { 1 }\n",
        )
        .unwrap();

        git(repo, &["init", "-q"]);
        git(repo, &["config", "user.email", "test@iron.local"]);
        git(repo, &["config", "user.name", "iron-test"]);
        git(repo, &["add", "."]);
        git(repo, &["commit", "-q", "-m", "initial legacy"]);

        // Edit 1: add a clean domain function — legacy line 1 is untouched!
        fs::write(
            repo.join("src/domain/order.rs"),
            "use crate::infrastructure::legacy_db::OldPool;\n\npub fn order_id() -> u64 { 1 }\npub fn subtotal() -> u64 { 42 }\n",
        )
        .unwrap();

        let diff_clean = check_repo_arch(repo, &[], true).unwrap();
        assert!(diff_clean.config_present);
        assert!(
            diff_clean.violations.is_empty(),
            "diff_only must ignore untouched legacy line 1, got: {:?}",
            diff_clean.violations
        );

        // Full scan (--all / diff_only=false) DOES report legacy line 1.
        let full_report = check_repo_arch(repo, &[], false).unwrap();
        assert_eq!(full_report.violations.len(), 1);
        assert_eq!(full_report.violations[0].line, 1);

        // Edit 2: add a NEW forbidden import on line 2 while legacy line 1 remains untouched.
        fs::write(
            repo.join("src/domain/order.rs"),
            "use crate::infrastructure::legacy_db::OldPool;\nuse crate::adapters::webhook::Sender;\n\npub fn order_id() -> u64 { 1 }\n",
        )
        .unwrap();

        let diff_dirty = check_repo_arch(repo, &[], true).unwrap();
        assert_eq!(
            diff_dirty.violations.len(),
            1,
            "diff_only must catch ONLY newly added line 2, got: {:?}",
            diff_dirty.violations
        );
        assert_eq!(diff_dirty.violations[0].line, 2);
        assert_eq!(diff_dirty.violations[0].source_layer, "domain");
        assert_eq!(diff_dirty.violations[0].target_layer, "adapters");

        let json_val = format_arch_json(&diff_dirty);
        assert_eq!(json_val["violation_count"], 1);
        assert_eq!(json_val["violations"][0]["line"], 2);
        let text = format_arch_text(&diff_dirty);
        assert!(text.contains("src/domain/order.rs:2"));
        assert!(text.contains("[domain -> adapters]"));
    }

    #[test]
    fn multiline_rust_use_and_ts_import_handled_accurately() {
        let tmp = TempDir::new().unwrap();
        write_arch_config(tmp.path(), r#"{"preset": "clean"}"#);

        let rust_multiline = vec![
            (10, "use crate::{".into()),
            (11, "    domain::Order,".into()),
            (12, "    infrastructure::PgPool,".into()),
            (13, "};".into()),
        ];
        let v = check_added_lines(tmp.path(), "src/domain/service.rs", &rust_multiline).unwrap();
        assert_eq!(v.len(), 1, "v={v:?}");
        assert_eq!(v[0].line, 12);
        assert_eq!(v[0].target_layer, "infrastructure");

        let ts_multiline = vec![
            (5, "import {".into()),
            (6, "  DbClient,".into()),
            (7, "} from '../../infrastructure/pg';".into()),
        ];
        let tv = check_added_lines(tmp.path(), "src/domain/sub/svc.ts", &ts_multiline).unwrap();
        assert_eq!(tv.len(), 1, "tv={tv:?}");
        assert_eq!(tv[0].line, 7);
        assert_eq!(tv[0].target_layer, "infrastructure");
    }

    #[test]
    fn rejects_oversized_config_over_512kib() {
        let tmp = TempDir::new().unwrap();
        let pad = " ".repeat((MAX_ARCH_CONFIG_BYTES as usize) + 1024);
        write_arch_config(tmp.path(), &format!("{{\"preset\":\"hexagonal\"}}{pad}"));
        let err = load_arch_config(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("512 KiB"),
            "expected size limit error, got: {err}"
        );
    }

    #[test]
    fn ignores_string_literals_and_catches_inline_attr_rust_use() {
        let tmp = TempDir::new().unwrap();
        write_arch_config(tmp.path(), r#"{"preset": "hexagonal"}"#);

        // Rust multiline string containing fake `use` must NOT false-positive,
        // while `#[allow(unused)] use ...` on the same line MUST be caught.
        let rust_lines = vec![
            (1, "const DOC: &str = \"".into()),
            (2, "use crate::infrastructure::fake_doc;".into()),
            (3, "\";".into()),
            (4, "#[allow(unused_imports)] use crate::infrastructure::real_db;".into()),
        ];
        let rv = check_added_lines(tmp.path(), "src/domain/doc.rs", &rust_lines).unwrap();
        assert_eq!(rv.len(), 1, "rv={rv:?}");
        assert_eq!(rv[0].line, 4);
        assert_eq!(rv[0].target_layer, "infrastructure");

        // JS/TS `export const msg = "hello from 'infrastructure'"` must NOT false-positive!
        let ts_lines = vec![
            (1, r#"export const msg = "loaded from 'infrastructure'""#.into()),
            (2, "import { Money } from './money'".into()),
        ];
        let tv = check_added_lines(tmp.path(), "src/domain/msg.ts", &ts_lines).unwrap();
        assert!(tv.is_empty(), "export const string must not false-positive: {tv:?}");
    }

    #[test]
    fn ignores_docstrings_and_string_literals_in_ts_python_and_rust_path_attr() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        fs::create_dir_all(repo.join("src/domain")).unwrap();
        write_arch_config(repo, r#"{"preset": "hexagonal"}"#);

        // TS/JS strings and template literals containing import/require/dynamic import
        fs::write(
            repo.join("src/domain/docs.ts"),
            concat!(
                "export const ex1 = \"import { pool } from '../../infrastructure/db'\";\n",
                "export const ex2 = 'const r = require(\"../../db/orders\")';\n",
                "export const ex3 = `\n",
                "  import { x } from '../../infrastructure/pg';\n",
                "  export { y } from '../../adapters/http';\n",
                "  await import('../../infra/client');\n",
                "`;\n",
            ),
        )
        .unwrap();

        // Python docstrings & quoted strings containing import/from statements
        fs::write(
            repo.join("src/domain/docs.py"),
            concat!(
                "\"\"\"\n",
                "Example usage:\n",
                "from infrastructure.db import Pool\n",
                "import adapters.http\n",
                "\"\"\"\n",
                "NOTE = 'from infrastructure.db import Pool'\n",
                "MSG = \"import infra.client\"\n",
            ),
        )
        .unwrap();

        // Rust raw string containing #[path = "..."] and mod
        fs::write(
            repo.join("src/domain/docs.rs"),
            "pub const EXAMPLE: &str = r#\"#[path = \"../infrastructure/db.rs\"] mod bad;\"#;\n",
        )
        .unwrap();

        let report = check_repo_arch(repo, &[], false).unwrap();
        assert!(
            report.violations.is_empty(),
            "string literals and docstrings must produce 0 false positives, got: {:?}",
            report.violations
        );

        // Sanity check: real #[path = "..."] outside strings is STILL caught!
        let real_attr = check_added_lines(
            repo,
            "src/domain/real_attr.rs",
            &[(1, "#[path = \"../infrastructure/db.rs\"] mod db;".into())],
        )
        .unwrap();
        assert_eq!(real_attr.len(), 1, "real_attr={real_attr:?}");
        assert_eq!(real_attr[0].target_layer, "infrastructure");
    }

    #[test]
    fn monorepo_subdir_catches_untracked_files_and_survives_diff_relative_true() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("mono");
        let svc = workspace.join("services/orders");
        fs::create_dir_all(svc.join("src/domain")).unwrap();
        write_arch_config(&svc, r#"{"preset": "hexagonal"}"#);

        fs::write(svc.join("src/domain/existing.rs"), "pub struct Order;\n").unwrap();

        git(&workspace, &["init", "-q"]);
        git(&workspace, &["config", "user.email", "test@iron.local"]);
        git(&workspace, &["config", "user.name", "iron-test"]);
        git(&workspace, &["add", "."]);
        git(&workspace, &["commit", "-q", "-m", "init monorepo"]);

        // Enable `diff.relative = true` at the repo level!
        git(&workspace, &["config", "diff.relative", "true"]);

        // 1. Add brand-new untracked file with domain -> infrastructure leak.
        fs::write(
            svc.join("src/domain/new_order.rs"),
            "use crate::infrastructure::db::Pool;\n",
        )
        .unwrap();

        // 2. Edit tracked file with domain -> adapters leak.
        fs::write(
            svc.join("src/domain/existing.rs"),
            "use crate::adapters::http::Router;\npub struct Order;\n",
        )
        .unwrap();

        let report = check_repo_arch(&svc, &[], true).unwrap();
        assert!(report.config_present);
        assert_eq!(report.checked_files, 2, "report={report:?}");
        let found: Vec<(&str, &str)> = report
            .violations
            .iter()
            .map(|v| (v.file.as_str(), v.target_layer.as_str()))
            .collect();
        assert_eq!(
            found,
            vec![
                ("src/domain/existing.rs", "adapters"),
                ("src/domain/new_order.rs", "infrastructure"),
            ],
            "report={report:?}"
        );
    }
}
