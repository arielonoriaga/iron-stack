use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::aliases::{read_private_file, sibling_path, write_private_file_atomic};
use crate::evolve::forecast;
use crate::output;

const CACHE_FILE: &str = "evolve-cost-cache.json";
const CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const SUBAGENT_DIR: &str = "subagents";
const SECONDS_PER_DAY: u64 = 86_400;
const TOP_PROJECTS: usize = 5;
const TREND_WEEKS: usize = 6;
const TOP_AGENTS: usize = 5;
const SCAN_VERSION: u32 = 6;
const LEDGER_MARKER: &str = "ledger.sh record";
const ASSISTANT_MARKER: &str = "\"type\":\"assistant\"";

static VERIFIED_RECORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"ledger\.sh record\s+\S+\s+\S+\s+\S+\s+verify\s+VERIFIED\b").expect("valid regex")
});
static EDIT_TOOL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""name"\s*:\s*"(?:Edit|Write|MultiEdit|NotebookEdit)""#).expect("valid regex")
});
static CORRECTION_CALL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"capture-correction\.sh\s+[A-Za-z]").expect("valid regex"));
static PUSHBACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(no\b|nop\b|te dije|no era|eso no|that's not|that is not|wrong|i said|not what)").expect("valid regex")
});
const META_SUFFIX: &str = ".meta.json";

static SKILL_LOADED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Base directory for this skill: [^\x22\\]*/skills/([A-Za-z0-9_.:-]+)").expect("valid regex"));
static SLASH_COMMAND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<command-name>/([A-Za-z0-9_.:-]+)</command-name>").expect("valid regex"));
static MCP_TOOL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""name"\s*:\s*"mcp__([A-Za-z0-9_-]+?)__"#).expect("valid regex"));

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CostWeights {
    pub input: f64,
    pub cache_write: f64,
    pub cache_read: f64,
    pub output: f64,
}

impl Default for CostWeights {
    fn default() -> Self {
        Self { input: 1.0, cache_write: 1.25, cache_read: 0.1, output: 5.0 }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TranscriptStats {
    pub session_id: String,
    pub project: String,
    pub subagent: bool,
    pub started: Option<String>,
    pub startup_load: u64,
    pub input: u64,
    pub cache_write: u64,
    pub cache_read: u64,
    pub output: u64,
    pub assistant_messages: u64,
    pub user_turns: u64,
    #[serde(default)]
    pub skill_listing_bytes: u64,
    #[serde(default)]
    pub skills_used: Vec<String>,
    #[serde(default)]
    pub mcp_servers_used: Vec<String>,
    #[serde(default)]
    pub agent_type: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub corrections: u64,
    #[serde(default)]
    pub pushbacks: u64,
    #[serde(default)]
    pub verify_rows: u64,
    #[serde(default)]
    pub verified_changes: u64,
    #[serde(default)]
    pub edit_tool_uses: u64,
}

impl TranscriptStats {
    pub fn weighted(&self, w: &CostWeights) -> f64 {
        self.input as f64 * w.input
            + self.cache_write as f64 * w.cache_write
            + self.cache_read as f64 * w.cache_read
            + self.output as f64 * w.output
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    #[serde(default)]
    version: u32,
    size: u64,
    mtime: u64,
    stats: TranscriptStats,
}

#[derive(Debug, Clone)]
struct TranscriptFile {
    path: PathBuf,
    project: String,
    session_id: String,
    subagent: bool,
    size: u64,
    mtime: u64,
}

pub struct CostQuery<'a> {
    pub claude_root: &'a Path,
    pub since_days: u64,
    pub project: Option<&'a str>,
    pub weights: CostWeights,
    pub utc_offset_secs: i64,
}

fn read_usage(value: &Value) -> Option<(u64, u64, u64, u64)> {
    let usage = value.pointer("/message/usage")?;
    let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
    Some((
        field("input_tokens"),
        field("cache_creation_input_tokens"),
        field("cache_read_input_tokens"),
        field("output_tokens"),
    ))
}

fn is_typed_user_prompt(value: &Value) -> bool {
    if value.get("type").and_then(Value::as_str) != Some("user") {
        return false;
    }
    if value.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    match value.pointer("/message/content") {
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Array(parts)) => parts
            .first()
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            == Some("text"),
        _ => false,
    }
}

pub fn scan_transcript(path: &Path, project: &str, session_id: &str, subagent: bool) -> Result<TranscriptStats> {
    let file = File::open(path).with_context(|| format!("cannot open transcript {}", path.display()))?;
    let mut stats = TranscriptStats {
        session_id: session_id.to_owned(),
        project: project.to_owned(),
        subagent,
        ..TranscriptStats::default()
    };
    let mut seen_messages: HashSet<String> = HashSet::new();
    let mut skills: BTreeSet<String> = BTreeSet::new();
    let mut servers: BTreeSet<String> = BTreeSet::new();
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { continue };
        collect_usage_markers(&line, &mut skills, &mut servers, &mut stats);
        let has_usage = line.contains("\"usage\"");
        let maybe_user = line.contains("\"type\":\"user\"");
        if !has_usage && !maybe_user && stats.started.is_some() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
        if stats.started.is_none()
            && let Some(ts) = value.get("timestamp").and_then(Value::as_str)
        {
            stats.started = Some(ts.to_owned());
        }
        if has_usage && let Some((input, write, read, out)) = read_usage(&value) {
            let message_id = value.pointer("/message/id").and_then(Value::as_str).unwrap_or_default();
            if !message_id.is_empty() && !seen_messages.insert(message_id.to_owned()) {
                continue;
            }
            if stats.assistant_messages == 0 {
                stats.startup_load = input + write + read;
            }
            stats.assistant_messages += 1;
            stats.input += input;
            stats.cache_write += write;
            stats.cache_read += read;
            stats.output += out;
        } else if maybe_user && is_typed_user_prompt(&value) {
            count_typed_prompt(&value, &mut stats);
        }
    }
    stats.skills_used = skills.into_iter().collect();
    stats.mcp_servers_used = servers.into_iter().collect();
    Ok(stats)
}

fn count_typed_prompt(value: &Value, stats: &mut TranscriptStats) {
    stats.user_turns += 1;
    if prompt_text(value).is_some_and(|text| PUSHBACK.is_match(text)) {
        stats.pushbacks += 1;
    }
}

fn prompt_text(value: &Value) -> Option<&str> {
    let content = value.pointer("/message/content")?;
    content.as_str().or_else(|| {
        content.as_array()?.iter().find_map(|block| block.get("text").and_then(Value::as_str))
    })
}

fn collect_usage_markers(line: &str, skills: &mut BTreeSet<String>, servers: &mut BTreeSet<String>, stats: &mut TranscriptStats) {
    if line.contains(ASSISTANT_MARKER) {
        stats.corrections += CORRECTION_CALL.find_iter(line).count() as u64;
        stats.verify_rows += line.matches(LEDGER_MARKER).count() as u64;
        stats.verified_changes += VERIFIED_RECORD.find_iter(line).count() as u64;
        stats.edit_tool_uses += EDIT_TOOL.find_iter(line).count() as u64;
    }
    if line.contains("Base directory for this skill") {
        skills.extend(SKILL_LOADED.captures_iter(line).map(|c| c[1].to_owned()));
    }
    if line.contains("<command-name>") {
        skills.extend(SLASH_COMMAND.captures_iter(line).map(|c| c[1].to_owned()));
    }
    if line.contains("mcp__") {
        servers.extend(MCP_TOOL.captures_iter(line).map(|c| c[1].to_owned()));
    }
    if line.contains("\"skill_listing\"")
        && let Ok(value) = serde_json::from_str::<Value>(line)
        && let Some(listing) = value.pointer("/attachment/content").and_then(Value::as_str)
    {
        stats.skill_listing_bytes = stats.skill_listing_bytes.max(listing.len() as u64);
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentMeta {
    agent_type: Option<String>,
    model: Option<String>,
}

fn read_agent_meta(transcript: &Path) -> AgentMeta {
    let meta_path = transcript.with_file_name(format!("{}{META_SUFFIX}", stem(transcript)));
    fs::read_to_string(meta_path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub(crate) fn transcript_paths(claude_root: &Path, since_days: u64) -> Vec<PathBuf> {
    let cutoff = now_secs().saturating_sub(since_days * SECONDS_PER_DAY);
    discover(claude_root, cutoff, None).into_iter().map(|f| f.path).collect()
}

fn file_times(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some((meta.len(), mtime))
}

fn jsonl_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("jsonl"))
        .collect()
}

fn stem(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn discover(claude_root: &Path, cutoff: u64, project_filter: Option<&str>) -> Vec<TranscriptFile> {
    let Ok(projects) = fs::read_dir(claude_root.join("projects")) else { return Vec::new() };
    let mut found = Vec::new();
    for project_dir in projects.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_dir()) {
        let project = project_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if project_filter.is_some_and(|f| !project.contains(f)) {
            continue;
        }
        let mut push = |path: PathBuf, session_id: String, subagent: bool| {
            if let Some((size, mtime)) = file_times(&path)
                && mtime >= cutoff
            {
                found.push(TranscriptFile { path, project: project.clone(), session_id, subagent, size, mtime });
            }
        };
        for path in jsonl_in(&project_dir) {
            let session = stem(&path);
            push(path, session, false);
        }
        if let Ok(sessions) = fs::read_dir(&project_dir) {
            for session_dir in sessions.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_dir()) {
                let session = session_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                for path in jsonl_in(&session_dir.join(SUBAGENT_DIR)) {
                    push(path, session.clone(), true);
                }
            }
        }
    }
    found
}

fn load_cache(path: &Path) -> HashMap<String, CacheEntry> {
    read_private_file(path, "evolve cost cache", CACHE_MAX_BYTES)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn scan_all(files: &[TranscriptFile], cache: &mut HashMap<String, CacheEntry>) -> (Vec<TranscriptStats>, usize) {
    let key = |f: &TranscriptFile| f.path.to_string_lossy().into_owned();
    let stale: Vec<&TranscriptFile> = files
        .iter()
        .filter(|f| cache.get(&key(f)).is_none_or(|c| c.version != SCAN_VERSION || c.size != f.size || c.mtime != f.mtime))
        .collect();
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).max(1);
    let chunk = stale.len().div_ceil(workers).max(1);
    let fresh: Vec<(String, CacheEntry)> = std::thread::scope(|scope| {
        let handles: Vec<_> = stale
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    part.iter()
                        .filter_map(|f| {
                            scan_transcript(&f.path, &f.project, &f.session_id, f.subagent)
                                .ok()
                                .map(|mut stats| {
                                    if f.subagent {
                                        let meta = read_agent_meta(&f.path);
                                        stats.agent_type = meta.agent_type;
                                        stats.model = meta.model;
                                    }
                                    (key(f), CacheEntry { version: SCAN_VERSION, size: f.size, mtime: f.mtime, stats })
                                })
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    let scanned = fresh.len();
    cache.extend(fresh);
    let stats = files.iter().filter_map(|f| cache.get(&key(f)).map(|c| c.stats.clone())).collect();
    (stats, scanned)
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((q * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1]
}

fn sorted(mut values: Vec<f64>) -> Vec<f64> {
    values.sort_by(f64::total_cmp);
    values
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

pub fn week_start(timestamp: &str) -> Option<String> {
    let date = timestamp.get(0..10)?;
    let mut parts = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, d) = (parts.next()??, parts.next()??, parts.next()??);
    let days = days_from_civil(y, m, d);
    let monday = days - (days + 3).rem_euclid(7);
    let (wy, wm, wd) = civil_from_days(monday);
    Some(format!("{wy:04}-{wm:02}-{wd:02}"))
}

struct SessionRow {
    project: String,
    started: Option<String>,
    startup_load: u64,
    own_cost: f64,
    subagent_cost: f64,
    user_turns: u64,
    skill_listing_bytes: u64,
}

fn group_sessions(stats: &[TranscriptStats], w: &CostWeights) -> Vec<SessionRow> {
    let mut sessions: BTreeMap<(String, String), SessionRow> = BTreeMap::new();
    for s in stats {
        let row = sessions.entry((s.project.clone(), s.session_id.clone())).or_insert_with(|| SessionRow {
            project: s.project.clone(),
            started: None,
            startup_load: 0,
            own_cost: 0.0,
            subagent_cost: 0.0,
            user_turns: 0,
            skill_listing_bytes: 0,
        });
        if s.subagent {
            row.subagent_cost += s.weighted(w);
        } else {
            row.own_cost += s.weighted(w);
            row.startup_load = s.startup_load;
            row.user_turns += s.user_turns;
            row.started = s.started.clone();
            row.skill_listing_bytes = s.skill_listing_bytes;
        }
    }
    sessions.into_values().filter(|r| r.startup_load > 0).collect()
}

const PROJECTS_MARKER: &str = "-Projects-";
const HOME_MARKER: &str = "-home-";

pub fn display_project(slug: &str) -> &str {
    if let Some(index) = slug.find(PROJECTS_MARKER) {
        return &slug[index + PROJECTS_MARKER.len()..];
    }
    slug.strip_prefix(HOME_MARKER)
        .and_then(|rest| rest.split_once('-').map(|(_, tail)| tail))
        .filter(|tail| !tail.is_empty())
        .unwrap_or(slug)
}

fn kilo(v: f64) -> String {
    if v >= 999_950.0 {
        format!("{:.1}M", v / 1_000_000.0)
    } else {
        format!("{:.1}k", v / 1_000.0)
    }
}

pub struct CollectedStats {
    pub transcripts: Vec<TranscriptStats>,
    pub files: usize,
    pub scanned: usize,
}

pub fn report(query: &CostQuery<'_>, cache_dir_db: &Path) -> Result<Value> {
    let collected = collect(query, cache_dir_db)?;
    let rows = group_sessions(&collected.transcripts, &query.weights);
    let mut value = summarize(&rows, query, collected.files, collected.scanned);
    let verified: u64 = collected.transcripts.iter().map(|t| t.verified_changes).sum();
    let total = value["weighted_total"].as_f64().unwrap_or(0.0);
    value["verified_changes"] = json!(verified);
    value["tokens_per_verified_change"] = json!(if verified > 0 { total / verified as f64 } else { 0.0 });
    value["subagents_by_type"] = agent_breakdown(&collected.transcripts, &query.weights);
    Ok(value)
}

fn agent_breakdown(stats: &[TranscriptStats], w: &CostWeights) -> Value {
    let mut by_type: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for s in stats.iter().filter(|s| s.subagent) {
        by_type.entry(s.agent_type.as_deref().unwrap_or("unknown")).or_default().push(s.weighted(w));
    }
    let total: f64 = by_type.values().flatten().sum();
    let mut rows: Vec<(&str, Vec<f64>)> = by_type.into_iter().map(|(k, v)| (k, sorted(v))).collect();
    rows.sort_by(|a, b| b.1.iter().sum::<f64>().total_cmp(&a.1.iter().sum::<f64>()));
    Value::Array(
        rows.into_iter()
            .take(TOP_AGENTS)
            .map(|(agent, costs)| {
                let sum: f64 = costs.iter().sum();
                json!({"agent": agent, "runs": costs.len(), "share": if total > 0.0 { sum / total } else { 0.0 }, "median_cost": percentile(&costs, 0.5)})
            })
            .collect(),
    )
}

pub fn collect(query: &CostQuery<'_>, cache_dir_db: &Path) -> Result<CollectedStats> {
    let cutoff = now_secs().saturating_sub(query.since_days * SECONDS_PER_DAY);
    let files = discover(query.claude_root, cutoff, query.project);
    let cache_path = sibling_path(cache_dir_db, CACHE_FILE);
    let mut cache = cache_path.as_deref().map(load_cache).unwrap_or_default();
    let (stats, scanned) = scan_all(&files, &mut cache);
    if let Some(path) = cache_path.as_deref()
        && scanned > 0
    {
        let live: HashMap<String, CacheEntry> = files
            .iter()
            .filter_map(|f| {
                let k = f.path.to_string_lossy().into_owned();
                cache.get(&k).cloned().map(|c| (k, c))
            })
            .collect();
        let mut retained = load_cache(path);
        retained.extend(live);
        write_private_file_atomic(path, "evolve cost cache", &serde_json::to_string(&retained)?)?;
    }
    Ok(CollectedStats { transcripts: stats, files: files.len(), scanned })
}

fn epoch_secs(iso: &str) -> Option<i64> {
    let date = iso.get(..10)?;
    let mut parts = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, d) = (parts.next()??, parts.next()??, parts.next()??);
    let time = iso.get(11..19)?;
    let mut hms = time.split(':').map(|p| p.parse::<i64>().ok());
    let (h, mi, s) = (hms.next()??, hms.next()??, hms.next()??);
    Some(days_from_civil(y, m, d) * SECONDS_PER_DAY as i64 + h * 3600 + mi * 60 + s)
}

fn local_day(iso: &str, offset_secs: i64) -> Option<String> {
    let local = epoch_secs(iso)? + offset_secs;
    let (y, m, d) = civil_from_days(local.div_euclid(SECONDS_PER_DAY as i64));
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

type DayAccumulator = (usize, u64, f64, Vec<f64>, Vec<f64>);

fn daily_points(rows: &[SessionRow], offset_secs: i64) -> Vec<forecast::DayPoint> {
    let mut days: BTreeMap<String, DayAccumulator> = BTreeMap::new();
    for r in rows {
        let Some(day) = r.started.as_deref().and_then(|s| local_day(s, offset_secs)) else { continue };
        let entry = days.entry(day).or_default();
        entry.0 += 1;
        entry.1 += r.user_turns;
        entry.2 += r.own_cost + r.subagent_cost;
        if r.startup_load > 0 {
            entry.3.push(r.startup_load as f64);
        }
        if r.user_turns > 0 {
            entry.4.push((r.own_cost + r.subagent_cost) / r.user_turns as f64);
        }
    }
    days.into_iter()
        .map(|(day, (sessions, turns, cost, loads, per_turn))| forecast::DayPoint {
            day,
            sessions,
            turns,
            cost,
            startup_median: percentile(&sorted(loads), 0.5),
            per_turn_median: percentile(&sorted(per_turn), 0.5),
        })
        .collect()
}

fn summarize(rows: &[SessionRow], query: &CostQuery<'_>, files: usize, scanned: usize) -> Value {
    let startup = sorted(rows.iter().map(|r| r.startup_load as f64).collect());
    let per_turn = sorted(
        rows.iter()
            .filter(|r| r.user_turns > 0)
            .map(|r| (r.own_cost + r.subagent_cost) / r.user_turns as f64)
            .collect(),
    );
    let daily = forecast::to_json(&daily_points(rows, query.utc_offset_secs));
    let listings = sorted(rows.iter().filter(|r| r.skill_listing_bytes > 0).map(|r| r.skill_listing_bytes as f64).collect());
    let total: f64 = rows.iter().map(|r| r.own_cost + r.subagent_cost).sum();
    let subagent: f64 = rows.iter().map(|r| r.subagent_cost).sum();
    let mut by_project: BTreeMap<&str, (f64, usize)> = BTreeMap::new();
    for r in rows {
        let entry = by_project.entry(r.project.as_str()).or_default();
        entry.0 += r.own_cost + r.subagent_cost;
        entry.1 += 1;
    }
    let mut projects: Vec<_> = by_project.into_iter().collect();
    projects.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
    let mut weeks: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for r in rows {
        if let Some(week) = r.started.as_deref().and_then(week_start) {
            weeks.entry(week).or_default().push(r.startup_load as f64);
        }
    }
    let trend: Vec<Value> = weeks
        .into_iter()
        .rev()
        .take(TREND_WEEKS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|(week, loads)| {
            let loads = sorted(loads);
            json!({"week": week, "sessions": loads.len(), "startup_median": percentile(&loads, 0.5)})
        })
        .collect();
    json!({
        "since_days": query.since_days,
        "transcripts": files,
        "transcripts_scanned": scanned,
        "sessions": rows.len(),
        "startup_load": {"median": percentile(&startup, 0.5), "p90": percentile(&startup, 0.9), "min": startup.first().copied().unwrap_or(0.0)},
        "cost_per_user_turn_median": percentile(&per_turn, 0.5),
        "skill_listing_bytes_median": percentile(&listings, 0.5),
        "weighted_total": total,
        "subagent_share": if total > 0.0 { subagent / total } else { 0.0 },
        "weights": {"input": query.weights.input, "cache_write": query.weights.cache_write, "cache_read": query.weights.cache_read, "output": query.weights.output},
        "weekly_startup": trend,
        "daily": daily["daily"],
        "projection": daily["projection"],
        "top_projects": projects.iter().take(TOP_PROJECTS).map(|(p, (cost, n))| json!({"project": p, "sessions": n, "share": if total > 0.0 { cost / total } else { 0.0 }})).collect::<Vec<_>>(),
    })
}

pub fn render_text(report: &Value, max_bytes: usize) -> String {
    let num = |ptr: &str| report.pointer(ptr).and_then(Value::as_f64).unwrap_or(0.0);
    let mut lines = vec![
        format!(
            "iron evolve cost · last {}d · {} sessions ({} transcripts, {} rescanned)",
            num("/since_days"),
            num("/sessions"),
            num("/transcripts"),
            num("/transcripts_scanned")
        ),
        format!(
            "startup load: median {} · p90 {} · min {} tokens",
            kilo(num("/startup_load/median")),
            kilo(num("/startup_load/p90")),
            kilo(num("/startup_load/min"))
        ),
        format!(
            "cost per user turn (weighted): median {} · subagents {:.0}% of cost · total {}",
            kilo(num("/cost_per_user_turn_median")),
            num("/subagent_share") * 100.0,
            kilo(num("/weighted_total"))
        ),
    ];
    let verified = num("/verified_changes");
    if verified > 0.0 {
        lines.push(format!(
            "verified changes: {} · ~{} weighted tokens per verified change",
            verified,
            kilo(num("/tokens_per_verified_change"))
        ));
    }
    let listing = num("/skill_listing_bytes_median");
    if listing > 0.0 {
        lines.push(format!("skills listing: median {} bytes per session (~{} tokens)", kilo(listing), kilo(listing / 4.0)));
    }
    if let Some(agents) = report.get("subagents_by_type").and_then(Value::as_array)
        && !agents.is_empty()
    {
        let top: Vec<String> = agents
            .iter()
            .map(|a| {
                format!(
                    "{} {:.0}% ({} runs, med {})",
                    a.get("agent").and_then(Value::as_str).unwrap_or("?"),
                    a.get("share").and_then(Value::as_f64).unwrap_or(0.0) * 100.0,
                    a.get("runs").and_then(Value::as_u64).unwrap_or(0),
                    kilo(a.get("median_cost").and_then(Value::as_f64).unwrap_or(0.0))
                )
            })
            .collect();
        lines.push(format!("subagents by type: {}", top.join(" · ")));
    }
    if let Some(weeks) = report.get("weekly_startup").and_then(Value::as_array)
        && !weeks.is_empty()
    {
        let trend: Vec<String> = weeks
            .iter()
            .map(|w| {
                let week = w.get("week").and_then(Value::as_str).unwrap_or("?");
                let median = w.get("startup_median").and_then(Value::as_f64).unwrap_or(0.0);
                format!("{} {}", week.get(5..).unwrap_or(week), kilo(median))
            })
            .collect();
        lines.push(format!("weekly startup median: {}", trend.join(" → ")));
    }
    if let Some(projects) = report.get("top_projects").and_then(Value::as_array) {
        let top: Vec<String> = projects
            .iter()
            .map(|p| {
                format!(
                    "{} {:.0}% ({})",
                    display_project(p.get("project").and_then(Value::as_str).unwrap_or("?")),
                    p.get("share").and_then(Value::as_f64).unwrap_or(0.0) * 100.0,
                    p.get("sessions").and_then(Value::as_u64).unwrap_or(0)
                )
            })
            .collect();
        lines.push(format!("top projects: {}", top.join(" · ")));
    }
    lines.extend(forecast::render(report, kilo));
    let text = lines.join("\n") + "\n";
    output::prefix(&text, max_bytes).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_land_on_their_local_day() {
        assert_eq!(local_day("2026-11-29T01:30:00.000Z", -3 * 3600).as_deref(), Some("2026-11-28"));
        assert_eq!(local_day("2026-11-29T01:30:00Z", 0).as_deref(), Some("2026-11-29"));
        assert_eq!(local_day("bad", 0), None);
    }

    #[test]
    fn only_verified_verify_records_count_as_changes() {
        let mut stats = TranscriptStats::default();
        let (mut skills, mut servers) = (BTreeSet::new(), BTreeSet::new());
        let line = |cmd: &str| format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","input":{{"command":"{cmd}"}}}}]}}}}"#);
        for cmd in [
            "~/.claude/hooks/verdicts/ledger.sh record /r feat/x HEAD verify VERIFIED all green",
            "~/.claude/hooks/verdicts/ledger.sh record /r feat/x HEAD review PASS",
            "~/.claude/hooks/verdicts/ledger.sh record /r feat/x HEAD verify NEEDS-FIXES",
            "rg VERIFIED ~/.claude/hooks/verdicts/ledger.sh",
        ] {
            collect_usage_markers(&line(cmd), &mut skills, &mut servers, &mut stats);
        }
        assert_eq!(stats.verified_changes, 1);
        assert_eq!(stats.verify_rows, 3);
    }

    #[test]
    fn only_real_correction_calls_count() {
        let mut stats = TranscriptStats::default();
        let (mut skills, mut servers) = (BTreeSet::new(), BTreeSet::new());
        let call = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","input":{"command":"bash ~/.claude/hooks/improve/capture-correction.sh scope \"note\""}}]}}"#;
        let read = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","input":{"command":"cat ~/.claude/hooks/improve/capture-correction.sh | head"}}]}}"#;
        collect_usage_markers(call, &mut skills, &mut servers, &mut stats);
        collect_usage_markers(read, &mut skills, &mut servers, &mut stats);
        assert_eq!(stats.corrections, 1);
    }

    fn line(v: Value) -> String {
        serde_json::to_string(&v).unwrap()
    }

    fn assistant(id: &str, input: u64, write: u64, read: u64, out: u64) -> String {
        line(json!({"type":"assistant","timestamp":"2026-11-26T10:00:00Z","message":{"id":id,"usage":{"input_tokens":input,"cache_creation_input_tokens":write,"cache_read_input_tokens":read,"output_tokens":out}}}))
    }

    fn write_transcript(path: &Path, lines: &[String]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, lines.join("\n") + "\n").unwrap();
    }

    #[test]
    fn counts_each_message_once_and_only_typed_prompts_as_turns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        write_transcript(&path, &[
            line(json!({"type":"user","timestamp":"2026-11-26T09:59:00Z","message":{"content":"hello"}})),
            assistant("m1", 2, 40_000, 0, 300),
            assistant("m1", 2, 40_000, 0, 300),
            line(json!({"type":"user","message":{"content":[{"type":"tool_result","content":"x"}]}})),
            line(json!({"type":"user","isMeta":true,"message":{"content":"injected"}})),
            assistant("m2", 1, 500, 40_000, 100),
            line(json!({"type":"user","message":{"content":[{"type":"text","text":"next"}]}})),
        ]);
        let s = scan_transcript(&path, "p", "s", false).unwrap();
        assert_eq!(s.assistant_messages, 2);
        assert_eq!(s.startup_load, 40_002);
        assert_eq!((s.input, s.cache_write, s.cache_read, s.output), (3, 40_500, 40_000, 400));
        assert_eq!(s.user_turns, 2);
        assert_eq!(s.started.as_deref(), Some("2026-11-26T09:59:00Z"));
    }

    #[test]
    fn report_attributes_subagents_to_parent_and_reuses_cache() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let db = state.path().join("memory.db");
        let project = root.path().join("projects/-home-u-shop");
        write_transcript(&project.join("s1.jsonl"), &[
            line(json!({"type":"user","timestamp":"2026-11-26T09:59:00Z","message":{"content":"go"}})),
            assistant("a", 0, 10_000, 0, 1_000),
        ]);
        write_transcript(&project.join("s1/subagents/agent-1.jsonl"), &[assistant("b", 0, 2_000, 0, 0)]);
        let query = CostQuery { claude_root: root.path(), since_days: 3650, project: None, weights: CostWeights::default(), utc_offset_secs: 0 };
        let first = report(&query, &db).unwrap();
        assert_eq!(first["sessions"], 1);
        assert_eq!(first["transcripts"], 2);
        assert_eq!(first["transcripts_scanned"], 2);
        let total = 10_000.0 * 1.25 + 1_000.0 * 5.0 + 2_000.0 * 1.25;
        assert!((first["weighted_total"].as_f64().unwrap() - total).abs() < 1e-6);
        assert!((first["subagent_share"].as_f64().unwrap() - 2_500.0 / total).abs() < 1e-9);
        assert_eq!(first["startup_load"]["median"], 10_000.0);
        let second = report(&query, &db).unwrap();
        assert_eq!(second["transcripts_scanned"], 0);
        assert_eq!(second["weighted_total"], first["weighted_total"]);
        let text = render_text(&second, 2_000);
        assert!(text.contains("1 sessions"), "{text}");
        assert!(text.contains("top projects: shop 100% (1)"), "{text}");
    }

    #[test]
    fn project_slugs_are_shown_without_the_home_prefix() {
        assert_eq!(display_project("-home-alex-Projects-shop-api"), "shop-api");
        assert_eq!(display_project("-home-alex--claude"), "-claude");
        assert_eq!(display_project("-home-alex"), "-home-alex");
        assert_eq!(display_project("custom"), "custom");
    }

    #[test]
    fn week_start_is_the_monday_of_the_iso_week() {
        assert_eq!(week_start("2026-11-28T10:00:00Z").as_deref(), Some("2026-11-23"));
        assert_eq!(week_start("2026-11-23T00:00:00Z").as_deref(), Some("2026-11-23"));
        assert_eq!(week_start("2026-01-01").as_deref(), Some("2025-12-29"));
        assert_eq!(week_start("bad"), None);
    }
}
