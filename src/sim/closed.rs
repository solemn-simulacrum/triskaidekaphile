//! The real decisions against the model (gate 2). No recorded round kept
//! the history it started from (`bench/pool.sh` deletes it before the
//! warm-up, and version 1 records have no digest), so each round is
//! replayed in order from an empty history, as the set ran: the warm-up,
//! then each round up to the one judged, each learning into the history
//! the next reads. The truth for all of them leaves the judged round out.

use crate::history::History;

use super::set::{Ended, RecordedRun, Round, Set};
use super::truth::{Noise, Truth, median, noise};
use super::world::{Knobs, Replay, replay};

/// One recorded round against its replays.
#[derive(Debug, Clone)]
pub struct Judged {
    pub round: Round,
    pub real: f64,
    /// One makespan per seed.
    pub sims: Vec<f64>,
    pub real_builds: Vec<usize>,
    /// Per seed, finished builds per executor.
    pub sim_builds: Vec<Vec<usize>>,
    pub real_first: Vec<(String, usize)>,
    /// Seed 0's.
    pub sim_first: Vec<(String, usize)>,
    /// The round's own schedule on the model, no noise (`open::follow`).
    pub followed: f64,
    /// Per seed: second runs started (races and hedges).
    pub races: Vec<usize>,
    /// Per seed: where each long build (over half the makespan) won,
    /// by executor.
    pub long_on: Vec<Vec<(String, usize)>>,
    /// Per seed: the fitted share of build seconds, and whether the build
    /// that ended last had a fitted time.
    pub fitted: Vec<(f64, bool)>,
}

pub fn quantile(xs: &[f64], q: f64) -> f64 {
    let mut v = xs.to_vec();
    v.sort_by(f64::total_cmp);
    if v.is_empty() {
        return f64::NAN;
    }
    let at = q * (v.len() - 1) as f64;
    let (lo, hi) = (at.floor() as usize, at.ceil() as usize);
    v[lo] + (v[hi] - v[lo]) * (at - lo as f64)
}

impl Judged {
    pub fn median(&self) -> f64 {
        median(&self.sims)
    }

    pub fn off(&self) -> f64 {
        (self.median() - self.real).abs() / self.real
    }

    pub fn within(&self) -> bool {
        (quantile(&self.sims, 0.05)..=quantile(&self.sims, 0.95)).contains(&self.real)
    }

    /// The median over seeds of each executor's builds.
    pub fn builds(&self) -> Vec<f64> {
        (0..self.real_builds.len())
            .map(|e| {
                median(
                    &self
                        .sim_builds
                        .iter()
                        .map(|b| b[e] as f64)
                        .collect::<Vec<_>>(),
                )
            })
            .collect()
    }
}

fn real_builds(r: &RecordedRun) -> Vec<usize> {
    let mut n = vec![0; r.profiles.len()];
    for j in r.jobs.iter().filter(|j| j.build && j.ended == Ended::Ok) {
        n[j.on] += 1;
    }
    n
}

/// A seed for one round of one sequence.
fn seed_of(seed: u64, round: Round) -> u64 {
    seed.wrapping_mul(1_000_003)
        ^ match round {
            Round::Warmup => 0,
            Round::Nth(n) => u64::from(n),
        }
}

/// Replays `upto` and the rounds before it, in order, on each round's own
/// executors; returns `upto`'s replay.
fn sequence(set: &Set, upto: Round, truth: &Truth, seed: u64, noise: &Noise) -> Replay {
    let mut history = History::default();
    let mut last = None;
    for r in set.runs.iter().filter(|r| r.round <= upto) {
        let knobs = Knobs {
            seed: seed_of(seed, r.round),
            noise,
        };
        last = Some(replay(&set.dag, &r.profiles, truth, &mut history, knobs));
    }
    last.expect("the judged round")
}

/// Every round but the warm-up, `seeds` times each.
pub fn judge(set: &Set, seeds: u64) -> Vec<Judged> {
    let noise = noise(set);
    let siblings = set.siblings();
    set.rounds()
        .map(|r| {
            let truth = set.truth(Some(r.round), &siblings);
            let mut j = Judged {
                round: r.round,
                real: r.makespan,
                sims: Vec::new(),
                real_builds: real_builds(r),
                sim_builds: Vec::new(),
                real_first: r.first_round.clone(),
                sim_first: Vec::new(),
                fitted: Vec::new(),
                followed: super::open::follow(set, r, &truth),
                races: Vec::new(),
                long_on: Vec::new(),
            };
            for seed in 0..seeds {
                let rep = sequence(set, r.round, &truth, seed, &noise);
                j.sims.push(rep.makespan());
                j.sim_builds.push(rep.builds_on(r.profiles.len()));
                j.fitted.push(rep.fitted());
                j.races.push(rep.report.races);
                let span = rep.makespan();
                j.long_on.push(
                    rep.report
                        .trace
                        .iter()
                        .filter(|t| t.ok && !t.cancelled && t.end_s - t.start_s > span / 2.0)
                        .map(|t| (t.name.clone(), t.on))
                        .collect(),
                );
                if seed == 0 {
                    j.sim_first = rep.first_round();
                }
            }
            j
        })
        .collect()
}

/// The warm-up's first round, which started from an empty history for
/// real too, against the log's, job by job: the order among jobs tied on
/// rank is the drv paths', which a fresh salt reshuffles.
#[derive(Debug, Clone)]
pub struct FirstRound {
    pub placed: usize,
    /// Placed by both on the same machine.
    pub same_machine: usize,
    /// Placed by both with every machine's `run` term the same, to the
    /// rounding of the speed the log's header printed (two decimals).
    pub same_terms: usize,
    pub differences: Vec<String>,
}

pub fn warmup_first_round(set: &Set) -> Option<FirstRound> {
    let w = set.runs.iter().find(|r| r.round == Round::Warmup)?;
    if w.first_places.is_empty() {
        return None;
    }
    let truth = set.truth(None, &set.siblings());
    let noise = Noise::none();
    let rep = replay(
        &set.dag,
        &w.profiles,
        &truth,
        &mut History::default(),
        Knobs {
            seed: 0,
            noise: &noise,
        },
    );
    let sim = rep.first_places();
    let mut out = FirstRound {
        placed: w.first_places.len(),
        same_machine: 0,
        same_terms: 0,
        differences: Vec::new(),
    };
    for p in &w.first_places {
        let Some(s) = sim.iter().find(|s| s.name == p.name) else {
            out.differences
                .push(format!("{}: not placed in the sim's first round", p.name));
            continue;
        };
        out.same_machine += usize::from(s.on == p.on);
        let close = p.runs.len() == s.runs.len()
            && p.runs.iter().zip(&s.runs).all(|(a, b)| {
                let speed = w.profiles[a.0].speed;
                a.0 == b.0 && (a.1 - b.1).abs() <= a.1 * 0.005 / speed + 0.05
            });
        out.same_terms += usize::from(close);
        if s.on != p.on || !close {
            out.differences.push(format!(
                "{}: log on {} {:?}, sim on {} {:?}",
                p.name, p.on, p.runs, s.on, s.runs
            ));
        }
    }
    Some(out)
}

/// A whole set in order from an empty history, with one truth (every
/// round) and one set of executors (the first round's), so only what the
/// history learned differs from round to round: each round's makespans,
/// one per seed.
pub fn trend(set: &Set, seeds: u64) -> Vec<(Round, Vec<f64>)> {
    let noise = noise(set);
    let truth = set.truth(None, &set.siblings());
    let profiles = &set.rounds().next().expect("a round").profiles;
    let mut out: Vec<(Round, Vec<f64>)> = set.runs.iter().map(|r| (r.round, Vec::new())).collect();
    for seed in 0..seeds {
        let mut history = History::default();
        for (i, r) in set.runs.iter().enumerate() {
            let knobs = Knobs {
                seed: seed_of(seed, r.round),
                noise: &noise,
            };
            out[i]
                .1
                .push(replay(&set.dag, profiles, &truth, &mut history, knobs).makespan());
        }
    }
    out
}
