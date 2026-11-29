use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::evolve::upstream_package::{FINGERPRINT_PREFIX, REPORT_LABEL, package};
use crate::evolve::upstream::{Finding, Report, ReportStatus};
use crate::aliases::{read_private_file, write_private_file_atomic};

pub const UPSTREAM_REPO: &str = "arielonoriaga/iron-stack";
const STORE_FILE: &str = "upstream.json";
const STORE_LABEL: &str = "upstream reports";
const STORE_MAX_BYTES: u64 = 4 * 1024 * 1024;
const RATE_LIMIT_SECS: u64 = 86_400;
const GH: &str = "gh";
const ISSUE_PATH_MARKER: &str = "/issues/";
const UNRESERVED: &[u8] = b"-_.~";
const LABEL_ERROR_HINT: &str = "label";
const LOCK_FILE: &str = "upstream.lock";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamStore {
    pub enabled: bool,
    pub last_sent_at: Option<u64>,
    pub reports: Vec<Report>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    Created(u64),
    Upvoted(u64),
    Link(String),
}

pub trait IssueTracker {
    fn available(&self) -> bool;
    fn find_by_fingerprint(&self, fingerprint: &str) -> Result<Option<u64>>;
    fn create(&self, title: &str, body: &str, label: &str) -> Result<String>;
    fn upvote(&self, number: u64) -> Result<()>;
}

pub fn store_path(dir: &Path) -> PathBuf {
    dir.join(STORE_FILE)
}

pub fn load(dir: &Path) -> Result<UpstreamStore> {
    let path = store_path(dir);
    if !path.exists() {
        return Ok(UpstreamStore::default());
    }
    let raw = read_private_file(&path, STORE_LABEL, STORE_MAX_BYTES)?;
    serde_json::from_str(&raw).with_context(|| format!("invalid JSON in {}", path.display()))
}

pub fn save(dir: &Path, store: &UpstreamStore) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    write_private_file_atomic(&store_path(dir), STORE_LABEL, &(serde_json::to_string_pretty(store)? + "\n"))
}

pub fn lock(dir: &Path) -> Result<std::fs::File> {
    use fs2::FileExt;
    std::fs::create_dir_all(dir)?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(LOCK_FILE))?;
    file.lock_exclusive().context("cannot lock the upstream store")?;
    Ok(file)
}

pub fn add_findings(store: &mut UpstreamStore, findings: &[Finding], version: &str, now: u64) -> usize {
    let mut added = 0;
    for finding in findings {
        let report = package(finding, version, now);
        if store.reports.iter().any(|r| r.fingerprint == report.fingerprint) {
            continue;
        }
        store.reports.push(report);
        added += 1;
    }
    added
}

fn report_mut<'a>(store: &'a mut UpstreamStore, fingerprint: &str) -> Result<&'a mut Report> {
    store.reports.iter_mut().find(|r| r.fingerprint == fingerprint).with_context(|| format!("unknown report: {fingerprint}"))
}

pub fn dismiss(store: &mut UpstreamStore, fingerprint: &str) -> Result<()> {
    report_mut(store, fingerprint)?.status = ReportStatus::Dismissed;
    Ok(())
}

pub fn show(store: &UpstreamStore, fingerprint: &str) -> Result<String> {
    let report = store.reports.iter().find(|r| r.fingerprint == fingerprint).with_context(|| format!("unknown report: {fingerprint}"))?;
    Ok(format!("title: {}\nlabels: {}\n\n{}", report.title, report.labels.join(","), report.body))
}

pub fn render_list(store: &UpstreamStore) -> String {
    let mut lines = vec![format!("upstream reporting: {} · {} reports", if store.enabled { "enabled" } else { "disabled" }, store.reports.len())];
    for r in &store.reports {
        lines.push(format!("  {} [{}] {}", r.fingerprint, format!("{:?}", r.status).to_lowercase(), r.title));
    }
    lines.join("\n") + "\n"
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || UNRESERVED.contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

pub fn issue_url(report: &Report) -> String {
    format!(
        "https://github.com/{UPSTREAM_REPO}/issues/new?title={}&body={}&labels={}",
        encode(&report.title),
        encode(&report.body),
        encode(REPORT_LABEL)
    )
}

pub fn send(store: &mut UpstreamStore, fingerprint: &str, confirm: &str, tracker: &dyn IssueTracker, now: u64) -> Result<SendOutcome> {
    if !store.enabled {
        bail!("upstream reporting is disabled; run iron evolve upstream enable first");
    }
    if confirm != fingerprint {
        bail!("pass --confirm {fingerprint} after reading the report with iron evolve upstream show {fingerprint}");
    }
    if store.last_sent_at.is_some_and(|t| now.saturating_sub(t) < RATE_LIMIT_SECS) {
        bail!("one report per day: try again later");
    }
    let report = report_mut(store, fingerprint)?;
    if report.status != ReportStatus::Pending {
        bail!("report {fingerprint} is {:?}, not pending", report.status);
    }
    if !tracker.available() {
        return Ok(SendOutcome::Link(issue_url(report)));
    }
    let outcome = match tracker.find_by_fingerprint(fingerprint)? {
        Some(number) => {
            tracker.upvote(number)?;
            report.status = ReportStatus::Upvoted;
            report.issue_number = Some(number);
            SendOutcome::Upvoted(number)
        }
        None => {
            let url = tracker.create(&report.title, &report.body, REPORT_LABEL)?;
            let number = issue_number_from_url(&url);
            report.status = ReportStatus::Sent;
            report.issue_number = number;
            SendOutcome::Created(number.unwrap_or_default())
        }
    };
    store.last_sent_at = Some(now);
    Ok(outcome)
}

pub struct GhCli;

fn gh(args: &[&str], stdin: Option<&str>) -> Result<String> {
    let mut child = Command::new(GH)
        .args(args)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run gh")?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(text.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("gh {} failed: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn issue_number_from_url(url: &str) -> Option<u64> {
    url.trim().rsplit_once(ISSUE_PATH_MARKER)?.1.parse().ok()
}

impl IssueTracker for GhCli {
    fn available(&self) -> bool {
        gh(&["auth", "status"], None).is_ok()
    }

    fn find_by_fingerprint(&self, fingerprint: &str) -> Result<Option<u64>> {
        let raw = gh(&["issue", "list", "--repo", UPSTREAM_REPO, "--state", "all", "--search", fingerprint, "--json", "number,body"], None)?;
        let issues: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();
        let marker = format!("{FINGERPRINT_PREFIX}{fingerprint}");
        Ok(issues
            .iter()
            .find(|i| i.get("body").and_then(Value::as_str).is_some_and(|b| b.contains(&marker)))
            .and_then(|i| i.get("number").and_then(Value::as_u64)))
    }

    fn create(&self, title: &str, body: &str, label: &str) -> Result<String> {
        let base = ["issue", "create", "--repo", UPSTREAM_REPO, "--title", title, "--body-file", "-"];
        let labelled: Vec<&str> = base.iter().copied().chain(["--label", label]).collect();
        match gh(&labelled, Some(body)) {
            Ok(url) => Ok(url),
            Err(error) if error.to_string().contains(LABEL_ERROR_HINT) => gh(&base, Some(body)),
            Err(error) => Err(error),
        }
    }

    fn upvote(&self, number: u64) -> Result<()> {
        gh(&["api", &format!("repos/{UPSTREAM_REPO}/issues/{number}/reactions"), "-f", "content=+1"], None).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::evolve::upstream::FindingClass;

    #[derive(Default)]
    struct Fake {
        offline: bool,
        existing: Option<u64>,
        created: RefCell<Vec<String>>,
        upvoted: RefCell<Vec<u64>>,
    }

    impl IssueTracker for Fake {
        fn available(&self) -> bool {
            !self.offline
        }
        fn find_by_fingerprint(&self, _fingerprint: &str) -> Result<Option<u64>> {
            Ok(self.existing)
        }
        fn create(&self, title: &str, _body: &str, _label: &str) -> Result<String> {
            self.created.borrow_mut().push(title.to_owned());
            Ok("https://github.com/arielonoriaga/iron-stack/issues/42\n".to_owned())
        }
        fn upvote(&self, number: u64) -> Result<()> {
            self.upvoted.borrow_mut().push(number);
            Ok(())
        }
    }

    fn store_with_one() -> (UpstreamStore, String) {
        let mut store = UpstreamStore { enabled: true, ..UpstreamStore::default() };
        let finding = Finding { class: FindingClass::CliError, pattern: "boom <n>".into(), title: "iron CLI: boom".into(), repro: "iron mcp".into(), occurrences: 1 };
        assert_eq!(add_findings(&mut store, std::slice::from_ref(&finding), "0.4.3", 1), 1);
        assert_eq!(add_findings(&mut store, &[finding], "0.4.3", 2), 0, "scan never duplicates a fingerprint");
        let fp = store.reports[0].fingerprint.clone();
        (store, fp)
    }

    #[test]
    fn send_refuses_without_consent_or_too_often() {
        let fake = Fake::default();
        let (mut store, fp) = store_with_one();
        store.enabled = false;
        assert!(send(&mut store, &fp, &fp, &fake, 10).is_err());
        store.enabled = true;
        assert!(send(&mut store, &fp, "wrong", &fake, 10).is_err());
        store.last_sent_at = Some(10);
        assert!(send(&mut store, &fp, &fp, &fake, 100).is_err());
        assert!(fake.created.borrow().is_empty());
    }

    #[test]
    fn send_creates_once_then_refuses_a_second_send() {
        let fake = Fake::default();
        let (mut store, fp) = store_with_one();
        assert_eq!(send(&mut store, &fp, &fp, &fake, 10).unwrap(), SendOutcome::Created(42));
        assert_eq!(store.reports[0].status, ReportStatus::Sent);
        assert!(send(&mut store, &fp, &fp, &fake, 10 + RATE_LIMIT_SECS).is_err(), "already sent");
        assert_eq!(fake.created.borrow().len(), 1);
    }

    #[test]
    fn existing_issue_gets_an_upvote_instead_of_a_new_issue() {
        let fake = Fake { existing: Some(7), ..Fake::default() };
        let (mut store, fp) = store_with_one();
        assert_eq!(send(&mut store, &fp, &fp, &fake, 10).unwrap(), SendOutcome::Upvoted(7));
        assert_eq!(*fake.upvoted.borrow(), vec![7]);
        assert!(fake.created.borrow().is_empty());
    }

    #[test]
    fn without_gh_it_prints_a_prefilled_link_and_stays_pending() {
        let fake = Fake { offline: true, ..Fake::default() };
        let (mut store, fp) = store_with_one();
        let SendOutcome::Link(url) = send(&mut store, &fp, &fp, &fake, 10).unwrap() else { panic!("expected a link") };
        assert!(url.starts_with("https://github.com/arielonoriaga/iron-stack/issues/new?title=%5Bevolve%5D"), "{url}");
        assert!(url.contains("labels=evolve-report"));
        assert_eq!(store.reports[0].status, ReportStatus::Pending);
        assert_eq!(store.last_sent_at, None);
    }

    #[test]
    fn store_round_trips_privately() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = store_with_one();
        save(dir.path(), &store).unwrap();
        assert_eq!(load(dir.path()).unwrap(), store);
        assert_eq!(std::fs::metadata(store_path(dir.path())).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(issue_number_from_url("https://github.com/o/r/issues/123\n"), Some(123));
    }
}
