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

/// Replays `held` with every decision forced, against `truth`.
pub fn replay(held: &RecordedRun, truth: &Truth) -> Vec<Prediction> {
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
    out
}

/// Every round of `set` held out in turn.
pub fn leave_one_out(set: &Set) -> Vec<Prediction> {
    set.runs
        .iter()
        .flat_map(|held| replay(held, &Truth::fit(set, Some(held.round))))
        .collect()
}
