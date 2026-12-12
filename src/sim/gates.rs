//! The simulator's checks against the recorded sets
//! (`docs/research/simulator.md`, "Validation"), as numbers.

use std::fmt;

use super::open::{self, Prediction};
use super::set::Set;

/// The wide sets of 10 December with three rounds or more, as
/// `fit_contention.py '2026-12-1*-wide-*'` takes them.
pub fn wide_sets() -> Vec<String> {
    let dir = super::set::repo().join("bench/results");
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str().map(String::from))
        .filter(|n| n.starts_with("2026-12-1") && n.contains("-wide-"))
        .collect();
    out.sort();
    out
}

/// Quantiles of the error ratio.
#[derive(Debug, Clone, Copy)]
pub struct Spread {
    pub n: usize,
    pub median: f64,
    pub p90: f64,
}

impl Spread {
    pub fn of(errors: &[f64]) -> Spread {
        let mut e: Vec<f64> = errors.iter().map(|x| x.ln()).collect();
        e.sort_by(f64::total_cmp);
        // the fit script's quantile: the element at q (n - 1), rounded down
        let q = |x: f64| {
            e.get((x * (e.len().max(1) - 1) as f64) as usize)
                .map_or(f64::NAN, |v| v.exp())
        };
        Spread {
            n: e.len(),
            median: q(0.5),
            p90: q(0.9),
        }
    }
}

impl fmt::Display for Spread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "n={:4} median x{:.3} p90 x{:.3}",
            self.n, self.median, self.p90
        )
    }
}

/// Gate 1 over some sets: every round held out in turn, its builds
/// predicted from the others with placements forced.
pub fn gate1(sets: &[Set], only: Option<&[&str]>) -> (Spread, Vec<Prediction>) {
    let preds: Vec<Prediction> = sets
        .iter()
        .filter(|s| s.runs.len() >= 3)
        .flat_map(open::leave_one_out)
        .filter(|p| only.is_none_or(|o| o.iter().any(|n| p.name.starts_with(n))))
        .collect();
    let errors: Vec<f64> = preds.iter().map(Prediction::error).collect();
    (Spread::of(&errors), preds)
}

/// One of gate 1's groups, and the bounds the doc set for it from what the
/// fit script reached, with margin.
pub struct Gate1 {
    pub group: &'static str,
    pub sets: Vec<String>,
    /// Only builds whose name starts with one of these.
    pub only: Option<&'static [&'static str]>,
    pub median: f64,
    pub p90: Option<f64>,
}

pub fn gate1_groups() -> Vec<Gate1> {
    vec![
        Gate1 {
            group: "wide",
            sets: wide_sets(),
            only: None,
            median: 1.10,
            p90: Some(1.35),
        },
        Gate1 {
            group: "two1",
            sets: vec!["2026-12-10-wide-two1".into()],
            only: None,
            median: 1.12,
            p90: Some(1.60),
        },
        Gate1 {
            group: "mixed-1, the two long builds",
            sets: vec!["2026-12-11-mixed-1".into()],
            only: Some(&["cockatrice", "rhystic-tracker"]),
            median: 1.10,
            p90: None,
        },
    ]
}

/// Each group's spread, and whether it is within its bounds.
pub fn check_gate1() -> Result<Vec<(Gate1, Spread, bool)>, String> {
    gate1_groups()
        .into_iter()
        .map(|g| {
            let sets = g
                .sets
                .iter()
                .map(|n| Set::load(n))
                .collect::<Result<Vec<_>, _>>()?;
            let (s, _) = gate1(&sets, g.only);
            let ok = s.n > 0 && s.median <= g.median && g.p90.is_none_or(|p| s.p90 <= p);
            Ok((g, s, ok))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wide sets' 1,757 builds are the fit script's: the same rounds
    /// (warm-ups included) and the same filter.
    #[test]
    fn gate1_holds() {
        let groups = check_gate1().unwrap();
        assert_eq!(groups[0].1.n, 1757);
        for (g, s, ok) in groups {
            assert!(ok, "gate 1, {}: {s}", g.group);
        }
    }
}
