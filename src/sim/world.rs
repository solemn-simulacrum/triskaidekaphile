//! `SimWorld`: a `drive::World` over the executor model and a virtual
//! clock, so the run's real decisions (`drive::run`) are made against
//! modelled machines. The clock moves only when the run waits, from one
//! event (a build ending, a staging ending, a sample) to the next.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::drive::{self, Done, Feed, Inputs, JobError, Launch, Ran, Report, World};
use crate::executor::{Answer, Profile};
use crate::history::History;
use crate::load::Reading;
use crate::plan::{Class, Node, NodeId, Plan};
use crate::sched::ExecutorId;
use crate::stage::{Holdings, Staged};
use crate::store::drv::{Derivation, Outputs};
use crate::store::path::{DrvPath, OutputName, StorePath};
use crate::store::shape::Shape;
use crate::worker::usage::{Reported, Usage};

use super::model::{Event, Machine, Model};
use super::set::DagNode;
use super::truth::{Basis, Noise, Truth};

/// How often a watched machine's sampler reads (`load::Watch`).
const SAMPLE_EVERY: f64 = 5.0;

/// Readings `load::capacity` averages over (`load::WINDOW`).
const WINDOW: usize = 3;

/// No replayed set runs anywhere near this long: a clock past it means a
/// run was lost between the decisions and the world, and the decisions
/// would wait for it forever.
const HORIZON: f64 = 1e6;

/// splitmix64: a few lines, deterministic everywhere, and each draw keyed
/// by what it is for, so a run started later in one replay than another
/// leaves every other run's draw alone.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

/// The noise key of the `nth` run of job `name` on machine `machine`.
pub(super) fn noise_key(seed: u64, name: &str, machine: usize, nth: u64) -> u64 {
    mix(seed ^ mix(fnv(name) ^ mix(machine as u64 ^ (nth << 32))))
}

/// A standard normal draw for `key` (Box-Muller).
pub(super) fn normal(key: u64) -> f64 {
    let a = mix(key);
    let b = mix(a);
    let u1 = ((a >> 11) as f64 + 0.5) / (1u64 << 53) as f64;
    let u2 = (b >> 11) as f64 / (1u64 << 53) as f64;
    (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
}

fn store_path(i: usize, name: &str, what: char) -> String {
    format!("/nix/store/{:0>32}-{name}", format!("{i}{what}"))
}

/// The set's plan as `plan::plan` would have made it: every node a build
/// against a store that holds everything else.
pub fn plan_of(dag: &[DagNode]) -> (Plan, BTreeMap<DrvPath, Derivation>) {
    let index: BTreeMap<&str, usize> = dag
        .iter()
        .enumerate()
        .map(|(i, n)| (n.name.as_str(), i))
        .collect();
    let drv_path = |i: usize| {
        DrvPath::parse(&store_path(i, &format!("{}.drv", dag[i].name), '1')).expect("drv path")
    };
    let out_path =
        |i: usize| StorePath::parse(&store_path(i, &dag[i].name, '2')).expect("out path");
    let mut plan = Plan::default();
    let mut drvs = BTreeMap::new();
    for (i, n) in dag.iter().enumerate() {
        let deps: Vec<usize> = n.deps.iter().map(|d| index[d.as_str()]).collect();
        // the salt is no longer part of a shape, so one per name is what a
        // fresh salt gives
        let shape = fnv(&n.name);
        let d = Derivation {
            name: n.name.clone(),
            outputs: Outputs::InputAddressed(BTreeMap::from([(OutputName::out(), out_path(i))])),
            input_drvs: deps
                .iter()
                .map(|&d| (drv_path(d), BTreeSet::from([OutputName::out()])))
                .collect(),
            input_srcs: BTreeSet::new(),
            system: "x86_64-linux".into(),
            pname: n.pname.clone(),
            role: None,
            parallel: n.parallel,
            prefer_local: n.prefer_local,
            allow_substitutes: true,
            required_features: n.features.iter().cloned().collect(),
            shape: Shape(shape),
            own_shape: shape,
        };
        let mut node = Node::run(
            Class::Build {
                drv: drv_path(i),
                wanted: BTreeSet::from([OutputName::out()]),
            },
            &d,
            deps.iter().map(|&d| NodeId(d as u32)).collect(),
        );
        node.dependents = Vec::new();
        plan.append(node);
        drvs.insert(drv_path(i), d);
    }
    plan.root_outputs = (0..dag.len())
        .filter(|&i| !dag.iter().any(|n| n.deps.contains(&dag[i].name)))
        .map(out_path)
        .collect();
    (plan, drvs)
}

/// A run handed to the world and not yet handed back.
struct Going {
    node: NodeId,
    on: ExecutorId,
    crowd: f64,
    raced: bool,
    est: crate::cost::Estimate,
    started: f64,
    staged: Staged,
    cpu: f64,
}

/// A replay's knobs besides its inputs.
#[derive(Debug, Clone, Copy)]
pub struct Knobs<'a> {
    pub seed: u64,
    /// Each run's lognormal noise; `Noise::none()` replays the medians.
    pub noise: &'a Noise,
}

pub struct SimWorld<'a> {
    model: Model,
    profiles: &'a [Profile],
    names: Vec<String>,
    truth: &'a Truth,
    holdings: &'a Mutex<Holdings>,
    /// What the plan makes: no store holds it before its build.
    made: BTreeSet<StorePath>,
    going: BTreeMap<u64, Going>,
    /// Cancelled runs, handed back on the next wait as the real world's
    /// threads do once their connection is cut.
    cut: VecDeque<Done>,
    readings: Vec<VecDeque<Reading>>,
    next_sample: f64,
    knobs: Knobs<'a>,
    /// Runs of a node already started on each executor, for noise keys.
    copies: BTreeMap<(NodeId, ExecutorId), u64>,
    /// Each winning or losing run's basis and build seconds, by ticket.
    pub bases: BTreeMap<u64, (NodeId, ExecutorId, Basis, f64)>,
}

/// Whether `e`'s builds can be told from its owner's (`main.rs`'s
/// `watched`): the system daemon, or a host over plain ssh.
fn watched(p: &Profile) -> bool {
    matches!(p.name.as_str(), "daemon" | "local")
        || p.name.starts_with("ssh-ng://")
        || p.name.starts_with("ssh://")
}

impl<'a> SimWorld<'a> {
    pub fn new(
        plan: &Plan,
        drvs: &BTreeMap<DrvPath, Derivation>,
        profiles: &'a [Profile],
        truth: &'a Truth,
        holdings: &'a Mutex<Holdings>,
        knobs: Knobs<'a>,
    ) -> SimWorld<'a> {
        let made = plan
            .nodes
            .iter()
            .filter_map(|n| n.class.drv())
            .flat_map(|d| {
                let outs = &drvs[d].outputs;
                outs.names()
                    .iter()
                    .filter_map(|o| outs.path(o).cloned())
                    .collect::<Vec<_>>()
            })
            .collect();
        let machines = profiles
            .iter()
            .map(|p| Machine::new(f64::from(p.physical_cores), 0.0))
            .collect();
        SimWorld {
            model: Model::new(machines),
            profiles,
            names: plan
                .nodes
                .iter()
                .map(|n| n.class.name().to_string())
                .collect(),
            truth,
            holdings,
            made,
            going: BTreeMap::new(),
            cut: VecDeque::new(),
            readings: vec![VecDeque::new(); profiles.len()],
            next_sample: 0.0,
            knobs,
            copies: BTreeMap::new(),
            bases: BTreeMap::new(),
        }
    }

    fn secs(&self) -> f64 {
        self.model.now()
    }

    fn sample(&mut self) {
        for (i, p) in self.profiles.iter().enumerate() {
            if !watched(p) {
                continue;
            }
            let m = &self.model.machines[i];
            let threads = f64::from(p.cap.cpu_milli) / 1000.0;
            let q = &mut self.readings[i];
            q.push_back(Reading {
                owner_cpu_milli: (m.owner * 1000.0) as u32,
                build_cpu_milli: (m.busy().min(threads) * 1000.0) as u32,
                build_mem_mb: p.cap.mem_mb,
                nah: false,
            });
            while q.len() > WINDOW {
                q.pop_front();
            }
        }
        self.next_sample += SAMPLE_EVERY;
    }

    fn done(&mut self, ticket: u64, result: Result<Ran, JobError>) -> Done {
        let g = self.going.remove(&ticket).expect("a run going");
        Done {
            node: g.node,
            on: g.on,
            ticket,
            crowd: g.crowd,
            raced: g.raced,
            est: g.est,
            started: Duration::from_secs_f64(g.started),
            ended: Duration::from_secs_f64(self.secs()),
            staged: g.staged,
            result,
        }
    }
}

impl World for SimWorld<'_> {
    fn start(&mut self) {
        // the samplers ran through planning: one idle reading at zero
        self.sample();
    }

    fn now(&self) -> Duration {
        Duration::from_secs_f64(self.secs())
    }

    fn reached(&self, _: ExecutorId) -> bool {
        true
    }

    fn watched(&self, e: ExecutorId) -> bool {
        watched(&self.profiles[e.ix()])
    }

    fn answered(&mut self, _: ExecutorId) -> Option<Answer> {
        None
    }

    fn look_for(&mut self, _: ExecutorId) {}

    fn readings(&self, e: ExecutorId) -> Option<VecDeque<Reading>> {
        watched(&self.profiles[e.ix()]).then(|| self.readings[e.ix()].clone())
    }

    fn probe(&mut self, _: &[ExecutorId]) -> Vec<ExecutorId> {
        Vec::new()
    }

    /// The pool sets ran after a warm-up that made everything but the
    /// salted builds valid on every machine.
    fn survey(&mut self, on: &[ExecutorId], paths: BTreeSet<StorePath>) {
        let mut h = self.holdings.lock().expect("holdings");
        for &e in on {
            h.mark(e, paths.iter().filter(|p| !self.made.contains(*p)).cloned());
        }
    }

    fn went_away(&mut self, _: ExecutorId) {}

    fn launch(&mut self, l: Launch) {
        let name = &self.names[l.node.ix()];
        let host = &self.profiles[l.on.ix()].host;
        let solo = self
            .truth
            .work(name, host)
            .unwrap_or_else(|| panic!("no recorded time of {name} anywhere"));
        let nth = self.copies.entry((l.node, l.on)).or_default();
        *nth += 1;
        let key = noise_key(self.knobs.seed, name, l.on.ix(), *nth);
        let work = solo.secs * (self.knobs.noise.sigma(name) * normal(key)).exp();
        let par = self.truth.par(name);
        let stage = self.truth.stage(name, host);
        self.holdings
            .lock()
            .expect("holdings")
            .mark(l.on, l.need.iter().cloned());
        let copied = l.need.iter().filter(|p| self.made.contains(*p)).count();
        self.model.start(l.ticket, l.on.ix(), stage, work, par);
        self.bases
            .insert(l.ticket, (l.node, l.on, solo.basis, work));
        self.going.insert(
            l.ticket,
            Going {
                node: l.node,
                on: l.on,
                crowd: l.crowd,
                raced: l.raced,
                est: l.est,
                started: self.secs(),
                staged: Staged {
                    copied,
                    took: Duration::from_secs_f64(stage),
                    copy_took: Duration::from_secs_f64(stage),
                    ..Staged::default()
                },
                cpu: work * par,
            },
        );
    }

    fn cancel(&mut self, ticket: u64) {
        if self.model.stop(ticket) {
            let d = self.done(ticket, Err(JobError::Cancelled));
            self.cut.push_back(d);
        }
    }

    fn copy_home(&mut self, outs: BTreeSet<StorePath>, _: Arc<BTreeSet<StorePath>>) {
        self.holdings
            .lock()
            .expect("holdings")
            .mark(ExecutorId::from_ix(0), outs);
    }

    /// The bench's roots are built at home (`preferLocalBuild`), so this
    /// copies nothing there; elsewhere it is counted, not timed.
    fn copy_roots_home(
        &mut self,
        roots: &BTreeSet<StorePath>,
        _: &BTreeSet<StorePath>,
    ) -> Result<Staged, String> {
        let mut h = self.holdings.lock().expect("holdings");
        let home = ExecutorId::from_ix(0);
        let copied = roots.iter().filter(|p| !h.holds(home, p)).count();
        h.mark(home, roots.iter().cloned());
        Ok(Staged {
            copied,
            ..Staged::default()
        })
    }

    fn feed(&mut self) -> Feed {
        Feed::Ended
    }

    fn next_done(&mut self, tick: Duration) -> Option<Done> {
        if let Some(d) = self.cut.pop_front() {
            return Some(d);
        }
        let deadline = self.secs() + tick.as_secs_f64();
        assert!(
            deadline < HORIZON,
            "the replay passed {HORIZON} s with {} runs going",
            self.going.len()
        );
        loop {
            let limit = deadline.min(self.next_sample);
            match self.model.step(limit) {
                Some((_, Event::Built(ticket))) => {
                    let cpu = self.going[&ticket].cpu;
                    let used = Usage::Daemon(Reported::cpu_only(Duration::from_secs_f64(cpu)));
                    return Some(self.done(ticket, Ok(Ran::Daemon(used))));
                }
                Some((_, Event::Staged(_))) => {}
                None => {
                    if self.secs() >= self.next_sample - 1e-9 {
                        self.sample();
                    }
                    if self.secs() >= deadline - 1e-9 {
                        return None;
                    }
                }
            }
        }
    }

    fn settle(&mut self) {}
}

/// One replay's result.
pub struct Replay {
    pub report: Report,
    pub bases: BTreeMap<u64, (NodeId, ExecutorId, Basis, f64)>,
    pub names: Vec<String>,
}

impl Replay {
    pub fn makespan(&self) -> f64 {
        self.report.wall.as_secs_f64()
    }

    /// Finished builds per executor: the runs that completed their job.
    pub fn builds_on(&self, executors: usize) -> Vec<usize> {
        let mut n = vec![0; executors];
        for t in self.report.trace.iter().filter(|t| t.ok && !t.cancelled) {
            n[t.on] += 1;
        }
        n
    }

    /// What started at once, before anything ended: (job, executor).
    pub fn first_round(&self) -> Vec<(String, usize)> {
        self.report
            .events
            .iter()
            .take_while(|e| e.t == 0.0)
            .filter_map(|e| match e.what {
                crate::record::What::Start {
                    node,
                    on,
                    raced: false,
                    ..
                } => Some((self.names[node as usize].clone(), on)),
                _ => None,
            })
            .collect()
    }

    /// The first round's placements, as the log prints them.
    pub fn first_places(&self) -> Vec<super::set::Placed> {
        self.report
            .events
            .iter()
            .take_while(|e| e.t == 0.0)
            .filter_map(|e| match &e.what {
                crate::record::What::Place { node, on, terms } if !terms.is_empty() => {
                    Some(super::set::Placed {
                        name: self.names[*node as usize].clone(),
                        on: *on,
                        // printed to 0.1 s
                        runs: terms
                            .iter()
                            .map(|t| (t.on, (t.run * 10.0).round() / 10.0))
                            .collect(),
                    })
                }
                _ => None,
            })
            .collect()
    }

    /// Of the winning runs' build seconds, the share from fitted solo
    /// times; and whether the last build to end had a fitted time.
    pub fn fitted(&self) -> (f64, bool) {
        let won: Vec<&crate::drive::TraceEntry> = self
            .report
            .trace
            .iter()
            .filter(|t| t.ok && !t.cancelled)
            .collect();
        let (mut all, mut fit) = (0.0, 0.0);
        for t in &won {
            if let Some((_, _, b, secs)) = self.bases.get(&t.ticket) {
                all += secs;
                if *b == Basis::Fitted {
                    fit += secs;
                }
            }
        }
        // the root ends last and takes no time: the last that does
        let last = won
            .iter()
            .filter(|t| {
                self.bases
                    .get(&t.ticket)
                    .is_some_and(|b| b.2 != Basis::Untimed)
            })
            .max_by(|a, b| a.end_s.total_cmp(&b.end_s))
            .and_then(|t| self.bases.get(&t.ticket))
            .is_some_and(|b| b.2 == Basis::Fitted);
        (if all > 0.0 { fit / all } else { 0.0 }, last)
    }
}

/// One replay of `dag` on `profiles`, learning into `history` as a real
/// run does.
pub fn replay(
    dag: &[DagNode],
    profiles: &[Profile],
    truth: &Truth,
    history: &mut History,
    knobs: Knobs<'_>,
) -> Replay {
    let (mut plan, mut drvs) = plan_of(dag);
    let seats: Vec<crate::cost::Seat> = profiles.iter().map(Profile::seat).collect();
    let estimates = crate::cost::estimate_all(&plan, history, &seats);
    let rank = crate::cost::ranks(&plan, |n| estimates[0][n.ix()].duration);
    let holdings = Mutex::new(Holdings::new(profiles.len()));
    let mut world = SimWorld::new(&plan, &drvs, profiles, truth, &holdings, knobs);
    let names = world.names.clone();
    let report = drive::run(
        Inputs {
            plan: &mut plan,
            drvs: &mut drvs,
            profiles,
            history,
            estimates,
            rank,
            quiet: true,
            nar_cache: None,
            feeding: false,
            holdings: &holdings,
        },
        &mut world,
    );
    Replay {
        report,
        bases: world.bases,
        names,
    }
}
