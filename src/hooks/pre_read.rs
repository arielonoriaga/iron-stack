use std::fs;
use std::path::Path;

use crate::graph::chunks::extract_chunks_for_stack;
use crate::graph::types::Stack;
use crate::output;

pub const LARGE_FILE_THRESHOLD_BYTES: u64 = 32_768;
pub const MAX_TOC_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_TOC_SYMBOLS: usize = 24;
pub const MAX_TOC_OUTPUT_BYTES: usize = 1_200;
pub const SEARCH_STREAK_TRIGGER: usize = 3;
pub const SEARCH_STREAK_MAX_TRIGGER: usize = 9;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TocSymbol {
    pub kind: String,
    pub name: String,
    pub start_line: usize,
    pub end_line: usize,
}

fn is_sensitive_single_path(path: &Path) -> bool {
    let file = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let has_sensitive_dir = path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), ".ssh" | ".aws" | ".gnupg"))
    });
    has_sensitive_dir
        || file == ".env"
        || file.starts_with(".env.")
        || file == ".npmrc"
        || file == ".netrc"
        || file == ".pypirc"
        || file == "id_rsa"
        || file == "id_ed25519"
        || file == "id_ecdsa"
        || file == "authorized_keys"
        || file.ends_with(".pem")
        || file.ends_with(".key")
        || file.ends_with(".p12")
        || file.ends_with(".pfx")
        || file.ends_with(".jks")
        || file.contains("secret")
        || file.contains("credential")
}

/// Refuses sensitive credential/secret filenames (checking both raw and canonicalized
/// paths so relative `.ssh/...` or symlinked parent dirs cannot bypass the guard).
pub fn is_sensitive_path(path: &Path) -> bool {
    if is_sensitive_single_path(path) {
        return true;
    }
    if let Ok(canon) = fs::canonicalize(path)
        && is_sensitive_single_path(&canon)
    {
        return true;
    }
    false
}

/// Returns `true` if `path` has a file extension supported by the zero-SQLite TOC extractor.
pub fn is_supported_toc_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("rs" | "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" | "astro" | "md" | "mdx" | "py" | "go")
    )
}

fn stack_for_path(path: &Path) -> Option<Stack> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some(Stack::Axum),
        "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" => Some(Stack::Hono),
        "astro" => Some(Stack::Web),
        _ => None,
    }
}

fn extract_markdown_toc(src: &str) -> Vec<TocSymbol> {
    let lines: Vec<&str> = src.lines().collect();
    let mut headings: Vec<(usize, String)> = Vec::new();
    let mut in_fence = false;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if trimmed.starts_with('#') {
            let hashes = trimmed.chars().take_while(|&c| c == '#').count();
            if (1..=3).contains(&hashes)
                && trimmed[hashes..].starts_with(|c: char| c.is_whitespace())
            {
                let title = trimmed[hashes..].trim();
                if !title.is_empty() {
                    headings.push((idx + 1, title.chars().take(64).collect()));
                }
            }
        }
    }
    let total = lines.len().max(1);
    let mut out = Vec::with_capacity(headings.len());
    for (i, (start, name)) in headings.iter().enumerate() {
        let end = headings
            .get(i + 1)
            .map(|(next_start, _)| next_start.saturating_sub(1).max(*start))
            .unwrap_or(total);
        out.push(TocSymbol {
            kind: "sec".to_owned(),
            name: name.clone(),
            start_line: *start,
            end_line: end,
        });
    }
    out
}

fn extract_python_toc(src: &str) -> Vec<TocSymbol> {
    let lines: Vec<&str> = src.lines().collect();
    let mut raw: Vec<(usize, &'static str, String)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if indent > 4 {
            continue;
        }
        let parsed = trimmed
            .strip_prefix("async def ")
            .map(|r| ("fn", r))
            .or_else(|| trimmed.strip_prefix("def ").map(|r| ("fn", r)))
            .or_else(|| trimmed.strip_prefix("class ").map(|r| ("class", r)));
        if let Some((kind, rest)) = parsed {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                raw.push((idx + 1, kind, name));
            }
        }
    }
    let total = lines.len().max(1);
    raw.iter()
        .enumerate()
        .map(|(i, (start, kind, name))| {
            let end = raw
                .get(i + 1)
                .map(|(n, _, _)| n.saturating_sub(1).max(*start))
                .unwrap_or(total);
            TocSymbol {
                kind: (*kind).to_owned(),
                name: name.clone(),
                start_line: *start,
                end_line: end,
            }
        })
        .collect()
}

fn extract_go_toc(src: &str) -> Vec<TocSymbol> {
    let lines: Vec<&str> = src.lines().collect();
    let mut raw: Vec<(usize, &'static str, String)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("func ") {
            let after_recv = if rest.starts_with('(') {
                rest.find(')').map(|p| rest[p + 1..].trim_start()).unwrap_or(rest)
            } else {
                rest
            };
            let name: String = after_recv
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                raw.push((idx + 1, "fn", name));
            }
        } else if let Some(rest) = trimmed.strip_prefix("type ") {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                raw.push((idx + 1, "type", name));
            }
        }
    }
    let total = lines.len().max(1);
    raw.iter()
        .enumerate()
        .map(|(i, (start, kind, name))| {
            let end = raw
                .get(i + 1)
                .map(|(n, _, _)| n.saturating_sub(1).max(*start))
                .unwrap_or(total);
            TocSymbol {
                kind: (*kind).to_owned(),
                name: name.clone(),
                start_line: *start,
                end_line: end,
            }
        })
        .collect()
}

/// Extracts up to `MAX_TOC_SYMBOLS` structural symbols from `path` with zero SQLite access.
/// Returns `None` if the file is smaller than `LARGE_FILE_THRESHOLD_BYTES`, oversized,
/// binary/unreadable, a symlink, sensitive, or yields no extractable symbols.
pub fn build_large_file_toc(path: &Path) -> Option<String> {
    if !is_supported_toc_path(path) || is_sensitive_path(path) {
        return None;
    }
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let size = meta.len();
    if !(LARGE_FILE_THRESHOLD_BYTES..=MAX_TOC_FILE_BYTES).contains(&size) {
        return None;
    }
    let src = fs::read_to_string(path).ok()?;
    let total_lines = src.lines().count();
    let rel_hint = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");

    let mut symbols: Vec<TocSymbol> = if let Some(stack) = stack_for_path(path) {
        extract_chunks_for_stack(rel_hint, &src, stack, false)
            .into_iter()
            .map(|c| TocSymbol {
                kind: c.kind.as_str().to_owned(),
                name: c.qualified_name,
                start_line: c.start_line,
                end_line: c.end_line,
            })
            .collect()
    } else {
        match path
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("md" | "mdx") => extract_markdown_toc(&src),
            Some("py") => extract_python_toc(&src),
            Some("go") => extract_go_toc(&src),
            _ => Vec::new(),
        }
    };

    if symbols.is_empty() {
        return None;
    }
    let total_symbols = symbols.len();
    symbols.truncate(MAX_TOC_SYMBOLS);

    let mut out = format!(
        "[Iron Pre-Read TOC] {} ({} KB, {} lines, {} symbols — read a specific line range to save tokens):\n",
        rel_hint,
        size.div_ceil(1024),
        total_lines,
        total_symbols
    );
    let mut printed = 0usize;
    let footer_reserve = 32usize;
    for sym in &symbols {
        let line = format!("  L{}-{} {} {}\n", sym.start_line, sym.end_line, sym.kind, sym.name);
        if out.len() + line.len() + footer_reserve > MAX_TOC_OUTPUT_BYTES {
            break;
        }
        out.push_str(&line);
        printed += 1;
    }
    if total_symbols > printed && out.len() + footer_reserve <= MAX_TOC_OUTPUT_BYTES {
        out.push_str(&format!("  (+{} more symbols)\n", total_symbols - printed));
    }
    Some(output::prefix(out.trim_end(), MAX_TOC_OUTPUT_BYTES).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn large_file_toc_skips_small_and_sensitive_files_and_extracts_rust_ranges() {
        let tmp = TempDir::new().unwrap();

        // Small file (< 32 KB) -> None (zero-overhead fast path)
        let small = tmp.path().join("small.rs");
        fs::write(&small, "pub fn tiny() {}\n").unwrap();
        assert!(build_large_file_toc(&small).is_none());

        // Sensitive file even if >= 32 KB -> None
        let env_file = tmp.path().join(".env.production");
        fs::write(&env_file, "SECRET=1\n".repeat(5_000)).unwrap();
        assert!(build_large_file_toc(&env_file).is_none());

        // Large Rust file (>= 32 KB) -> compact TOC with line ranges <= 1200 bytes
        let big = tmp.path().join("big_billing.rs");
        let mut content = String::new();
        for i in 0..40 {
            content.push_str(&format!(
                "pub fn process_invoice_{i}(amount: i64) -> i64 {{\n    // {}\n    amount + {i}\n}}\n\n",
                "x".repeat(900)
            ));
        }
        assert!(content.len() >= LARGE_FILE_THRESHOLD_BYTES as usize);
        fs::write(&big, &content).unwrap();

        let toc = build_large_file_toc(&big).expect("expected TOC for >=32KB rust file");
        assert!(toc.len() <= MAX_TOC_OUTPUT_BYTES, "toc len={}", toc.len());
        assert!(toc.contains("big_billing.rs"), "toc={toc}");
        assert!(toc.contains("process_invoice_0"), "toc={toc}");
        assert!(toc.contains("L1-"), "toc={toc}");

        // Large Markdown file -> heading TOC (ignores #hashtags without trailing space)
        let big_md = tmp.path().join("guide.md");
        let mut md = String::from("# Architecture\n\n#hashtag_not_heading\n\n");
        for i in 0..40 {
            md.push_str(&format!("## Section {i}\n{}\n\n", "prose ".repeat(160)));
        }
        fs::write(&big_md, &md).unwrap();
        let md_toc = build_large_file_toc(&big_md).expect("expected markdown TOC");
        assert!(md_toc.contains("Section 0"), "md_toc={md_toc}");
        assert!(!md_toc.contains("hashtag_not_heading"), "md_toc={md_toc}");
        assert!(md_toc.len() <= MAX_TOC_OUTPUT_BYTES);

        // Relative sensitive dir & unsupported large extension both skipped cleanly
        assert!(is_sensitive_path(Path::new(".ssh/config")));
        let big_json = tmp.path().join("huge.json");
        fs::write(&big_json, "{}".repeat(20_000)).unwrap();
        assert!(build_large_file_toc(&big_json).is_none());
    }
}
