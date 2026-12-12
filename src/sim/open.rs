//! The executor model on its own (gate 1): a recorded round's placements,
//! start times, staging and cancels are forced in, and the model predicts
//! when each build ends, from solo times fitted on the set's other rounds.

use super::model::{Event, Machine, Model, RunId};
use super::set::{Ended, RecordedRun, Set};
use super::truth::{Basis, Truth, timed};

#[derive(Debug, Clone)]
pub struct Prediction {
    pub name: String,
    pub host: String,
    /// Build time, staging aside, as recorded and as predicted.
    pub real: f64,
    pub predicted: f64,
}

impl Prediction {
    /// `max(predicted / real, real / predicted)`.
    pub fn error(&self) -> f64 {
        (self.predicted / self.real).max(self.real / self.predicted)
    }
}

/// Replays `held` with every decision forced, against `truth`: each timed
/// build's prediction, and when the last build ended.
pub fn replay(held: &RecordedRun, truth: &Truth) -> (Vec<Prediction>, f64) {
    let machines = held
        .profiles
        .iter()
        .map(|p| Machine::new(f64::from(p.physical_cores), 0.0))
        .collect();
    let mut model = Model::new(machines);
    let mut arrivals: Vec<usize> = (0..held.jobs.len()).collect();
    arrivals.sort_by(|&a, &b| {
        held.jobs[a]
            .start
            .total_cmp(&held.jobs[b].start)
            .then(a.cmp(&b))
    });
    // cancelled and failed runs end when the record says: that was decided
    let mut stops: Vec<usize> = (0..held.jobs.len())
        .filter(|&i| held.jobs[i].ended != Ended::Ok)
        .collect();
    stops.sort_by(|&a, &b| {
        held.jobs[a]
            .end
            .total_cmp(&held.jobs[b].end)
            .then(a.cmp(&b))
    });
    let (mut next_arrival, mut next_stop) = (0, 0);
    let mut out = Vec::new();
    let mut last = 0.0f64;
    loop {
        let ta = arrivals
            .get(next_arrival)
            .map_or(f64::INFINITY, |&i| held.jobs[i].start);
        let ts = stops
            .get(next_stop)
            .map_or(f64::INFINITY, |&i| held.jobs[i].end);
        let limit = ta.min(ts);
        if limit.is_infinite() && model.next_at().is_none() {
            break;
        }
        match model.step(limit) {
            Some((t, Event::Built(id))) => {
                let j = &held.jobs[id as usize];
                if j.ended == Ended::Ok {
                    last = last.max(t);
                }
                let host = &held.profiles[j.on].host;
                if timed(j)
                    && matches!(
                        truth.solo(&j.name, host).map(|s| s.basis),
                        Some(Basis::Recorded(_))
                    )
                {
                    out.push(Prediction {
                        name: j.name.clone(),
                        host: host.clone(),
                        real: j.built(),
                        predicted: t - j.start - j.stage,
                    });
                }
            }
            Some((_, Event::Staged(_))) => {}
            None if ts <= ta => {
                model.stop(stops[next_stop] as RunId);
                next_stop += 1;
            }
            None => {
                let i = arrivals[next_arrival];
                next_arrival += 1;
                let j = &held.jobs[i];
                let host = &held.profiles[j.on].host;
                // a job the other rounds never timed anywhere (a warm-up's
                // one-time dependency) loads its machine for as long as it
                // took; it is not among the predictions
                let work = truth
                    .solo(&j.name, host)
                    .map_or(j.built().max(0.0), |s| s.secs);
                model.start(i as RunId, j.on, j.stage, work, truth.par(&j.name));
            }
        }
    }
    (out, last)
}

/// Every round of `set` held out in turn.
pub fn leave_one_out(set: &Set) -> Vec<Prediction> {
    set.runs
        .iter()
        .flat_map(|held| replay(held, &Truth::fit(set, Some(held.round))).0)
        .collect()
}

/// The round's own schedule on the model: every run on its recorded
/// machine, starting the recorded gap after its inputs' simulated ends (at
/// its recorded time if it has none), and a losing copy stopped when its
/// job's winner ends. What changes is only the model's times, so this
/// makespan's error is the model's, apart from any decision.
pub fn follow(set: &Set, held: &RecordedRun, truth: &Truth) -> f64 {
    let deps: std::collections::BTreeMap<&str, &[String]> = set
        .dag
        .iter()
        .map(|n| (n.name.as_str(), n.deps.as_slice()))
        .collect();
    let winner: std::collections::BTreeMap<&str, usize> = held
        .jobs
        .iter()
        .enumerate()
        .filter(|(_, j)| j.ended == Ended::Ok)
        .map(|(i, j)| (j.name.as_str(), i))
        .collect();
    let machines = held
        .profiles
        .iter()
        .map(|p| Machine::new(f64::from(p.physical_cores), 0.0))
        .collect();
    let mut model = Model::new(machines);
    let mut sim_end: std::collections::BTreeMap<&str, f64> = std::collections::BTreeMap::new();
    let mut waiting: Vec<usize> = (0..held.jobs.len()).collect();
    let mut last = 0.0f64;
    // when a run may start: its recorded gap after its inputs' ends
    let release = |i: usize, sim_end: &std::collections::BTreeMap<&str, f64>| -> Option<f64> {
        let j = &held.jobs[i];
        let ds = deps.get(j.name.as_str()).copied().unwrap_or_default();
        let mut at = if ds.is_empty() { j.start } else { 0.0 };
        for d in ds {
            let real_end = held.jobs.get(*winner.get(d.as_str())?)?.end;
            at = at.max(sim_end.get(d.as_str())? + (j.start - real_end).max(0.0));
        }
        Some(at)
    };
    loop {
        let next = waiting
            .iter()
            .filter_map(|&i| release(i, &sim_end).map(|t| (t, i)))
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let limit = next.map_or(f64::INFINITY, |n| n.0);
        if limit.is_infinite() && model.next_at().is_none() {
            break;
        }
        match model.step(limit) {
            Some((t, Event::Built(id))) => {
                let j = &held.jobs[id as usize];
                if j.ended == Ended::Ok {
                    sim_end.insert(j.name.as_str(), t);
                    last = last.max(t);
                    // its losing copies stop now
                    for (k, o) in held.jobs.iter().enumerate() {
                        if k != id as usize && o.name == j.name {
                            model.stop(k as RunId);
                            waiting.retain(|&w| w != k);
                        }
                    }
                }
            }
            Some((_, Event::Staged(_))) => {}
            None => {
                let (_, i) = next.expect("a release");
                waiting.retain(|&w| w != i);
                let j = &held.jobs[i];
                if j.ended != Ended::Ok && sim_end.contains_key(j.name.as_str()) {
                    continue;
                }
                let host = &held.profiles[j.on].host;
                let work = truth
                    .work(&j.name, host)
                    .map_or(j.built().max(0.0), |s| s.secs);
                model.start(i as RunId, j.on, j.stage, work, truth.par(&j.name));
            }
        }
    }
    last
}
