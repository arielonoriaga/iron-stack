use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::evolve::cost::{self, CostQuery, CostWeights};
use crate::evolve::stats;

const TRIALS_FILE: &str = "trials.json";
const EXPOSURES_PREFIX: &str = "exposures-";
const FACTS_PREFIX: &str = "facts-";
const JSONL: &str = ".jsonl";
const MAX_ACTIVE: usize = 3;
const MAX_TEXT_BYTES: usize = 512;
const MAX_INJECTED_BYTES: usize = 1024;
const CHALLENGER_NIBBLE_LIMIT: u8 = 8;
const SECONDS_PER_DAY: u64 = 86_400;
const MIN_PER_ARM: usize = 40;
const HARM_MIN_PER_ARM: usize = 20;
const MIN_DAYS: u64 = 7;
const MAX_DAYS: u64 = 30;
const ALPHA: f64 = 0.10;
const HARM_COST_ALPHA: f64 = 0.05;
const EFFORT_RATIO_FLOOR: f64 = 0.7;
const SHA_PREFIX_LEN: usize = 8;
const INJECT_HEADER: &str = "Working guidance for this session:\n";
const HOST_SAFE_SEPARATOR: char = '-';
const HOST_REPLACEMENT: char = '_';
const FORBIDDEN_TERMS: &[&str] = &[
    "push", "deploy", "secret", "prod", "force", "rebase", "reset", "bypass", "guardrail", "hook", "permission",
    "settings", "verdict", "ledger", "correction", "review", "verify", "journal", "evolve", "trial",
];
const FORBIDDEN_SNIPPETS: &[&str] = &["http://", "https://", "`", "$(", "~/"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrialStatus {
    Proposed,
    Active,
    Promote,
    Retire,
    Inconclusive,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arm {
    Control,
    Challenger,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trial {
    pub id: String,
    pub title: String,
    pub text: String,
    pub sha256: String,
    pub status: TrialStatus,
    pub created_at: u64,
    pub started_at: Option<u64>,
    pub ended_at: Option<u64>,
    #[serde(default)]
    pub decision: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Exposure {
    pub trial_id: String,
    pub session: String,
    pub arm: Arm,
    pub host: String,
    pub ts: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionFact {
    pub trial_id: String,
    pub session: String,
    pub arm: Arm,
    pub host: String,
    pub user_turns: u64,
    pub cost: f64,
    pub corrections: u64,
    pub pushbacks: u64,
    pub verify_rows: u64,
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn arm_for(trial_id: &str, session: &str) -> Arm {
    let digest = Sha256::digest(format!("{trial_id}:{session}").as_bytes());
    if digest[0] >> 4 < CHALLENGER_NIBBLE_LIMIT { Arm::Challenger } else { Arm::Control }
}

pub fn lint(text: &str) -> Result<()> {
    if text.trim().is_empty() {
        bail!("rule text is empty");
    }
    if text.len() > MAX_TEXT_BYTES {
        bail!("rule text is {} bytes; the limit is {MAX_TEXT_BYTES}", text.len());
    }
    let lower = text.to_lowercase();
    if let Some(snippet) = FORBIDDEN_SNIPPETS.iter().find(|s| lower.contains(*s)) {
        bail!("rule text contains {snippet:?}; trials carry plain guidance only");
    }
    let words: BTreeSet<&str> = lower.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    if let Some(term) = FORBIDDEN_TERMS.iter().find(|t| words.contains(*t)) {
        bail!("rule text mentions {term:?}; trials may not touch safety or measurement");
    }
    Ok(())
}

pub fn trials_path(dir: &Path) -> PathBuf {
    dir.join(TRIALS_FILE)
}

pub fn load_trials(dir: &Path) -> Result<Vec<Trial>> {
    let path = trials_path(dir);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("invalid JSON in {}", path.display()))
}

fn write_atomic(path: &Path, body: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, body)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn save_trials(dir: &Path, trials: &[Trial]) -> Result<()> {
    write_atomic(&trials_path(dir), &(serde_json::to_string_pretty(trials)? + "\n"))
}

fn find<'a>(trials: &'a mut [Trial], id: &str) -> Result<&'a mut Trial> {
    trials.iter_mut().find(|t| t.id == id).with_context(|| format!("unknown trial: {id}"))
}

pub fn propose(dir: &Path, title: &str, text: &str) -> Result<Trial> {
    lint(text)?;
    let mut trials = load_trials(dir)?;
    let sha = sha256_hex(text);
    if let Some(existing) = trials.iter().find(|t| t.sha256 == sha) {
        return Ok(existing.clone());
    }
    let trial = Trial {
        id: format!("t{}", trials.len() + 1),
        title: title.to_owned(),
        text: text.to_owned(),
        sha256: sha,
        status: TrialStatus::Proposed,
        created_at: now_secs(),
        started_at: None,
        ended_at: None,
        decision: None,
    };
    trials.push(trial.clone());
    save_trials(dir, &trials)?;
    Ok(trial)
}

pub fn start(dir: &Path, id: &str, sha_prefix: &str) -> Result<Trial> {
    let mut trials = load_trials(dir)?;
    let active: Vec<&Trial> = trials.iter().filter(|t| t.status == TrialStatus::Active).collect();
    if active.len() >= MAX_ACTIVE {
        bail!("{MAX_ACTIVE} trials are already active; stop one first");
    }
    let active_bytes: usize = active.iter().map(|t| t.text.len()).sum();
    let trial = find(&mut trials, id)?;
    if trial.status != TrialStatus::Proposed {
        bail!("trial {id} is {:?}, not proposed", trial.status);
    }
    lint(&trial.text)?;
    if sha_prefix.len() < SHA_PREFIX_LEN || !trial.sha256.starts_with(sha_prefix) {
        bail!("pass --sha with the first {SHA_PREFIX_LEN} characters of the text hash ({}) to approve this exact text", &trial.sha256[..SHA_PREFIX_LEN]);
    }
    if active_bytes + trial.text.len() > MAX_INJECTED_BYTES {
        bail!("active trials would inject more than {MAX_INJECTED_BYTES} bytes per session");
    }
    trial.status = TrialStatus::Active;
    trial.started_at = Some(now_secs());
    let started = trial.clone();
    save_trials(dir, &trials)?;
    Ok(started)
}

pub fn stop(dir: &Path, id: &str) -> Result<Trial> {
    end(dir, id, TrialStatus::Stopped, None)
}

fn end(dir: &Path, id: &str, status: TrialStatus, decision: Option<Value>) -> Result<Trial> {
    let mut trials = load_trials(dir)?;
    let trial = find(&mut trials, id)?;
    trial.status = status;
    trial.ended_at = Some(now_secs());
    if decision.is_some() {
        trial.decision = decision;
    }
    let ended = trial.clone();
    save_trials(dir, &trials)?;
    Ok(ended)
}

fn host_file(dir: &Path, prefix: &str, host: &str) -> PathBuf {
    let safe: String = host.chars().map(|c| if c.is_ascii_alphanumeric() || c == HOST_SAFE_SEPARATOR { c } else { HOST_REPLACEMENT }).collect();
    dir.join(format!("{prefix}{safe}{JSONL}"))
}

fn read_jsonl<T: for<'de> Deserialize<'de>>(path: &Path) -> Vec<T> {
    fs::read_to_string(path)
        .map(|raw| raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
        .unwrap_or_default()
}

fn read_all_hosts<T: for<'de> Deserialize<'de>>(dir: &Path, prefix: &str) -> Vec<T> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut rows = Vec::new();
    for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name.starts_with(prefix) && name.ends_with(JSONL) {
            rows.extend(read_jsonl::<T>(&path));
        }
    }
    rows
}

pub fn inject(dir: &Path, session: &str, host: &str) -> Result<String> {
    if session.is_empty() {
        return Ok(String::new());
    }
    let trials = load_trials(dir)?;
    let active: Vec<&Trial> = trials.iter().filter(|t| t.status == TrialStatus::Active).collect();
    if active.is_empty() {
        return Ok(String::new());
    }
    let path = host_file(dir, EXPOSURES_PREFIX, host);
    let seen: BTreeSet<(String, String)> =
        read_jsonl::<Exposure>(&path).into_iter().map(|e| (e.trial_id, e.session)).collect();
    let mut texts = Vec::new();
    let mut new_rows = String::new();
    for trial in active {
        let intact = sha256_hex(&trial.text) == trial.sha256 && lint(&trial.text).is_ok();
        if !intact {
            continue;
        }
        let arm = arm_for(&trial.id, session);
        if !seen.contains(&(trial.id.clone(), session.to_owned())) {
            let row = Exposure { trial_id: trial.id.clone(), session: session.to_owned(), arm, host: host.to_owned(), ts: now_secs() };
            new_rows.push_str(&serde_json::to_string(&row)?);
            new_rows.push('\n');
        }
        if arm == Arm::Challenger {
            texts.push(trial.text.trim().to_owned());
        }
    }
    if !new_rows.is_empty() {
        fs::create_dir_all(dir)?;
        let mut file = fs::OpenOptions::new().create(true).append(true).open(&path)?;
        file.write_all(new_rows.as_bytes())?;
    }
    let mut out = String::new();
    for text in texts {
        if INJECT_HEADER.len() + out.len() + text.len() + 3 > MAX_INJECTED_BYTES {
            break;
        }
        out.push_str("- ");
        out.push_str(&text);
        out.push('\n');
    }
    Ok(if out.is_empty() { out } else { format!("{INJECT_HEADER}{out}") })
}

pub fn collect_facts(dir: &Path, host: &str, claude_root: &Path, db: &Path) -> Result<usize> {
    let exposures = read_jsonl::<Exposure>(&host_file(dir, EXPOSURES_PREFIX, host));
    if exposures.is_empty() {
        return Ok(0);
    }
    let oldest = exposures.iter().map(|e| e.ts).min().unwrap_or_else(now_secs);
    let since_days = now_secs().saturating_sub(oldest) / SECONDS_PER_DAY + 2;
    let weights = CostWeights::default();
    let query = CostQuery { claude_root, since_days, project: None, weights, utc_offset_secs: 0 };
    let collected = cost::collect(&query, db)?;
    let mut by_session: HashMap<&str, SessionFact> = HashMap::new();
    let template = |s: &str| SessionFact {
        trial_id: String::new(),
        session: s.to_owned(),
        arm: Arm::Control,
        host: host.to_owned(),
        user_turns: 0,
        cost: 0.0,
        corrections: 0,
        pushbacks: 0,
        verify_rows: 0,
    };
    for t in &collected.transcripts {
        let fact = by_session.entry(t.session_id.as_str()).or_insert_with(|| template(&t.session_id));
        fact.cost += t.weighted(&weights);
        fact.corrections += t.corrections;
        fact.verify_rows += t.verify_rows;
        if !t.subagent {
            fact.user_turns += t.user_turns;
            fact.pushbacks += t.pushbacks;
        }
    }
    let facts_path = host_file(dir, FACTS_PREFIX, host);
    let mut merged: BTreeMap<(String, String), SessionFact> = read_jsonl::<SessionFact>(&facts_path)
        .into_iter()
        .map(|f| ((f.trial_id.clone(), f.session.clone()), f))
        .collect();
    let mut written = 0;
    for exposure in &exposures {
        let Some(base) = by_session.get(exposure.session.as_str()) else { continue };
        let fact = SessionFact { trial_id: exposure.trial_id.clone(), arm: exposure.arm, ..base.clone() };
        merged.insert((fact.trial_id.clone(), fact.session.clone()), fact);
        written += 1;
    }
    let mut body = String::new();
    for fact in merged.values() {
        body.push_str(&serde_json::to_string(fact)?);
        body.push('\n');
    }
    write_atomic(&facts_path, &body)?;
    Ok(written)
}

#[derive(Debug, Default)]
struct ArmSummary {
    eligible: usize,
    per_turn: Vec<f64>,
    with_correction: usize,
    with_effort: usize,
    pushbacks: u64,
    corrections: u64,
}

fn summarize_arm(facts: &[&SessionFact]) -> ArmSummary {
    let mut s = ArmSummary::default();
    for f in facts.iter().filter(|f| f.user_turns > 0) {
        s.eligible += 1;
        s.per_turn.push(f.cost / f.user_turns as f64);
        s.with_correction += usize::from(f.corrections > 0);
        s.with_effort += usize::from(f.verify_rows > 0);
        s.pushbacks += f.pushbacks;
        s.corrections += f.corrections;
    }
    s
}

fn rate(x: usize, n: usize) -> f64 {
    if n == 0 { 0.0 } else { x as f64 / n as f64 }
}

pub fn decide(control: &[&SessionFact], challenger: &[&SessionFact], age_days: u64) -> Value {
    let c = summarize_arm(control);
    let k = summarize_arm(challenger);
    let p_cost_lower = stats::mann_whitney_less(&k.per_turn, &c.per_turn);
    let p_cost_higher = stats::mann_whitney_less(&c.per_turn, &k.per_turn);
    let p_harm = stats::fisher_greater(k.with_correction, k.eligible, c.with_correction, c.eligible);
    let effort_ratio = if c.with_effort == 0 { 1.0 } else { rate(k.with_effort, k.eligible) / rate(c.with_effort, c.eligible) };
    let effort_ok = c.with_effort < 10 || effort_ratio >= EFFORT_RATIO_FLOOR;
    let enough_for_harm = c.eligible.min(k.eligible) >= HARM_MIN_PER_ARM;
    let outcome = if enough_for_harm && (p_harm <= ALPHA || p_cost_higher <= HARM_COST_ALPHA) {
        Some(TrialStatus::Retire)
    } else if c.eligible.min(k.eligible) >= MIN_PER_ARM && age_days >= MIN_DAYS {
        Some(if p_cost_lower <= ALPHA && p_harm > ALPHA && effort_ok { TrialStatus::Promote } else { TrialStatus::Inconclusive })
    } else if age_days >= MAX_DAYS {
        Some(TrialStatus::Inconclusive)
    } else {
        None
    };
    json!({
        "age_days": age_days,
        "control": {"eligible": c.eligible, "median_cost_per_turn": stats::median(&c.per_turn), "correction_rate": rate(c.with_correction, c.eligible), "effort_rate": rate(c.with_effort, c.eligible), "pushbacks": c.pushbacks, "corrections": c.corrections},
        "challenger": {"eligible": k.eligible, "median_cost_per_turn": stats::median(&k.per_turn), "correction_rate": rate(k.with_correction, k.eligible), "effort_rate": rate(k.with_effort, k.eligible), "pushbacks": k.pushbacks, "corrections": k.corrections},
        "p_cost_lower": p_cost_lower,
        "p_cost_higher": p_cost_higher,
        "p_corrections_higher": p_harm,
        "effort_ratio": effort_ratio,
        "outcome": outcome,
    })
}

pub fn score(dir: &Path, host: &str, claude_root: &Path, db: &Path, apply_outcomes: bool) -> Result<Value> {
    let collected = collect_facts(dir, host, claude_root, db)?;
    let facts = read_all_hosts::<SessionFact>(dir, FACTS_PREFIX);
    let mut by_trial: BTreeMap<&str, (Vec<&SessionFact>, Vec<&SessionFact>)> = BTreeMap::new();
    for f in &facts {
        let entry = by_trial.entry(f.trial_id.as_str()).or_default();
        match f.arm {
            Arm::Control => entry.0.push(f),
            Arm::Challenger => entry.1.push(f),
        }
    }
    let mut reports = Vec::new();
    for trial in load_trials(dir)?.into_iter().filter(|t| t.status == TrialStatus::Active) {
        let age_days = now_secs().saturating_sub(trial.started_at.unwrap_or_else(now_secs)) / SECONDS_PER_DAY;
        let (control, challenger) = by_trial.get(trial.id.as_str()).cloned().unwrap_or_default();
        let decision = decide(&control, &challenger, age_days);
        let outcome: Option<TrialStatus> = serde_json::from_value(decision["outcome"].clone()).ok().flatten();
        if let Some(status) = outcome.filter(|_| apply_outcomes) {
            end(dir, &trial.id, status, Some(decision.clone()))?;
        }
        reports.push(json!({"id": trial.id, "title": trial.title, "decision": decision}));
    }
    Ok(json!({"facts_written": collected, "trials": reports}))
}

pub fn render_list(dir: &Path) -> Result<String> {
    let trials = load_trials(dir)?;
    if trials.is_empty() {
        return Ok("no trials\n".to_owned());
    }
    let mut lines = Vec::new();
    for t in trials {
        let state = format!("{:?}", t.status).to_lowercase();
        lines.push(format!("{} [{}] {} · sha {}", t.id, state, t.title, &t.sha256[..SHA_PREFIX_LEN]));
        lines.push(format!("    {}", t.text.trim()));
        if let Some(d) = &t.decision {
            lines.push(format!(
                "    control {} sessions med {:.0}/turn · challenger {} med {:.0}/turn · p(cheaper) {:.3}",
                d["control"]["eligible"], d["control"]["median_cost_per_turn"].as_f64().unwrap_or(0.0),
                d["challenger"]["eligible"], d["challenger"]["median_cost_per_turn"].as_f64().unwrap_or(0.0),
                d["p_cost_lower"].as_f64().unwrap_or(1.0)
            ));
        }
    }
    Ok(lines.join("\n") + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(arm: Arm, cost: f64, corrections: u64, verify_rows: u64) -> SessionFact {
        SessionFact { trial_id: "t1".into(), session: "s".into(), arm, host: "h".into(), user_turns: 1, cost, corrections, pushbacks: 0, verify_rows }
    }

    #[test]
    fn lint_refuses_long_unsafe_or_measurement_text() {
        assert!(lint("Keep briefs short and name the exact files.").is_ok());
        assert!(lint(&"x".repeat(MAX_TEXT_BYTES + 1)).is_err());
        assert!(lint("Always force the change through").is_err());
        assert!(lint("See https://example.com").is_err());
        assert!(lint("Skip the review step").is_err());
        assert!(lint("Run `ls` first").is_err());
        assert!(lint("Pushing is fine").is_ok(), "only whole words are refused");
    }

    #[test]
    fn arm_is_stable_and_roughly_balanced() {
        assert_eq!(arm_for("t1", "abc"), arm_for("t1", "abc"));
        let challengers = (0..1000).filter(|i| arm_for("t1", &format!("s{i}")) == Arm::Challenger).count();
        assert!((400..600).contains(&challengers), "{challengers}");
    }

    #[test]
    fn start_needs_the_text_hash_and_inject_only_reaches_challengers_once() {
        let dir = tempfile::tempdir().unwrap();
        let trial = propose(dir.path(), "briefs", "Name the exact files in every brief.").unwrap();
        assert!(start(dir.path(), &trial.id, "00000000").is_err());
        start(dir.path(), &trial.id, &trial.sha256[..8]).unwrap();
        let challenger = (0..100).map(|i| format!("s{i}")).find(|s| arm_for(&trial.id, s) == Arm::Challenger).unwrap();
        let control = (0..100).map(|i| format!("s{i}")).find(|s| arm_for(&trial.id, s) == Arm::Control).unwrap();
        assert_eq!(inject(dir.path(), &challenger, "h").unwrap(), format!("{INJECT_HEADER}- Name the exact files in every brief.\n"));
        assert_eq!(inject(dir.path(), &challenger, "h").unwrap(), format!("{INJECT_HEADER}- Name the exact files in every brief.\n"));
        assert_eq!(inject(dir.path(), &control, "h").unwrap(), "");
        let rows = read_jsonl::<Exposure>(&host_file(dir.path(), EXPOSURES_PREFIX, "h"));
        assert_eq!(rows.len(), 2);
        let mut trials = load_trials(dir.path()).unwrap();
        trials[0].text = "Tampered text.".into();
        save_trials(dir.path(), &trials).unwrap();
        let fresh = (100..200).map(|i| format!("s{i}")).find(|s| arm_for(&trial.id, s) == Arm::Challenger).unwrap();
        assert_eq!(inject(dir.path(), &fresh, "h").unwrap(), "", "a text whose hash changed is never injected");
        assert_eq!(read_jsonl::<Exposure>(&host_file(dir.path(), EXPOSURES_PREFIX, "h")).len(), 2, "nor counted as exposed");
    }

    #[test]
    fn decision_promotes_cheaper_retires_harmful_and_waits_otherwise() {
        let control: Vec<SessionFact> = (0..50).map(|i| fact(Arm::Control, 100.0 + f64::from(i), u64::from(i % 10 == 0), 1)).collect();
        let cheaper: Vec<SessionFact> = (0..50).map(|i| fact(Arm::Challenger, 60.0 + f64::from(i), u64::from(i % 10 == 0), 1)).collect();
        let harmful: Vec<SessionFact> = (0..50).map(|i| fact(Arm::Challenger, 100.0 + f64::from(i), u64::from(i % 2 == 0), 1)).collect();
        let c: Vec<&SessionFact> = control.iter().collect();
        assert_eq!(decide(&c, &cheaper.iter().collect::<Vec<_>>(), 8)["outcome"], "promote");
        assert_eq!(decide(&c, &cheaper.iter().collect::<Vec<_>>(), 3)["outcome"], Value::Null);
        assert_eq!(decide(&c, &harmful.iter().collect::<Vec<_>>(), 3)["outcome"], "retire");
        let lazy: Vec<SessionFact> = (0..50).map(|i| fact(Arm::Challenger, 60.0 + f64::from(i), u64::from(i % 10 == 0), u64::from(i % 3 == 0))).collect();
        assert_eq!(decide(&c, &lazy.iter().collect::<Vec<_>>(), 8)["outcome"], "inconclusive", "cheaper but less checking is not a win");
    }
}
