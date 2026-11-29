use serde::Serialize;
use serde_json::{Value, json};

const MIN_TURNS_PER_DAY: u64 = 10;
const FIT_DAYS: usize = 14;
const HORIZON_DAYS: usize = 7;
const MIN_FIT_POINTS: usize = 4;
const MAX_DAILY_SLOPE: f64 = 0.10;
const BAND_Z: f64 = 1.2816;
const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const TREND_FLAT: f64 = 0.005;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DayPoint {
    pub day: String,
    pub sessions: usize,
    pub turns: u64,
    pub cost: f64,
    pub startup_median: f64,
    pub per_turn_median: f64,
}

impl DayPoint {
    pub fn per_turn(&self) -> f64 {
        self.per_turn_median
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Projection {
    pub daily_change: f64,
    pub per_turn_next: f64,
    pub per_turn_low: f64,
    pub per_turn_high: f64,
    pub week_tokens: f64,
    pub change_since_peak: f64,
    pub fit_days: usize,
}

fn fit_log_linear(values: &[f64]) -> Option<(f64, f64, f64)> {
    let n = values.len() as f64;
    if values.len() < MIN_FIT_POINTS {
        return None;
    }
    let logs: Vec<f64> = values.iter().map(|v| v.max(1.0).ln()).collect();
    let mean_x = (n - 1.0) / 2.0;
    let mean_y = logs.iter().sum::<f64>() / n;
    let (mut sxy, mut sxx) = (0.0, 0.0);
    for (i, y) in logs.iter().enumerate() {
        let dx = i as f64 - mean_x;
        sxy += dx * (y - mean_y);
        sxx += dx * dx;
    }
    let slope = (sxy / sxx).clamp(-MAX_DAILY_SLOPE, MAX_DAILY_SLOPE);
    let intercept = mean_y - slope * mean_x;
    let residual: f64 = logs.iter().enumerate().map(|(i, y)| (y - intercept - slope * i as f64).powi(2)).sum();
    let sigma = (residual / (n - 2.0).max(1.0)).sqrt();
    Some((intercept, slope, sigma))
}

pub fn project(days: &[DayPoint]) -> Option<Projection> {
    let usable: Vec<&DayPoint> = days.iter().filter(|d| d.turns >= MIN_TURNS_PER_DAY).collect();
    let window: Vec<&DayPoint> = usable.iter().rev().take(FIT_DAYS).rev().copied().collect();
    let values: Vec<f64> = window.iter().map(|d| d.per_turn()).collect();
    let (intercept, slope, sigma) = fit_log_linear(&values)?;
    let horizon_mid = values.len() as f64 - 1.0 + (HORIZON_DAYS as f64 + 1.0) / 2.0;
    let next = (intercept + slope * values.len() as f64).exp();
    let mid_week = (intercept + slope * horizon_mid).exp();
    let recent: Vec<&&DayPoint> = window.iter().rev().take(HORIZON_DAYS).collect();
    let turns_per_day = recent.iter().map(|d| d.turns as f64).sum::<f64>() / recent.len() as f64;
    let peak = values.iter().copied().fold(0.0, f64::max);
    let last = *values.last()?;
    Some(Projection {
        daily_change: slope.exp() - 1.0,
        per_turn_next: next,
        per_turn_low: next * (-BAND_Z * sigma).exp(),
        per_turn_high: next * (BAND_Z * sigma).exp(),
        week_tokens: mid_week * turns_per_day * HORIZON_DAYS as f64,
        change_since_peak: if peak > 0.0 { last / peak - 1.0 } else { 0.0 },
        fit_days: values.len(),
    })
}

pub fn sparkline(values: &[f64]) -> String {
    let (lo, hi) = values.iter().fold((f64::MAX, f64::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
    let span = (hi - lo).max(f64::EPSILON);
    values
        .iter()
        .map(|v| SPARK[(((v - lo) / span) * (SPARK.len() - 1) as f64).round() as usize])
        .collect()
}

fn arrow(change: f64) -> &'static str {
    if change < -TREND_FLAT {
        "▼"
    } else if change > TREND_FLAT {
        "▲"
    } else {
        "▶"
    }
}

pub fn to_json(days: &[DayPoint]) -> Value {
    json!({"daily": days, "projection": project(days)})
}

pub fn render(report: &Value, kilo: fn(f64) -> String) -> Vec<String> {
    let days: Vec<DayPoint> = report
        .get("daily")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    Some(DayPoint {
                        day: r.get("day")?.as_str()?.to_owned(),
                        sessions: r.get("sessions")?.as_u64()? as usize,
                        turns: r.get("turns")?.as_u64()?,
                        cost: r.get("cost")?.as_f64()?,
                        startup_median: r.get("startup_median")?.as_f64()?,
                        per_turn_median: r.get("per_turn_median")?.as_f64()?,
                    })
                })
                .filter(|d| d.turns >= MIN_TURNS_PER_DAY)
                .collect()
        })
        .unwrap_or_default();
    let recent: Vec<&DayPoint> = days.iter().rev().take(FIT_DAYS).rev().collect();
    if recent.len() < MIN_FIT_POINTS {
        return Vec::new();
    }
    let first = recent.first().map(|d| d.day.get(5..).unwrap_or(&d.day)).unwrap_or_default();
    let last_day = recent.last().map(|d| d.day.get(5..).unwrap_or(&d.day)).unwrap_or_default();
    let per_turn: Vec<f64> = recent.iter().map(|d| d.per_turn()).collect();
    let startup: Vec<f64> = recent.iter().map(|d| d.startup_median).collect();
    let peak_startup = startup.iter().copied().fold(0.0, f64::max);
    let now_startup = startup.last().copied().unwrap_or(0.0);
    let startup_change = if peak_startup > 0.0 { now_startup / peak_startup - 1.0 } else { 0.0 };
    let mut lines = vec![
        format!("━━ daily trend {first} → {last_day} ━━"),
        format!(
            "  cost per message  {}  {} now (median session) · {} {:+.0}% vs peak",
            sparkline(&per_turn),
            kilo(per_turn.last().copied().unwrap_or(0.0)),
            arrow(per_turn.last().copied().unwrap_or(0.0) - per_turn.iter().copied().fold(0.0, f64::max)),
            (per_turn.last().copied().unwrap_or(0.0) / per_turn.iter().copied().fold(f64::MIN_POSITIVE, f64::max) - 1.0) * 100.0
        ),
        format!(
            "  startup load      {}  {} now · {} {:+.0}% vs peak {}",
            sparkline(&startup),
            kilo(now_startup),
            arrow(startup_change),
            startup_change * 100.0,
            kilo(peak_startup)
        ),
    ];
    if let Some(p) = report.get("projection").filter(|p| !p.is_null()) {
        let f = |k: &str| p.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        lines.push(format!(
            "  next 7 days (est) {} {:+.1}%/day · ~{} per message (80%: {}–{}) · ~{} tokens/week",
            arrow(f("daily_change")),
            f("daily_change") * 100.0,
            kilo(f("per_turn_next")),
            kilo(f("per_turn_low")),
            kilo(f("per_turn_high")),
            kilo(f("week_tokens"))
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(i: usize, per_turn: f64) -> DayPoint {
        DayPoint { day: format!("2026-11-{:02}", i + 1), sessions: 5, turns: 100, cost: per_turn * 100.0, startup_median: 40_000.0, per_turn_median: per_turn }
    }

    #[test]
    fn recovers_a_steady_decline_and_projects_forward() {
        let days: Vec<DayPoint> = (0..10).map(|i| day(i, 1_000_000.0 * 0.95f64.powi(i as i32))).collect();
        let p = project(&days).unwrap();
        assert!((p.daily_change + 0.05).abs() < 1e-6, "{}", p.daily_change);
        assert!((p.per_turn_next - 1_000_000.0 * 0.95f64.powi(10)).abs() < 1.0);
        assert!(p.per_turn_low <= p.per_turn_next && p.per_turn_next <= p.per_turn_high);
        assert!(p.change_since_peak < -0.3);
    }

    #[test]
    fn caps_wild_slopes_and_needs_enough_days() {
        let crash: Vec<DayPoint> = (0..6).map(|i| day(i, 1_000_000.0 * 0.5f64.powi(i as i32))).collect();
        assert!((project(&crash).unwrap().daily_change - ((-MAX_DAILY_SLOPE).exp() - 1.0)).abs() < 1e-9);
        assert!(project(&crash[..3]).is_none());
        let quiet: Vec<DayPoint> = (0..6).map(|i| DayPoint { turns: 2, ..day(i, 1.0) }).collect();
        assert!(project(&quiet).is_none(), "days with too few messages are ignored");
    }

    #[test]
    fn sparkline_spans_the_full_range() {
        assert_eq!(sparkline(&[1.0, 5.0, 9.0]), "▁▅█");
        assert_eq!(sparkline(&[3.0, 3.0]).chars().count(), 2);
    }
}
