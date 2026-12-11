pub mod architecture;
pub mod axum;
pub mod chunks;
pub mod contracts;
pub mod express;
pub mod hono;
pub mod memory;
pub mod nginx;
pub mod query;
pub mod resolve;
pub mod rust_client;
pub mod scan;
pub mod shared_pairs;
pub mod store;
pub mod suggest;
pub mod sync;
pub mod tests_select;
pub mod ts_client;
pub mod types;
pub mod web_client;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::aliases::{read_private_file, sibling_path, write_private_file_atomic};
use crate::intelligence::now_ms;

use self::nginx::NginxRoute;
use self::store::{CallRow, EdgeUpdateBatch, EndpointRow, GraphStore};
use self::sync::META_CONFIG_HASH;

pub use self::sync::TouchReport;
pub use self::types::{
    ChunkKind, Confidence, DEFAULT_MAX_BYTES, Direction, EXTRACTOR_VERSION, ExtractedCall,
    ExtractedChunk, ExtractedEndpoint, GraphConfig, HttpMethod, McpGraphRequest, PairVerifyState,
    PrefixState, RefreshStatus, ServiceConfig, Stack, StaleReason, TOUCH_MAX_BYTES,
};

const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_MCP_QUERY_BYTES: usize = 512;
const MAX_MCP_LIMIT: usize = 50;
const MAX_CONFIG_BACKUPS: usize = 5;
const CONFIG_FILE_NAME: &str = "system-graph.json";
const CONFIG_BACKUP_PREFIX: &str = "system-graph.json.bak.";
const LEARNING_LOG_NAME: &str = "graph-learning.jsonl";
const MISSING_GRAPH_MESSAGE: &str =
    "System graph not built yet. Add system-graph.json beside memory.db and run `iron memory graph refresh`.\n";

pub fn config_path(db: &Path) -> Option<PathBuf> {
    sibling_path(db, CONFIG_FILE_NAME)
}

pub fn graph_db_path(db: &Path) -> Option<PathBuf> {
    sibling_path(db, "graph.db")
}

pub fn learning_log_path(db: &Path) -> Option<PathBuf> {
    sibling_path(db, LEARNING_LOG_NAME)
}

pub fn load_config(db: &Path) -> Result<(GraphConfig, String)> {
    let path = config_path(db).context("system-graph requires a durable index path")?;
    let raw = read_private_file(&path, "system-graph config", MAX_CONFIG_BYTES)?;
    let parsed: GraphConfig = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in system-graph config {}", path.display()))?;
    let digest = format!("{:x}", Sha256::digest(raw.as_bytes()));
    Ok((parsed, digest))
}

pub fn save_config(db: &Path, config: &GraphConfig) -> Result<String> {
    let path = config_path(db).context("system-graph requires a durable index path")?;
    let payload = serde_json::to_string_pretty(config)? + "\n";
    write_private_file_atomic(&path, "system-graph config", &payload)?;
    Ok(format!("{:x}", Sha256::digest(payload.as_bytes())))
}

pub fn refresh(db: &Path) -> Result<Value> {
    let (config, config_hash) = load_config(db)?;
    let graph_db = graph_db_path(db).context("system-graph requires a durable index path")?;
    let mut report = sync::refresh_graph(&config, &config_hash, &graph_db)?;
    let imported = sync::import_shared_pairs(&config, &graph_db)?;
    if let Some(object) = report.as_object_mut() {
        object.insert("shared_pairs_applied".into(), json!(imported));
    }
    Ok(report)
}

pub fn touch(db: &Path, paths: &[PathBuf]) -> Result<TouchReport> {
    let (config, config_hash) = load_config(db)?;
    let graph_db = graph_db_path(db).context("system-graph requires a durable index path")?;
    let mut report = sync::touch_paths(&config, &config_hash, &graph_db, paths)?;
    append_touch_arch_violations(&mut report, paths);
    Ok(report)
}

fn append_touch_arch_violations(report: &mut TouchReport, paths: &[PathBuf]) {
    let mut by_repo: std::collections::BTreeMap<PathBuf, Vec<String>> =
        std::collections::BTreeMap::new();
    for p in paths {
        if let Some(root) = architecture::find_arch_repo_root(p) {
            let key = std::fs::canonicalize(&root).unwrap_or(root);
            by_repo
                .entry(key)
                .or_default()
                .push(p.to_string_lossy().into_owned());
        }
    }
    if by_repo.is_empty() {
        return;
    }

    let mut violations = Vec::new();
    for (repo_root, repo_files) in by_repo {
        if let Ok(arch_report) = architecture::check_repo_arch(&repo_root, &repo_files, true) {
            violations.extend(arch_report.violations);
        }
    }
    if violations.is_empty() {
        return;
    }

    if let Some(obj) = report.json_value.as_object_mut() {
        obj.insert("arch_violations".into(), json!(violations));
    }

    let existing = report.impact_text.trim_end();
    if existing.is_empty() {
        report.impact_text =
            architecture::format_compact_violations("[Iron Arch Guard]", &violations, TOUCH_MAX_BYTES);
    } else {
        let remaining = TOUCH_MAX_BYTES.saturating_sub(existing.len() + 1);
        if remaining >= 48 {
            let fitted =
                architecture::format_compact_violations("[Iron Arch Guard]", &violations, remaining);
            if !fitted.is_empty() {
                report.impact_text = format!("{existing}\n{fitted}");
            }
        } else {
            let arch_budget = TOUCH_MAX_BYTES / 2;
            let fitted = architecture::format_compact_violations(
                "[Iron Arch Guard]",
                &violations,
                arch_budget,
            );
            let impact_budget = TOUCH_MAX_BYTES.saturating_sub(fitted.len() + 1);
            let trimmed = crate::output::prefix(existing, impact_budget).trim_end();
            report.impact_text = if trimmed.is_empty() {
                fitted
            } else {
                format!("{trimmed}\n{fitted}")
            };
        }
    }
}

pub fn verify(db: &Path, repo: &str, sha: Option<&str>) -> Result<Value> {
    let (config, _) = load_config(db)?;
    let graph_db = graph_db_path(db).context("system-graph requires a durable index path")?;
    sync::verify_repo(&config, &graph_db, repo, sha)
}

pub fn run_suggest(db: &Path, apply: bool, safe: bool) -> Result<Value> {
    let graph_db = graph_db_path(db).context("system-graph requires a durable index path")?;
    if !apply {
        let (config, _) = load_config(db)?;
        let Some(store) = GraphStore::open_readonly(&graph_db)? else {
            bail!("{}", MISSING_GRAPH_MESSAGE.trim());
        };
        let (auto_env, nginx_routes, suggestions, fog_before) =
            load_suggestions(&store, &config)?;
        if safe {
            let outcome =
                compute_safe_outcome(&store, &config, &auto_env, &nginx_routes, &suggestions)?;
            let edges = store.counts()?.edges;
            return Ok(format_safe_suggest_json(false, edges, &outcome));
        }
        return Ok(format_suggest_json(false, fog_before, fog_before, &suggestions));
    }

    if !graph_db.exists() {
        bail!("{}", MISSING_GRAPH_MESSAGE.trim());
    }
    let _lock = store::lock_graph_file(&graph_db)?;
    let (mut config, _) = load_config(db)?;
    let mut store = GraphStore::open_writable(&graph_db)?;
    let (auto_env, nginx_routes, suggestions, fog_before) = load_suggestions(&store, &config)?;

    if safe {
        let outcome =
            compute_safe_outcome(&store, &config, &auto_env, &nginx_routes, &suggestions)?;
        let applied = !outcome.applied_rules.is_empty();
        if applied {
            let cfg_path = config_path(db).context("system-graph requires a durable index path")?;
            let log_path =
                learning_log_path(db).context("system-graph requires a durable index path")?;
            suggest::backup_config_keep_last(
                &cfg_path,
                CONFIG_BACKUP_PREFIX,
                MAX_CONFIG_BYTES,
                MAX_CONFIG_BACKUPS,
            )?;
            suggest::merge_suggestions(&mut config, &outcome.accepted);
            let new_hash = save_config(db, &config)?;
            apply_config_re_resolve(&mut store, &config, &auto_env, &nginx_routes, &new_hash)?;
            suggest::append_learning_log(&log_path, now_ms(), &outcome.applied_rules)?;
        }
        let edges = store.counts()?.edges;
        return Ok(format_safe_suggest_json(applied, edges, &outcome));
    }

    let merged = suggest::merge_suggestions(&mut config, &suggestions);
    if merged {
        let new_hash = save_config(db, &config)?;
        apply_config_re_resolve(&mut store, &config, &auto_env, &nginx_routes, &new_hash)?;
    }
    let fog_after = store.counts()?.fog;
    Ok(format_suggest_json(merged, fog_before, fog_after, &suggestions))
}

#[allow(clippy::type_complexity)]
fn load_suggestions(
    store: &GraphStore,
    config: &GraphConfig,
) -> Result<(
    std::collections::BTreeMap<String, String>,
    Vec<NginxRoute>,
    suggest::GraphSuggestions,
    usize,
)> {
    let active_repos = active_repo_set(config);
    let active_services = active_service_set(config);
    let auto_env = store.load_all_compose_env(&active_repos)?;
    let nginx_routes = store.load_all_nginx_routes(&active_services)?;
    let fog_before = store.counts()?.fog;
    let suggestions = suggest::compute_suggestions(store, config, &auto_env, &nginx_routes)?;
    Ok((auto_env, nginx_routes, suggestions, fog_before))
}

fn compute_safe_outcome(
    store: &GraphStore,
    config: &GraphConfig,
    auto_env: &std::collections::BTreeMap<String, String>,
    nginx_routes: &[NginxRoute],
    suggestions: &suggest::GraphSuggestions,
) -> Result<suggest::SafeFilterOutcome> {
    let services = store.load_all_services()?;
    let endpoints = store.load_all_endpoints()?;
    let calls = store.load_all_calls()?;
    Ok(suggest::filter_safe_suggestions(
        &make_resolve_inputs(config, auto_env, nginx_routes, &services, &endpoints, &calls),
        suggestions,
    ))
}

fn make_resolve_inputs<'a>(
    config: &'a GraphConfig,
    extra_env: &'a std::collections::BTreeMap<String, String>,
    nginx_routes: &'a [NginxRoute],
    services: &'a [store::ServiceRow],
    endpoints: &'a [EndpointRow],
    calls: &'a [CallRow],
) -> resolve::ResolveInputs<'a> {
    resolve::ResolveInputs {
        config,
        extra_env,
        nginx_routes,
        services,
        endpoints,
        calls,
    }
}

pub fn nightly_maintenance(db: &Path) -> Option<Value> {
    if !config_path(db).is_some_and(|p| p.exists()) {
        return None;
    }
    let refreshed = match refresh(db) {
        Ok(val) => val,
        Err(err) => {
            return Some(json!({
                "ok": false,
                "error": format!("{err:#}"),
            }));
        }
    };
    let suggested = match run_suggest(db, true, true) {
        Ok(val) => val,
        Err(err) => {
            return Some(json!({
                "ok": false,
                "scanned": refreshed["scanned"],
                "skipped": refreshed["skipped"],
                "endpoints": refreshed["endpoints"],
                "calls": refreshed["calls"],
                "edges": refreshed["edges"],
                "fog": refreshed["fog"],
                "suggest_error": format!("{err:#}"),
            }));
        }
    };
    Some(json!({
        "ok": true,
        "scanned": refreshed["scanned"],
        "skipped": refreshed["skipped"],
        "endpoints": refreshed["endpoints"],
        "calls": refreshed["calls"],
        "edges": suggested["edges"],
        "fog": suggested["fog_after"],
        "fog_before": suggested["fog_before"],
        "fog_after": suggested["fog_after"],
        "rules_applied": suggested["rules_applied"],
        "rejected": suggested["rejected"],
    }))
}

fn active_repo_set(config: &GraphConfig) -> HashSet<String> {
    config.services.values().map(|s| s.repo.clone()).collect()
}

fn active_service_set(config: &GraphConfig) -> HashSet<String> {
    config.services.keys().cloned().collect()
}

fn format_suggest_json(
    applied: bool,
    fog_before: usize,
    fog_after: usize,
    suggestions: &suggest::GraphSuggestions,
) -> Value {
    json!({
        "applied": applied,
        "fog_before": fog_before,
        "fog_after": fog_after,
        "prefixes": suggestions.prefixes,
        "env": suggestions.env,
        "external": suggestions.external,
    })
}

fn format_safe_suggest_json(
    applied: bool,
    edges: usize,
    outcome: &suggest::SafeFilterOutcome,
) -> Value {
    json!({
        "applied": applied,
        "safe": true,
        "edges": edges,
        "rules_applied": outcome.applied_rules.len(),
        "rejected": outcome.rejected,
        "fog_before": outcome.fog_before,
        "fog_after": outcome.fog_after,
        "prefixes": outcome.accepted.prefixes,
        "env": outcome.accepted.env,
        "external": outcome.accepted.external,
    })
}

fn apply_config_re_resolve(
    store: &mut GraphStore,
    config: &GraphConfig,
    auto_env: &std::collections::BTreeMap<String, String>,
    nginx_routes: &[NginxRoute],
    new_hash: &str,
) -> Result<()> {
    let now = now_ms();
    let tx = store.begin_write()?;
    tx.update_calls_external_flags(&config.external)?;
    let old_snaps = tx.snapshot_all_edges()?;
    let services = tx.load_all_services()?;
    let endpoints = tx.load_all_endpoints()?;
    let calls = tx.load_all_calls()?;
    let new_edges = resolve::resolve_edges(&make_resolve_inputs(
        config,
        auto_env,
        nginx_routes,
        &services,
        &endpoints,
        &calls,
    ));
    let calls_map: HashMap<i64, &CallRow> = calls.iter().map(|c| (c.id, c)).collect();
    let eps_map: HashMap<i64, &EndpointRow> = endpoints.iter().map(|e| (e.id, e)).collect();
    let empty_repos = HashSet::new();
    tx.apply_edge_updates(&EdgeUpdateBatch {
        full_replace: true,
        replace_call_ids: &[],
        old_snapshots: &old_snaps,
        new_edges: &new_edges,
        calls_by_id: &calls_map,
        eps_by_id: &eps_map,
        changed_repos: &empty_repos,
        now_ms: now,
    })?;
    tx.set_meta(META_CONFIG_HASH, new_hash)?;
    tx.commit()
}

fn with_readonly_graph(db: &Path, run: impl FnOnce(&GraphStore) -> Result<String>) -> Result<String> {
    let Some(store) = open_readonly_graph(db)? else {
        return Ok(MISSING_GRAPH_MESSAGE.to_owned());
    };
    run(&store)
}

pub fn query_who_calls(
    db: &Path,
    query: &str,
    repo: Option<&str>,
    limit: Option<usize>,
    max_bytes: usize,
) -> Result<String> {
    with_readonly_graph(db, |store| {
        query::who_calls(store, query, repo, limit, max_bytes, Some(db))
    })
}

pub fn query_impact(
    db: &Path,
    file: &Path,
    repo: Option<&str>,
    limit: Option<usize>,
    max_bytes: usize,
) -> Result<String> {
    with_readonly_graph(db, |store| {
        query::impact(store, file, repo, limit, max_bytes, Some(db))
    })
}

pub fn query_fog(
    db: &Path,
    repo: Option<&str>,
    limit: Option<usize>,
    max_bytes: usize,
) -> Result<String> {
    with_readonly_graph(db, |store| query::fog(store, repo, limit, max_bytes))
}

pub fn query_changes(
    db: &Path,
    since_days: u64,
    repo: Option<&str>,
    limit: Option<usize>,
    max_bytes: usize,
) -> Result<String> {
    with_readonly_graph(db, |store| {
        query::changes(store, since_days, repo, limit, max_bytes, now_ms())
    })
}

pub fn query_contracts(
    db: &Path,
    repo: Option<&str>,
    mismatches_only: bool,
    limit: Option<usize>,
    max_bytes: usize,
) -> Result<String> {
    with_readonly_graph(db, |store| {
        query::contracts(store, repo, mismatches_only, limit, max_bytes)
    })
}

pub fn query_unverified(
    db: &Path,
    repo: Option<&str>,
    limit: Option<usize>,
    max_bytes: usize,
) -> Result<String> {
    with_readonly_graph(db, |store| query::unverified(store, repo, limit, max_bytes))
}

pub fn query_stale_memories(
    db: &Path,
    repo: Option<&str>,
    limit: Option<usize>,
    max_bytes: usize,
) -> Result<String> {
    with_readonly_graph(db, |store| {
        query::stale_memories(store, db, repo, limit, max_bytes)
    })
}

pub fn query_mcp(db: &Path, req: McpGraphRequest) -> Result<Value> {
    if req.query.trim().is_empty() || req.query.len() > MAX_MCP_QUERY_BYTES {
        bail!("query must contain between 1 and {MAX_MCP_QUERY_BYTES} UTF-8 bytes");
    }
    if req.limit.is_some_and(|l| !(1..=MAX_MCP_LIMIT).contains(&l)) {
        bail!("limit must be between 1 and {MAX_MCP_LIMIT}");
    }
    let max_bytes = req.max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
    crate::output::validate_budget(max_bytes)?;
    let text = with_readonly_graph(db, |store| match req.direction {
        Direction::Callers => query::who_calls(
            store,
            &req.query,
            req.repo.as_deref(),
            req.limit,
            max_bytes,
            Some(db),
        ),
        Direction::Callees => {
            query::callees(store, &req.query, req.repo.as_deref(), req.limit, max_bytes)
        }
        Direction::Impact => query::impact(
            store,
            Path::new(&req.query),
            req.repo.as_deref(),
            req.limit,
            max_bytes,
            Some(db),
        ),
    })?;
    Ok(Value::String(text))
}

fn open_readonly_graph(db: &Path) -> Result<Option<GraphStore>> {
    let path = graph_db_path(db).context("system-graph requires a durable index path")?;
    GraphStore::open_readonly(&path)
}

fn resolve_repo_root(db: &Path, repo: Option<&str>, file_hints: &[PathBuf]) -> Result<PathBuf> {
    if let Some(name) = repo {
        let p = Path::new(name);
        if p.is_dir() {
            return Ok(p.to_path_buf());
        }
        if let Ok((cfg, _)) = load_config(db) {
            let candidate = cfg.repos_root.join(name);
            if candidate.is_dir() {
                return Ok(candidate);
            }
        }
        bail!("cannot resolve repository path `{name}`");
    }
    for hint in file_hints {
        if let Some(root) = architecture::find_arch_repo_root(hint) {
            return Ok(root);
        }
    }
    let cwd = std::env::current_dir().context("cannot determine current directory")?;
    let mut cur = cwd.as_path();
    loop {
        if cur.join(".git").exists()
            || cur
                .join(architecture::ARCH_DIR_NAME)
                .join(architecture::ARCH_CONFIG_FILE)
                .exists()
        {
            return Ok(cur.to_path_buf());
        }
        let Some(parent) = cur.parent() else {
            return Ok(cwd);
        };
        cur = parent;
    }
}

pub fn query_tests(
    db: &Path,
    files: &[PathBuf],
    repo: Option<&str>,
    as_json: bool,
) -> Result<String> {
    let repo_root = resolve_repo_root(db, repo, &[])?;
    let changed: Vec<String> = if files.is_empty() {
        tests_select::git_uncommitted_files(&repo_root)?
    } else {
        files
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    };
    let sel = tests_select::select_affected_tests(&repo_root, &changed)?;
    if as_json {
        crate::output::encode(&tests_select::format_test_selection_json(&sel))
    } else {
        Ok(tests_select::format_test_selection_text(&sel))
    }
}

pub fn query_arch(
    db: &Path,
    files: &[PathBuf],
    repo: Option<&str>,
    diff_only: bool,
    as_json: bool,
) -> Result<String> {
    let repo_root = resolve_repo_root(db, repo, files)?;
    let file_strs: Vec<String> = files
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let report = architecture::check_repo_arch(&repo_root, &file_strs, diff_only)?;
    if as_json {
        crate::output::encode(&architecture::format_arch_json(&report))
    } else {
        Ok(architecture::format_arch_text(&report))
    }
}

#[cfg(test)]
mod arch_wiring_tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    #[test]
    fn query_arch_and_touch_arch_budget_enforcement() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("memory.db");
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

        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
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

        // Add newly introduced domain -> infrastructure violation
        std::fs::write(
            &domain_file,
            "use crate::infrastructure::pg::PgPool;\npub struct Order;\n",
        )
        .unwrap();

        let text = query_arch(
            &db,
            std::slice::from_ref(&domain_file),
            None,
            true,
            false,
        )
        .unwrap();
        assert!(text.contains("src/domain/order.rs:1"), "text={text}");
        assert!(text.contains("[domain -> infrastructure]"), "text={text}");

        let json_str = query_arch(
            &db,
            std::slice::from_ref(&domain_file),
            Some(&repo.display().to_string()),
            true,
            true,
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["violation_count"], 1);
        assert_eq!(parsed["violations"][0]["target_layer"], "infrastructure");

        // Touch alert stays strictly under TOUCH_MAX_BYTES even when impact_text is already large.
        let mut report = TouchReport {
            impact_text: "x".repeat(TOUCH_MAX_BYTES - 10),
            json_value: json!({ "touched": 1 }),
        };
        append_touch_arch_violations(&mut report, std::slice::from_ref(&domain_file));
        assert!(
            report.impact_text.len() <= TOUCH_MAX_BYTES,
            "impact_text len {} exceeded TOUCH_MAX_BYTES {TOUCH_MAX_BYTES}",
            report.impact_text.len()
        );
        assert!(
            report.impact_text.contains("[Iron Arch Guard]"),
            "impact_text={}",
            report.impact_text
        );
        assert_eq!(
            report.json_value["arch_violations"].as_array().unwrap().len(),
            1
        );
    }
}
