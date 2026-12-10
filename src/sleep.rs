use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use crate::aliases;
use crate::drift;
use crate::graph;
use crate::intelligence::{Contradiction, build_review_queue, load_state, now_ms, save_state};
use crate::linker;
use crate::native::lock_native_writes;
use crate::semantic;
use crate::store::{Store, canonical_project_root};

const MAX_CONTRADICTIONS: usize = 30;
const MAX_ANCHOR_DF_FOR_CONFLICT: usize = 15;

const PROHIBITIVE_CUES: &[&str] = &[
    "never ",
    "do not ",
    "don't ",
    "avoid ",
    "deprecated",
    "replaced by",
    "instead of",
    "must not ",
    "forbid",
    "no longer ",
    "stop using",
];

const PRESCRIPTIVE_CUES: &[&str] = &[
    "always ",
    "must ",
    "use ",
    "prefer ",
    "require ",
    "enable ",
    "run ",
];

fn contains_word_cue(lower: &str, cues: &[&str]) -> bool {
    for cue in cues {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(cue) {
            let abs = search_from + rel;
            let at_boundary = abs == 0
                || lower[..abs]
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_alphanumeric() && c != '_');
            if at_boundary {
                return true;
            }
            search_from = abs + cue.len();
        }
    }
    false
}

fn has_prohibitive_polarity(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    contains_word_cue(&lower, PROHIBITIVE_CUES)
}

fn has_prescriptive_polarity(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    contains_word_cue(&lower, PRESCRIPTIVE_CUES)
}

fn anchor_match_needle(anchor: &str) -> &str {
    anchor
        .strip_prefix("sym:")
        .or_else(|| anchor.strip_prefix("file:"))
        .or_else(|| anchor.strip_prefix("path:"))
        .or_else(|| anchor.strip_prefix("code:"))
        .unwrap_or(anchor)
}

/// Extracts an anchor-local polarity window: every line mentioning `anchor` plus ±1
/// adjacent line within the same paragraph (never crossing blank lines or headings),
/// and `title` whenever `title` mentions `anchor`.
fn anchor_local_context(title: &str, content: &str, anchor: &str) -> String {
    let needle = anchor_match_needle(anchor).to_ascii_lowercase();
    if needle.is_empty() {
        return String::new();
    }
    let mut chunks = Vec::new();
    if title.to_ascii_lowercase().contains(&needle) {
        chunks.push(title);
    }
    let lines: Vec<&str> = content.lines().map(str::trim).collect();
    let mut picked = vec![false; lines.len()];
    let is_body_line = |l: &str| !l.is_empty() && !l.starts_with('#');
    for (idx, line) in lines.iter().enumerate() {
        if line.to_ascii_lowercase().contains(&needle) {
            if idx > 0 && is_body_line(line) && is_body_line(lines[idx - 1]) {
                picked[idx - 1] = true;
            }
            if !line.is_empty() {
                picked[idx] = true;
            }
            if idx + 1 < lines.len() && is_body_line(lines[idx + 1]) {
                picked[idx + 1] = true;
            }
        }
    }
    for (idx, keep) in picked.into_iter().enumerate() {
        if keep {
            chunks.push(lines[idx]);
        }
    }
    chunks.join("\n")
}

fn anchor_polarity(title: &str, content: &str, anchor: &str) -> (bool, bool) {
    let local = anchor_local_context(title, content, anchor);
    if local.is_empty() {
        return (false, false);
    }
    (
        has_prohibitive_polarity(&local),
        has_prescriptive_polarity(&local),
    )
}

pub fn detect_contradictions(store: &Store) -> Result<Vec<Contradiction>> {
    struct ActiveDoc {
        id: String,
        title: String,
        content: String,
        root: String,
        anchors: Vec<String>,
    }

    let mut docs = Vec::new();
    let mut superseded_pairs: HashSet<(String, String)> = HashSet::new();

    for source_type in ["markdown", "iron"] {
        for rec in store.list_records(source_type, &[])? {
            let sig = store.record_signal(&rec.id)?;
            if sig
                .as_ref()
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str)
                == Some("superseded")
            {
                if let Some(by) = sig
                    .as_ref()
                    .and_then(|v| v.get("superseded_by"))
                    .and_then(Value::as_str)
                {
                    superseded_pairs.insert((rec.id.clone(), by.to_owned()));
                    superseded_pairs.insert((by.to_owned(), rec.id.clone()));
                }
                continue;
            }
            let anchors = linker::extract_anchors(&rec.title, &rec.content);
            if anchors.is_empty() {
                continue;
            }
            docs.push(ActiveDoc {
                root: canonical_project_root(&rec.project),
                id: rec.id,
                title: rec.title,
                content: rec.content,
                anchors,
            });
        }
    }

    // Group by (canonical_root, anchor) for fast high-IDF conflict discovery
    let mut by_root_anchor: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (idx, doc) in docs.iter().enumerate() {
        for anchor in &doc.anchors {
            by_root_anchor
                .entry((doc.root.clone(), anchor.clone()))
                .or_default()
                .push(idx);
        }
    }

    let mut pair_anchors: BTreeMap<(usize, usize), Vec<String>> = BTreeMap::new();
    for ((_, anchor), indices) in &by_root_anchor {
        if indices.len() < 2 || indices.len() > MAX_ANCHOR_DF_FOR_CONFLICT {
            continue;
        }
        for i in 0..indices.len() {
            for j in (i + 1)..indices.len() {
                let a = indices[i].min(indices[j]);
                let b = indices[i].max(indices[j]);
                pair_anchors.entry((a, b)).or_default().push(anchor.clone());
            }
        }
    }

    let mut contradictions = Vec::new();
    for ((a_idx, b_idx), mut shared) in pair_anchors {
        let a = &docs[a_idx];
        let b = &docs[b_idx];
        if superseded_pairs.contains(&(a.id.clone(), b.id.clone())) {
            continue;
        }
        shared.sort();
        shared.dedup();

        // Evaluate opposing polarity locally around each shared anchor so multi-topic
        // docs neither false-positive across unrelated sections nor mask real conflicts.
        let conflicting: Vec<String> = shared
            .into_iter()
            .filter(|anchor| {
                let (a_proh, a_pres) = anchor_polarity(&a.title, &a.content, anchor);
                let (b_proh, b_pres) = anchor_polarity(&b.title, &b.content, anchor);
                (a_proh && b_pres && !b_proh) || (b_proh && a_pres && !a_proh)
            })
            .collect();
        if conflicting.is_empty() {
            continue;
        }
        let preview = conflicting
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        contradictions.push(Contradiction {
            a_id: a.id.clone(),
            a_title: a.title.clone(),
            b_id: b.id.clone(),
            b_title: b.title.clone(),
            project: a.root.clone(),
            shared_anchors: conflicting,
            reason: format!("Opposing directives sharing technical anchor(s): {preview}"),
        });
    }

    contradictions.sort_by(|x, y| {
        y.shared_anchors
            .len()
            .cmp(&x.shared_anchors.len())
            .then_with(|| x.a_id.cmp(&y.a_id))
    });
    contradictions.truncate(MAX_CONTRADICTIONS);
    Ok(contradictions)
}

pub fn run(db: &Path, repos_root: Option<&Path>) -> Result<Value> {
    ensure!(
        db != Path::new(":memory:"),
        "sleep consolidation requires a durable index path"
    );
    let started = now_ms();
    let _lock = lock_native_writes(db)?;
    let alias_map = aliases::load(db)?;
    let mut store = Store::open(db, true)?;

    let auto_links_built = store.rebuild_auto_links()?;
    let consolidated = store.consolidate(None, 3, 20)?;
    let consolidation_count = consolidated
        .get("clusters")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);

    let contradictions = detect_contradictions(&store)?;
    let (drift_entries, repo_audits) = if let Some(root) = repos_root {
        drift::audit_repos_root(&store, &alias_map, root)?
    } else {
        (BTreeMap::new(), Vec::new())
    };
    let semantic_records = semantic::rebuild_index(db, &store)?;

    let mut state = load_state(db)?;
    state.version = 1;
    state.sleep_ran_at = now_ms();
    state.consolidation_count = consolidation_count;
    state.semantic_records = semantic_records;
    state.contradictions = contradictions;
    if repos_root.is_some() {
        state.drift = drift_entries;
    }
    build_review_queue(&store, &mut state)?;
    save_state(db, &state)?;

    let graph_report = graph::nightly_maintenance(db);

    let mut summary = json!({
        "sleep_ran_at": state.sleep_ran_at,
        "elapsed_ms": (now_ms() - started).max(0),
        "auto_links_built": auto_links_built,
        "consolidation_candidates": state.consolidation_count,
        "contradictions_found": state.contradictions.len(),
        "drifted_records": state.drift.values().filter(|d| d.drifted).count(),
        "semantic_records_indexed": state.semantic_records,
        "review_queue_len": state.review_queue.len(),
        "repos_audited": repo_audits,
        "needs_review_flags": state.needs_review.len(),
    });
    if let Some(graph_val) = graph_report {
        summary["graph"] = graph_val;
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ImportBatch, MemoryRecord};
    use tempfile::TempDir;

    #[test]
    fn sleep_detects_contradictions_builds_semantic_index_and_populates_morning_queue() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("memory.db");
        let mut store = Store::open(&db, true).unwrap();
        store
            .apply(&ImportBatch {
                groups: vec!["seed".into()],
                records: vec![
                    MemoryRecord {
                        id: "rec_a".into(),
                        source_group: "seed".into(),
                        source_key: "a".into(),
                        source_type: "markdown".into(),
                        kind: "curated".into(),
                        project: "acme".into(),
                        title: "Use polling for order_status_sync".into(),
                        content: "Always use polling inside `order_status_sync` worker.".into(),
                        source_path: "/mem/a.md".into(),
                        updated_at: 1_700_000_000_000,
                        metadata: json!({}),
                    },
                    MemoryRecord {
                        id: "rec_b".into(),
                        source_group: "seed".into(),
                        source_key: "b".into(),
                        source_type: "iron".into(),
                        kind: "correction".into(),
                        project: "acme".into(),
                        title: "Stop polling order_status_sync".into(),
                        content: "Never use polling in `order_status_sync`; it is deprecated and replaced by SSE.".into(),
                        source_path: "native://iron/b".into(),
                        updated_at: 1_700_000_005_000,
                        metadata: json!({}),
                    },
                ],
                ..Default::default()
            })
            .unwrap();

        let summary = run(&db, None).unwrap();
        assert_eq!(summary["contradictions_found"], 1);
        assert_eq!(summary["semantic_records_indexed"], 2);
        assert!(summary["review_queue_len"].as_u64().unwrap() >= 1);

        let state = load_state(&db).unwrap();
        assert_eq!(state.contradictions.len(), 1);
        assert_eq!(state.review_queue[0].kind, "contradiction");
        assert!(summary.get("graph").is_none());
    }

    #[test]
    fn sleep_runs_graph_refresh_and_safe_suggest_and_survives_graph_errors() {
        use std::fs;
        use std::process::Command;

        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("memory.db");
        let _store = Store::open(&db, true).unwrap();

        let repos_root = tmp.path().join("repos");
        let prov_repo = repos_root.join("core");
        let cli_repo = repos_root.join("client");
        fs::create_dir_all(prov_repo.join("src")).unwrap();
        fs::create_dir_all(cli_repo.join("src")).unwrap();

        fs::write(
            prov_repo.join("src/main.rs"),
            "fn app() -> Router { Router::new().route(\"/api/catalog/v1/brands\", get(list_brands)) }\n",
        )
        .unwrap();
        fs::write(
            cli_repo.join("src/client.rs"),
            "async fn load(c: &reqwest::Client, base_url: &str) { let _ = c.get(format!(\"{base_url}/v1/brands\")).send().await; }\n",
        )
        .unwrap();

        for repo in [&prov_repo, &cli_repo] {
            let run_git = |args: &[&str]| {
                assert!(Command::new("git").arg("-C").arg(repo).args(args).status().unwrap().success());
            };
            run_git(&["init", "-q"]);
            run_git(&["config", "user.email", "t@t.local"]);
            run_git(&["config", "user.name", "t"]);
            run_git(&["add", "."]);
            run_git(&["commit", "-q", "-m", "init"]);
        }

        let mut services = BTreeMap::new();
        for (name, repo, entry) in [
            ("core-api", "core", Some("src/main.rs")),
            ("client-api", "client", None),
        ] {
            services.insert(
                name.to_owned(),
                graph::ServiceConfig {
                    repo: repo.to_owned(),
                    root: String::new(),
                    stack: graph::Stack::Axum,
                    entry: entry.map(str::to_owned),
                    client: None,
                    base: None,
                    base_prefix: None,
                },
            );
        }
        graph::save_config(&db, &graph::GraphConfig::with_services(repos_root, services)).unwrap();
        let cfg_path = graph::config_path(&db).unwrap();

        let summary = run(&db, None).unwrap();
        assert_eq!(summary["graph"]["ok"], true, "graph={}", summary["graph"]);
        assert_eq!(summary["graph"]["edges"], 1, "graph={}", summary["graph"]);
        assert_eq!(summary["graph"]["rules_applied"], 1, "graph={}", summary["graph"]);
        assert_eq!(summary["graph"]["fog_before"], 1);
        assert_eq!(summary["graph"]["fog_after"], 0);
        let log = fs::read_to_string(tmp.path().join("graph-learning.jsonl")).unwrap();
        assert!(log.contains("\"fog_before\":1"));
        assert!(log.contains("\"fog_after\":0"));

        fs::write(&cfg_path, "{ invalid json").unwrap();
        let recovered = run(&db, None).unwrap();
        assert_eq!(recovered["graph"]["ok"], false);
        assert!(recovered["graph"]["error"].as_str().is_some());
    }

    #[test]
    fn anchor_local_contradictions_ignore_unrelated_sections_and_catch_multi_topic_conflicts() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("memory.db");
        let mut store = Store::open(&db, true).unwrap();
        store
            .apply(&ImportBatch {
                groups: vec!["seed".into()],
                records: vec![
                    // Multi-topic doc: prohibits legacy_foo in §1, prescribes invoice_sync_worker in §2
                    MemoryRecord {
                        id: "rec_multi".into(),
                        source_group: "seed".into(),
                        source_key: "m".into(),
                        source_type: "markdown".into(),
                        kind: "curated".into(),
                        project: "acme".into(),
                        title: "Backend rules".into(),
                        content: "## Legacy\nNever use `legacy_foo`.\n\n## Billing\nAlways run `invoice_sync_worker` on startup.\n\n## Metrics\nRecord `shared_neutral_metric` once per minute.\n".into(),
                        source_path: "/mem/m.md".into(),
                        updated_at: 1_700_000_000_000,
                        metadata: json!({}),
                    },
                    // Contradicts invoice_sync_worker specifically
                    MemoryRecord {
                        id: "rec_conflict".into(),
                        source_group: "seed".into(),
                        source_key: "c".into(),
                        source_type: "iron".into(),
                        kind: "correction".into(),
                        project: "acme".into(),
                        title: "Disable invoice_sync_worker".into(),
                        content: "Never run `invoice_sync_worker` on startup; it is deprecated.".into(),
                        source_path: "native://iron/c".into(),
                        updated_at: 1_700_000_005_000,
                        metadata: json!({}),
                    },
                    // Shares only shared_neutral_metric neutrally, while prescribing an unrelated thing
                    MemoryRecord {
                        id: "rec_unrelated".into(),
                        source_group: "seed".into(),
                        source_key: "u".into(),
                        source_type: "markdown".into(),
                        kind: "curated".into(),
                        project: "acme".into(),
                        title: "Observability notes".into(),
                        content: "## Alerts\nAlways enable pager alerts.\n\n## Telemetry\n`shared_neutral_metric` is exported as a gauge.\n".into(),
                        source_path: "/mem/u.md".into(),
                        updated_at: 1_700_000_006_000,
                        metadata: json!({}),
                    },
                ],
                ..Default::default()
            })
            .unwrap();

        let conflicts = detect_contradictions(&store).unwrap();
        assert_eq!(conflicts.len(), 1, "conflicts={conflicts:?}");
        assert_eq!(conflicts[0].shared_anchors, vec!["sym:invoice_sync_worker"]);
        let ids = [conflicts[0].a_id.as_str(), conflicts[0].b_id.as_str()];
        assert!(ids.contains(&"rec_multi") && ids.contains(&"rec_conflict"));

        // Heading boundary regression: anchor on a `##` heading directly after a prohibitive line
        // must NOT pull the previous section's line backward across the heading.
        let heading_doc = "## Legacy\nNever use `legacy_foo`.\n## invoice_sync_worker\nAlways run it on startup.\n";
        let (proh, pres) = anchor_polarity("Rules", heading_doc, "sym:invoice_sync_worker");
        assert!(!proh && pres, "heading crossed backward: proh={proh} pres={pres}");
    }
}
