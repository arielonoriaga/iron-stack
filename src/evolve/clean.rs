use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::aliases::{read_private_file, sibling_path, write_private_file_atomic};
use crate::evolve::cost::{self, CostQuery, CostWeights, TranscriptStats};
use crate::evolve::model_advice;
use crate::output;

const PROPOSALS_FILE: &str = "evolve-proposals.json";
const PROPOSALS_MAX_BYTES: u64 = 4 * 1024 * 1024;
const SETTINGS_FILE: &str = "settings.json";
const SETTINGS_BACKUP: &str = "settings.json.iron-evolve-backup";
const SETTINGS_MAX_BYTES: u64 = 4 * 1024 * 1024;
const SKILL_OVERRIDES_KEY: &str = "skillOverrides";
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillVisibility {
    On,
    NameOnly,
    UserInvocableOnly,
    Off,
}

impl SkillVisibility {
    fn parse(raw: &str) -> Self {
        match raw {
            "name-only" => Self::NameOnly,
            "user-invocable-only" => Self::UserInvocableOnly,
            "off" => Self::Off,
            _ => Self::On,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::NameOnly => "name-only",
            Self::UserInvocableOnly => "user-invocable-only",
            Self::Off => "off",
        }
    }

    fn is_listed(self) -> bool {
        matches!(self, Self::On | Self::NameOnly)
    }
}

const HIDDEN_OVERRIDE: SkillVisibility = SkillVisibility::UserInvocableOnly;
const BYTES_PER_TOKEN: u64 = 4;
const LISTING_LINE_OVERHEAD: u64 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalKind {
    SkillHide,
    McpDisable,
    ModelDowngrade,
}

impl ProposalKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::SkillHide => "skill_hide",
            Self::McpDisable => "mcp_disable",
            Self::ModelDowngrade => "model_downgrade",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Pending,
    Accepted,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    pub kind: ProposalKind,
    pub target: String,
    pub status: ProposalStatus,
    pub sessions_observed: usize,
    pub window_days: u64,
    pub est_tokens_per_session: Option<u64>,
    pub created_at: String,
    pub decided_at: Option<String>,
    pub baseline_startup_median: Option<f64>,
    #[serde(default)]
    pub note: Option<String>,
}

pub struct CleanQuery<'a> {
    pub claude_root: &'a Path,
    pub claude_json: &'a Path,
    pub window_days: u64,
    pub min_sessions: usize,
}

struct Inventory {
    skills: BTreeMap<String, u64>,
    overrides: BTreeMap<String, String>,
    mcp_servers: BTreeSet<String>,
}

fn frontmatter_field(text: &str, field: &str) -> Option<String> {
    let body = text.strip_prefix("---")?;
    let end = body.find("\n---")?;
    body[..end].lines().find_map(|line| {
        line.strip_prefix(field)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(|v| v.trim().trim_matches('"').to_owned())
    })
}

fn skill_listing_tokens(name: &str, description: &str) -> u64 {
    (name.len() as u64 + description.len() as u64 + LISTING_LINE_OVERHEAD).div_ceil(BYTES_PER_TOKEN)
}

fn read_any_json(path: &Path) -> Option<Value> {
    fs::read_to_string(path).ok().and_then(|raw| serde_json::from_str(&raw).ok())
}

fn inventory(query: &CleanQuery<'_>) -> Inventory {
    let mut skills = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(query.claude_root.join("skills")) {
        for dir in entries.filter_map(|e| e.ok().map(|e| e.path())) {
            let Ok(text) = fs::read_to_string(dir.join("SKILL.md")) else { continue };
            let name = frontmatter_field(&text, "name")
                .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default();
            let description = frontmatter_field(&text, "description").unwrap_or_default();
            if !name.is_empty() {
                let tokens = skill_listing_tokens(&name, &description);
                skills.insert(name, tokens);
            }
        }
    }
    let overrides = read_any_json(&query.claude_root.join(SETTINGS_FILE))
        .and_then(|v| v.get(SKILL_OVERRIDES_KEY).cloned())
        .and_then(|v| serde_json::from_value::<BTreeMap<String, String>>(v).ok())
        .unwrap_or_default();
    let mut mcp_servers = BTreeSet::new();
    if let Some(config) = read_any_json(query.claude_json) {
        mcp_servers.extend(server_names(config.get(MCP_SERVERS_KEY)));
        if let Some(projects) = config.get(PROJECTS_KEY).and_then(Value::as_object) {
            for project in projects.values() {
                let disabled: BTreeSet<String> = server_names_list(project.get(DISABLED_MCP_KEY));
                mcp_servers.extend(server_names(project.get(MCP_SERVERS_KEY)).filter(|name| !disabled.contains(name)));
            }
        }
    }
    Inventory { skills, overrides, mcp_servers }
}

const MCP_SERVERS_KEY: &str = "mcpServers";
const PROJECTS_KEY: &str = "projects";
const DISABLED_MCP_KEY: &str = "disabledMcpServers";
const CLAUDE_JSON_BACKUP_SUFFIX: &str = ".iron-evolve-backup";
const PRIVATE_MODE: u32 = 0o600;

fn write_preserving_mode(original: &Path, target: &Path, body: &str) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mode = fs::metadata(original).map(|m| m.permissions().mode() & 0o777).unwrap_or(PRIVATE_MODE);
    let mut file = fs::OpenOptions::new().create(true).write(true).truncate(true).mode(PRIVATE_MODE).open(target)?;
    std::io::Write::write_all(&mut file, body.as_bytes())?;
    fs::set_permissions(target, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn replace_file(path: &Path, previous: &str, body: &str, backup: &Path) -> Result<()> {
    if !backup.exists() {
        write_preserving_mode(path, backup, previous).with_context(|| format!("cannot back up {}", path.display()))?;
    }
    let tmp = PathBuf::from(format!("{}.iron-evolve-{}", path.display(), std::process::id()));
    write_preserving_mode(path, &tmp, body)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

const AGENTS_DIR: &str = "agents";
const AGENT_EXTENSION: &str = "md";
const DOWNGRADE_MODEL: &str = "sonnet";
const MODEL_KEY: &str = "model:";
const FRONTMATTER: &str = "---";

fn with_model(text: &str, model: &str) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if lines.first().map(String::as_str) != Some(FRONTMATTER) {
        return None;
    }
    let end = lines.iter().skip(1).position(|l| l == FRONTMATTER)? + 1;
    let wanted = format!("{MODEL_KEY} {model}");
    match lines[1..end].iter().position(|l| l.starts_with(MODEL_KEY)) {
        Some(index) => lines[index + 1] = wanted,
        None => lines.insert(end, wanted),
    }
    Some(lines.join("\n") + "\n")
}

fn set_agent_model(agents_dir: &Path, agent_type: &str, model: &str) -> Result<Vec<String>> {
    let path = agents_dir.join(agent_type).with_extension(AGENT_EXTENSION);
    if !path.exists() {
        return Ok(vec![format!("'{agent_type}' is a built-in agent: pass model: \"{model}\" when you dispatch it")]);
    }
    let raw = fs::read_to_string(&path)?;
    let Some(updated) = with_model(&raw, model) else {
        return Ok(vec![format!("{} has no frontmatter: add model: {model} by hand", path.display())]);
    };
    let backup = PathBuf::from(format!("{}{CLAUDE_JSON_BACKUP_SUFFIX}", path.display()));
    replace_file(&path, &raw, &updated, &backup)?;
    Ok(Vec::new())
}

fn server_names(servers: Option<&Value>) -> impl Iterator<Item = String> + '_ {
    servers.and_then(Value::as_object).into_iter().flat_map(|map| map.keys().cloned())
}

fn server_names_list(list: Option<&Value>) -> BTreeSet<String> {
    list.and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn disable_mcp_server(claude_json: &Path, server: &str) -> Result<Vec<String>> {
    let raw = read_private_file_lenient(claude_json)?;
    let mut config: Value = serde_json::from_str(&raw).with_context(|| format!("invalid JSON in {}", claude_json.display()))?;
    let mut manual = Vec::new();
    if config.get(MCP_SERVERS_KEY).and_then(Value::as_object).is_some_and(|m| m.contains_key(server)) {
        manual.push(format!("'{server}' is a user-scope server: remove it with claude mcp remove -s user {server}"));
    }
    let mut changed = 0;
    if let Some(projects) = config.get_mut(PROJECTS_KEY).and_then(Value::as_object_mut) {
        for project in projects.values_mut() {
            let defines = project.get(MCP_SERVERS_KEY).and_then(Value::as_object).is_some_and(|m| m.contains_key(server));
            let Some(object) = project.as_object_mut().filter(|_| defines) else { continue };
            let list = object.entry(DISABLED_MCP_KEY).or_insert_with(|| json!([]));
            if let Some(items) = list.as_array_mut()
                && !items.iter().any(|v| v.as_str() == Some(server))
            {
                items.push(json!(server));
                changed += 1;
            }
        }
    }
    if changed > 0 {
        let backup = PathBuf::from(format!("{}{CLAUDE_JSON_BACKUP_SUFFIX}", claude_json.display()));
        replace_file(claude_json, &raw, &(serde_json::to_string_pretty(&config)? + "\n"), &backup)?;
    }
    Ok(manual)
}

fn normalize_server(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect()
}

fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let (y, m, d) = cost::civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

pub fn proposals_path(db: &Path) -> Result<PathBuf> {
    sibling_path(db, PROPOSALS_FILE).context("iron evolve requires a durable index path")
}

pub fn load_proposals(db: &Path) -> Result<Vec<Proposal>> {
    let path = proposals_path(db)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = read_private_file(&path, "evolve proposals", PROPOSALS_MAX_BYTES)?;
    serde_json::from_str(&raw).with_context(|| format!("invalid JSON in {}", path.display()))
}

fn save_proposals(db: &Path, proposals: &[Proposal]) -> Result<()> {
    let path = proposals_path(db)?;
    write_private_file_atomic(&path, "evolve proposals", &(serde_json::to_string_pretty(proposals)? + "\n"))
}

fn usage(stats: &[TranscriptStats]) -> (usize, BTreeSet<String>, BTreeSet<String>) {
    let sessions = stats.iter().filter(|s| !s.subagent && s.startup_load > 0).count();
    let skills = stats.iter().flat_map(|s| s.skills_used.iter().cloned()).collect();
    let servers = stats.iter().flat_map(|s| s.mcp_servers_used.iter().map(|n| normalize_server(n))).collect();
    (sessions, skills, servers)
}

pub fn detect(inventory_query: &CleanQuery<'_>, stats: &[TranscriptStats]) -> (usize, Vec<(ProposalKind, String, Option<u64>)>) {
    let inv = inventory(inventory_query);
    let (sessions, skills_used, servers_used) = usage(stats);
    if sessions < inventory_query.min_sessions {
        return (sessions, Vec::new());
    }
    let mut found = Vec::new();
    for (name, tokens) in &inv.skills {
        let state = inv.overrides.get(name).map_or(SkillVisibility::On, |raw| SkillVisibility::parse(raw));
        if state.is_listed() && !skills_used.contains(name) {
            let saving = if state == SkillVisibility::NameOnly { name.len() as u64 / BYTES_PER_TOKEN + 1 } else { *tokens };
            found.push((ProposalKind::SkillHide, name.clone(), Some(saving)));
        }
    }
    for server in &inv.mcp_servers {
        if !servers_used.contains(&normalize_server(server)) {
            found.push((ProposalKind::McpDisable, server.clone(), None));
        }
    }
    (sessions, found)
}

pub fn clean(db: &Path, query: &CleanQuery<'_>) -> Result<Value> {
    let cost_query = CostQuery { claude_root: query.claude_root, since_days: query.window_days, project: None, weights: CostWeights::default(), utc_offset_secs: 0 };
    let collected = cost::collect(&cost_query, db)?;
    let (sessions, found) = detect(query, &collected.transcripts);
    let mut proposals = load_proposals(db)?;
    let known: BTreeSet<String> = proposals.iter().map(|p| p.id.clone()).collect();
    let mut added = 0;
    for (kind, target, saving) in found {
        let id = format!("{}:{}", kind.as_str(), target);
        if known.contains(&id) {
            continue;
        }
        proposals.push(Proposal {
            id,
            kind,
            target,
            status: ProposalStatus::Pending,
            sessions_observed: sessions,
            window_days: query.window_days,
            est_tokens_per_session: saving,
            created_at: now_iso(),
            decided_at: None,
            baseline_startup_median: None,
            note: None,
        });
        added += 1;
    }
    for advice in model_advice::advise(&collected.transcripts, model_advice::MIN_RUNS, model_advice::READ_ONLY_SHARE) {
        let id = format!("{}:{}", ProposalKind::ModelDowngrade.as_str(), advice.agent_type);
        if known.contains(&id) {
            continue;
        }
        proposals.push(Proposal {
            id,
            kind: ProposalKind::ModelDowngrade,
            target: advice.agent_type.clone(),
            status: ProposalStatus::Pending,
            sessions_observed: advice.runs,
            window_days: query.window_days,
            est_tokens_per_session: None,
            created_at: now_iso(),
            decided_at: None,
            baseline_startup_median: None,
            note: Some(advice.note()),
        });
        added += 1;
    }
    save_proposals(db, &proposals)?;
    let pending: Vec<&Proposal> = proposals.iter().filter(|p| p.status == ProposalStatus::Pending).collect();
    let saving: u64 = pending.iter().filter_map(|p| p.est_tokens_per_session).sum();
    Ok(json!({
        "sessions_observed": sessions,
        "min_sessions": query.min_sessions,
        "enough_data": sessions >= query.min_sessions,
        "added": added,
        "pending": pending.len(),
        "pending_est_tokens_per_session": saving,
    }))
}

fn startup_median_since(db: &Path, claude_root: &Path, since: Option<&str>, until: Option<&str>) -> Result<Option<f64>> {
    let query = CostQuery { claude_root, since_days: 3650, project: None, weights: CostWeights::default(), utc_offset_secs: 0 };
    let collected = cost::collect(&query, db)?;
    let mut loads: Vec<f64> = collected
        .transcripts
        .iter()
        .filter(|s| !s.subagent && s.startup_load > 0)
        .filter(|s| {
            let started = s.started.as_deref().unwrap_or_default();
            since.is_none_or(|t| started >= t) && until.is_none_or(|t| started < t)
        })
        .map(|s| s.startup_load as f64)
        .collect();
    if loads.is_empty() {
        return Ok(None);
    }
    loads.sort_by(f64::total_cmp);
    Ok(Some(loads[loads.len() / 2]))
}

fn hide_skill(claude_root: &Path, skill: &str) -> Result<()> {
    let path = claude_root.join(SETTINGS_FILE);
    let raw = if path.exists() { read_private_file_lenient(&path)? } else { "{}".to_owned() };
    let mut settings: Value = serde_json::from_str(&raw).with_context(|| format!("invalid JSON in {}", path.display()))?;
    let object = settings.as_object_mut().context("settings.json is not a JSON object")?;
    let overrides = object.entry(SKILL_OVERRIDES_KEY).or_insert_with(|| json!({}));
    let map = overrides.as_object_mut().context("skillOverrides is not an object")?;
    map.insert(skill.to_owned(), json!(HIDDEN_OVERRIDE.as_str()));
    if !path.exists() {
        write_preserving_mode(&path, &path, "{}")?;
    }
    replace_file(&path, &raw, &(serde_json::to_string_pretty(&settings)? + "\n"), &claude_root.join(SETTINGS_BACKUP))
}

fn read_private_file_lenient(path: &Path) -> Result<String> {
    let len = fs::metadata(path)?.len();
    if len > SETTINGS_MAX_BYTES {
        bail!("{} is larger than {} bytes", path.display(), SETTINGS_MAX_BYTES);
    }
    Ok(fs::read_to_string(path)?)
}

pub fn decide(db: &Path, claude_root: &Path, claude_json: &Path, ids: &[String], accept: bool) -> Result<Value> {
    let mut proposals = load_proposals(db)?;
    let mut done = Vec::new();
    let mut manual = Vec::new();
    for id in ids {
        let Some(proposal) = proposals.iter_mut().find(|p| &p.id == id) else {
            bail!("unknown proposal: {id}");
        };
        if proposal.status != ProposalStatus::Pending {
            continue;
        }
        let now = now_iso();
        if accept {
            proposal.baseline_startup_median = startup_median_since(db, claude_root, None, Some(&now))?;
            match proposal.kind {
                ProposalKind::SkillHide => hide_skill(claude_root, &proposal.target)?,
                ProposalKind::McpDisable => manual.extend(disable_mcp_server(claude_json, &proposal.target)?),
                ProposalKind::ModelDowngrade => manual.extend(set_agent_model(&claude_root.join(AGENTS_DIR), &proposal.target, DOWNGRADE_MODEL)?),
            }
            proposal.status = ProposalStatus::Accepted;
        } else {
            proposal.status = ProposalStatus::Rejected;
        }
        proposal.decided_at = Some(now);
        done.push(proposal.id.clone());
    }
    save_proposals(db, &proposals)?;
    Ok(json!({"decided": done, "accepted": accept, "manual_steps": manual}))
}

pub fn render_proposals(db: &Path, claude_root: &Path, include_decided: bool, max_bytes: usize) -> Result<String> {
    let proposals = load_proposals(db)?;
    let pending: Vec<&Proposal> = proposals.iter().filter(|p| p.status == ProposalStatus::Pending).collect();
    let saving: u64 = pending.iter().filter_map(|p| p.est_tokens_per_session).sum();
    let mut lines = vec![format!(
        "evolve proposals: {} pending (~{} startup tokens per session)",
        pending.len(),
        saving
    )];
    for p in &pending {
        if let Some(note) = &p.note {
            lines.push(format!("  {} · {}d · {note}", p.id, p.window_days));
            continue;
        }
        let est = p.est_tokens_per_session.map_or_else(|| "saving measured after".to_owned(), |t| format!("~{t} tok/session"));
        lines.push(format!("  {} · unused in {} sessions / {}d · {}", p.id, p.sessions_observed, p.window_days, est));
    }
    if include_decided {
        for p in proposals.iter().filter(|p| p.status != ProposalStatus::Pending) {
            let measured = match (p.status, p.baseline_startup_median, p.decided_at.as_deref()) {
                (ProposalStatus::Accepted, Some(before), Some(at)) => startup_median_since(db, claude_root, Some(at), None)?
                    .map_or_else(|| "no sessions since".to_owned(), |after| format!("startup median {before:.0} → {after:.0}")),
                _ => String::new(),
            };
            lines.push(format!("  [{:?}] {} {}", p.status, p.id, measured).to_lowercase());
        }
    }
    Ok(output::prefix(&(lines.join("\n") + "\n"), max_bytes).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(session: &str, skills: &[&str], servers: &[&str]) -> TranscriptStats {
        TranscriptStats {
            session_id: session.into(),
            project: "p".into(),
            startup_load: 30_000,
            skills_used: skills.iter().map(|s| (*s).to_owned()).collect(),
            mcp_servers_used: servers.iter().map(|s| (*s).to_owned()).collect(),
            started: Some("2026-11-20T00:00:00Z".into()),
            ..TranscriptStats::default()
        }
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".claude");
        for (name, desc) in [("used-skill", "Used often"), ("idle-skill", "Never used but long description here"), ("hidden", "x")] {
            fs::create_dir_all(root.join("skills").join(name)).unwrap();
            fs::write(root.join("skills").join(name).join("SKILL.md"), format!("---\nname: {name}\ndescription: {desc}\n---\nbody\n")).unwrap();
        }
        fs::write(root.join("settings.json"), r#"{"zeta":1,"skillOverrides":{"hidden":"user-invocable-only"},"alpha":2}"#).unwrap();
        let claude_json = dir.path().join(".claude.json");
        fs::write(&claude_json, r#"{"mcpServers":{"busy-server":{},"idle-server":{}},"projects":{"/p":{"mcpServers":{"proj-server":{},"off-server":{},"idle-proj":{}},"disabledMcpServers":["off-server"]}}}"#).unwrap();
        (dir, root, claude_json)
    }

    #[test]
    fn proposes_only_unused_visible_skills_and_servers_once_enough_sessions_exist() {
        let (_dir, root, claude_json) = fixture();
        let query = CleanQuery { claude_root: &root, claude_json: &claude_json, window_days: 30, min_sessions: 2 };
        let used = vec![stats("a", &["used-skill"], &["busy-server"]), stats("b", &[], &["proj_server"])];
        let (sessions, found) = detect(&query, &used);
        assert_eq!(sessions, 2);
        let ids: Vec<String> = found.iter().map(|(k, t, _)| format!("{}:{t}", k.as_str())).collect();
        assert_eq!(ids, vec!["skill_hide:idle-skill", "mcp_disable:idle-proj", "mcp_disable:idle-server"]);
        assert_eq!(found[0].2, Some(skill_listing_tokens("idle-skill", "Never used but long description here")));
        let too_few = CleanQuery { min_sessions: 3, ..query };
        assert!(detect(&too_few, &used).1.is_empty());
    }

    #[test]
    fn disabling_a_project_server_adds_it_to_the_project_list_once_and_backs_up() {
        let (dir, _root, claude_json) = fixture();
        assert!(disable_mcp_server(&claude_json, "idle-proj").unwrap().is_empty());
        assert!(disable_mcp_server(&claude_json, "idle-proj").unwrap().is_empty());
        let config: Value = serde_json::from_str(&fs::read_to_string(&claude_json).unwrap()).unwrap();
        assert_eq!(config["projects"]["/p"]["disabledMcpServers"], json!(["off-server", "idle-proj"]));
        assert_eq!(disable_mcp_server(&claude_json, "idle-server").unwrap().len(), 1, "user-scope servers are left to the owner");
        let backup = dir.path().join(".claude.json.iron-evolve-backup");
        assert!(!fs::read_to_string(&backup).unwrap().contains("idle-proj\"]"), "the backup keeps the original, not a later edit");
        disable_mcp_server(&claude_json, "proj-server").unwrap();
        assert!(!fs::read_to_string(&backup).unwrap().contains("\"proj-server\"]"));
    }

    #[test]
    fn model_downgrade_rewrites_the_agent_frontmatter_or_explains_built_ins() {
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join("agents");
        fs::create_dir_all(&agents).unwrap();
        fs::write(agents.join("searcher.md"), "---\nname: searcher\nmodel: inherit\n---\nbody model: keep\n").unwrap();
        fs::write(agents.join("plain.md"), "---\nname: plain\n---\nbody\n").unwrap();
        assert!(set_agent_model(&agents, "searcher", "sonnet").unwrap().is_empty());
        assert_eq!(fs::read_to_string(agents.join("searcher.md")).unwrap(), "---\nname: searcher\nmodel: sonnet\n---\nbody model: keep\n");
        assert!(set_agent_model(&agents, "plain", "sonnet").unwrap().is_empty());
        assert_eq!(fs::read_to_string(agents.join("plain.md")).unwrap(), "---\nname: plain\nmodel: sonnet\n---\nbody\n");
        assert_eq!(set_agent_model(&agents, "Explore", "sonnet").unwrap().len(), 1);
        assert!(fs::read_to_string(agents.join("searcher.md.iron-evolve-backup")).unwrap().contains("model: inherit"));
    }

    #[test]
    fn replaced_files_keep_their_private_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, _root, claude_json) = fixture();
        fs::set_permissions(&claude_json, fs::Permissions::from_mode(0o600)).unwrap();
        disable_mcp_server(&claude_json, "idle-proj").unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&claude_json), 0o600);
        assert_eq!(mode(&dir.path().join(".claude.json.iron-evolve-backup")), 0o600);
    }

    #[test]
    fn accepting_a_skill_hide_writes_the_override_keeps_key_order_and_backs_up() {
        let (dir, root, _claude_json) = fixture();
        let db = dir.path().join("state/memory.db");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        save_proposals(&db, &[Proposal {
            id: "skill_hide:idle-skill".into(),
            kind: ProposalKind::SkillHide,
            target: "idle-skill".into(),
            status: ProposalStatus::Pending,
            sessions_observed: 2,
            window_days: 30,
            est_tokens_per_session: Some(10),
            created_at: "2026-11-28T00:00:00Z".into(),
            decided_at: None,
            baseline_startup_median: None,
            note: None,
        }]).unwrap();
        let out = decide(&db, &root, &dir.path().join(".claude.json"), &["skill_hide:idle-skill".into()], true).unwrap();
        assert_eq!(out["decided"][0], "skill_hide:idle-skill");
        let raw = fs::read_to_string(root.join("settings.json")).unwrap();
        let settings: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(settings["skillOverrides"]["idle-skill"], HIDDEN_OVERRIDE.as_str());
        assert_eq!(settings["skillOverrides"]["hidden"], HIDDEN_OVERRIDE.as_str());
        assert!(raw.find("zeta").unwrap() < raw.find("alpha").unwrap(), "{raw}");
        assert!(root.join(SETTINGS_BACKUP).exists());
        assert_eq!(load_proposals(&db).unwrap()[0].status, ProposalStatus::Accepted);
        let again = decide(&db, &root, &dir.path().join(".claude.json"), &["skill_hide:idle-skill".into()], true).unwrap();
        assert_eq!(again["decided"], json!([]));
    }
}
