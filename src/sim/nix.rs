//! Nix's scheduling as a second policy on the same executor model, so
//! "triskaidekaphile against Nix" can be asked of the simulator. Read from
//! Determinate Nix 3.24.5 (`libstore/build/worker.cc`,
//! `derivation-building-goal.cc`, `nix/build-remote/build-remote.cc`):
//!
//! - **Order.** A goal's subgoals are made when it first works and are
//!   woken in the worker's next pass, and a pass works its awake goals in
//!   key order (`dd$<name>$<path>`). So builds are tried by their
//!   discovery depth from the root, then by name: `full2` r1's log starts
//!   the 13 builds right under the root in name order, then gmp, libxml2,
//!   pcre2, xz and zstd (two levels down), then ncurses (three).
//! - **Placement.** Every build but a `preferLocalBuild` one goes to the
//!   build hook first, which takes the remote machine with a free slot and
//!   the lowest `running / speedFactor` (running counted in slots, not as
//!   a share of max-jobs), a higher speedFactor on a tie, then fewer
//!   running, then the machines file's order. With no remote slot free the
//!   hook declines if a local slot is free (the build runs at home), and
//!   postpones otherwise.
//! - **Waits.** A postponed build is tried again only when
//!   `build-poll-interval` (5 s in nixconf) has passed since the waiting
//!   began or was last woken, not when a slot frees. A build waiting for a
//!   local slot is woken when a local build ends.
//! - **Resources.** Every build gets every thread (`cores = 0`) and keeps
//!   its measured parallelism busy, under the same processor sharing.
//! - **Overhead.** A remote build holds its slot for a fixed time besides
//!   the build: the ssh session, the hook, copying inputs there and
//!   outputs back. One constant, calibrated on `full1`.
//!
//! Version 1 models the static machines file: the deployed pool's probe,
//! which lowers a peer's max-jobs under load, is not modelled.

use std::collections::{BTreeMap, VecDeque};

use super::model::{Event, Machine, Model, RunId};
use super::set::{DagNode, NixMachine, Set};
use super::truth::{Basis, Noise, Truth};

/// `build-poll-interval` in nixconf.
pub const POLL: f64 = 5.0;

/// A machine Nix builds on.
#[derive(Debug, Clone)]
pub struct Slots {
    /// The host's key in the truth table (`local`, `ssh:HOST`).
    pub host: String,
    pub cores: f64,
    pub max_jobs: u32,
    pub speed_factor: f64,
}

/// Nix's machines: home (`max-jobs`) and the machines file, in its order.
#[derive(Debug, Clone)]
pub struct Pool {
    pub home: Slots,
    pub remotes: Vec<Slots>,
}

/// Which machines file a Nix round had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    /// `nix-pool-full`: every remote at max-jobs = its threads.
    Full,
    /// `nix-pool`: the machines file as `env.txt` recorded it.
    Deployed,
}

impl Pool {
    /// From a set's machines file and its first round's executors (for
    /// threads and physical cores); home's max-jobs is `auto`, its threads.
    pub fn of(set: &Set, variant: Variant) -> Result<Pool, String> {
        let profiles = &set.runs.first().ok_or("no rounds")?.profiles;
        let slots =
            |host: &str, max_jobs: Option<u32>, speed_factor: f64| -> Result<Slots, String> {
                let p = profiles
                    .iter()
                    .find(|p| p.host == host)
                    .ok_or_else(|| format!("{}: no executor is {host}", set.name))?;
                Ok(Slots {
                    host: host.to_string(),
                    cores: f64::from(p.physical_cores),
                    max_jobs: max_jobs.unwrap_or(p.cap.cpu_milli / 1000),
                    speed_factor,
                })
            };
        let remotes = set
            .nix_machines
            .iter()
            .map(|m: &NixMachine| {
                let max = match variant {
                    Variant::Full => None,
                    Variant::Deployed => Some(m.max_jobs),
                };
                slots(&format!("ssh:{}", m.host), max, m.speed_factor)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Pool {
            home: slots("local", None, 1.0)?,
            remotes,
        })
    }
}

/// Where a build ran: home, or the remote at this index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum On {
    Home,
    Remote(usize),
}

#[derive(Debug, Clone)]
enum State {
    /// Waiting for this many inputs.
    Blocked(usize),
    /// Turned down by the hook, tried again at the next poll.
    Postponed,
    /// `preferLocalBuild`, waiting for a local slot.
    WantsSlot,
    Running(On),
    Done,
}

/// One simulated `nix build`.
pub struct NixRun {
    pub makespan: f64,
    /// Every build's machine, in the order they started, with the time.
    pub starts: Vec<(String, On, f64)>,
    /// Of the build seconds, the share from fitted solo times.
    pub fitted: f64,
}

/// The node's breadth-first distance from the roots.
fn depths(dag: &[DagNode]) -> Vec<usize> {
    let index: BTreeMap<&str, usize> = dag
        .iter()
        .enumerate()
        .map(|(i, n)| (n.name.as_str(), i))
        .collect();
    let mut depth = vec![usize::MAX; dag.len()];
    let mut queue: VecDeque<usize> = (0..dag.len())
        .filter(|&i| !dag.iter().any(|n| n.deps.contains(&dag[i].name)))
        .collect();
    for &r in &queue {
        depth[r] = 0;
    }
    while let Some(i) = queue.pop_front() {
        for d in &dag[i].deps {
            let j = index[d.as_str()];
            if depth[j] == usize::MAX {
                depth[j] = depth[i] + 1;
                queue.push_back(j);
            }
        }
    }
    depth
}

/// Nix reads a structured-attrs derivation's `preferLocalBuild` from its
/// `__json`, which triskaidekaphile does not (`set::DagNode::nix`).
fn prefer_local(n: &DagNode) -> bool {
    n.nix.as_ref().map_or(n.prefer_local, |x| x.prefer_local)
}

struct Sim<'a> {
    dag: &'a [DagNode],
    pool: &'a Pool,
    truth: &'a Truth,
    noise: &'a Noise,
    seed: u64,
    overhead: f64,
    model: Model,
    state: Vec<State>,
    order: Vec<(usize, &'a str)>,
    home_running: u32,
    remote_running: Vec<u32>,
    poll_from: Option<f64>,
    starts: Vec<(String, On, f64)>,
    secs: f64,
    fitted: f64,
}

impl Sim<'_> {
    fn key(&self, i: usize) -> (usize, &str) {
        self.order[i]
    }

    /// The hook's pick: a free remote, lowest load per speed factor, ties
    /// to the higher factor, then the lower load, then the file's order.
    fn hook(&self) -> Option<usize> {
        let mut best: Option<usize> = None;
        for (i, m) in self.pool.remotes.iter().enumerate() {
            let load = f64::from(self.remote_running[i]);
            if self.remote_running[i] >= m.max_jobs {
                continue;
            }
            let better = match best {
                None => true,
                Some(b) => {
                    let (bl, bm) = (f64::from(self.remote_running[b]), &self.pool.remotes[b]);
                    let (x, y) = (load / m.speed_factor, bl / bm.speed_factor);
                    x < y
                        || (x == y
                            && (m.speed_factor > bm.speed_factor
                                || (m.speed_factor == bm.speed_factor && load < bl)))
                }
            };
            if better {
                best = Some(i);
            }
        }
        best
    }

    fn start(&mut self, i: usize, on: On) {
        let n = &self.dag[i];
        let (machine, host, stage) = match on {
            On::Home => {
                self.home_running += 1;
                (0, &self.pool.home.host, 0.0)
            }
            On::Remote(r) => {
                self.remote_running[r] += 1;
                (r + 1, &self.pool.remotes[r].host, self.overhead)
            }
        };
        let solo = self
            .truth
            .work(&n.name, host)
            .unwrap_or_else(|| panic!("no recorded time of {} anywhere", n.name));
        let key = super::world::noise_key(self.seed, &n.name, machine, 1);
        let work = solo.secs * (self.noise.sigma(&n.name) * super::world::normal(key)).exp();
        if solo.basis == Basis::Fitted {
            self.fitted += work;
        }
        self.secs += work;
        self.model
            .start(i as RunId, machine, stage, work, self.truth.par(&n.name));
        self.state[i] = State::Running(on);
        self.starts.push((n.name.clone(), on, self.model.now()));
    }

    /// One goal's turn: locally if it prefers that, else the hook.
    fn attempt(&mut self, i: usize) {
        let home_free = self.home_running < self.pool.home.max_jobs;
        if prefer_local(&self.dag[i]) {
            if home_free {
                self.start(i, On::Home);
            } else {
                self.state[i] = State::WantsSlot;
            }
            return;
        }
        match self.hook() {
            Some(r) => self.start(i, On::Remote(r)),
            None if home_free => self.start(i, On::Home),
            None => {
                if self.poll_from.is_none() {
                    self.poll_from = Some(self.model.now());
                }
                self.state[i] = State::Postponed;
            }
        }
    }

    fn attempt_all(&mut self, mut goals: Vec<usize>) {
        goals.sort_by_key(|&i| self.key(i));
        for i in goals {
            self.attempt(i);
        }
    }

    fn waiting(&self, which: fn(&State) -> bool) -> Vec<usize> {
        (0..self.dag.len())
            .filter(|&i| which(&self.state[i]))
            .collect()
    }
}

/// One `nix build` of `set`'s plan on `pool`.
pub fn run(
    dag: &[DagNode],
    pool: &Pool,
    truth: &Truth,
    noise: &Noise,
    seed: u64,
    overhead: f64,
) -> NixRun {
    let depth = depths(dag);
    let machines = std::iter::once(&pool.home)
        .chain(&pool.remotes)
        .map(|s| Machine::new(s.cores, 0.0))
        .collect();
    let mut sim = Sim {
        dag,
        pool,
        truth,
        noise,
        seed,
        overhead,
        model: Model::new(machines),
        state: dag.iter().map(|n| State::Blocked(n.deps.len())).collect(),
        order: dag
            .iter()
            .zip(&depth)
            .map(|(n, &d)| (d, n.name.as_str()))
            .collect(),
        home_running: 0,
        remote_running: vec![0; pool.remotes.len()],
        poll_from: None,
        starts: Vec::new(),
        secs: 0.0,
        fitted: 0.0,
    };
    let dependents: Vec<Vec<usize>> = (0..dag.len())
        .map(|i| {
            (0..dag.len())
                .filter(|&j| dag[j].deps.contains(&dag[i].name))
                .collect()
        })
        .collect();
    let ready: Vec<usize> = (0..dag.len()).filter(|&i| dag[i].deps.is_empty()).collect();
    sim.attempt_all(ready);
    let mut last = 0.0f64;
    loop {
        let postponed = sim.waiting(|s| matches!(s, State::Postponed));
        if postponed.is_empty() {
            sim.poll_from = None;
        }
        let poll_at = sim.poll_from.map_or(f64::INFINITY, |t| t + POLL);
        if poll_at.is_infinite() && sim.model.next_at().is_none() {
            break;
        }
        match sim.model.step(poll_at) {
            Some((t, Event::Built(id))) => {
                let i = id as usize;
                last = last.max(t);
                let on = match sim.state[i] {
                    State::Running(on) => on,
                    _ => unreachable!("a build ended that was not running"),
                };
                match on {
                    On::Home => sim.home_running -= 1,
                    On::Remote(r) => sim.remote_running[r] -= 1,
                }
                sim.state[i] = State::Done;
                let mut woken = Vec::new();
                for &d in &dependents[i] {
                    if let State::Blocked(k) = &mut sim.state[d] {
                        *k -= 1;
                        if *k == 0 {
                            woken.push(d);
                        }
                    }
                }
                sim.attempt_all(woken);
                // then the local slot's waiters, as many as there are slots
                if on == On::Home {
                    let mut wants = sim.waiting(|s| matches!(s, State::WantsSlot));
                    wants.sort_by_key(|&w| sim.key(w));
                    for w in wants {
                        if sim.home_running < sim.pool.home.max_jobs {
                            sim.start(w, On::Home);
                        }
                    }
                }
            }
            Some((_, Event::Staged(_))) => {}
            None => {
                // the poll: every postponed build tries again
                sim.poll_from = Some(sim.model.now());
                sim.attempt_all(postponed);
            }
        }
    }
    debug_assert!(sim.state.iter().all(|s| matches!(s, State::Done)));
    NixRun {
        makespan: last,
        starts: sim.starts,
        fitted: if sim.secs > 0.0 {
            sim.fitted / sim.secs
        } else {
            0.0
        },
    }
}

/// The first wave: what started before anything ended, by machine host.
pub fn first_wave(r: &NixRun, pool: &Pool) -> BTreeMap<String, Option<String>> {
    r.starts
        .iter()
        .take_while(|s| s.2 == 0.0)
        .map(|(n, on, _)| {
            (
                n.clone(),
                match on {
                    On::Home => None,
                    On::Remote(i) => {
                        Some(pool.remotes[*i].host.trim_start_matches("ssh:").to_string())
                    }
                },
            )
        })
        .collect()
}

/// The hook's machine for each of `order`'s builds, started in that order
/// with nothing ending: what the log's first wave says the hook chose.
pub fn hook_in_order(pool: &Pool, order: &[String]) -> Vec<Option<String>> {
    let mut running = vec![0u32; pool.remotes.len()];
    let mut home = 0u32;
    order
        .iter()
        .map(|_| {
            let mut best: Option<usize> = None;
            for (i, m) in pool.remotes.iter().enumerate() {
                if running[i] >= m.max_jobs {
                    continue;
                }
                let load = f64::from(running[i]);
                let better = best.is_none_or(|b| {
                    let (bl, bm) = (f64::from(running[b]), &pool.remotes[b]);
                    let (x, y) = (load / m.speed_factor, bl / bm.speed_factor);
                    x < y
                        || (x == y
                            && (m.speed_factor > bm.speed_factor
                                || (m.speed_factor == bm.speed_factor && load < bl)))
                });
                if better {
                    best = Some(i);
                }
            }
            match best {
                Some(i) => {
                    running[i] += 1;
                    Some(pool.remotes[i].host.trim_start_matches("ssh:").to_string())
                }
                None => {
                    home += 1;
                    None
                }
            }
        })
        .collect()
}

/// Median makespan of `seeds` runs.
pub fn median_makespan(
    set: &Set,
    pool: &Pool,
    truth: &Truth,
    noise: &Noise,
    seeds: u64,
    overhead: f64,
) -> f64 {
    let xs: Vec<f64> = (0..seeds)
        .map(|s| run(&set.dag, pool, truth, noise, s, overhead).makespan)
        .collect();
    super::truth::median(&xs)
}

/// The per-build overhead that puts the median simulated makespan on
/// `target`: a bisection, since more overhead never shortens a run.
pub fn calibrate(
    set: &Set,
    pool: &Pool,
    truth: &Truth,
    noise: &Noise,
    seeds: u64,
    target: f64,
) -> f64 {
    let (mut lo, mut hi) = (0.0, 60.0);
    for _ in 0..30 {
        let mid = (lo + hi) / 2.0;
        if median_makespan(set, pool, truth, noise, seeds, mid) < target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo + hi) / 2.0
}
