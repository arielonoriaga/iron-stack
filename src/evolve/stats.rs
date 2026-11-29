pub fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) { (sorted[mid - 1] + sorted[mid]) / 2.0 } else { sorted[mid] }
}

fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.5 * z);
    let poly = -z * z - 1.265_512_23
        + t * (1.000_023_68
            + t * (0.374_091_96
                + t * (0.096_784_18
                    + t * (-0.186_288_06
                        + t * (0.278_868_07 + t * (-1.135_203_98 + t * (1.488_515_87 + t * (-0.822_152_23 + t * 0.170_872_77))))))));
    let r = t * poly.exp();
    if x >= 0.0 { r } else { 2.0 - r }
}

pub fn normal_cdf(z: f64) -> f64 {
    0.5 * erfc(-z / std::f64::consts::SQRT_2)
}

pub fn mann_whitney_less(a: &[f64], b: &[f64]) -> f64 {
    let (n1, n2) = (a.len() as f64, b.len() as f64);
    if a.is_empty() || b.is_empty() {
        return 1.0;
    }
    let mut all: Vec<(f64, bool)> = a.iter().map(|v| (*v, true)).chain(b.iter().map(|v| (*v, false))).collect();
    all.sort_by(|x, y| x.0.total_cmp(&y.0));
    let n = all.len();
    let mut rank_a = 0.0;
    let mut tie_term = 0.0;
    let mut i = 0;
    while i < n {
        let mut j = i;
        while j + 1 < n && all[j + 1].0 == all[i].0 {
            j += 1;
        }
        let ties = (j - i + 1) as f64;
        let mid_rank = (i + j) as f64 / 2.0 + 1.0;
        rank_a += mid_rank * all[i..=j].iter().filter(|x| x.1).count() as f64;
        tie_term += ties.powi(3) - ties;
        i = j + 1;
    }
    let u = rank_a - n1 * (n1 + 1.0) / 2.0;
    let total = n1 + n2;
    let variance = n1 * n2 / 12.0 * ((total + 1.0) - tie_term / (total * (total - 1.0)));
    if variance <= 0.0 {
        return 1.0;
    }
    let z = (u - n1 * n2 / 2.0 + 0.5) / variance.sqrt();
    normal_cdf(z)
}

fn ln_factorials(n: usize) -> Vec<f64> {
    let mut table = vec![0.0; n + 1];
    for i in 1..=n {
        table[i] = table[i - 1] + (i as f64).ln();
    }
    table
}

pub fn fisher_greater(x1: usize, n1: usize, x2: usize, n2: usize) -> f64 {
    if n1 == 0 || n2 == 0 {
        return 1.0;
    }
    let total = n1 + n2;
    let successes = x1 + x2;
    let lf = ln_factorials(total);
    let ln_choose = |n: usize, k: usize| lf[n] - lf[k] - lf[n - k];
    let denominator = ln_choose(total, successes);
    let high = successes.min(n1);
    let low = successes.saturating_sub(n2);
    (x1.max(low)..=high).map(|k| (ln_choose(n1, k) + ln_choose(n2, successes - k) - denominator).exp()).sum::<f64>().min(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fisher_matches_a_known_table() {
        let p = fisher_greater(8, 10, 2, 10);
        assert!((p - 0.011_485).abs() < 1e-4, "{p}");
        assert!((fisher_greater(1, 10, 1, 10) - 0.763_16).abs() < 1e-3);
    }

    #[test]
    fn mann_whitney_detects_a_shift_and_not_noise() {
        let low: Vec<f64> = (0..30).map(f64::from).collect();
        let high: Vec<f64> = (10..40).map(f64::from).collect();
        assert!(mann_whitney_less(&low, &high) < 0.01);
        assert!(mann_whitney_less(&high, &low) > 0.99);
        assert!((mann_whitney_less(&low, &low) - 0.5).abs() < 0.05);
        assert!((normal_cdf(1.959_964) - 0.975).abs() < 1e-5);
    }

    #[test]
    fn median_handles_even_and_empty() {
        assert_eq!(median(&[3.0, 1.0, 2.0, 4.0]), 2.5);
        assert_eq!(median(&[]), 0.0);
    }
}
