//! The run's decisions against a scripted world: jobs take what the script
//! says on each machine, machines leave, join and say no when it says, and
//! the clock moves only when the run waits. The event log, the jobs and the
//! history learned are kept under tests/data/drive/, from the code before
//! the decisions moved out of `run.rs`; any change to what is decided, or in
//! what order, shows as a difference there. `TK_BLESS=1` writes them anew.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;
use crate::executor::{Answer, Platform, Profile};
use crate::load::Reading;
use crate::plan::Node;
use crate::store::drv::Outputs;
use crate::store::path::OutputName;
use crate::store::shape::Shape;

#[derive(Clone, Copy)]
enum K {
    Build,
    Fetch,
}

/// One job of a plan: its name, kind, the jobs it needs, its seconds on a
/// speed-1.0 machine, and the cores it keeps busy.
type Spec = (&'static str, K, &'static [usize], f64, f64);

/// A machine as the script runs it.
#[derive(Clone)]
struct Machine {
    url: &'static str,
    speed: f64,
    /// How much slower than its speed says it really is.
    slow: f64,
    reached: bool,
    /// When it answers, if it was away at the start.
    joins: Option<f64>,
    /// When it stops answering: its runs then end lost.
    leaves: Option<f64>,
    watched: bool,
    /// When its owner says no, from and to.
    nah: Option<(f64, f64)>,
}

const MACHINE: Machine = Machine {
    url: "daemon",
    speed: 1.0,
    slow: 1.0,
    reached: true,
    joins: None,
    leaves: None,
    watched: false,
    nah: None,
};

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s)
}

fn hash(i: usize, salt: usize) -> String {
    format!("{:0>32}", i * 7 + salt)
}

fn drv_path(i: usize, name: &str) -> DrvPath {
    DrvPath::parse(&format!("/nix/store/{}-{name}.drv", hash(i, 1))).unwrap()
}

fn out_path(i: usize, name: &str) -> StorePath {
    StorePath::parse(&format!("/nix/store/{}-{name}", hash(i, 2))).unwrap()
}

fn derivation(i: usize, s: &Spec, all: &[Spec]) -> Derivation {
    let (name, _, deps, _, _) = *s;
    Derivation {
        name: name.into(),
        outputs: Outputs::InputAddressed(BTreeMap::from([(OutputName::out(), out_path(i, name))])),
        input_drvs: deps
            .iter()
            .map(|&d| (drv_path(d, all[d].0), BTreeSet::from([OutputName::out()])))
            .collect(),
        input_srcs: BTreeSet::new(),
        system: "x86_64-linux".into(),
        pname: name.into(),
        role: None,
        parallel: true,
        prefer_local: false,
        allow_substitutes: true,
        required_features: BTreeSet::new(),
        shape: Shape(i as u64),
        own_shape: i as u64,
    }
}

fn node(i: usize, s: &Spec, all: &[Spec]) -> Node {
    let (name, kind, deps, _, _) = *s;
    let (drv, wanted) = (drv_path(i, name), BTreeSet::from([OutputName::out()]));
    let mut n = Node::run(
        match kind {
            K::Build => Class::Build { drv, wanted },
            K::Fetch => Class::Fetch { drv, wanted },
        },
        &derivation(i, s, all),
        deps.iter().map(|&d| NodeId(d as u32)).collect(),
    );
    n.dependents = Vec::new();
    n
}

/// The plan of `spec`, its derivations, and its roots: whatever nothing
/// else needs.
fn plan_of(spec: &[Spec]) -> (Plan, BTreeMap<DrvPath, Derivation>) {
    let mut plan = Plan::default();
    let mut drvs = BTreeMap::new();
    for (i, s) in spec.iter().enumerate() {
        plan.append(node(i, s, spec));
        drvs.insert(drv_path(i, s.0), derivation(i, s, spec));
    }
    plan.root_outputs = (0..spec.len())
        .filter(|&i| !spec.iter().any(|s| s.2.contains(&i)))
        .map(|i| out_path(i, spec[i].0))
        .collect();
    (plan, drvs)
}

struct Scripted<'a> {
    now: Duration,
    machines: Vec<Machine>,
    spec: &'a [Spec],
    profiles: &'a [Profile],
    holdings: &'a Mutex<Holdings>,
    answered: BTreeSet<usize>,
    /// Runs going, by when they end, then ticket.
    going: BTreeMap<(Duration, u64), Done>,
    /// Growths not yet handed over, by when they come.
    growths: VecDeque<(Duration, Growth)>,
}

impl Scripted<'_> {
    fn gone(&self, e: usize) -> bool {
        self.machines[e].leaves.is_some_and(|t| self.now >= secs(t))
    }
}

impl World for Scripted<'_> {
    fn start(&mut self) {}

    fn now(&self) -> Duration {
        self.now
    }

    fn reached(&self, e: ExecutorId) -> bool {
        self.machines[e.ix()].reached
    }

    fn watched(&self, e: ExecutorId) -> bool {
        self.machines[e.ix()].watched
    }

    fn answered(&mut self, e: ExecutorId) -> Option<Answer> {
        let m = &self.machines[e.ix()];
        let back = m.joins.is_some_and(|t| self.now >= secs(t));
        (back && self.answered.insert(e.ix())).then(|| Answer {
            hello: ", scripted".into(),
            came_back: true,
        })
    }

    fn look_for(&mut self, _: ExecutorId) {}

    fn readings(&self, e: ExecutorId) -> Option<VecDeque<Reading>> {
        let m = &self.machines[e.ix()];
        m.watched.then(|| {
            let busy: f64 = self
                .going
                .values()
                .filter(|d| d.on == e)
                .map(|d| self.spec[d.node.ix()].4)
                .sum();
            VecDeque::from([Reading {
                owner_cpu_milli: 500,
                build_cpu_milli: (busy * 1000.0) as u32,
                build_mem_mb: 16000,
                nah: m
                    .nah
                    .is_some_and(|(a, b)| self.now >= secs(a) && self.now < secs(b)),
            }])
        })
    }

    fn probe(&mut self, up: &[ExecutorId]) -> Vec<ExecutorId> {
        up.iter().copied().filter(|e| self.gone(e.ix())).collect()
    }

    /// Home holds every `.drv`; nothing else holds anything at first.
    fn survey(&mut self, on: &[ExecutorId], paths: BTreeSet<StorePath>) {
        let mut h = self.holdings.lock().unwrap();
        for &e in on.iter().filter(|e| e.ix() == 0) {
            h.mark(
                e,
                paths.iter().filter(|p| p.name().ends_with(".drv")).cloned(),
            );
        }
    }

    fn went_away(&mut self, _: ExecutorId) {}

    fn launch(&mut self, l: Launch) {
        let e = l.on.ix();
        let m = &self.machines[e];
        let (_, _, _, base, par) = self.spec[l.node.ix()];
        let mut end = self.now + secs(base * self.profiles[e].speed * m.slow);
        let mut result = Ok(Ran::Daemon(Usage::daemon_cpu(secs(base * par))));
        if self.spec[l.node.ix()].0.starts_with("broken") {
            result = Err(JobError::Failed("builder failed".into()));
        }
        // a scratch tree bigger than the RAM dir it was given
        if self.spec[l.node.ix()].0.starts_with("overflows") && l.opts.build_dir.is_some() {
            result = Err(JobError::Failed("No space left on device".into()));
        }
        if let Some(t) = m.leaves
            && end > secs(t)
        {
            end = secs(t).max(self.now);
            result = Err(JobError::Lost("connection reset".into()));
        }
        self.holdings
            .lock()
            .unwrap()
            .mark(l.on, l.need.iter().cloned());
        let staged = Staged {
            copied: l.need.len(),
            ..Staged::default()
        };
        self.going.insert(
            (end, l.ticket),
            Done {
                node: l.node,
                on: l.on,
                ticket: l.ticket,
                crowd: l.crowd,
                raced: l.raced,
                est: l.est,
                started: self.now,
                ended: end,
                staged,
                result,
            },
        );
    }

    fn cancel(&mut self, ticket: u64) {
        let Some(&key) = self.going.keys().find(|k| k.1 == ticket) else {
            return;
        };
        let mut d = self.going.remove(&key).unwrap();
        d.ended = self.now;
        d.result = Err(JobError::Cancelled);
        self.going.insert((self.now, ticket), d);
    }

    fn copy_home(&mut self, outs: BTreeSet<StorePath>, _: Arc<BTreeSet<StorePath>>) {
        self.holdings
            .lock()
            .unwrap()
            .mark(ExecutorId::from_ix(0), outs);
    }

    fn copy_roots_home(
        &mut self,
        roots: &BTreeSet<StorePath>,
        _: &BTreeSet<StorePath>,
    ) -> Result<Staged, String> {
        Ok(Staged {
            copied: roots.len(),
            ..Staged::default()
        })
    }

    fn feed(&mut self) -> Feed {
        match self.growths.front() {
            Some((t, _)) if *t <= self.now => Feed::Growth(self.growths.pop_front().unwrap().1),
            Some(_) => Feed::Empty,
            None => Feed::Ended,
        }
    }

    fn next_done(&mut self, tick: Duration) -> Option<Done> {
        match self.going.keys().next().copied() {
            Some(k) if k.0 <= self.now + tick => {
                self.now = self.now.max(k.0);
                self.going.remove(&k)
            }
            _ => {
                self.now += tick;
                None
            }
        }
    }

    fn settle(&mut self) {}
}

struct Scenario {
    name: &'static str,
    spec: &'static [Spec],
    machines: Vec<Machine>,
    /// For a stream: the plan comes over in growths of this many nodes,
    /// each at the time given; the run starts with none of it.
    growths: Option<&'static [(f64, usize)]>,
}

fn run_scenario(sc: &Scenario) -> serde_json::Value {
    let (full, full_drvs) = plan_of(sc.spec);
    let profiles: Vec<Profile> = sc
        .machines
        .iter()
        .map(|m| {
            let mut p = Profile::new(
                m.url.into(),
                Resources {
                    cpu_milli: 8000,
                    mem_mb: 16000,
                    net_slots: 4,
                    disk_iops: 100_000,
                },
                Platform::new(&["x86_64-linux"], &[]),
            );
            p.speed = m.speed;
            p.physical_cores = 4;
            p
        })
        .collect();
    let (mut plan, mut drvs, growths) = match sc.growths {
        None => (full, full_drvs, VecDeque::new()),
        Some(gs) => {
            let mut out = VecDeque::new();
            let mut first = 0;
            for (k, &(t, n)) in gs.iter().enumerate() {
                let nodes: Vec<Node> = (first..first + n).map(|i| full.nodes[i].clone()).collect();
                let nodes = nodes
                    .into_iter()
                    .map(|mut n| {
                        n.dependents = Vec::new();
                        n
                    })
                    .collect();
                let drvs = (first..first + n)
                    .map(|i| {
                        let d = drv_path(i, sc.spec[i].0);
                        (d.clone(), full_drvs[&d].clone())
                    })
                    .collect();
                let last = k + 1 == gs.len();
                out.push_back((
                    secs(t),
                    Growth {
                        first: first as u32,
                        nodes,
                        drvs,
                        root_outputs: if last {
                            full.root_outputs.clone()
                        } else {
                            Vec::new()
                        },
                        last: last.then(Vec::new),
                    },
                ));
                first += n;
            }
            (Plan::default(), BTreeMap::new(), out)
        }
    };
    let mut history = History::default();
    let seats: Vec<crate::cost::Seat> = profiles.iter().map(Profile::seat).collect();
    let estimates = crate::cost::estimate_all(&plan, &history, &seats);
    let rank = crate::cost::ranks(&plan, |n| estimates[0][n.ix()].duration);
    let holdings = Mutex::new(Holdings::new(profiles.len()));
    let feeding = sc.growths.is_some();
    let mut world = Scripted {
        now: Duration::ZERO,
        machines: sc.machines.clone(),
        spec: sc.spec,
        profiles: &profiles,
        holdings: &holdings,
        answered: BTreeSet::new(),
        going: BTreeMap::new(),
        growths,
    };
    let report = run(
        Inputs {
            plan: &mut plan,
            drvs: &mut drvs,
            profiles: &profiles,
            history: &mut history,
            estimates,
            rank,
            quiet: true,
            nar_cache: None,
            feeding,
            holdings: &holdings,
        },
        &mut world,
    );
    serde_json::json!({
        "events": report.events,
        "jobs": report.trace,
        "failed": report.failed,
        "lost": report.lost,
        "joined": report.joined,
        "requeued": report.requeued,
        "races": report.races,
        "races_won": report.races_won,
        "withdrawn": report.withdrawn,
        "skipped": report.skipped,
        "unwanted": report.unwanted,
        "wall": report.wall.as_secs_f64(),
        "history": serde_json::to_value(&history).unwrap(),
    })
}

fn far(url: &'static str, speed: f64) -> Machine {
    Machine {
        url,
        speed,
        ..MACHINE
    }
}

fn pool() -> Vec<Machine> {
    vec![
        Machine {
            speed: 0.6,
            watched: true,
            ..MACHINE
        },
        far("ssh-ng://far.example", 0.9),
    ]
}

/// The sched.rs test plans, with times, run on two to three machines.
fn scenarios() -> Vec<Scenario> {
    vec![
        // the_critical_path_starts_first; far's builds take 4x its speed,
        // so the run races them, and hedges the head
        Scenario {
            name: "critical-path",
            spec: &[
                ("a", K::Build, &[], 60.0, 3.0),
                ("b", K::Build, &[0], 90.0, 4.0),
                ("c", K::Build, &[], 45.0, 1.0),
                ("d", K::Build, &[], 20.0, 2.0),
                ("e", K::Build, &[], 20.0, 2.0),
                ("g", K::Build, &[1], 30.0, 2.0),
                ("h", K::Build, &[5], 30.0, 2.0),
                ("root", K::Build, &[2, 3, 4, 6], 1.0, 1.0),
            ],
            machines: vec![
                pool()[0].clone(),
                Machine {
                    slow: 4.0,
                    ..far("ssh-ng://far.example", 0.9)
                },
                far("ssh-ng://idle.example", 0.9),
            ],
            growths: None,
        },
        // a_failure_skips_everything_above_it
        Scenario {
            name: "failure",
            spec: &[
                ("broken-a", K::Build, &[], 10.0, 1.0),
                ("b", K::Build, &[0], 10.0, 1.0),
                ("c", K::Build, &[1], 10.0, 1.0),
                ("d", K::Build, &[], 30.0, 2.0),
            ],
            machines: pool(),
            growths: None,
        },
        // outputs_lost_with_a_machine_are_built_again_before_their_users:
        // far leaves mid-run with a and b built there
        Scenario {
            name: "lost-machine",
            spec: &[
                ("a", K::Build, &[], 20.0, 2.0),
                ("b", K::Build, &[], 25.0, 2.0),
                ("c", K::Build, &[0, 1], 40.0, 3.0),
                ("d", K::Build, &[2], 30.0, 1.0),
                ("e", K::Build, &[], 80.0, 4.0),
                ("f", K::Build, &[], 80.0, 4.0),
            ],
            machines: vec![
                pool()[0].clone(),
                Machine {
                    leaves: Some(12.0),
                    ..far("ssh-ng://far.example", 0.5)
                },
                far("ssh-ng://third.example", 0.8),
            ],
            growths: None,
        },
        // idle_cpu_pulls_the_download_that_unlocks_a_build_ahead_of_rank,
        // with a third machine away at the start that joins, and home's
        // owner saying no for a while
        Scenario {
            name: "join-and-nah",
            spec: &[
                ("critical", K::Fetch, &[], 30.0, 0.2),
                ("toolchain", K::Fetch, &[], 10.0, 0.2),
                ("compile", K::Build, &[0, 1], 60.0, 4.0),
                ("crate", K::Fetch, &[], 1.0, 0.2),
                ("unpack", K::Build, &[3], 1.0, 1.0),
                ("more", K::Build, &[0], 100.0, 2.0),
            ],
            machines: vec![
                Machine {
                    nah: Some((35.0, 70.0)),
                    ..pool()[0].clone()
                },
                far("ssh-ng://far.example", 0.9),
                Machine {
                    reached: false,
                    joins: Some(12.0),
                    ..far("ssh-ng://late.example", 0.7)
                },
            ],
            growths: None,
        },
        // a_grown_job_waits_only_for_what_is_not_done, as a stream
        Scenario {
            name: "stream",
            spec: &[
                ("a", K::Build, &[], 10.0, 1.0),
                ("b", K::Build, &[], 40.0, 2.0),
                ("c", K::Build, &[0, 1], 20.0, 2.0),
                ("d", K::Build, &[], 15.0, 1.0),
                ("e", K::Build, &[2, 3], 5.0, 1.0),
            ],
            machines: pool(),
            growths: Some(&[(0.0, 2), (12.0, 2), (30.0, 1)]),
        },
    ]
}

#[test]
fn the_decisions_against_a_scripted_world_are_as_recorded() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/drive");
    let bless = std::env::var_os("TK_BLESS").is_some();
    let mut differ = Vec::new();
    for sc in scenarios() {
        let got = serde_json::to_string_pretty(&run_scenario(&sc)).unwrap() + "\n";
        let path = dir.join(format!("{}.json", sc.name));
        if bless {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&path, &got).unwrap();
            continue;
        }
        let want = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{}: {e} (TK_BLESS=1 writes it)", path.display()));
        if got != want {
            let at = got
                .lines()
                .zip(want.lines())
                .position(|(a, b)| a != b)
                .unwrap_or(got.lines().count().min(want.lines().count()));
            differ.push(format!(
                "{}: line {}: got {:?}, recorded {:?}",
                sc.name,
                at + 1,
                got.lines().nth(at),
                want.lines().nth(at)
            ));
        }
    }
    assert!(differ.is_empty(), "{}", differ.join("\n"));
}

/// Each scenario does what it is there for, so the recorded logs cover
/// races, hedges, losses, joins, withdrawals, failures and growths.
#[test]
fn the_scenarios_reach_every_kind_of_decision() {
    let mut kinds = BTreeSet::new();
    for sc in scenarios() {
        let r = run_scenario(&sc);
        for e in r["events"].as_array().unwrap() {
            let k = e["kind"].as_str().unwrap().to_string();
            let k = match (k.as_str(), e.get("hedge")) {
                ("race", Some(serde_json::Value::Bool(true))) => "hedge".to_string(),
                _ => k,
            };
            kinds.insert(k);
        }
    }
    for k in [
        "place", "start", "race", "hedge", "reading", "join", "lose", "growth", "unwanted",
        "withdraw", "ended", "stop", "requeue", "done",
    ] {
        assert!(kinds.contains(k), "no scenario logs a {k}: {kinds:?}");
    }
}

mod ram;
