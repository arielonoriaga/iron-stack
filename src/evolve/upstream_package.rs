use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::evolve::upstream::{Finding, FindingClass, Report, ReportStatus};
use crate::privacy;

pub const REPORT_LABEL: &str = "evolve-report";
pub const FINGERPRINT_PREFIX: &str = "evolve-fingerprint: ";
const FINGERPRINT_LEN: usize = 12;

static EMAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").expect("valid regex"));
static IPV4: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b").expect("valid regex"));
static GIT_REMOTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:git@[^\s:]+:[^\s]+|https?://(?:github|gitlab|bitbucket)\.[a-z]+/[^\s]+)").expect("valid regex")
});
static ABS_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:~|/(?:home|Users|root|tmp|srv|var|opt))/[^\s"'`]*"#).expect("valid regex"));

pub fn class_name(class: FindingClass) -> &'static str {
    match class {
        FindingClass::CliError => "cli_error",
        FindingClass::HookError => "hook_error",
        FindingClass::GraphFog => "graph_fog",
        FindingClass::PromotedRule => "promoted_rule",
        FindingClass::CleanDefault => "clean_default",
    }
}

pub fn fingerprint(class: FindingClass, pattern: &str) -> String {
    let digest = Sha256::digest(format!("{}:{pattern}", class_name(class)).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect::<String>()[..FINGERPRINT_LEN].to_owned()
}

fn local_names() -> Vec<String> {
    let home = std::env::var("HOME").ok();
    let user = std::env::var("USER").ok();
    let host = std::fs::read_to_string("/etc/hostname").ok().map(|h| h.trim().to_owned());
    let mut names: Vec<String> = [home, user, host].into_iter().flatten().filter(|s| s.len() > 2).collect();
    names.sort_by_key(|s| std::cmp::Reverse(s.len()));
    names
}

pub fn scrub(text: &str) -> String {
    let mut out = privacy::redact(text);
    for name in local_names() {
        out = out.replace(&name, "<redacted>");
    }
    let out = GIT_REMOTE.replace_all(&out, "<remote>");
    let out = EMAIL.replace_all(&out, "<email>");
    let out = IPV4.replace_all(&out, "<ip>");
    ABS_PATH.replace_all(&out, "<path>").into_owned()
}

pub fn package(finding: &Finding, version: &str, now: u64) -> Report {
    let pattern = scrub(&finding.pattern);
    let fp = fingerprint(finding.class, &pattern);
    let body = format!(
        "Reported by iron evolve upstream (opt-in, owner-confirmed).\n\n- iron version: {version}\n- platform: {}/{}\n- class: {}\n- pattern: {pattern}\n- repro: {}\n- occurrences on this installation: {}\n\n{FINGERPRINT_PREFIX}{fp}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        class_name(finding.class),
        scrub(&finding.repro),
        finding.occurrences,
    );
    Report {
        fingerprint: fp,
        class: finding.class,
        title: format!("[evolve] {}", scrub(&finding.title)),
        body,
        labels: vec![REPORT_LABEL.to_owned()],
        created_at: now,
        status: ReportStatus::Pending,
        issue_number: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(pattern: &str) -> Finding {
        Finding { class: FindingClass::CliError, pattern: pattern.into(), title: format!("iron CLI: {pattern}"), repro: "iron memory graph refresh".into(), occurrences: 3 }
    }

    #[test]
    fn scrub_removes_paths_emails_ips_and_remotes() {
        let text = "failed at /home/alice/work/x.rs for bob@example.com via 10.0.0.12 from git@github.com:alice/private.git and ~/notes";
        let out = scrub(text);
        for leak in ["alice", "bob@example.com", "10.0.0.12", "private.git", "notes"] {
            assert!(!out.contains(leak), "{leak} leaked: {out}");
        }
    }

    #[test]
    fn scrub_removes_the_local_home_user_and_host() {
        for name in local_names() {
            assert!(!scrub(&format!("x {name} y")).contains(&name));
        }
    }

    #[test]
    fn fingerprint_is_stable_and_class_sensitive() {
        assert_eq!(fingerprint(FindingClass::CliError, "a"), fingerprint(FindingClass::CliError, "a"));
        assert_ne!(fingerprint(FindingClass::CliError, "a"), fingerprint(FindingClass::HookError, "a"));
        assert_eq!(fingerprint(FindingClass::CliError, "a").len(), FINGERPRINT_LEN);
    }

    #[test]
    fn package_builds_a_pending_labelled_report_ending_with_the_fingerprint() {
        let report = package(&finding("cannot open <path>"), "0.4.3", 7);
        assert_eq!(report.status, ReportStatus::Pending);
        assert_eq!(report.labels, vec![REPORT_LABEL]);
        assert!(report.body.trim_end().ends_with(&format!("{FINGERPRINT_PREFIX}{}", report.fingerprint)));
        assert!(report.body.contains("iron version: 0.4.3"));
    }
}
