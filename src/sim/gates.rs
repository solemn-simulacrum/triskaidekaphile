//! The simulator's checks against the recorded sets
//! (`docs/research/simulator.md`, "Validation"), as numbers.

use std::fmt;

use super::closed;
use super::open::{self, Prediction};
use super::set::{Round, Set};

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

/// Gate 2 for one set: each round replayed `seeds` times with the real
/// decisions (`closed::judge`).
pub struct Gate2 {
    pub set: String,
    pub judged: Vec<closed::Judged>,
    /// How far the median round's sim median may be from it.
    pub median_bound: f64,
    pub first: Option<closed::FirstRound>,
}

/// A single round may be off by this much.
pub const ROUND_BOUND: f64 = 0.25;
/// This share of rounds falls within the sim's 5th to 95th percentile.
pub const WITHIN_SHARE: f64 = 0.8;
/// Builds per executor, either way.
pub const BUILDS_BOUND: f64 = 2.0;

/// The sets gate 2 uses, and the bound on each one's median round:
/// mixed-1's makespan is its two long builds, which gate 1 covers.
pub fn gate2_sets() -> Vec<(&'static str, f64)> {
    vec![
        ("2026-12-11-mixed-1", 0.05),
        ("2026-12-10-wide-two1", 0.10),
        ("2026-12-10-wide-full1", 0.10),
        ("2026-12-10-wide-full2", 0.10),
        ("2026-12-10-wide-three6", 0.10),
    ]
}

impl Gate2 {
    pub fn run(name: &str, median_bound: f64, seeds: u64) -> Result<Gate2, String> {
        let set = Set::load(name)?;
        Ok(Gate2 {
            set: name.to_string(),
            judged: closed::judge(&set, seeds),
            median_bound,
            first: closed::warmup_first_round(&set),
        })
    }

    /// The round whose real makespan is the set's median.
    pub fn median_round(&self) -> &closed::Judged {
        let mut v: Vec<&closed::Judged> = self.judged.iter().collect();
        v.sort_by(|a, b| a.real.total_cmp(&b.real));
        v[(v.len() - 1) / 2]
    }

    pub fn median_ok(&self) -> bool {
        self.median_round().off() <= self.median_bound
    }

    pub fn worst(&self) -> f64 {
        self.judged
            .iter()
            .map(closed::Judged::off)
            .fold(0.0, f64::max)
    }

    pub fn within(&self) -> usize {
        self.judged.iter().filter(|j| j.within()).count()
    }

    /// Rounds whose every executor got within `BUILDS_BOUND` of its
    /// recorded builds.
    pub fn builds_ok(&self) -> usize {
        self.judged
            .iter()
            .filter(|j| {
                j.builds()
                    .iter()
                    .zip(&j.real_builds)
                    .all(|(s, &r)| (s - r as f64).abs() <= BUILDS_BOUND)
            })
            .count()
    }
}

/// Gate 2's last part: `two1` from an empty history, in order, with only
/// the history differing from round to round. The medians of rounds 1-2
/// and 4-5, simulated and real.
pub struct Trend {
    pub sim_early: f64,
    pub sim_late: f64,
    pub real_early: f64,
    pub real_late: f64,
    /// Of the seeds, the share whose rounds 4-5 were slower than 1-2.
    pub slower_share: f64,
}

pub fn trend(seeds: u64) -> Result<Trend, String> {
    let set = Set::load("2026-12-10-wide-two1")?;
    let t = closed::trend(&set, seeds);
    let at = |r: u32| &t.iter().find(|x| x.0 == Round::Nth(r)).expect("a round").1;
    let real = |r: u32| {
        set.runs
            .iter()
            .find(|x| x.round == Round::Nth(r))
            .expect("a round")
            .makespan
    };
    let mean2 = |a: &[f64], b: &[f64]| -> Vec<f64> {
        a.iter().zip(b).map(|(x, y)| (x + y) / 2.0).collect()
    };
    let early = mean2(at(1), at(2));
    let late = mean2(at(4), at(5));
    Ok(Trend {
        sim_early: super::truth::median(&early),
        sim_late: super::truth::median(&late),
        real_early: (real(1) + real(2)) / 2.0,
        real_late: (real(4) + real(5)) / 2.0,
        slower_share: early.iter().zip(&late).filter(|(e, l)| l > e).count() as f64
            / early.len().max(1) as f64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wide sets' 1,757 builds are the fit script's: the same rounds
    /// (warm-ups included) and the same filter.
    /// The real decisions replay mixed-1, two1 and full2 against the model
    /// and land within a quarter of every recorded round, and the wide
    /// sets' median rounds within gate 2's 10%: a change that breaks the
    /// seam between the decisions and a world (a launch lost, a clock that
    /// does not move, a cancel never handed back) fails here. Gate 2 as a
    /// whole does not hold on these version 1 sets (docs/research/
    /// simulator.md, "As built (step 5)"); `triskaidekaphile sim gates`
    /// prints it.
    #[test]
    fn replays_land_near_every_recorded_round() {
        for (name, median_bound) in [
            ("2026-12-11-mixed-1", ROUND_BOUND),
            ("2026-12-10-wide-two1", 0.10),
            ("2026-12-10-wide-full2", 0.10),
        ] {
            let g = Gate2::run(name, median_bound, 4).unwrap();
            for j in &g.judged {
                assert!(
                    j.off() <= ROUND_BOUND,
                    "{name} {}: real {:.1}, sim {:?}",
                    j.round.tag(),
                    j.real,
                    j.sims
                );
                let all: usize = j.real_builds.iter().sum();
                assert!(
                    j.sim_builds.iter().all(|b| b.iter().sum::<usize>() == all),
                    "{name} {}: a replay built {:?} of {all}",
                    j.round.tag(),
                    j.sim_builds
                );
            }
            assert!(
                g.median_ok(),
                "{name}: median round {:.1}% off",
                100.0 * g.median_round().off()
            );
        }
    }

    #[test]
    fn gate1_holds() {
        let groups = check_gate1().unwrap();
        assert_eq!(groups[0].1.n, 1757);
        for (g, s, ok) in groups {
            assert!(ok, "gate 1, {}: {s}", g.group);
        }
    }
}
