//! Choosing an executor for a ready job.
//!
//! The cost of running node n on executor e, in seconds:
//!
//! ```text
//! wait(e)   until e has room for n's charge, from its running jobs' expected ends
//! + ship(e) for each input e lacks: a per-path cost plus bytes over e's link
//! + run(e)  n's expected duration times e's probed speed
//! ```
//!
//! The cheapest executor wins. If it has no room now, the job waits for it
//! rather than going somewhere worse; that is how a node stays where its
//! inputs already are. iets' executors proposal argues for placing whole
//! subtrees to cut fewer edges. This greedy rule is per node, so each choice
//! can be read and checked, and the proposal's subtree rule is what replaces
//! it once traces show the cuts it makes.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::cost::{Estimate, Resources};
use crate::executor::Executor;
use crate::history::History;
use crate::plan::{Class, NodeId, Plan};
use crate::sched::{ExecutorId, ExecutorView, Health, Placement};
use crate::stage::Holdings;
use crate::store::path::StorePath;

/// The fixed cost of moving one path into a store: a round trip and the
/// daemon's registration. iets measured about 0.5 ms per path on a unix
/// socket; over ssh it is a network round trip.
pub fn per_path(e: &Executor) -> Duration {
    if e.host == "local" {
        Duration::from_micros(500)
    } else {
        Duration::from_millis(5)
    }
}

/// Bytes per second into `e` when nothing is measured: loopback for this
/// machine, a modest tailnet link otherwise.
pub fn link_prior(e: &Executor) -> f64 {
    if e.host == "local" { 500e6 } else { 20e6 }
}

/// A guess at a path's NAR size when no store has said: a `.drv` is a few
/// KiB, a build output not yet built is anyone's guess.
fn size_hint(p: &StorePath) -> u64 {
    if p.name().ends_with(".drv") {
        4 << 10
    } else {
        20 << 20
    }
}

/// A build that asks for more cores than a spare machine has free gets the
/// free whole cores instead, and its expected time stretched to match: a
/// parallel build's request is every core of the machine it was estimated
/// for, which a spare machine, with one core always left to its owner,
/// never has. The build is then told to use only those cores
/// (`crate::run`), so it does not spill onto the owner's.
pub fn shrink_to_room(mut est: Estimate, free: Resources) -> Estimate {
    let cores = free.cpu_milli / 1000 * 1000;
    if est.charge.cpu_milli > cores && cores > 0 {
        let k = f64::from(est.charge.cpu_milli) / f64::from(cores);
        est.charge.cpu_milli = cores;
        est.duration = est.duration.mul_f64(k);
    }
    est
}

/// How much slower each build on `e` runs with `used_cpu_milli` charged
/// there: 1 up to `FULL_SPEED_PER_CORE` per physical core, then in
/// proportion, since cpu is shared by time. Admission overcommits cpu
/// (`load::CPU_OVERCOMMIT`), which keeps cores busy through builds' serial
/// phases, but a build placed into that overcommit does not get its
/// charge. Without this the placer took a machine that looked fast to be as
/// fast with 11 builds as with 1: a Callisto (8 threads) that history rated
/// well got every big build at once, each took twice its estimate, and luna
/// idled (bench set `peer1`).
///
/// Counting threads read saturn's times with 19 builds on its 8 cores as
/// hardly crowded, so they were compared against luna's quiet ones as if
/// saturn were slow (three2 r2), and crowding moved to physical cores.
pub fn crowding(e: &Executor, used_cpu_milli: u32) -> f64 {
    let threads = f64::from(e.cap.cpu_milli.max(1000));
    let full_speed = (f64::from(e.physical_cores.max(1) * 1000) * FULL_SPEED_PER_CORE).min(threads);
    (f64::from(used_cpu_milli) / full_speed).max(1.0)
}

/// How much charged cpu a physical core takes before its builds slow down.
/// Charges are average parallelism, and builds' serial phases leave room
/// in each other's, and a core's second thread does add some.
///
/// Fitted by predicting one round's build time from another's, same build
/// and machine, over the bench traces (builds of 30 s or more: luna 1,845
/// pairs, Callisto 913, saturn 1,227). Crowding from physical cores was off
/// by 1.248x, 1.188x and 1.109x on average; from 1.5 per core 1.235x,
/// 1.178x and 1.097x, better on each machine (paired bootstrap over
/// packages, 95%: luna 0.3-1.8%, Callisto 0.03-1.8%, saturn 0.0-2.0%).
/// Threads (2 per core) were no better than 1.5 on luna and saturn and
/// worse on Callisto. On builds of 120 s or more, physical cores fitted
/// worst on both machines with such builds. The charges then were low on
/// ssh hosts (one core for a build whose cpu was not measured), which
/// pulls the fit towards crowding early, so 1.5 is the cautious end.
const FULL_SPEED_PER_CORE: f64 = 1.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Terms {
    pub wait: Duration,
    pub ship: Duration,
    pub run: Duration,
    pub fits: bool,
    pub est: Estimate,
    /// How much later the job could finish without the run finishing later.
    pub slack: Duration,
    /// How much it would hold up the critical jobs already running there.
    pub harm: Duration,
    /// How many times `run` it may take (`History::overrun`).
    pub overrun: f64,
}

impl Terms {
    pub fn total(&self) -> Duration {
        self.wait + self.ship + self.run
    }

    /// What putting the job here costs the run as a whole: how far past its
    /// slack it would finish, and how much it slows the critical jobs
    /// already running here.
    ///
    /// Each job used to go where it finished first, slack or not. On three
    /// machines that piled 19-22 builds on saturn's 8 cores while Callisto
    /// ran 0-2, and ncurses, at the head of the critical path, took 72-93 s
    /// there among them where alone it takes 38 s (`three3`). A leaf that
    /// finishes at 80 s on Callisto instead of 40 s on saturn costs the run
    /// nothing; every leaf beside ncurses costs it seconds.
    ///
    /// The run is counted at what it may take (`Terms::risk`), not its
    /// estimate: slack spent on a machine whose builds often run long is
    /// slack that is not there (`three5` r2, where three leaves sent to luna
    /// within their slack took 2-3x and ended the run 70 s late). With no
    /// slack the risk counts only against the other candidates' (`least`,
    /// the lowest of theirs): a factor they all share changes nothing,
    /// where scaling every run by it would tip the balance against waiting
    /// or shipping.
    pub fn cost(&self, least: f64) -> Duration {
        let cost = if self.slack.is_zero() {
            self.wait + self.ship + self.run.mul_f64(self.risk() / least)
        } else {
            (self.wait + self.ship + self.run.mul_f64(self.risk())).saturating_sub(self.slack)
        };
        cost + self.harm
    }

    /// How many times its estimate the run may take here: the host's own
    /// overrun (`History::overrun`) times the doubt in the kind of estimate
    /// (`Source::doubt`).
    pub fn risk(&self) -> f64 {
        self.overrun * self.est.source.doubt()
    }
}

/// A job running on an executor, as the placer sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Running {
    pub end: Duration,
    pub charge: Resources,
    pub rank: Duration,
}

/// Jobs ranked within this share of the highest rank still ahead count as
/// critical: estimates are not exact enough to protect only the one job at
/// the top.
const CRITICAL_SHARE: f64 = 0.9;

/// What the placer needs to know about one ready node.
pub struct NodeInputs {
    /// The paths a build on another store would have to receive: its `.drv`
    /// closure and the outputs it reads.
    pub paths: Arc<BTreeSet<StorePath>>,
}

pub struct Placer<'a> {
    pub plan: &'a Plan,
    pub executors: &'a [Executor],
    pub history: &'a History,
    pub estimate: &'a dyn Fn(NodeId, ExecutorId) -> Estimate,
    pub inputs: &'a dyn Fn(NodeId) -> NodeInputs,
    pub holdings: &'a Mutex<Holdings>,
    /// Download bytes of every path a substituter has. An executor that
    /// lacks one fetches it over its own link instead of receiving a copy.
    pub substitutable: &'a BTreeMap<StorePath, u64>,
    /// The running jobs per executor, including those this placer admitted
    /// in the current pass.
    pub running: RefCell<Vec<Vec<Running>>>,
    /// Every node's rank (`cost::ranks`), in speed-1.0 seconds.
    pub rank: &'a dyn Fn(NodeId) -> Duration,
    /// The highest rank among jobs ready or running: how long the run still
    /// has to go at the least, in speed-1.0 seconds. Zero: unknown, and no
    /// job has slack or counts as critical.
    pub critical: Duration,
    pub now: Duration,
    pub log: bool,
    /// Where each placement that runs is logged, with its terms.
    pub events: Option<&'a RefCell<crate::record::Log>>,
}

impl Placer<'_> {
    pub fn terms(&self, node: NodeId, view: &ExecutorView) -> Terms {
        let e = &self.executors[view.id.ix()];
        let mut est = (self.estimate)(node, view.id);
        if e.is_spare() {
            est = shrink_to_room(est, view.free());
        }
        // what the build will use: on a dedicated machine it gets every
        // thread (`cores`), whatever it is charged
        let uses_cpu = est.charge.cpu_milli;
        let mut fits = est.charge.fits(view.used, view.cap);
        if !fits && !e.is_spare() {
            // Cpu is shared by time, so a build short of cpu starts now,
            // charged what is free, and runs crowded (the run below is
            // costed at its full use), where waiting for its whole charge
            // could take until the longest build there ends. A big parallel
            // build at the head of the critical path waited that way: moby
            // was charged all 8 of luna's cores, started at 115-123 s behind
            // bind where Nix started it at 38 s, and a NixOS rebuild on luna
            // alone took 287-331 s against Nix's 266-269
            // (docs/research/evaluator-protocol.md). Memory, network and
            // disk still have to fit, and at least one core must be free.
            let free = view.free().cpu_milli / 1000 * 1000;
            let mut now = est;
            now.charge.cpu_milli = free;
            if free >= 1000 && now.charge.fits(view.used, view.cap) {
                est = now;
                fits = true;
            }
        }
        let wait = if fits {
            Duration::ZERO
        } else {
            self.time_until_room(view, est.charge)
        };
        let ship = {
            let h = self.holdings.lock().expect("holdings");
            let ins = (self.inputs)(node);
            let (mut copies, mut copy_bytes, mut sub_bytes) = (0u32, 0u64, 0u64);
            for p in ins.paths.iter().filter(|p| !h.holds(view.id, p)) {
                match self.substitutable.get(p) {
                    Some(b) => sub_bytes += b,
                    None => {
                        copies += 1;
                        copy_bytes += h.nar_size(p).unwrap_or_else(|| size_hint(p));
                    }
                }
            }
            let copy_bps = self
                .history
                .link(&format!("copy:{}", e.host))
                .map_or(link_prior(e), |l| l.bytes_per_s);
            let sub_bps = self
                .history
                .link(&e.host)
                .map_or(crate::cost::prior::LINK_BYTES_PER_S, |l| l.bytes_per_s);
            per_path(e) * copies
                + Duration::from_secs_f64(copy_bytes as f64 / copy_bps + sub_bytes as f64 / sub_bps)
        };
        let speed = e.speed;
        // once it can start: with what runs there then, or now
        let used = view.used.cpu_milli.min(view.cap.cpu_milli);
        let (before, after) = (crowding(e, used), crowding(e, used + uses_cpu));
        let run = est.duration.mul_f64(speed * after);
        // ranks are speed-1.0 seconds; what is left of the critical path
        // runs, at best, on the fastest machine
        let slack = if self.critical.is_zero() {
            Duration::ZERO
        } else {
            self.critical
                .saturating_sub((self.rank)(node))
                .mul_f64(self.fastest())
        };
        let harm = if fits && after > before && !self.critical.is_zero() {
            let line = self.critical.mul_f64(CRITICAL_SHARE);
            self.running.borrow()[view.id.ix()]
                .iter()
                .filter(|r| r.rank >= line)
                // slower by after/before for as long as both run
                .map(|r| {
                    r.end
                        .saturating_sub(self.now)
                        .min(run)
                        .mul_f64(after / before - 1.0)
                })
                .sum()
        } else {
            Duration::ZERO
        };
        Terms {
            wait,
            ship,
            run,
            fits,
            est,
            slack,
            harm,
            overrun: self.history.overrun(&e.host),
        }
    }

    /// The speed of the run's fastest machine: lowest is fastest.
    fn fastest(&self) -> f64 {
        self.executors
            .iter()
            .map(|e| e.speed)
            .fold(f64::INFINITY, f64::min)
            .min(1e6)
    }

    /// The cheapest dedicated executor, unless it cannot start the job now
    /// and a spare one can, sooner. A job never waits for a spare machine
    /// (its room is its owner's to take back) unless only spare machines
    /// can build it.
    fn choose(
        &self,
        all: &[(ExecutorId, Terms)],
        views: &[ExecutorView],
    ) -> Option<(ExecutorId, Terms)> {
        // on equal cost, the machine with more cpu free: ties went to home,
        // which piled every job on luna while Callisto idled
        let least = all
            .iter()
            .map(|(_, t)| t.risk())
            .fold(f64::INFINITY, f64::min)
            .max(1e-9);
        let cheapest = |spare: bool, fits_only: bool| {
            all.iter()
                .filter(|(id, t)| {
                    self.executors[id.ix()].is_spare() == spare && (t.fits || !fits_only)
                })
                .min_by_key(|(id, t)| {
                    (
                        t.cost(least),
                        t.total(),
                        std::cmp::Reverse(views[id.ix()].free().cpu_milli),
                    )
                })
                .copied()
        };
        match (cheapest(false, false), cheapest(true, true)) {
            (Some(d), _) if d.1.fits => Some(d),
            (Some(d), Some(s)) if s.1.total() < d.1.total() => Some(s),
            (Some(d), _) => Some(d),
            (None, Some(s)) => Some(s),
            (None, None) => cheapest(true, false),
        }
    }

    /// When enough running jobs on `view` will have ended for `charge` to fit.
    fn time_until_room(&self, view: &ExecutorView, charge: Resources) -> Duration {
        let mut ends = self.running.borrow()[view.id.ix()].clone();
        ends.sort_by_key(|r| r.end);
        let mut used = view.used;
        for r in ends {
            used = used.saturating_sub(r.charge);
            if charge.fits(used, view.cap) {
                return r.end.saturating_sub(self.now);
            }
        }
        Duration::MAX / 4
    }

    fn logged(&self, node: NodeId, on: ExecutorId, terms: Vec<crate::record::Term>) {
        if let Some(log) = self.events {
            log.borrow_mut().push(
                self.now,
                crate::record::What::Place {
                    node: node.0,
                    on: on.ix(),
                    terms,
                },
            );
        }
    }

    pub fn place(&self, node: NodeId, views: &[ExecutorView]) -> Placement {
        // network work has no inputs to ship and fills the home store, which
        // is where the next consumer most likely runs
        if matches!(
            self.plan.node(node).class,
            Class::Substitute { .. } | Class::Prefetch { .. }
        ) {
            let home = &views[0];
            let est = (self.estimate)(node, home.id);
            return if est.charge.fits(home.used, home.cap) {
                self.logged(node, home.id, Vec::new());
                Placement::Run { on: home.id, est }
            } else {
                Placement::wait(&est, home)
            };
        }
        let n = self.plan.node(node);
        let all: Vec<(ExecutorId, Terms)> = views
            .iter()
            .filter(|v| {
                v.health == Health::Up
                    && self.executors[v.id.ix()]
                        .platform
                        .can_build(&n.system, &n.features)
            })
            .map(|v| (v.id, self.terms(node, v)))
            .collect();
        let Some((best, t)) = self.choose(&all, views) else {
            return Placement::Nowhere;
        };
        if self.log && all.len() > 1 && t.fits {
            let mut line = format!("place {}:", self.plan.node(node).class.name());
            for (id, t) in &all {
                // no running job's end makes room: a spare machine whose
                // owner has it
                let wait = if t.wait >= Duration::MAX / 8 {
                    "never".to_string()
                } else {
                    format!("{:.1}", t.wait.as_secs_f64())
                };
                line.push_str(&format!(
                    " {}{}=wait {wait}+ship {:.1}+run {:.1}",
                    if *id == best { "*" } else { "" },
                    self.executors[id.ix()].host,
                    t.ship.as_secs_f64(),
                    t.run.as_secs_f64()
                ));
                if !t.harm.is_zero() {
                    line.push_str(&format!("+harm {:.1}", t.harm.as_secs_f64()));
                }
            }
            if !t.slack.is_zero() {
                line.push_str(&format!(" (slack {:.0})", t.slack.as_secs_f64()));
            }
            eprintln!("{line}");
        }
        if t.fits {
            self.logged(
                node,
                best,
                all.iter()
                    .map(|(id, t)| crate::record::Term::of(*id, t))
                    .collect(),
            );
            self.running.borrow_mut()[best.ix()].push(Running {
                end: self.now + t.run,
                charge: t.est.charge,
                rank: (self.rank)(node),
            });
            Placement::Run {
                on: best,
                est: t.est,
            }
        } else {
            Placement::wait(&t.est, &views[best.ix()])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::{Lane, Source};
    use crate::plan::Node;
    use crate::sched::ExecutorView;
    use crate::store::path::DrvPath;
    use crate::worker::Transport;

    const CAP: Resources = Resources {
        cpu_milli: 8000,
        mem_mb: 16000,
        net_slots: 8,
        disk_iops: 100_000,
    };

    fn sp(name: &str) -> StorePath {
        StorePath::parse(&format!("/nix/store/{}-{name}", "a".repeat(32))).unwrap()
    }

    fn one_build() -> Plan {
        let drv = DrvPath::parse(&format!("/nix/store/{}-app.drv", "b".repeat(32))).unwrap();
        Plan {
            nodes: vec![Node {
                class: Class::Build {
                    drv,
                    wanted: Default::default(),
                },
                pname: "app".into(),
                role: None,
                shape: None,
                system: "x86_64-linux".into(),
                features: Default::default(),
                parallel: false,
                prefer_local: false,
                deps: vec![],
                dependents: vec![],
            }],
            ..Plan::default()
        }
    }

    fn executors() -> Vec<Executor> {
        ["daemon", "ssh-ng://far.example"]
            .iter()
            .map(|u| {
                Executor::new(
                    u.to_string(),
                    Transport::parse(u).unwrap(),
                    CAP,
                    crate::executor::Platform::new(&["x86_64-linux"], &[]),
                )
            })
            .collect()
    }

    fn views(used_home: u32) -> Vec<ExecutorView> {
        (0..2)
            .map(|i| ExecutorView {
                id: ExecutorId::from_ix(i),
                cap: CAP,
                used: Resources {
                    cpu_milli: if i == 0 { used_home } else { 0 },
                    ..Resources::default()
                },
                running: 0,
                health: crate::sched::Health::Up,
            })
            .collect()
    }

    fn est(_: NodeId, _: ExecutorId) -> Estimate {
        Estimate {
            lane: Lane::Cpu,
            charge: Resources {
                cpu_milli: 4000,
                mem_mb: 100,
                net_slots: 0,
                disk_iops: 0,
            },
            duration: Duration::from_secs(60),
            source: Source::Prior,
        }
    }

    fn placer<'a>(
        plan: &'a Plan,
        execs: &'a [Executor],
        history: &'a History,
        holdings: &'a Mutex<Holdings>,
        subs: &'a BTreeMap<StorePath, u64>,
        inputs: &'a dyn Fn(NodeId) -> NodeInputs,
        running: Vec<Vec<(Duration, Resources)>>,
    ) -> Placer<'a> {
        let running = running
            .into_iter()
            .map(|v| {
                v.into_iter()
                    .map(|(end, charge)| Running {
                        end,
                        charge,
                        rank: Duration::ZERO,
                    })
                    .collect()
            })
            .collect();
        Placer {
            plan,
            executors: execs,
            history,
            estimate: &est,
            inputs,
            holdings,
            substitutable: subs,
            running: RefCell::new(running),
            rank: &|_| Duration::ZERO,
            critical: Duration::ZERO,
            now: Duration::ZERO,
            log: false,
            events: None,
        }
    }

    #[test]
    fn a_core_and_its_second_thread_take_one_and_a_half_cores_of_charge() {
        // luna and Callisto: 8 threads on 4 cores. mixed-1's two long
        // builds, cockatrice (3.92) and rhystic-tracker (1.96), together
        let mut e = executors().remove(0);
        e.physical_cores = 4;
        assert_eq!(crowding(&e, 5880), 1.0);
        assert!((crowding(&e, 8000) - 8.0 / 6.0).abs() < 1e-9);
        // a machine whose topology is not known counts its threads
        e.physical_cores = 8;
        assert_eq!(crowding(&e, 8000), 1.0);
        assert_eq!(crowding(&e, 12000), 1.5);
    }

    #[test]
    fn a_node_goes_where_its_inputs_are() {
        // the far executor built the input and home lacks it: home would
        // ship it (20 MiB, the guess for an unmeasured output), the far
        // executor ships nothing, so the far one wins at equal load
        let (plan, execs, history) = (one_build(), executors(), History::default());
        let big = sp("big-input");
        let holdings = Mutex::new(Holdings::new(2));
        holdings
            .lock()
            .unwrap()
            .mark(ExecutorId::from_ix(1), [big.clone()]);
        let paths = Arc::new(BTreeSet::from([big]));
        let inputs = move |_| NodeInputs {
            paths: paths.clone(),
        };
        let subs = BTreeMap::new();
        let p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            vec![vec![], vec![]],
        );
        assert!(matches!(
            p.place(NodeId(0), &views(0)),
            Placement::Run { on, .. } if on == ExecutorId::from_ix(1)
        ));
    }

    #[test]
    fn a_faster_machine_already_full_loses_to_an_idle_slower_one() {
        // home probes faster (0.7) and has room in its overcommit (12 of
        // 8 cores' worth), but 8 cores are already charged there: a 4-core
        // build would run at 1.5x, 63 s against the idle machine's 60
        let (plan, mut execs, history) = (one_build(), executors(), History::default());
        execs[0].speed = 0.7;
        let holdings = Mutex::new(Holdings::new(2));
        let paths = Arc::new(BTreeSet::new());
        let inputs = move |_| NodeInputs {
            paths: paths.clone(),
        };
        let subs = BTreeMap::new();
        let p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            vec![vec![], vec![]],
        );
        let mut v = views(8000);
        v[0].cap.cpu_milli = 12_000;
        v[1].cap.cpu_milli = 12_000;
        assert!(matches!(
            p.place(NodeId(0), &v),
            Placement::Run { on, .. } if on == ExecutorId::from_ix(1)
        ));
        // with only 2 cores charged it has its 4 to itself, and is faster
        let mut v = views(2000);
        v[0].cap.cpu_milli = 12_000;
        assert!(matches!(
            p.place(NodeId(0), &v),
            Placement::Run { on, .. } if on == ExecutorId::from_ix(0)
        ));
    }

    #[test]
    fn a_job_with_slack_stays_off_the_machine_running_the_critical_path() {
        // home is twice as fast, but its 8 cores are taken by the job at the
        // head of the critical path (rank 400 s, ending at 100 s). The leaf
        // would run there in 45 s (60 s at speed 0.5, 1.5x crowded) against
        // 60 s on the idle far machine, and slow the critical job by half
        // for those 45 s. Even at the 3x a prior estimate may take on a new
        // machine (180 s far), its 190 s of slack cover it: finishing later
        // costs nothing, so it goes far.
        let (plan, mut execs, history) = (one_build(), executors(), History::default());
        execs[0].speed = 0.5;
        let holdings = Mutex::new(Holdings::new(2));
        let paths = Arc::new(BTreeSet::new());
        let inputs = move |_| NodeInputs {
            paths: paths.clone(),
        };
        let subs = BTreeMap::new();
        let leaf_rank = |_| Duration::from_secs(20);
        let mut p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            vec![vec![], vec![]],
        );
        p.rank = &leaf_rank;
        p.critical = Duration::from_secs(400);
        p.running.borrow_mut()[0].push(Running {
            end: Duration::from_secs(100),
            charge: Resources {
                cpu_milli: 8000,
                ..Resources::default()
            },
            rank: Duration::from_secs(400),
        });
        let mut v = views(8000);
        v[0].cap.cpu_milli = 12_000;
        assert!(matches!(
            p.place(NodeId(0), &v),
            Placement::Run { on, .. } if on == ExecutorId::from_ix(1)
        ));
        // a job on the critical path itself has no slack to spend: on a far
        // machine four times slower (120 s) it would hold up the run more
        // than slowing its neighbour does
        execs[1].speed = 2.0;
        let critical_rank = |_| Duration::from_secs(400);
        let mut p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            vec![vec![], vec![]],
        );
        p.rank = &critical_rank;
        p.critical = Duration::from_secs(400);
        assert!(matches!(
            p.place(NodeId(0), &v),
            Placement::Run { on, .. } if on == ExecutorId::from_ix(0)
        ));
    }

    #[test]
    fn a_build_short_of_cpu_starts_now_on_what_is_free() {
        // both machines have 2 of 8 cores' charge free and the build wants
        // 4: it starts now, charged the 2, instead of waiting for a whole 4
        let (plan, execs, history) = (one_build(), executors(), History::default());
        let holdings = Mutex::new(Holdings::new(2));
        let paths = Arc::new(BTreeSet::new());
        let inputs = move |_| NodeInputs {
            paths: paths.clone(),
        };
        let subs = BTreeMap::new();
        let p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            vec![vec![], vec![]],
        );
        let mut v = views(6000);
        v[1].used.cpu_milli = 6000;
        let Placement::Run { est, .. } = p.place(NodeId(0), &v) else {
            panic!("waited for cpu with cores free")
        };
        assert_eq!(est.charge.cpu_milli, 2000);
        // with less than a core free it waits: the machine is already
        // overcommitted past its share
        let mut v = views(7500);
        v[1].used.cpu_milli = 7500;
        assert!(matches!(p.place(NodeId(0), &v), Placement::Wait { .. }));
    }

    #[test]
    fn a_machine_that_built_it_beats_a_guess_that_is_a_little_quicker() {
        // three5 r5: ncurses had saturn's own record (63.7 s) and Callisto's
        // guess from the shared record (60.0 s), went to Callisto, took 136
        let (plan, execs, history) = (one_build(), executors(), History::default());
        let holdings = Mutex::new(Holdings::new(2));
        let paths = Arc::new(BTreeSet::new());
        let inputs = move |_| NodeInputs {
            paths: paths.clone(),
        };
        let subs = BTreeMap::new();
        let own_or_guess = |n: NodeId, e: ExecutorId| {
            let mut x = est(n, e);
            (x.duration, x.source) = if e == ExecutorId::from_ix(0) {
                (
                    Duration::from_secs(63),
                    Source::OnHost(crate::history::Tier::Pname),
                )
            } else {
                (
                    Duration::from_secs(60),
                    Source::Learned(crate::history::Tier::Pname),
                )
            };
            x
        };
        let mut p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            vec![vec![], vec![]],
        );
        p.estimate = &own_or_guess;
        assert!(matches!(
            p.place(NodeId(0), &views(0)),
            Placement::Run { on, .. } if on == ExecutorId::from_ix(0)
        ));
    }

    #[test]
    fn a_busy_home_sends_work_away_and_an_idle_one_keeps_it() {
        let (plan, execs, history) = (one_build(), executors(), History::default());
        let holdings = Mutex::new(Holdings::new(2));
        let paths = Arc::new(BTreeSet::new());
        let inputs = move |_| NodeInputs {
            paths: paths.clone(),
        };
        let subs = BTreeMap::new();
        let busy = Resources {
            cpu_milli: 8000,
            ..Resources::default()
        };
        let p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            vec![vec![(Duration::from_secs(100), busy)], vec![]],
        );
        assert!(matches!(
            p.place(NodeId(0), &views(8000)),
            Placement::Run { on, .. } if on == ExecutorId::from_ix(1)
        ));
        let p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            vec![vec![], vec![]],
        );
        // a tie goes to the first executor, home
        assert!(matches!(
            p.place(NodeId(0), &views(0)),
            Placement::Run { on, .. } if on == ExecutorId::from_ix(0)
        ));
    }

    #[test]
    fn only_a_machine_that_can_build_it_and_is_up_gets_it() {
        let (mut plan, mut execs, history) = (one_build(), executors(), History::default());
        execs[0].platform = crate::executor::Platform::new(&["aarch64-linux"], &[]);
        let holdings = Mutex::new(Holdings::new(2));
        let paths = Arc::new(BTreeSet::new());
        let inputs = move |_| NodeInputs {
            paths: paths.clone(),
        };
        let subs = BTreeMap::new();
        let mut v = views(0);
        {
            let p = placer(
                &plan,
                &execs,
                &history,
                &holdings,
                &subs,
                &inputs,
                vec![vec![], vec![]],
            );
            // home is idle but builds for another system
            assert!(matches!(
                p.place(NodeId(0), &v),
                Placement::Run { on, .. } if on == ExecutorId::from_ix(1)
            ));
            v[1].health = Health::Away;
            assert_eq!(p.place(NodeId(0), &v), Placement::Nowhere);
        }
        // a required feature no machine offers
        v[1].health = Health::Up;
        plan.nodes[0].features.insert("kvm".into());
        let p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            vec![vec![], vec![]],
        );
        assert_eq!(p.place(NodeId(0), &v), Placement::Nowhere);
    }

    /// Home, a dedicated machine and a desktop lending its spare room.
    fn with_spare() -> Vec<Executor> {
        let mut e = executors();
        let mut desk = Executor::new(
            "ssh-ng://desk.example".into(),
            Transport::parse("ssh-ng://desk.example").unwrap(),
            CAP,
            crate::executor::Platform::new(&["x86_64-linux"], &[]),
        );
        desk.role = crate::executor::Role::Spare;
        e.push(desk);
        e
    }

    fn view(i: usize, used_cpu: u32) -> ExecutorView {
        ExecutorView {
            id: ExecutorId::from_ix(i),
            cap: CAP,
            used: Resources {
                cpu_milli: used_cpu,
                ..Resources::default()
            },
            running: 0,
            health: crate::sched::Health::Up,
        }
    }

    #[test]
    fn a_spare_machine_only_gets_what_the_build_machines_cannot_start() {
        let (plan, execs, history) = (one_build(), with_spare(), History::default());
        let holdings = Mutex::new(Holdings::new(3));
        let paths = Arc::new(BTreeSet::new());
        let inputs = move |_| NodeInputs {
            paths: paths.clone(),
        };
        let subs = BTreeMap::new();
        let busy = Resources {
            cpu_milli: 8000,
            ..Resources::default()
        };
        let ends = |a: u64, b: u64| {
            vec![
                vec![(Duration::from_secs(a), busy)],
                vec![(Duration::from_secs(b), busy)],
                vec![],
            ]
        };
        // home is full, the dedicated machine is free: it goes there, though
        // the desktop is free too
        let mut free_1 = ends(100, 0);
        free_1[1].clear();
        let p = placer(&plan, &execs, &history, &holdings, &subs, &inputs, free_1);
        let v = [view(0, 8000), view(1, 0), view(2, 0)];
        assert!(matches!(
            p.place(NodeId(0), &v),
            Placement::Run { on, .. } if on == ExecutorId::from_ix(1)
        ));
        // both build machines are full for a while: the desktop takes it
        let p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            ends(100, 100),
        );
        let v = [view(0, 8000), view(1, 8000), view(2, 0)];
        assert!(matches!(
            p.place(NodeId(0), &v),
            Placement::Run { on, .. } if on == ExecutorId::from_ix(2)
        ));
        // the desktop's owner is busy (no room): wait for a build machine,
        // never for the desktop
        let p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            ends(100, 100),
        );
        let mut v = v;
        v[2].cap.cpu_milli = 1000;
        assert!(matches!(
            p.place(NodeId(0), &v),
            Placement::Wait { on, .. } if on != ExecutorId::from_ix(2)
        ));
    }

    #[test]
    fn a_parallel_build_takes_the_cores_a_desktop_has_free() {
        let est = Estimate {
            charge: Resources {
                cpu_milli: 8000,
                ..est(NodeId(0), ExecutorId::from_ix(0)).charge
            },
            ..est(NodeId(0), ExecutorId::from_ix(0))
        };
        let free = Resources {
            cpu_milli: 6500,
            ..CAP
        };
        let s = shrink_to_room(est, free);
        assert_eq!(s.charge.cpu_milli, 6000);
        assert_eq!(s.duration, Duration::from_secs(80));
        // nothing free: unchanged, and it does not fit
        let none = shrink_to_room(est, Resources::default());
        assert_eq!(none, est);
    }

    #[test]
    fn shipping_a_big_input_outweighs_a_short_wait() {
        let (plan, execs, history) = (one_build(), executors(), History::default());
        let big = sp("big-input");
        let holdings = Mutex::new(Holdings::new(2));
        holdings
            .lock()
            .unwrap()
            .mark(ExecutorId::from_ix(0), [big.clone()]);
        // 2 GiB the far executor would have to fetch at 25 MB/s: ~86 s
        let subs = BTreeMap::from([(big.clone(), 2u64 << 30)]);
        let paths = Arc::new(BTreeSet::from([big]));
        let inputs = move |_| NodeInputs {
            paths: paths.clone(),
        };
        let busy = Resources {
            cpu_milli: 8000,
            ..Resources::default()
        };
        // home frees up in 10 s
        let p = placer(
            &plan,
            &execs,
            &history,
            &holdings,
            &subs,
            &inputs,
            vec![vec![(Duration::from_secs(10), busy)], vec![]],
        );
        assert_eq!(
            p.place(NodeId(0), &views(8000)),
            Placement::Wait {
                on: ExecutorId::from_ix(0),
                short: crate::sched::Short::Cpu,
            }
        );
    }
}
