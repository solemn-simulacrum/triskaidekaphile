//! The executor model: processor sharing over each machine's physical
//! cores, weighted by how many cores each run keeps busy. With `L` the sum
//! of the parallelism of the runs building on a machine, plus its owner's
//! load, every run there advances at `1 / max(1, L / cores)` of its solo
//! speed. Rates change only when a run starts or ends, or its staging
//! ends, so the clock jumps from one of those to the next with no time step.

use std::collections::BTreeMap;

/// A run's identity: its ticket in a replay, its index in an open loop.
pub type RunId = u64;

#[derive(Debug, Clone)]
enum Phase {
    /// Copying inputs in: a fixed time, which loads no core.
    Staging { left: f64 },
    /// Building: solo-seconds of work left.
    Building { left: f64 },
}

#[derive(Debug, Clone)]
struct Run {
    phase: Phase,
    work: f64,
    par: f64,
}

#[derive(Debug, Clone)]
pub struct Machine {
    pub cores: f64,
    /// Cores its owner keeps busy.
    pub owner: f64,
    runs: BTreeMap<RunId, Run>,
}

impl Machine {
    pub fn new(cores: f64, owner: f64) -> Machine {
        Machine {
            cores: cores.max(1.0),
            owner,
            runs: BTreeMap::new(),
        }
    }

    /// Cores its builds keep busy now.
    pub fn busy(&self) -> f64 {
        self.runs
            .values()
            .filter(|r| matches!(r.phase, Phase::Building { .. }))
            .map(|r| r.par)
            .sum()
    }

    fn rate(&self) -> f64 {
        1.0 / ((self.busy() + self.owner) / self.cores).max(1.0)
    }
}

/// What happened at an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Staged(RunId),
    /// Built: `work` solo-seconds done.
    Built(RunId),
}

#[derive(Debug, Clone)]
pub struct Model {
    now: f64,
    pub machines: Vec<Machine>,
}

impl Model {
    pub fn new(machines: Vec<Machine>) -> Model {
        Model { now: 0.0, machines }
    }

    pub fn now(&self) -> f64 {
        self.now
    }

    /// A run on `m`: `stage` seconds of staging, then `work` solo-seconds
    /// keeping `par` cores busy.
    pub fn start(&mut self, id: RunId, m: usize, stage: f64, work: f64, par: f64) {
        let phase = if stage > 0.0 {
            Phase::Staging { left: stage }
        } else {
            Phase::Building { left: work }
        };
        let prev = self.machines[m].runs.insert(
            id,
            Run {
                phase,
                work,
                par: par.max(0.0),
            },
        );
        assert!(prev.is_none(), "run {id} started twice");
    }

    /// Takes a run off its machine; whether it was there.
    pub fn stop(&mut self, id: RunId) -> bool {
        self.machines
            .iter_mut()
            .any(|m| m.runs.remove(&id).is_some())
    }

    pub fn running(&self, id: RunId) -> bool {
        self.machines.iter().any(|m| m.runs.contains_key(&id))
    }

    fn next(&self) -> Option<(f64, usize, RunId)> {
        let mut best: Option<(f64, usize, RunId)> = None;
        for (i, m) in self.machines.iter().enumerate() {
            let rate = m.rate();
            for (&id, r) in &m.runs {
                let t = self.now
                    + match r.phase {
                        Phase::Staging { left } => left,
                        Phase::Building { left } => left / rate,
                    };
                if best.is_none_or(|b| (t, id) < (b.0, b.2)) {
                    best = Some((t, i, id));
                }
            }
        }
        best
    }

    /// When the next event is, if any run is going.
    pub fn next_at(&self) -> Option<f64> {
        self.next().map(|n| n.0)
    }

    fn advance(&mut self, to: f64) {
        let dt = to - self.now;
        debug_assert!(dt >= -1e-9, "the clock went back");
        if dt > 0.0 {
            for m in &mut self.machines {
                let rate = m.rate();
                for r in m.runs.values_mut() {
                    match &mut r.phase {
                        Phase::Staging { left } => *left -= dt,
                        Phase::Building { left } => *left -= dt * rate,
                    }
                }
            }
        }
        self.now = self.now.max(to);
    }

    /// Moves the clock to the next event, if it comes by `limit`, and
    /// returns it; else moves the clock to `limit`.
    pub fn step(&mut self, limit: f64) -> Option<(f64, Event)> {
        match self.next() {
            Some((t, m, id)) if t <= limit => {
                self.advance(t);
                let run = self.machines[m].runs.get_mut(&id).expect("next run");
                match run.phase {
                    Phase::Staging { .. } => {
                        run.phase = Phase::Building { left: run.work };
                        Some((t, Event::Staged(id)))
                    }
                    Phase::Building { .. } => {
                        self.machines[m].runs.remove(&id);
                        Some((t, Event::Built(id)))
                    }
                }
            }
            _ => {
                self.advance(limit);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn runs_share_the_cores_they_overfill() {
        // two 4-core builds on 4 cores: each at half speed until the
        // shorter ends, then the other alone
        let mut m = Model::new(vec![Machine::new(4.0, 0.0)]);
        m.start(0, 0, 0.0, 10.0, 4.0);
        m.start(1, 0, 0.0, 20.0, 4.0);
        assert_eq!(m.step(f64::INFINITY), Some((20.0, Event::Built(0))));
        let (t, e) = m.step(f64::INFINITY).unwrap();
        assert!(close(t, 30.0) && e == Event::Built(1));
    }

    #[test]
    fn staging_loads_nothing_and_the_owner_does() {
        let mut m = Model::new(vec![Machine::new(2.0, 2.0)]);
        m.start(0, 0, 3.0, 10.0, 2.0);
        assert_eq!(m.step(f64::INFINITY), Some((3.0, Event::Staged(0))));
        // 2 build cores + 2 owner on 2 cores: half speed
        let (t, _) = m.step(f64::INFINITY).unwrap();
        assert!(close(t, 23.0));
    }

    #[test]
    fn a_stopped_run_frees_its_share() {
        let mut m = Model::new(vec![Machine::new(1.0, 0.0)]);
        m.start(0, 0, 0.0, 10.0, 1.0);
        m.start(1, 0, 0.0, 10.0, 1.0);
        assert_eq!(m.step(4.0), None);
        assert!(m.stop(1));
        // 2 s done of run 0's 10, then alone
        let (t, _) = m.step(f64::INFINITY).unwrap();
        assert!(close(t, 12.0));
    }
}
