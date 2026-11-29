use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingClass {
    CliError,
    HookError,
    GraphFog,
    PromotedRule,
    CleanDefault,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub class: FindingClass,
    pub pattern: String,
    pub title: String,
    pub repro: String,
    pub occurrences: u32,
}

pub struct Sources<'a> {
    pub claude_root: &'a Path,
    pub evolve_dir: &'a Path,
    pub graph_db: Option<&'a Path>,
    pub proposals_file: Option<&'a Path>,
    pub since_days: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportStatus {
    Pending,
    Sent,
    Upvoted,
    Dismissed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub fingerprint: String,
    pub class: FindingClass,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    pub created_at: u64,
    pub status: ReportStatus,
    pub issue_number: Option<u64>,
}
