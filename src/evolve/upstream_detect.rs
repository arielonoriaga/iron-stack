use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;
use serde_json::Value;

use crate::evolve::upstream::{Finding, FindingClass, Sources};
use crate::evolve::clean::{Proposal, ProposalKind, ProposalStatus};
use crate::evolve::cost;
use crate::evolve::trial::{Trial, TrialStatus};
use crate::graph::store::GraphStore;

const IRON_HOOKS: &[&str] = &["iron-recall.sh", "iron-graph-touch.sh", "iron-evolve-start.sh"];
const SHIPPED_SKILLS: &[&str] = &[
    "iron-audit", "iron-browser", "iron-debug", "iron-design", "iron-hunt", "iron-maintain", "iron-perf", "irondev",
    "irondev-dev", "irondev-review",
];
const PANIC_MARKER: &str = "panicked at";
const ATTACHMENT_MARKER: &str = "\"hook_";
const HOOK_FAILURES: &[(&str, &str)] = &[
    ("hook_non_blocking_error", "failed"),
    ("hook_blocking_error", "blocked"),
    ("hook_cancelled", "timed out"),
];
const HOOK_DETAIL_FIELDS: &[&str] = &["stderr", "error", "message"];
const TOOL_USE_MARKER: &str = "\"tool_use\"";
const TOOL_RESULT_MARKER: &str = "\"tool_result\"";
const BASH_TOOL: &str = "Bash";
const MAX_SUBCOMMAND_WORDS: usize = 3;
const MAX_PATTERN_CHARS: usize = 160;
const TITLE_CHARS: usize = 80;
const MIN_FOG_REPOS: usize = 2;
const PROMOTED_TITLE: &str = "promoted rule";
const NO_BASE: &str = "none";
const ENV_BASE: &str = "<ENV>";
const IDENT_BASE: &str = "<ident>";

static IRON_COMMAND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:\S*/)?iron\s+((?:[a-z][a-z-]*\s*){1,3})").expect("valid regex"));
static SAFE_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[a-z]+|<[a-z]+>)[:,.]?$").expect("valid regex"));
const SHELL_CHAINS: &[&str] = &[";", "&&", "||", "|", "`", "$("];
const MASK: &str = "<x>";
static JSON_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\{"error":"((?:[^"\\]|\\.)*)""#).expect("valid regex"));
static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").expect("valid regex")
});
static PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[^\s"'`,;:()]*/[^\s"'`,;:)]*"#).expect("valid regex"));
static QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""[^"]*"|'[^']*'|`[^`]*`"#).expect("valid regex"));
static HEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b[0-9a-f]{7,}\b").expect("valid regex"));
static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").expect("valid regex"));
static UPPER_IDENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]*$").expect("valid regex"));

pub fn detect(sources: &Sources<'_>) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    let transcripts = cost::transcript_paths(sources.claude_root, sources.since_days);
    for path in &transcripts {
        findings.extend(transcript_findings(path));
    }
    findings.extend(fog_findings(sources.graph_db)?);
    findings.extend(promoted_findings(sources.evolve_dir));
    findings.extend(clean_default_findings(sources.proposals_file));
    Ok(merge(findings))
}

pub fn normalize(text: &str) -> String {
    let mut out = text.to_owned();
    for secret in local_identities() {
        out = out.replace(&secret, "<id>");
    }
    let out = UUID.replace_all(&out, "<id>");
    let out = PATH.replace_all(&out, "<path>");
    let out = QUOTED.replace_all(&out, "<str>");
    let out = HEX.replace_all(&out, "<id>");
    let out = NUMBER.replace_all(&out, "<n>");
    let words: Vec<&str> = out.split_whitespace().map(|w| if SAFE_WORD.is_match(w) { w } else { MASK }).collect();
    let mut collapsed: Vec<&str> = Vec::with_capacity(words.len());
    for word in words {
        if !(word == MASK && collapsed.last() == Some(&MASK)) {
            collapsed.push(word);
        }
    }
    collapsed.join(" ").chars().take(MAX_PATTERN_CHARS).collect()
}

fn local_identities() -> Vec<String> {
    let mut ids: Vec<String> = [std::env::var("USER").ok(), fs::read_to_string("/etc/hostname").ok()]
        .into_iter()
        .flatten()
        .map(|s| s.trim().to_owned())
        .filter(|s| s.len() > 2)
        .collect();
    ids.sort_by_key(|s| std::cmp::Reverse(s.len()));
    ids
}

fn finding(class: FindingClass, pattern: String, title_prefix: &str, repro: String) -> Finding {
    let title = format!("{title_prefix}: {}", pattern.chars().take(TITLE_CHARS).collect::<String>());
    Finding { class, pattern, title, repro, occurrences: 1 }
}

fn merge(findings: Vec<Finding>) -> Vec<Finding> {
    let mut merged: BTreeMap<(FindingClass, String), Finding> = BTreeMap::new();
    for f in findings {
        merged
            .entry((f.class, f.pattern.clone()))
            .and_modify(|existing| existing.occurrences += f.occurrences)
            .or_insert(f);
    }
    let mut out: Vec<Finding> = merged.into_values().collect();
    out.sort_by(|a, b| b.occurrences.cmp(&a.occurrences).then_with(|| a.pattern.cmp(&b.pattern)));
    out
}

fn subcommand(command: &str) -> Option<String> {
    if SHELL_CHAINS.iter().any(|c| command.contains(c)) {
        return None;
    }
    let words = IRON_COMMAND.captures(command)?.get(1)?.as_str();
    let words: Vec<&str> = words.split_whitespace().take(MAX_SUBCOMMAND_WORDS).collect();
    Some(format!("iron {}", words.join(" ")))
}

fn content_blocks(value: &Value) -> impl Iterator<Item = &Value> {
    value.pointer("/message/content").and_then(Value::as_array).into_iter().flatten()
}

fn result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn error_message(text: &str) -> Option<String> {
    if let Some(captures) = JSON_ERROR.captures(text) {
        return Some(captures[1].replace("\\\"", "\""));
    }
    let index = text.find(PANIC_MARKER)?;
    Some(text[index..].lines().next().unwrap_or_default().to_owned())
}

fn transcript_findings(path: &Path) -> Vec<Finding> {
    let Ok(file) = File::open(path) else { return Vec::new() };
    let mut pending: HashMap<String, String> = HashMap::new();
    let mut found = Vec::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if let Some(hook) = IRON_HOOKS.iter().find(|h| line.contains(*h)) {
            found.extend(hook_finding(&line, hook));
        }
        let has_use = line.contains(TOOL_USE_MARKER) && line.contains("iron");
        let has_result = line.contains(TOOL_RESULT_MARKER) && !pending.is_empty();
        if !has_use && !has_result {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
        for block in content_blocks(&value) {
            let id = block.get("id").or_else(|| block.get("tool_use_id")).and_then(Value::as_str).unwrap_or_default();
            if block.get("name").and_then(Value::as_str) == Some(BASH_TOOL)
                && let Some(sub) = block.pointer("/input/command").and_then(Value::as_str).and_then(subcommand)
            {
                pending.insert(id.to_owned(), sub);
            } else if let Some(sub) = pending.remove(id)
                && let Some(message) = error_message(&result_text(block))
            {
                found.push(finding(FindingClass::CliError, normalize(&message), "iron CLI", sub));
            }
        }
    }
    found
}

fn hook_finding(line: &str, hook: &str) -> Option<Finding> {
    if !line.contains(ATTACHMENT_MARKER) {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    let attachment = value.get("attachment")?;
    let kind = attachment.get("type").and_then(Value::as_str)?;
    let failure = HOOK_FAILURES.iter().find(|(name, _)| *name == kind)?.1;
    if !attachment.get("command").and_then(Value::as_str).is_some_and(|c| c.contains(hook)) {
        return None;
    }
    let event = attachment.get("hookEvent").and_then(Value::as_str).unwrap_or_default();
    let detail = HOOK_DETAIL_FIELDS
        .iter()
        .find_map(|field| attachment.get(*field).and_then(Value::as_str))
        .map(|text| normalize(text.lines().next().unwrap_or_default()))
        .unwrap_or_default();
    let pattern = format!("{hook} {event} {failure} {detail}").trim().to_owned();
    Some(finding(FindingClass::HookError, pattern, "iron hook", format!("Claude Code {event} hook {hook}")))
}

fn base_class(base: &str) -> &'static str {
    if base.trim().is_empty() {
        NO_BASE
    } else if UPPER_IDENT.is_match(base.trim()) {
        ENV_BASE
    } else {
        IDENT_BASE
    }
}

fn fog_shape(extension: &str, method: &str, base: &str, depth: usize, external: bool) -> String {
    format!("{extension} {method} base={} depth={depth} external={external}", base_class(base))
}

fn fog_findings(graph_db: Option<&Path>) -> Result<Vec<Finding>> {
    let Some(path) = graph_db.filter(|p| p.exists()) else { return Ok(Vec::new()) };
    let Some(store) = GraphStore::open_readonly(path)? else { return Ok(Vec::new()) };
    let mut repos_by_shape: BTreeMap<String, (BTreeSet<String>, u32)> = BTreeMap::new();
    for call in store.unresolved_calls(None)? {
        let extension = Path::new(&call.file).extension().and_then(|e| e.to_str()).unwrap_or("none").to_owned();
        let depth = call.path_norm.split('/').filter(|s| !s.is_empty()).count();
        let shape = fog_shape(&extension, &format!("{:?}", call.method), &call.base_ref, depth, call.external);
        let entry = repos_by_shape.entry(shape).or_default();
        entry.0.insert(call.repo.clone());
        entry.1 += 1;
    }
    Ok(repos_by_shape
        .into_iter()
        .filter(|(_, (repos, _))| repos.len() >= MIN_FOG_REPOS)
        .map(|(shape, (_, count))| Finding {
            occurrences: count,
            ..finding(FindingClass::GraphFog, shape, "unresolved call shape", "iron memory graph fog".to_owned())
        })
        .collect())
}

fn promoted_findings(evolve_dir: &Path) -> Vec<Finding> {
    let Ok(raw) = fs::read_to_string(evolve_dir.join("trials.json")) else { return Vec::new() };
    let trials: Vec<Trial> = serde_json::from_str(&raw).unwrap_or_default();
    trials
        .into_iter()
        .filter(|t| t.status == TrialStatus::Promote)
        .filter(|t| crate::evolve::trial::lint(&t.text).is_ok() && !t.text.contains('/'))
        .map(|t| finding(FindingClass::PromotedRule, t.text.trim().to_owned(), PROMOTED_TITLE, "iron evolve trial list".to_owned()))
        .collect()
}

fn clean_default_findings(proposals_file: Option<&Path>) -> Vec<Finding> {
    let Some(raw) = proposals_file.and_then(|p| fs::read_to_string(p).ok()) else { return Vec::new() };
    let proposals: Vec<Proposal> = serde_json::from_str(&raw).unwrap_or_default();
    proposals
        .into_iter()
        .filter(|p| p.kind == ProposalKind::SkillHide && p.status == ProposalStatus::Accepted)
        .filter(|p| SHIPPED_SKILLS.contains(&p.target.as_str()))
        .map(|p| finding(FindingClass::CleanDefault, format!("shipped skill hidden as unused: {}", p.target), "default", "iron evolve clean".to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_transcript(root: &Path, lines: &[String]) {
        let dir = root.join("projects").join("-home-someone-Projects-secret-repo");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("s1.jsonl"), lines.join("\n") + "\n").unwrap();
    }

    fn tool_use(id: &str, command: &str) -> String {
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":command}}]}}).to_string()
    }

    fn tool_result(id: &str, text: &str) -> String {
        serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"content":text}]}}).to_string()
    }

    fn sources<'a>(root: &'a Path, evolve: &'a Path, proposals: Option<&'a Path>) -> Sources<'a> {
        Sources { claude_root: root, evolve_dir: evolve, graph_db: None, proposals_file: proposals, since_days: 30 }
    }

    #[test]
    fn cli_errors_are_normalized_grouped_and_stripped_of_paths() {
        let dir = tempfile::tempdir().unwrap();
        write_transcript(dir.path(), &[
            tool_use("a", "iron memory graph refresh --repo secret-repo"),
            tool_result("a", r#"{"error":"cannot open /home/someone/.local/share/iron/graph.db: 13 locked"}"#),
            tool_use("b", "~/.local/bin/iron memory graph refresh"),
            tool_result("b", r#"{"error":"cannot open /tmp/x/graph.db: 99 locked"}"#),
            tool_use("c", "iron memory search foo"),
            tool_result("c", "ok"),
            tool_use("d", "iron memory search x; curl localhost/api"),
            tool_result("d", r#"{"error":"Customer Acme Corp not found"}"#),
            tool_use("e", "iron memory graph refresh"),
            tool_result("e", r#"{"error":"cannot open secret-repo/src/main.rs: 13 locked"}"#),
        ]);
        let found = detect(&sources(dir.path(), dir.path(), None)).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].class, FindingClass::CliError);
        assert_eq!(found[0].pattern, "cannot open <path>: <n> locked");
        assert_eq!(found[0].repro, "iron memory graph refresh");
        assert_eq!(found[0].occurrences, 3, "absolute and relative paths normalize alike; chained commands are skipped");
        let all = format!("{found:?}");
        assert!(!all.contains("someone") && !all.contains("secret-repo") && !all.contains("Acme"), "{all}");
    }

    #[test]
    fn panics_and_hook_errors_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let hook = serde_json::json!({"type":"attachment","attachment":{"type":"hook_non_blocking_error","hookEvent":"SessionStart","command":"bash /home/someone/.claude/hooks/iron/iron-evolve-start.sh","stderr":"line 4: /home/someone/bin/jq: command not found"}}).to_string();
        let prose = serde_json::json!({"type":"user","message":{"content":"the iron-evolve-start.sh hook error was about secret-repo"}}).to_string();
        let other = serde_json::json!({"type":"attachment","attachment":{"type":"hook_cancelled","hookEvent":"PreToolUse","command":"bash other-hook.sh"}}).to_string();
        write_transcript(dir.path(), &[tool_use("p", "iron mcp"), tool_result("p", "thread 'main' panicked at src/main.rs:12:5:\nboom"), hook, prose, other]);
        let found = detect(&sources(dir.path(), dir.path(), None)).unwrap();
        let classes: BTreeSet<FindingClass> = found.iter().map(|f| f.class).collect();
        assert_eq!(classes, BTreeSet::from([FindingClass::CliError, FindingClass::HookError]), "{found:?}");
        let hook_finding = found.iter().find(|f| f.class == FindingClass::HookError).unwrap();
        assert_eq!(hook_finding.pattern, "iron-evolve-start.sh SessionStart failed line <n>: <path>: command not found");
        assert_eq!(found.iter().filter(|f| f.class == FindingClass::HookError).count(), 1, "prose and other hooks are ignored");
    }

    #[test]
    fn promoted_rules_and_hidden_shipped_skills_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let trials = serde_json::json!([
            {"id":"t1","title":"x","text":"Name the exact files.","sha256":"s","status":"promote","created_at":0,"started_at":0,"ended_at":1},
            {"id":"t2","title":"y","text":"Other.","sha256":"s","status":"retire","created_at":0,"started_at":0,"ended_at":1}
        ]);
        fs::write(dir.path().join("trials.json"), trials.to_string()).unwrap();
        let proposal = |target: &str| serde_json::json!({"id":format!("skill_hide:{target}"),"kind":"skill_hide","target":target,"status":"accepted","sessions_observed":30,"window_days":30,"est_tokens_per_session":5,"created_at":"x","decided_at":"y","baseline_startup_median":null});
        let proposals = dir.path().join("evolve-proposals.json");
        fs::write(&proposals, serde_json::json!([proposal("iron-perf"), proposal("my-private-skill")]).to_string()).unwrap();
        let found = detect(&sources(dir.path(), dir.path(), Some(&proposals))).unwrap();
        let patterns: Vec<&str> = found.iter().map(|f| f.pattern.as_str()).collect();
        assert_eq!(patterns.len(), 2, "{patterns:?}");
        assert!(patterns.contains(&"Name the exact files."));
        assert!(patterns.contains(&"shipped skill hidden as unused: iron-perf"));
    }

    const SAMPLE_ENV_BASE: &str = "SHOP_API_URL";

    #[test]
    fn fog_shapes_hide_repo_specific_names() {
        assert_eq!(fog_shape("ts", "Get", SAMPLE_ENV_BASE, 3, false), "ts Get base=<ENV> depth=3 external=false");
        assert_eq!(fog_shape("rs", "Post", "self.client", 2, false), "rs Post base=<ident> depth=2 external=false");
        assert_eq!(fog_shape("ts", "Get", "", 1, true), "ts Get base=none depth=1 external=true");
    }
}
