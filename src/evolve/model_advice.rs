use std::collections::BTreeMap;

use crate::evolve::cost::{CostWeights, TranscriptStats};

const STRONG_MODEL_MARKERS: &[&str] = &["opus", "fable"];
pub const MIN_RUNS: usize = 10;
pub const READ_ONLY_SHARE: f64 = 0.9;
const MIN_KNOWN_MODEL_RUNS: usize = 5;

#[derive(Debug, Clone, PartialEq)]
pub struct ModelAdvice {
    pub agent_type: String,
    pub runs: usize,
    pub read_only_runs: usize,
    pub known_model_runs: usize,
    pub strong_runs: usize,
    pub strong_tokens: u64,
}

const MILLION: f64 = 1_000_000.0;

impl ModelAdvice {
    pub fn note(&self) -> String {
        format!(
            "{}/{} runs made no file edits · {}/{} with a known model ran on the strongest one · ~{:.1}M weighted tokens there",
            self.read_only_runs, self.runs, self.strong_runs, self.known_model_runs, self.strong_tokens as f64 / MILLION
        )
    }
}

fn is_strong(model: Option<&str>) -> bool {
    model.is_some_and(|m| STRONG_MODEL_MARKERS.iter().any(|marker| m.contains(marker)))
}

pub fn advise(stats: &[TranscriptStats], min_runs: usize, read_only_share: f64) -> Vec<ModelAdvice> {
    let weights = CostWeights::default();
    let mut by_type: BTreeMap<&str, ModelAdvice> = BTreeMap::new();
    for s in stats.iter().filter(|s| s.subagent) {
        let Some(agent_type) = s.agent_type.as_deref() else { continue };
        let entry = by_type.entry(agent_type).or_insert_with(|| ModelAdvice {
            agent_type: agent_type.to_owned(),
            runs: 0,
            read_only_runs: 0,
            known_model_runs: 0,
            strong_runs: 0,
            strong_tokens: 0,
        });
        entry.runs += 1;
        entry.read_only_runs += usize::from(s.edit_tool_uses == 0);
        entry.known_model_runs += usize::from(s.model.is_some());
        if is_strong(s.model.as_deref()) {
            entry.strong_runs += 1;
            entry.strong_tokens += s.weighted(&weights) as u64;
        }
    }
    let mut advice: Vec<ModelAdvice> = by_type
        .into_values()
        .filter(|a| a.runs >= min_runs)
        .filter(|a| a.read_only_runs as f64 / a.runs as f64 >= read_only_share)
        .filter(|a| a.known_model_runs >= MIN_KNOWN_MODEL_RUNS && a.strong_runs * 2 > a.known_model_runs)
        .collect();
    advice.sort_by_key(|a| std::cmp::Reverse(a.strong_tokens));
    advice
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(agent: &str, model: &str, edits: u64) -> TranscriptStats {
        TranscriptStats {
            subagent: true,
            agent_type: Some(agent.into()),
            model: Some(model.into()).filter(|m: &String| !m.is_empty()),
            edit_tool_uses: edits,
            cache_read: 1_000_000,
            ..TranscriptStats::default()
        }
    }

    #[test]
    fn flags_read_only_types_running_on_the_strongest_model() {
        let mut stats = Vec::new();
        stats.extend((0..12).map(|_| run("searcher", "claude-opus-5-5", 0)));
        stats.extend((0..12).map(|_| run("builder", "claude-opus-5-5", 3)));
        stats.extend((0..12).map(|_| run("fetcher", "claude-haiku-5-5", 0)));
        stats.extend((0..3).map(|_| run("rare", "claude-opus-5-5", 0)));
        stats.extend((0..8).map(|_| run("searcher", "", 0)));
        stats.extend((0..11).map(|_| run("unknown", "", 0)));
        stats.push(run("unknown", "claude-opus-5-5", 0));
        let advice = advise(&stats, MIN_RUNS, READ_ONLY_SHARE);
        assert_eq!(advice.len(), 1, "{advice:?}");
        assert_eq!(advice[0].agent_type, "searcher");
        assert_eq!(advice[0].strong_runs, 12);
        assert_eq!(advice[0].strong_tokens, 12 * 100_000);
    }
}
