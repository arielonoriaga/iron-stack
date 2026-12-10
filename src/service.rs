use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::{
    intelligence::{self, now_ms},
    model::{SearchHit, SearchOptions},
    output, semantic,
    store::{HISTORY_SOURCE_TYPE, Store, extract_best_section, extract_named_section},
};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const RRF_K: f64 = 60.0;
const NINETY_DAYS_MS: i64 = 90 * 86_400 * 1_000;
const COVERAGE_WINDOW_LINES: usize = 6;
const COVERAGE_WINDOW_STEP: usize = 3;

fn normalized_query_terms(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    for tok in semantic::split_identifier_tokens(query) {
        let norm = semantic::normalize_term(&tok);
        if norm.len() < 2 || semantic::is_stopword(&norm) {
            continue;
        }
        if seen.insert(norm.clone()) {
            terms.push(norm);
        }
    }
    terms
}

fn line_terms(line: &str) -> Vec<String> {
    semantic::split_identifier_tokens(line)
        .into_iter()
        .map(|t| semantic::normalize_term(&t))
        .filter(|t| t.len() >= 2 && !semantic::is_stopword(t))
        .collect()
}

/// Computes peak localized query-term coverage in `[0.0, 1.0]` across `title` and
/// 6-non-empty-line sliding windows (step 3, reset on Markdown `#` headings) using
/// a `u128` bitmask fast path (falling back to a reference `Vec<bool>` when > 128 terms).
/// Returns `None` for single-term queries where localized co-occurrence is vacuous.
pub fn window_section_coverage(title: &str, content: &str, query: &str) -> Option<f64> {
    let q_terms = normalized_query_terms(query);
    if q_terms.len() < 2 {
        return None;
    }
    if q_terms.len() <= 128 {
        Some(window_section_coverage_u128(title, content, &q_terms))
    } else {
        Some(window_section_coverage_slow(title, content, &q_terms))
    }
}

fn window_section_coverage_u128(title: &str, content: &str, q_terms: &[String]) -> f64 {
    let total = q_terms.len() as f64;
    let term_bits: HashMap<&str, u128> = q_terms
        .iter()
        .enumerate()
        .map(|(i, t)| (t.as_str(), 1u128 << i))
        .collect();
    let mut stem_bits: HashMap<String, u128> = HashMap::new();
    for (i, q) in q_terms.iter().enumerate() {
        if q.len() >= 4 {
            *stem_bits.entry(semantic::stem_word(q)).or_insert(0) |= 1u128 << i;
        }
    }
    let mut memo: HashMap<String, u128> = HashMap::new();
    let mut mask_of = |line: &str| -> u128 {
        let mut mask = 0u128;
        for tok in line_terms(line) {
            if let Some(&cached) = memo.get(&tok) {
                mask |= cached;
            } else {
                let mut bit = term_bits.get(tok.as_str()).copied().unwrap_or(0);
                if tok.len() >= 4 {
                    let stem = semantic::stem_word(&tok);
                    if let Some(&sbit) = stem_bits.get(&stem) {
                        bit |= sbit;
                    }
                }
                memo.insert(tok, bit);
                mask |= bit;
            }
        }
        mask
    };

    let mut best_bits = mask_of(title).count_ones();
    let mut section_masks: Vec<u128> = Vec::new();
    let flush_section = |masks: &mut Vec<u128>, best: &mut u32| {
        if masks.is_empty() {
            return;
        }
        if masks.len() <= COVERAGE_WINDOW_LINES {
            let combined = masks.iter().fold(0u128, |acc, &m| acc | m);
            *best = (*best).max(combined.count_ones());
        } else {
            let mut start = 0usize;
            while start < masks.len() {
                let end = (start + COVERAGE_WINDOW_LINES).min(masks.len());
                let combined = masks[start..end].iter().fold(0u128, |acc, &m| acc | m);
                *best = (*best).max(combined.count_ones());
                if end == masks.len() {
                    break;
                }
                start += COVERAGE_WINDOW_STEP;
            }
        }
        masks.clear();
    };

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            flush_section(&mut section_masks, &mut best_bits);
            section_masks.push(mask_of(trimmed));
        } else {
            section_masks.push(mask_of(trimmed));
        }
    }
    flush_section(&mut section_masks, &mut best_bits);
    (best_bits as f64 / total).clamp(0.0, 1.0)
}

fn window_section_coverage_slow(title: &str, content: &str, q_terms: &[String]) -> f64 {
    let total = q_terms.len();
    let q_stems: Vec<String> = q_terms.iter().map(|q| semantic::stem_word(q)).collect();
    let eval_slice = |lines: &[&str]| -> usize {
        let mut matched = vec![false; total];
        for line in lines {
            for tok in line_terms(line) {
                let stem = semantic::stem_word(&tok);
                for (idx, q) in q_terms.iter().enumerate() {
                    if !matched[idx]
                        && (tok == *q || (tok.len() >= 4 && q.len() >= 4 && stem == q_stems[idx]))
                    {
                        matched[idx] = true;
                    }
                }
            }
        }
        matched.into_iter().filter(|&b| b).count()
    };

    let mut best = eval_slice(&[title]);
    let mut section: Vec<&str> = Vec::new();
    let flush = |sec: &mut Vec<&str>, best: &mut usize| {
        if sec.is_empty() {
            return;
        }
        if sec.len() <= COVERAGE_WINDOW_LINES {
            *best = (*best).max(eval_slice(sec));
        } else {
            let mut start = 0usize;
            while start < sec.len() {
                let end = (start + COVERAGE_WINDOW_LINES).min(sec.len());
                *best = (*best).max(eval_slice(&sec[start..end]));
                if end == sec.len() {
                    break;
                }
                start += COVERAGE_WINDOW_STEP;
            }
        }
        sec.clear();
    };

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            flush(&mut section, &mut best);
        }
        section.push(trimmed);
    }
    flush(&mut section, &mut best);
    (best as f64 / total as f64).clamp(0.0, 1.0)
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    pub query: String,
    pub project: Option<String>,
    #[serde(default)]
    pub strict_project: bool,
    pub limit: Option<usize>,
    pub max_bytes: Option<usize>,
    pub role: Option<String>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetRequest {
    pub id: String,
    #[serde(default)]
    pub offset: usize,
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub section: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelatedRequest {
    pub id: String,
    pub relation: Option<String>,
    pub limit: Option<usize>,
    pub max_bytes: Option<usize>,
}

fn limit(value: Option<usize>) -> Result<usize> {
    let value = value.unwrap_or(10);
    if !(1..=50).contains(&value) {
        bail!("limit must be between 1 and 50");
    }
    Ok(value)
}

fn identifier(id: &str) -> Result<()> {
    if id.len() > 128
        || id.is_empty()
        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        bail!("invalid memory ID");
    }
    Ok(())
}

pub fn search(store: &Store, req: SearchRequest) -> Result<Value> {
    search_with_archive(store, None, req)
}

pub fn search_with_archive(
    store: &Store,
    db_path: Option<&Path>,
    req: SearchRequest,
) -> Result<Value> {
    if req.query.trim().is_empty() || req.query.len() > 2048 {
        bail!("query must contain between 1 and 2048 UTF-8 bytes");
    }
    if req.project.as_ref().is_some_and(|p| p.is_empty() || p.len() > 256) {
        bail!("project must contain between 1 and 256 UTF-8 bytes");
    }
    if req.strict_project && req.project.is_none() {
        bail!("strict_project requires a project or repository scope");
    }
    if req
        .role
        .as_ref()
        .is_some_and(|r| !matches!(r.as_str(), "developer" | "reviewer" | "verifier"))
    {
        bail!("role must be developer, reviewer, or verifier");
    }
    let budget = req.max_bytes.unwrap_or(output::DEFAULT_BUDGET);
    output::validate_budget(budget)?;
    let req = if let Some(db) = db_path {
        let alias_map = crate::aliases::load(db).unwrap_or_default();
        SearchRequest {
            project: req.project.map(|p| crate::aliases::resolve(&alias_map, &p)),
            ..req
        }
    } else {
        req
    };
    let requested = limit(req.limit)?;
    let source = req.source.as_deref().unwrap_or("all");
    if req.role.as_deref() == Some("reviewer") && matches!(source, "history" | "native" | "archive") {
        bail!("reviewer context excludes history, archive, and native notes; use source all or curated");
    }
    if source == "archive" {
        let Some(archive_path) = db_path.map(|p| p.with_file_name("archive.db")) else {
            return output::items(Vec::new(), budget);
        };
        if !archive_path.is_file() {
            return output::items(Vec::new(), budget);
        }
        let archive_store = Store::open(&archive_path, false)?;
        let hits = archive_store.search(
            &req.query,
            &SearchOptions {
                project: req.project,
                include_global: !req.strict_project,
                kinds: Vec::new(),
                source_types: Vec::new(),
                exclude_superseded: false,
                limit: requested,
            },
        )?;
        let values = hits
            .into_iter()
            .map(|mut hit| {
                hit.title = output::prefix(&hit.title, 200).to_owned();
                hit.snippet = output::prefix(&hit.snippet, 480).to_owned();
                serde_json::to_value(hit)
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        return output::items(values, budget);
    }

    let source_types = match source {
        "all" => Vec::new(),
        "curated" => vec!["markdown".to_owned(), "iron".to_owned()],
        "history" => vec![HISTORY_SOURCE_TYPE.to_owned()],
        "native" => vec!["iron".to_owned()],
        _ => bail!("source must be all, curated, history, native, or archive"),
    };
    let effective_source_types = if req.role.as_deref() == Some("reviewer") {
        vec!["markdown".to_owned()]
    } else {
        source_types
    };
    let search_opts = SearchOptions {
        project: req.project.clone(),
        include_global: !req.strict_project,
        kinds: Vec::new(),
        source_types: effective_source_types.clone(),
        exclude_superseded: false,
        limit: requested,
    };

    let fts_hits = store.search(&req.query, &search_opts)?;
    let mut fused: HashMap<String, SearchHit> = HashMap::new();
    let mut fts_ranks: HashMap<String, usize> = HashMap::new();
    let mut max_fts_score: f64 = 1.0;

    for (idx, mut hit) in fts_hits.iter().cloned().enumerate() {
        // Apply localized 6-line sliding-window section coverage (cobertura^2) on curated
        // hits for multi-term queries so focused notes beat giant docs with scattered terms.
        if matches!(hit.source_type.as_str(), "markdown" | "iron")
            && let Ok(Some(rec)) = store.get(&hit.id)
            && let Some(cov) = window_section_coverage(&rec.title, &rec.content, &req.query)
        {
            hit.score *= 0.25 + 0.75 * cov * cov;
            if cov >= 0.8 {
                hit.evidence.push(format!("window:{cov:.2}"));
            }
        }
        if hit.score > max_fts_score {
            max_fts_score = hit.score;
        }
        fts_ranks.insert(hit.id.clone(), idx + 1);
        fused.insert(hit.id.clone(), hit);
    }

    // 1. Optional Hybrid Semantic RRF on curated records (strictly honoring role/project/source)
    let mut sem_ranks: HashMap<String, (usize, f32)> = HashMap::new();
    if let Some(db) = db_path
        && source != "history"
        && let Ok(sem_hits) = semantic::search_semantic(
            db,
            &req.query,
            search_opts.project.as_deref(),
            search_opts.include_global,
            &effective_source_types,
            requested.min(20),
        )
        && !sem_hits.is_empty()
    {
        let missing_ids: Vec<String> = sem_hits
            .iter()
            .filter(|(id, _)| !fused.contains_key(id))
            .map(|(id, _)| id.clone())
            .collect();
        let fetched = if missing_ids.is_empty() {
            HashMap::new()
        } else {
            store.fetch_hits_by_ids(&missing_ids, &search_opts)?
        };
        for (idx, (id, sim)) in sem_hits.into_iter().enumerate() {
            sem_ranks.insert(id.clone(), (idx + 1, sim));
            if !fused.contains_key(&id)
                && let Some(mut hit) = fetched.get(&id).cloned()
            {
                if let Ok(Some(rec)) = store.get(&id)
                    && let Some((_, sec_snip)) = extract_best_section(&rec.content, &req.query)
                {
                    hit.snippet = sec_snip;
                }
                hit.score *= sim as f64;
                hit.relation = Some("semantic_rrf".to_owned());
                hit.evidence = vec![format!("cosine:{sim:.2}")];
                fused.insert(id, hit);
            }
        }
    }

    // 2. 1-Hop Graph Expansion from top FTS hits (respecting exact role & scope filters)
    if !fts_hits.is_empty() && fused.len() < requested.saturating_mul(2) {
        let graph_budget = requested.min(4);
        if let Ok(neighbors) = store.expand_graph_neighbors(&fts_hits, &search_opts, graph_budget) {
            for nb in neighbors {
                fused.entry(nb.id.clone()).or_insert(nb);
            }
        }
    }

    // 3. Apply Reciprocal Rank Fusion boost when both FTS and Semantic agree,
    //    plus deterministic Code-Drift (0.5x) & gentle Unverified Staleness (0.85x floor)
    let intel = db_path
        .and_then(|db| intelligence::load_state(db).ok())
        .unwrap_or_default();
    let all_ids: Vec<String> = fused.keys().cloned().collect();
    let stats_map = store.record_stats_map(&all_ids).unwrap_or_default();
    let now = now_ms();

    let max_sem_only_score = fused
        .iter()
        .filter(|(id, _)| !fts_ranks.contains_key(*id) && sem_ranks.contains_key(*id))
        .map(|(id, h)| {
            let rs = sem_ranks[id].0;
            h.score * (RRF_K / (RRF_K + rs as f64))
        })
        .fold(0.0f64, f64::max);
    let sem_cap = if !fts_hits.is_empty() && max_sem_only_score > max_fts_score * 0.78 {
        Some((max_fts_score * 0.78) / max_sem_only_score)
    } else {
        None
    };

    for (id, hit) in &mut fused {
        if let (Some(&rf), Some(&(rs, sim))) = (fts_ranks.get(id), sem_ranks.get(id)) {
            let rrf_lift =
                1.0 + 0.35 * ((RRF_K / (RRF_K + rf as f64)) + (RRF_K / (RRF_K + rs as f64))) * 0.5;
            hit.score *= rrf_lift;
            if hit.evidence.is_empty() {
                hit.evidence.push(format!("semantic:{sim:.2}"));
            }
        } else if let Some(&(rs, _)) = sem_ranks.get(id)
            && !fts_ranks.contains_key(id)
        {
            // Preserve exact cosine rank order; smoothly scale below FTS only when FTS matched.
            let raw_sem = hit.score * (RRF_K / (RRF_K + rs as f64));
            hit.score = match sem_cap {
                Some(factor) => raw_sem * factor,
                None => raw_sem,
            };
        }

        // Code-drift decay (0.5x) when cited repo paths vanished from HEAD
        if let Some(d) = intel.drift.get(id)
            && d.drifted
        {
            hit.score *= 0.5;
            hit.evidence.push("drifted:0.5x".to_owned());
        }

        // Gentle staleness decay (down to 0.85x after 90d idle) ONLY for unverified memories;
        // human-confirmed memories (confirm_count > 0) remain 1.0x evergreen.
        let (confirm_count, last_used_at) = stats_map.get(id).copied().unwrap_or((0, 0));
        if confirm_count == 0 {
            let last_touch = hit.updated_at.max(last_used_at);
            if last_touch > 0 && now > last_touch {
                let age_ms = now - last_touch;
                if age_ms > NINETY_DAYS_MS {
                    let excess = ((age_ms - NINETY_DAYS_MS) as f64 / NINETY_DAYS_MS as f64).min(1.0);
                    hit.score *= 1.0 - 0.15 * excess;
                }
            }
        }
    }

    let mut ranked: Vec<SearchHit> = fused.into_values().collect();
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    ranked.truncate(requested);

    let values = ranked
        .into_iter()
        .map(|mut hit| {
            hit.title = output::prefix(&hit.title, 200).to_owned();
            hit.snippet = output::prefix(&hit.snippet, 480).to_owned();
            serde_json::to_value(hit)
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    output::items(values, budget)
}

pub fn get(store: &Store, req: GetRequest) -> Result<Value> {
    get_with_archive(store, None, req)
}

pub fn get_with_archive(
    store: &Store,
    db_path: Option<&Path>,
    req: GetRequest,
) -> Result<Value> {
    identifier(&req.id)?;
    if req.section.as_ref().is_some_and(|s| s.len() > 256) {
        bail!("section heading query must not exceed 256 UTF-8 bytes");
    }
    let budget = req.max_bytes.unwrap_or(output::DEFAULT_BUDGET);
    output::validate_budget(budget)?;
    if let Some(record) = store.get(&req.id)? {
        let (content, matched_section) = if let Some(sec_q) = req.section.as_deref() {
            if let Some((heading, body)) = extract_named_section(&record.content, sec_q) {
                (body, Some(heading))
            } else {
                (record.content.clone(), None)
            }
        } else {
            (record.content.clone(), None)
        };
        let signal = store.record_signal(&req.id)?;
        let mut value = serde_json::to_value(record)?;
        value["found"] = json!(true);
        if let Some(heading) = matched_section {
            value["section"] = json!(heading);
        }
        if let Some(sig) = signal
            && sig.get("status").and_then(Value::as_str) == Some("superseded")
        {
            value["metadata"]["status"] = json!("superseded");
            if let Some(rep) = sig.get("superseded_by") {
                value["metadata"]["superseded_by"] = rep.clone();
            }
        }
        return output::body(value, &content, req.offset, budget);
    }
    if let Some(archive_path) = db_path.map(|p| p.with_file_name("archive.db"))
        && archive_path.is_file()
    {
        let archive_store = Store::open(&archive_path, false)?;
        if let Some(record) = archive_store.get(&req.id)? {
            let content = record.content.clone();
            let mut value = serde_json::to_value(record)?;
            value["found"] = json!(true);
            return output::body(value, &content, req.offset, budget);
        }
    }
    Ok(json!({"found": false, "id": req.id}))
}

pub fn related(store: &Store, req: RelatedRequest) -> Result<Value> {
    identifier(&req.id)?;
    let budget = req.max_bytes.unwrap_or(output::DEFAULT_BUDGET);
    output::validate_budget(budget)?;
    if req.relation.as_ref().is_some_and(|r| r.len() > 64) {
        bail!("relation is too long");
    }
    let hits = store.related(&req.id, req.relation.as_deref(), limit(req.limit)?)?;
    output::items(
        hits.into_iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()?,
        budget,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ImportBatch, MemoryRecord};
    use tempfile::TempDir;

    #[test]
    fn u128_window_coverage_matches_slow_reference_and_favors_localized_matches() {
        let query = "billing webhook retry deadlock";
        let q_terms = normalized_query_terms(query);
        let focused = "## Billing Webhooks\nAvoid deadlock on billing webhook retry workers by locking in ID order.\n";
        let scattered = "## Billing\nBilling invoices run hourly.\n\n## Webhooks\nWebhooks deliver JSON.\n\n## Retries\nRetry backoff uses jitter.\n\n## Concurrency\nDeadlock happens on advisory locks.\n";

        let fast_f = window_section_coverage_u128("Rule", focused, &q_terms);
        let slow_f = window_section_coverage_slow("Rule", focused, &q_terms);
        assert!((fast_f - slow_f).abs() < 1e-9, "fast={fast_f} slow={slow_f}");

        let fast_s = window_section_coverage_u128("Guide", scattered, &q_terms);
        let slow_s = window_section_coverage_slow("Guide", scattered, &q_terms);
        assert!((fast_s - slow_s).abs() < 1e-9, "fast={fast_s} slow={slow_s}");

        assert!(fast_f > 0.95, "focused should cover all terms: {fast_f}");
        assert!(fast_s <= 0.30, "scattered across sections should score low: {fast_s}");

        // Stem-overlapping query terms must score identically across fast u128 and slow paths
        for (sq, sdoc) in [
            ("billing billed", "billing"),
            ("billing billed", "bill"),
            ("retry retrying", "retry worker"),
        ] {
            let st = normalized_query_terms(sq);
            let f_val = window_section_coverage_u128("T", sdoc, &st);
            let s_val = window_section_coverage_slow("T", sdoc, &st);
            assert!(
                (f_val - s_val).abs() < 1e-9,
                "divergence on query={sq:?} doc={sdoc:?}: fast={f_val} slow={s_val}"
            );
        }

        // End-to-end search ranking proof: focused short rule beats sprawling multi-section doc
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("memory.db");
        let mut store = Store::open(&db, true).unwrap();
        let mut filler = String::new();
        for i in 0..25 {
            filler.push_str(&format!("Line {i}: unrelated operational prose filler.\n"));
        }
        let sprawling = format!(
            "## Billing\nBilling billing billing.\n{filler}\n## Webhooks\nWebhook webhook.\n{filler}\n## Retries\nRetry retry.\n{filler}\n## Locks\nDeadlock deadlock.\n"
        );
        store
            .apply(&ImportBatch {
                groups: vec!["seed".into()],
                records: vec![
                    MemoryRecord {
                        id: "rec_sprawling".into(),
                        source_group: "seed".into(),
                        source_key: "s".into(),
                        source_type: "markdown".into(),
                        kind: "curated".into(),
                        project: "acme".into(),
                        title: "Operations manual".into(),
                        content: sprawling,
                        source_path: "/mem/ops.md".into(),
                        updated_at: 1_700_000_000_000,
                        metadata: json!({}),
                    },
                    MemoryRecord {
                        id: "rec_focused".into(),
                        source_group: "seed".into(),
                        source_key: "f".into(),
                        source_type: "markdown".into(),
                        kind: "curated".into(),
                        project: "acme".into(),
                        title: "Worker rule".into(),
                        content: focused.to_owned(),
                        source_path: "/mem/rule.md".into(),
                        updated_at: 1_700_000_000_000,
                        metadata: json!({}),
                    },
                ],
                ..Default::default()
            })
            .unwrap();

        let res = search_with_archive(
            &store,
            Some(&db),
            SearchRequest {
                query: query.into(),
                project: Some("acme".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let items = res["results"].as_array().unwrap();
        assert_eq!(items[0]["id"], "rec_focused", "results={items:?}");
    }
}
