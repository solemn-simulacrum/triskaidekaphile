//! The run's decisions, apart from what they act on: which job goes where
//! and when, races, hedges, withdrawals, losses and requeues, and what
//! history learns. Everything they ask of the machines, and everything they
//! do to them, goes through a `World`: `crate::run`'s real one, with a
//! thread and a connection per job, or a simulated one
//! (`docs/research/simulator.md`).
//!
//! Time comes only from `World::now`, and nothing here iterates a hash map,
//! so a world that answers the same way gets the same decisions.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;

use crate::cost::{Estimate, Lane, Resources, Source};
use crate::executor::{Answer, Profile, Role};
use crate::history::{History, JobKind, Measured, Subject};
use crate::load::{Lending, Reading};
use crate::place::{NodeInputs, Placer, Running};
use crate::plan::{Class, NodeId, Plan, Via};
use crate::record::{self, Ending, ExecutorRecord, Log, PlanRecord, What};
use crate::sched::{Admission, ExecutorId, Health, Outcome, Scheduler, State};
use crate::scratch::Scratch;
use crate::stage::{self, Holdings, Staged};
use crate::store::drv::Derivation;
use crate::store::path::{DrvPath, StorePath};
use crate::stream::Growth;
use crate::worker::usage::Usage;
use crate::worker::{DerivedPath, Options};

/// What a run decides from.
pub struct Inputs<'a> {
    /// Grows while the run goes when `feeding`.
    pub plan: &'a mut Plan,
    pub drvs: &'a mut BTreeMap<DrvPath, Derivation>,
    /// The first is home: where the plan was made and the roots must end up.
    pub profiles: &'a [Profile],
    pub history: &'a mut History,
    /// Per executor, per node. Worked out again as jobs finish, so a run
    /// learns from its own first builds.
    pub estimates: Vec<Vec<Estimate>>,
    pub rank: Vec<Duration>,
    pub quiet: bool,
    /// The NAR cache's substituter URL, when imports read from it
    /// (`crate::prefetch`).
    pub nar_cache: Option<String>,
    /// An evaluator still hands the plan over (`crate::stream`); the run
    /// ends when the plan is done and the last growth came.
    pub feeding: bool,
    /// What each store holds; the world's staging marks it too.
    pub holdings: &'a Mutex<Holdings>,
}

/// Everything the decisions ask of the outside, and everything they do to it.
pub trait World {
    /// Time zero. What came before (the first survey) was planning's.
    fn start(&mut self);
    fn now(&self) -> Duration;
    /// Whether `e` answered before the run began.
    fn reached(&self, e: ExecutorId) -> bool;
    /// Whether `e` has a load sampler.
    fn watched(&self, e: ExecutorId) -> bool;
    /// What `e` said, if it answered since last asked (`Executor::answered`).
    fn answered(&mut self, e: ExecutorId) -> Option<Answer>;
    /// Asks after `e`, which is away, if it is time to (`Executor::look_for`).
    fn look_for(&mut self, e: ExecutorId);
    /// `e`'s recent load readings, oldest first; `None` where unwatched.
    fn readings(&self, e: ExecutorId) -> Option<VecDeque<Reading>>;
    /// Which of `up` no longer answer.
    fn probe(&mut self, up: &[ExecutorId]) -> Vec<ExecutorId>;
    /// What each store in `on` holds of `paths`, and their sizes, into the
    /// holdings.
    fn survey(&mut self, on: &[ExecutorId], paths: BTreeSet<StorePath>);
    fn went_away(&mut self, e: ExecutorId);
    /// Stage, then run; a `Done` comes back through `next_done`.
    fn launch(&mut self, l: Launch);
    fn cancel(&mut self, ticket: u64);
    /// Copy built outputs home ahead of need; a failure is left to the
    /// consumer's own staging.
    fn copy_home(&mut self, outs: BTreeSet<StorePath>, substitutable: Arc<BTreeSet<StorePath>>);
    /// Copy the roots' outputs home at the end of the run.
    fn copy_roots_home(
        &mut self,
        roots: &BTreeSet<StorePath>,
        substitutable: &BTreeSet<StorePath>,
    ) -> Result<Staged, String>;
    /// What the evaluator handed over, one growth at a time.
    fn feed(&mut self) -> Feed;
    /// The next run to end, waiting at most `tick`.
    fn next_done(&mut self, tick: Duration) -> Option<Done>;
    /// Waits out every run still going: a cancelled run ends only when its
    /// connection is cut.
    fn settle(&mut self);
}

/// One run handed to a world.
pub struct Launch {
    pub node: NodeId,
    pub on: ExecutorId,
    pub ticket: u64,
    /// `place::crowding` on its machine as it starts.
    pub crowd: f64,
    pub raced: bool,
    pub est: Estimate,
    pub class: Class,
    /// What the daemon is told.
    pub opts: Options,
    /// What staging makes valid on `on` first.
    pub need: Arc<BTreeSet<StorePath>>,
    pub request: Vec<DerivedPath>,
    pub substitutable: Arc<BTreeSet<StorePath>>,
}

/// What the evaluator's feed has now.
pub enum Feed {
    Growth(Growth),
    /// Nothing yet.
    Empty,
    /// It ended without a last growth.
    Ended,
}

/// What `e` has room for now with `used` charged there: the machine less
/// what its owner and over-running builds use (`crate::load`), or its size
/// where it is not watched.
fn capacity(e: &Profile, readings: Option<&VecDeque<Reading>>, used: Resources) -> Resources {
    let lending = match e.role {
        Role::Dedicated => Lending::All,
        Role::Spare => Lending::Spare,
    };
    match readings {
        Some(r) => crate::load::capacity(e.cap, used, r, lending),
        None => crate::load::overcommitted(e.cap),
    }
}

/// The executors other than home that are up, which a broken connection
/// puts in doubt.
fn remote_up(sched: &Scheduler) -> Vec<ExecutorId> {
    sched
        .executors()
        .iter()
        .skip(1)
        .filter(|v| v.health == Health::Up)
        .map(|v| v.id)
        .collect()
}

/// One finished job, as `--trace` writes it.
#[derive(Debug, Clone, Serialize)]
pub struct TraceEntry {
    /// The plan node (`record::PlanRecord`) and the run of it.
    pub node: u32,
    pub ticket: u64,
    pub name: String,
    pub pname: String,
    pub class: &'static str,
    pub executor: String,
    /// The executor's index in `record::Record::executors`.
    pub on: usize,
    pub start_s: f64,
    pub end_s: f64,
    /// Of `end_s - start_s`, the part spent getting inputs onto the executor.
    pub stage_s: f64,
    pub staged_paths: usize,
    pub copied_bytes: u64,
    pub cpu_s: Option<f64>,
    pub peak_mem_mb: Option<f64>,
    pub io_mb: Option<f64>,
    pub io_ops: Option<u64>,
    /// Where the four above came from (`worker::usage::Usage::source`):
    /// `cgroup`, `daemon`, `reaped` or `none`; absent for a failed job.
    pub measured_by: Option<&'static str>,
    pub charge_cpu_milli: u32,
    pub charge_mem_mb: u32,
    pub expected_s: f64,
    pub lane: &'static str,
    /// Where `expected_s` came from (`cost::Source::label`).
    pub source: &'static str,
    /// `place::crowding` on its machine when it started and when it ended.
    pub crowd_start: f64,
    pub crowd_end: f64,
    pub ok: bool,
    /// An extra run of a job already running elsewhere (a race).
    pub raced: bool,
    /// Stopped because the job's other run finished first.
    pub cancelled: bool,
}

#[derive(Debug, Default)]
pub struct Report {
    pub trace: Vec<TraceEntry>,
    pub failed: Vec<(String, String)>,
    pub skipped: usize,
    /// Planned while the evaluation went on, and needed by no root.
    pub unwanted: usize,
    pub wall: Duration,
    /// Copying the roots' outputs home from where they were built.
    pub return_home: Staged,
    /// Executors that stopped answering during the run.
    pub lost: Vec<String>,
    /// Machines that came during the run: away at its start, or back after
    /// leaving.
    pub joined: Vec<String>,
    /// Jobs placed again after their connection broke.
    pub requeued: usize,
    /// Extra runs of a running job on other machines, and how many of
    /// them finished first.
    pub races: usize,
    pub races_won: usize,
    /// Runs stopped because their machine's owner said no.
    pub withdrawn: usize,
    /// Every decision, in order (`crate::record`).
    pub events: Vec<record::Event>,
    pub plan: PlanRecord,
    /// As they were when the run began.
    pub executors: Vec<ExecutorRecord>,
}

/// Whether `n`'s outputs will be wanted at home anyway: they are roots, or
/// a consumer is `preferLocalBuild` (a `linkFarm`, a `runCommandLocal`),
/// which runs where its inputs are cheapest to have, and that is home once
/// the rest of its inputs are there. Copying them home as soon as they are
/// built overlaps the copy with other work, instead of leaving every
/// remote output to cross at the end for the one job that gathers them.
fn goes_home(plan: &Plan, n: NodeId, outs: &BTreeSet<StorePath>) -> bool {
    outs.iter().any(|p| plan.root_outputs.contains(p))
        || plan
            .node(n)
            .dependents
            .iter()
            .any(|&d| plan.node(d).prefer_local)
}

/// The paths a node makes that its consumers wanted.
fn wanted_outputs(plan: &Plan, drvs: &BTreeMap<DrvPath, Derivation>, n: NodeId) -> Vec<StorePath> {
    match &plan.node(n).class {
        Class::Fetch { drv, wanted } | Class::Build { drv, wanted } => wanted
            .iter()
            .filter_map(|o| drvs[drv].outputs.path(o).cloned())
            .collect(),
        Class::Substitute { path, .. } | Class::Prefetch { path, .. } => vec![path.clone()],
    }
}

/// The executors that answer, as the scheduler last heard.
fn up(sched: &Scheduler) -> Vec<ExecutorId> {
    sched
        .executors()
        .iter()
        .filter(|v| v.health == Health::Up)
        .map(|v| v.id)
        .collect()
}

/// Takes `e` out of the run. What only it held is gone, so every finished
/// job whose outputs are now nowhere, and that something still needs (an
/// unfinished job, or the caller as a root), is run again; those are
/// returned.
fn lose(
    e: ExecutorId,
    sched: &mut Scheduler,
    profiles: &[Profile],
    world: &mut dyn World,
    holdings: &Mutex<Holdings>,
    plan: &Plan,
    drvs: &BTreeMap<DrvPath, Derivation>,
) -> BTreeSet<NodeId> {
    sched.lose(e);
    world.went_away(e);
    let mut h = holdings.lock().expect("holdings");
    h.forget(e);
    // a substitute or prefetch ran at home, which is never lost
    let outputs = |n: NodeId| -> Vec<StorePath> {
        match plan.node(n).class {
            Class::Fetch { .. } | Class::Build { .. } => wanted_outputs(plan, drvs, n),
            Class::Substitute { .. } | Class::Prefetch { .. } => Vec::new(),
        }
    };
    let roots: BTreeSet<&StorePath> = plan.root_outputs.iter().collect();
    let gone: Vec<NodeId> = (0..plan.nodes.len())
        .map(|i| NodeId(i as u32))
        .filter(|&n| sched.state(n) == State::Done(Outcome::Succeeded))
        .filter(|&n| outputs(n).iter().any(|p| !h.held_elsewhere(p, &[])))
        .collect();
    // needed by something unfinished, counting what is reopened itself, so a
    // chain built on the lost machine comes back whole
    let mut reopen: BTreeSet<NodeId> = BTreeSet::new();
    loop {
        let more: Vec<NodeId> = gone
            .iter()
            .copied()
            .filter(|n| !reopen.contains(n))
            .filter(|&n| {
                outputs(n).iter().any(|p| roots.contains(p))
                    || plan.node(n).dependents.iter().any(|d| {
                        reopen.contains(d)
                            || !matches!(
                                sched.state(*d),
                                State::Done(Outcome::Succeeded | Outcome::Unwanted)
                            )
                    })
            })
            .collect();
        if more.is_empty() {
            break;
        }
        reopen.extend(more);
    }
    eprintln!(
        "[{:7.1}s] {} stopped answering; {} finished jobs to run again, and it joins again when it answers",
        world.now().as_secs_f64(),
        profiles[e.ix()].name,
        reopen.len()
    );
    sched.reopen(&reopen);
    reopen
}

pub struct Done {
    pub node: NodeId,
    pub on: ExecutorId,
    pub ticket: u64,
    /// `place::crowding` on its machine when it started.
    pub crowd: f64,
    pub raced: bool,
    pub est: Estimate,
    pub started: Duration,
    pub ended: Duration,
    pub staged: Staged,
    pub result: Result<Ran, JobError>,
}

/// What a job that finished did, wall time aside (the driver has that).
#[derive(Debug, Clone, Copy)]
pub enum Ran {
    /// The daemon ran it.
    Daemon(Usage),
    /// triskaidekaphile downloaded this many bytes into its NAR cache: a
    /// link's rate, not the executor's disk.
    Prefetched { bytes: u64 },
}

impl Ran {
    fn usage(&self) -> Usage {
        match self {
            Ran::Daemon(u) => *u,
            Ran::Prefetched { .. } => Usage::Unmeasured,
        }
    }
}

fn ending(r: &Result<Ran, JobError>) -> Ending {
    match r {
        Ok(_) => Ending::Ok,
        Err(JobError::Failed(_)) => Ending::Failed,
        Err(JobError::Lost(_)) => Ending::Lost,
        Err(JobError::Cancelled) => Ending::Cancelled,
    }
}

/// Why a job did not finish.
#[derive(Debug, Clone)]
pub enum JobError {
    /// The daemon ran it and said no: a failing build, a hash mismatch.
    /// Running it again elsewhere would fail the same way.
    Failed(String),
    /// A connection broke under it: its executor, or a store its inputs
    /// came from, may be gone. The job is not at fault and goes back.
    Lost(String),
    /// Its other run finished first.
    Cancelled,
}

impl JobError {
    pub fn message(&self) -> &str {
        match self {
            JobError::Failed(m) | JobError::Lost(m) => m,
            JobError::Cancelled => "cancelled",
        }
    }
}

fn trace_entry(
    n: &crate::plan::Node,
    exec: &Profile,
    d: &Done,
    cancelled: bool,
    crowd_end: f64,
) -> TraceEntry {
    let used = d.result.as_ref().ok().map(Ran::usage);
    TraceEntry {
        node: d.node.0,
        ticket: d.ticket,
        name: n.class.name().to_string(),
        pname: n.pname.clone(),
        class: n.class.label(),
        executor: exec.name.clone(),
        on: d.on.ix(),
        start_s: d.started.as_secs_f64(),
        end_s: d.ended.as_secs_f64(),
        stage_s: d.staged.took.as_secs_f64(),
        staged_paths: d.staged.copied + d.staged.substituted,
        copied_bytes: d.staged.copied_bytes,
        cpu_s: used.and_then(|u| u.cpu()).map(|c| c.as_secs_f64()),
        peak_mem_mb: used
            .and_then(|u| u.peak_mem())
            .map(|b| b as f64 / (1u64 << 20) as f64),
        io_mb: used
            .and_then(|u| u.io_bytes())
            .map(|b| b as f64 / (1u64 << 20) as f64),
        io_ops: used.and_then(|u| u.io_ops()),
        measured_by: used.map(|u| u.source()),
        charge_cpu_milli: d.est.charge.cpu_milli,
        charge_mem_mb: d.est.charge.mem_mb,
        expected_s: d.est.duration.as_secs_f64(),
        lane: record::lane(d.est.lane),
        source: d.est.source.label(),
        crowd_start: d.crowd,
        crowd_end,
        ok: d.result.is_ok() && !cancelled,
        raced: d.raced,
        cancelled,
    }
}

/// One run in flight, as the driver tracks it.
struct Live {
    ticket: u64,
    on: ExecutorId,
    started: Duration,
    /// `place::crowding` on its machine when it started.
    crowd: f64,
    scratch: Scratch,
}

/// A build is a straggler once it has run this many times its expected
/// time on its machine...
const STRAGGLER_FACTOR: f64 = 2.0;

/// ...and this much longer than expected: short jobs' estimates are rough,
/// and a race costs a staging.
const STRAGGLER_MIN_OVER: Duration = Duration::from_secs(30);

/// Another run starts only if it would finish within this share of the
/// time its best run is expected to still need. A straggler that ran t is
/// expected to need about t more, a weak guess for a job just past its
/// estimate: with a margin of 1, the bench's ordinary misestimates (up to
/// 1.8x) started 19 second runs in one set, and every first run finished
/// first, typically seconds later.
const RACE_MARGIN: f64 = 0.5;

/// The job at the head of the critical path, ranked within this share of
/// the top, is hedged: a second run starts at once on the next-best machine
/// that has room, if that machine is expected to take at most
/// `HEDGE_MARGIN` times what the first still needs. The whole run waits on
/// this job, and its estimate on a machine that never built it can be far
/// off: ncurses went to luna at 57 s, 63 s and 56 s predicted and took 182,
/// 128 and 91 s (`three1` r2, `three2` r2, `three4` r2) while saturn, which
/// took 70-80 s, had room. luna's builds overran their estimates by 3.1x
/// at the 90th percentile, saturn's by 2.2x.
const HEDGE_SHARE: f64 = 0.97;

const HEDGE_MARGIN: f64 = 1.5;

/// How much longer a run is expected to take: what its estimate has left,
/// or, once it is a straggler, as long as it has run. A run past its
/// estimate but not yet a straggler is about to finish.
fn remaining(ran: Duration, expected: Duration) -> Duration {
    if ran.as_secs_f64() >= expected.as_secs_f64() * STRAGGLER_FACTOR
        && ran >= expected + STRAGGLER_MIN_OVER
    {
        ran
    } else {
        expected.saturating_sub(ran)
    }
}

/// How often the driver looks again with no job ending: a watched machine's
/// room (its sampler's period) and stragglers change with time alone.
const TICK: Duration = Duration::from_secs(5);

/// How soon the driver looks at the evaluator's feed again with no job
/// ending. A build that is ready waits at most this long to start; the
/// feed's batches are the store round trips of a few derivations, so a
/// shorter tick only spins.
const FEED_TICK: Duration = Duration::from_millis(50);

/// Attempts at one job before a broken connection counts as its failure:
/// enough to ride out one lost machine and a stale connection to another.
const MAX_ATTEMPTS: u32 = 3;

fn job_kind(class: &Class) -> Option<JobKind> {
    match class {
        Class::Substitute { .. } | Class::Prefetch { .. } => None,
        Class::Fetch { .. } => Some(JobKind::Fetch),
        Class::Build { .. } => Some(JobKind::Build),
    }
}

/// What to ask the daemon for one node.
fn request(class: &Class) -> Vec<DerivedPath> {
    match class {
        Class::Substitute { path, .. } => vec![DerivedPath::Opaque(path.clone())],
        // not the daemon's: triskaidekaphile downloads it (`crate::prefetch`)
        Class::Prefetch { .. } => Vec::new(),
        Class::Fetch { drv, wanted } | Class::Build { drv, wanted } => vec![DerivedPath::Built {
            drv: drv.clone(),
            outputs: wanted.clone(),
        }],
    }
}

/// What a job reads: its `.drv` closure and its inputs' outputs. Cached, as
/// the placer asks for every ready job on every round.
fn need_of(
    needs: &mut BTreeMap<NodeId, Arc<BTreeSet<StorePath>>>,
    plan: &Plan,
    drvs: &BTreeMap<DrvPath, Derivation>,
    node: NodeId,
) -> Arc<BTreeSet<StorePath>> {
    needs
        .entry(node)
        .or_insert_with(|| {
            Arc::new(match plan.node(node).class.drv() {
                Some(d) => {
                    let mut s = stage::drv_closure(drvs, d);
                    for (input, outs) in &drvs[d].input_drvs {
                        s.extend(
                            outs.iter()
                                .filter_map(|o| drvs[input].outputs.path(o).cloned()),
                        );
                    }
                    s
                }
                None => BTreeSet::new(),
            })
        })
        .clone()
}

/// The paths of the plan's substitutes from node `from` on, with their
/// download sizes.
fn substitutes(plan: &Plan, from: usize) -> impl Iterator<Item = (StorePath, u64)> + '_ {
    plan.nodes[from..].iter().filter_map(|n| match &n.class {
        Class::Substitute {
            path,
            download_bytes,
            ..
        } => Some((path.clone(), *download_bytes)),
        _ => None,
    })
}

/// The run's decisions and what they keep between rounds. The caller's
/// loop is `run`'s: a round, then the next run to end, if one does within
/// the tick.
pub struct Core<'a> {
    plan: &'a mut Plan,
    drvs: &'a mut BTreeMap<DrvPath, Derivation>,
    profiles: &'a [Profile],
    history: &'a mut History,
    holdings: &'a Mutex<Holdings>,
    quiet: bool,
    nar_cache: Option<String>,
    feeding: bool,
    sched: Scheduler,
    estimates: Vec<Vec<Estimate>>,
    links: Vec<crate::cost::Seat<'a>>,
    sub_bytes: BTreeMap<StorePath, u64>,
    /// Shared with the world's runs, so replaced, not changed, as the plan
    /// grows.
    substitutable: Arc<BTreeSet<StorePath>>,
    needs: BTreeMap<NodeId, Arc<BTreeSet<StorePath>>>,
    report: Report,
    /// Grows when a lost executor's finished jobs are run again.
    total: usize,
    finished: usize,
    attempts: Vec<u32>,
    /// Jobs a run of which failed with its build dir in RAM: they build on
    /// disk for the rest of the run, wherever they go.
    ram_failed: BTreeSet<NodeId>,
    /// The placer's view of what runs where: each run's expected end and
    /// charge.
    running: Vec<BTreeMap<NodeId, (Duration, Resources)>>,
    live: BTreeMap<NodeId, Vec<Live>>,
    next_ticket: u64,
    log: RefCell<Log>,
}

impl<'a> Core<'a> {
    /// Takes the machines planned for from memory that have not answered
    /// as away, surveys what every store holds, and starts the clock.
    pub fn new(inputs: Inputs<'a>, world: &mut dyn World) -> Core<'a> {
        let Inputs {
            plan,
            drvs,
            profiles,
            history,
            estimates,
            rank,
            quiet,
            nar_cache,
            feeding,
            holdings,
        } = inputs;
        let caps: Vec<_> = profiles.iter().map(|e| e.cap).collect();
        let mut sched = Scheduler::new(plan, rank, &caps);
        // planned for from memory: up if its opening handshake has
        // answered by now, else away until it does
        for (i, e) in profiles.iter().enumerate() {
            if world.reached(ExecutorId::from_ix(i)) {
                continue;
            }
            match world.answered(ExecutorId::from_ix(i)) {
                Some(a) => eprintln!("executor {} answers{}", e.name, a.hello),
                None => sched.lose(ExecutorId::from_ix(i)),
            }
        }
        let sub_bytes: BTreeMap<StorePath, u64> = substitutes(plan, 0).collect();
        let substitutable: Arc<BTreeSet<StorePath>> = Arc::new(sub_bytes.keys().cloned().collect());
        let mut needs: BTreeMap<NodeId, Arc<BTreeSet<StorePath>>> = BTreeMap::new();
        let links: Vec<crate::cost::Seat> = profiles.iter().map(Profile::seat).collect();

        if profiles.len() > 1 {
            let all: BTreeSet<StorePath> = (0..plan.nodes.len())
                .flat_map(|i| {
                    need_of(&mut needs, plan, drvs, NodeId(i as u32))
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .collect();
            world.survey(&up(&sched), all);
        }

        world.start();
        let mut report = Report::default();
        let total = plan.nodes.len();
        let finished = 0usize;
        let attempts = vec![0u32; plan.nodes.len()];
        let running: Vec<BTreeMap<NodeId, (Duration, Resources)>> =
            vec![BTreeMap::new(); profiles.len()];
        let live: BTreeMap<NodeId, Vec<Live>> = BTreeMap::new();
        let next_ticket = 0u64;
        let log = RefCell::new(Log::default());
        report.executors = profiles
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let id = ExecutorId::from_ix(i);
                ExecutorRecord::of(p, world.reached(id), world.watched(id))
            })
            .collect();

        Core {
            plan,
            drvs,
            profiles,
            history,
            holdings,
            quiet,
            nar_cache,
            feeding,
            sched,
            estimates,
            links,
            sub_bytes,
            substitutable,
            needs,
            report,
            total,
            finished,
            attempts,
            ram_failed: BTreeSet::new(),
            running,
            live,
            next_ticket,
            log,
        }
    }

    /// The plan is done, and no more of it is coming.
    pub fn finished(&self) -> bool {
        self.sched.finished() && !self.feeding
    }

    /// One pass: growths, joins, capacity, withdrawals, admission, races;
    /// every launch and cancel is handed to `world`.
    pub fn round(&mut self, world: &mut dyn World) {
        let Core {
            plan,
            drvs,
            profiles,
            history,
            holdings,
            quiet,
            nar_cache,
            feeding,
            sched,
            estimates,
            links,
            sub_bytes,
            substitutable,
            needs,
            report,
            total,
            attempts,
            ram_failed,
            running,
            live,
            next_ticket,
            log,
            ..
        } = self;
        let (plan, drvs, history): (&mut Plan, &mut BTreeMap<DrvPath, Derivation>, &mut History) =
            (plan, drvs, history);
        let (profiles, holdings, quiet): (&[Profile], &Mutex<Holdings>, bool) =
            (profiles, holdings, *quiet);
        let log: &RefCell<Log> = log;
        // what the evaluator handed over since the last round
        if *feeding {
            let from = plan.nodes.len();
            let mut unwanted: Option<Vec<NodeId>> = None;
            loop {
                match world.feed() {
                    Feed::Growth(g) => {
                        assert_eq!(g.first as usize, plan.nodes.len(), "growths out of order");
                        log.borrow_mut().push(
                            world.now(),
                            What::Growth {
                                first: g.first,
                                nodes: g.nodes.len() as u32,
                            },
                        );
                        for n in g.nodes {
                            plan.append(n);
                        }
                        drvs.extend(g.drvs);
                        plan.root_outputs.extend(g.root_outputs);
                        if g.last.is_some() {
                            unwanted = g.last;
                            break;
                        }
                    }
                    Feed::Empty => break,
                    Feed::Ended => {
                        eprintln!(
                            "triskaidekaphile: the evaluator's feed ended without a last growth"
                        );
                        unwanted = Some((0..plan.nodes.len() as u32).map(NodeId).collect());
                        break;
                    }
                }
            }
            if plan.nodes.len() > from {
                *estimates = crate::cost::estimate_all(plan, history, links);
                sched.grow(
                    plan,
                    crate::cost::ranks(plan, |n| estimates[0][n.ix()].duration),
                );
                attempts.resize(plan.nodes.len(), 0);
                *total += plan.nodes.len() - from;
                let new: Vec<(StorePath, u64)> = substitutes(plan, from).collect();
                if !new.is_empty() {
                    let mut all = (**substitutable).clone();
                    all.extend(new.iter().map(|(p, _)| p.clone()));
                    *substitutable = Arc::new(all);
                    sub_bytes.extend(new);
                }
                if profiles.len() > 1 {
                    let paths: BTreeSet<StorePath> = (from..plan.nodes.len())
                        .flat_map(|i| {
                            need_of(needs, plan, drvs, NodeId(i as u32))
                                .iter()
                                .cloned()
                                .collect::<Vec<_>>()
                        })
                        .collect();
                    world.survey(&up(sched), paths);
                }
            }
            if let Some(unwanted) = unwanted {
                log.borrow_mut().push(
                    world.now(),
                    What::Unwanted {
                        nodes: unwanted.len() as u32,
                    },
                );
                sched.unwant(&unwanted);
                *feeding = false;
                if sched.finished() {
                    return;
                }
            }
        }
        // A machine that is away (shut, asleep, never on) is asked
        // now and then, off this thread, and takes work once it
        // answers: someone opening a laptop to help is how a pool
        // grows.
        for (i, e) in profiles.iter().enumerate() {
            let id = ExecutorId::from_ix(i);
            if sched.executors()[i].health != Health::Away {
                continue;
            }
            let Some(answer) = world.answered(id) else {
                world.look_for(id);
                continue;
            };
            sched.join(id);
            log.borrow_mut().push(
                world.now(),
                What::Join {
                    on: i,
                    came_back: answer.came_back,
                },
            );
            let all: BTreeSet<StorePath> = (0..plan.nodes.len())
                .flat_map(|n| {
                    need_of(needs, plan, drvs, NodeId(n as u32))
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .collect();
            world.survey(&[id], all);
            // one only slow to answer the opening handshake never
            // went anywhere
            if answer.came_back {
                report.joined.push(e.name.clone());
            }
            eprintln!(
                "[{:7.1}s] {} answers{}; it takes work",
                world.now().as_secs_f64(),
                e.name,
                answer.hello
            );
        }
        // what each machine has free now, its owner's use and any
        // build over-running its charge taken out
        for (i, e) in profiles.iter().enumerate() {
            let id = ExecutorId::from_ix(i);
            let readings = world.readings(id);
            if let Some(&r) = readings.as_ref().and_then(|r| r.back()) {
                log.borrow_mut().reading(world.now(), id, r);
            }
            let used = sched.executors()[i].used;
            sched.set_capacity(id, capacity(e, readings.as_ref(), used));
        }
        // An owner who said no gets the machine back now, not when
        // its builds end: each run there is cut (its daemon kills
        // the build) and the job goes on elsewhere, raced or placed
        // again. Not an attempt against the job: nothing failed.
        for (i, e) in profiles.iter().enumerate() {
            let id = ExecutorId::from_ix(i);
            if !world
                .readings(id)
                .is_some_and(|r| r.back().is_some_and(|r| r.nah))
            {
                continue;
            }
            let here: Vec<NodeId> = live
                .iter()
                .filter(|(_, runs)| runs.iter().any(|l| l.on == id))
                .map(|(&n, _)| n)
                .collect();
            for node in here {
                let runs = live.get_mut(&node).expect("live");
                let i = runs.iter().position(|l| l.on == id).expect("runs here");
                let cut = runs.remove(i);
                world.cancel(cut.ticket);
                running[id.ix()].remove(&node);
                let elsewhere = !runs.is_empty();
                log.borrow_mut().push(
                    world.now(),
                    What::Withdraw {
                        node: node.0,
                        on: id.ix(),
                        ticket: cut.ticket,
                        elsewhere,
                    },
                );
                if elsewhere {
                    sched.drop_run(node, id);
                } else {
                    live.remove(&node);
                    sched.requeue(node);
                }
                report.withdrawn += 1;
                eprintln!(
                    "[{:7.1}s] nah   {} on {}: its owner wants it back; {}",
                    world.now().as_secs_f64(),
                    plan.node(node).class.name(),
                    e.name,
                    if elsewhere {
                        "its other runs go on"
                    } else {
                        "placed again"
                    }
                );
            }
        }
        // Running builds that another machine might finish first.
        // Builds are pure, so a job can run in several places at
        // once and whichever run ends first completes it; the
        // others are cancelled. Two cases call for it: a machine
        // slower than it looked (its disk shared with someone's
        // compiles, its owner back, its cpu throttled: set 2 had
        // gnused 2,073 s on luna, 67 s of it cpu, while Callisto
        // idled), and a job that started on a slow machine before a
        // fast one came free. Each candidate comes with how long its
        // best run is expected to still need.
        let now = world.now();
        let mut raceable: Vec<(NodeId, Duration)> = Vec::new();
        if profiles.len() > 1 {
            for (&node, runs) in live.iter() {
                if !matches!(plan.node(node).class, Class::Build { .. }) {
                    continue;
                }
                let best = runs
                    .iter()
                    .filter_map(|l| {
                        let r = sched.runs(node).iter().find(|r| r.on == l.on)?;
                        let expected = r.est.duration.mul_f64(profiles[l.on.ix()].speed * l.crowd);
                        Some(remaining(now.saturating_sub(l.started), expected))
                    })
                    .min();
                if let Some(best) = best
                    && best > STRAGGLER_MIN_OVER
                {
                    raceable.push((node, best));
                }
            }
            // the critical path first
            raceable.sort_by_key(|&(n, _)| (std::cmp::Reverse(sched.rank(n)), n));
        }
        let ends: Vec<Vec<Running>> = running
            .iter()
            .map(|m| {
                m.iter()
                    .map(|(&node, &(end, charge))| Running {
                        end,
                        charge,
                        rank: sched.rank(node),
                    })
                    .collect()
            })
            .collect();
        // a copy: admission below borrows the scheduler mutably
        let ranks: Vec<Duration> = (0..plan.nodes.len())
            .map(|i| sched.rank(NodeId(i as u32)))
            .collect();
        let rank_of = |n: NodeId| ranks[n.ix()];
        // the placer asks for inputs only of nodes it is costing;
        // computing them needs `need_of`'s cache, so collect first
        let ready_inputs: BTreeMap<NodeId, Arc<BTreeSet<StorePath>>> = if profiles.len() > 1 {
            (0..plan.nodes.len())
                .map(|i| NodeId(i as u32))
                .filter(|&n| sched.state(n) == State::Ready)
                .chain(raceable.iter().map(|&(n, _)| n))
                .map(|n| (n, need_of(needs, plan, drvs, n)))
                .collect()
        } else {
            BTreeMap::new()
        };
        let inputs = |n: NodeId| NodeInputs {
            paths: ready_inputs.get(&n).cloned().unwrap_or_default(),
        };
        let est = |n: NodeId, e: ExecutorId| estimates[e.ix()][n.ix()];
        let placer = Placer {
            plan,
            executors: profiles,
            history,
            estimate: &est,
            inputs: &inputs,
            holdings,
            substitutable: sub_bytes,
            running: std::cell::RefCell::new(ends),
            rank: &rank_of,
            critical: sched.top_rank(),
            now,
            log: !quiet,
            events: Some(log),
        };
        let admitted = sched.admit(|n, views| placer.place(n, views));
        for node in sched.take_nowhere() {
            log.borrow_mut()
                .push(world.now(), What::Nowhere { node: node.0 });
            let n = plan.node(node);
            let why = format!(
                "no executor that is up builds {}{}",
                n.system,
                if n.features.is_empty() {
                    String::new()
                } else {
                    format!(
                        " with {}",
                        n.features.iter().cloned().collect::<Vec<_>>().join(", ")
                    )
                }
            );
            eprintln!(
                "[{:7.1}s] FAIL  {} {}: {why}",
                world.now().as_secs_f64(),
                n.class.label(),
                n.class.name()
            );
            report.failed.push((n.class.name().to_string(), why));
        }
        // After admission, so a race takes only room no ready job
        // took. A machine with nothing to do while nothing is ready
        // races anything it might win: its time is free, and the
        // run measures how this build fares there, for per-host
        // history. Otherwise a race must be a clear win.
        let mut races = Vec::new();
        let nothing_ready = sched.ready_count() == 0;
        let top = sched.top_rank();
        for (node, mut best) in raceable {
            let n = plan.node(node);
            let head = !top.is_zero() && sched.rank(node) >= top.mul_f64(HEDGE_SHARE);
            loop {
                let views = sched.executors().to_vec();
                let here: Vec<ExecutorId> = sched.runs(node).iter().map(|r| r.on).collect();
                // one hedge, not one per machine
                let hedge = head && here.len() == 1;
                let pick = views
                    .iter()
                    .filter(|v| {
                        !here.contains(&v.id)
                            && v.health == Health::Up
                            && profiles[v.id.ix()]
                                .platform
                                .can_build(&n.system, &n.features)
                    })
                    .map(|v| (v, placer.terms(node, v)))
                    .filter(|(v, t)| {
                        let margin = if hedge {
                            HEDGE_MARGIN
                        } else if nothing_ready && v.running == 0 {
                            1.0
                        } else {
                            RACE_MARGIN
                        };
                        t.fits && t.total() < best.mul_f64(margin)
                    })
                    .min_by_key(|(_, t)| t.total())
                    .map(|(v, t)| (v.id, t));
                let Some((on, t)) = pick else { break };
                eprintln!(
                    "[{:7.1}s] {} {} on {}: its best run needs ~{:.0}s more, here ~{:.0}s",
                    now.as_secs_f64(),
                    if hedge { "hedge" } else { "race " },
                    n.class.name(),
                    profiles[on.ix()].name,
                    best.as_secs_f64(),
                    t.total().as_secs_f64()
                );
                log.borrow_mut().push(
                    now,
                    What::Race {
                        node: node.0,
                        on: on.ix(),
                        hedge,
                        best_left: best.as_secs_f64(),
                        here: t.total().as_secs_f64(),
                    },
                );
                sched.race(node, on, t.est);
                placer.running.borrow_mut()[on.ix()].push(Running {
                    end: now + t.run,
                    charge: t.est.charge,
                    rank: sched.rank(node),
                });
                report.races += 1;
                races.push(Admission {
                    node,
                    on,
                    est: t.est,
                });
                best = best.min(t.total());
            }
        }
        let launches = admitted
            .into_iter()
            .map(|a| (a, false))
            .chain(races.into_iter().map(|a| (a, true)));
        for (Admission { node, on, est }, raced) in launches {
            let exec = &profiles[on.ix()];
            let n = plan.node(node);
            let cores = if exec.is_spare() {
                // the owner's cores are not the build's to take
                est.charge.cpu_milli.div_ceil(1000).max(1)
            } else {
                // the limit is the machine, the charge is the request
                exec.cap.cpu_milli / 1000
            };
            let mut opts = Options {
                cores: u64::from(cores),
                // The plan already asked the caches, and a build or
                // fetch is here because none has it; its inputs
                // were staged on their own connections. Left on,
                // the daemon asks every substituter again, one after
                // another, before it builds: 1.1-1.4 s a build in
                // the traces of luna, saturn and Callisto (9
                // substituters), against 10 ms for `nix build`,
                // whose own query up front leaves the daemon's
                // cache warm (docs/research/build-overheads.md).
                substitute: !matches!(n.class, Class::Build { .. } | Class::Fetch { .. }),
                ..Options::default()
            };
            if let (
                Class::Substitute {
                    via: Via::Cache, ..
                },
                Some(url),
            ) = (&n.class, &nar_cache)
            {
                opts.overrides
                    .push(("extra-substituters".into(), url.clone()));
            }
            // its build dir in RAM, where it fits (`crate::scratch`)
            let in_ram = match (&exec.ram_dir, &n.class) {
                (Some(dir), Class::Build { .. }) if !ram_failed.contains(&node) => {
                    let known =
                        history.footprint(&crate::cost::subject(n, JobKind::Build), &exec.host);
                    crate::scratch::need(known, est.charge.mem_mb)
                        .filter(|&need| sched.scratch_in_ram(node, on, need, dir.free_mb))
                        .map(|need| (dir, need))
                }
                _ => None,
            };
            if let Some((dir, _)) = in_ram {
                opts.build_dir = Some(dir.path.clone());
            }
            let scratch = match in_ram {
                Some(_) => Scratch::Ram,
                None => Scratch::Disk,
            };
            let class = n.class.clone();
            if !quiet {
                let lane = match est.lane {
                    Lane::Net => "net".to_string(),
                    Lane::Cpu => {
                        format!("{:.1} cores", f64::from(est.charge.cpu_milli) / 1000.0)
                    }
                };
                let ram = match in_ram {
                    Some((_, need)) => format!(", build dir in RAM ({} MiB)", need.dir_mb),
                    None => String::new(),
                };
                eprintln!(
                    "[{:7.1}s] start {:<10} {} ({lane}{ram}) on {}",
                    world.now().as_secs_f64(),
                    if raced { "race" } else { n.class.label() },
                    n.class.name(),
                    exec.name
                );
            }
            // in this host's seconds, as the placer's wait terms are
            let speed = exec.speed;
            running[on.ix()].insert(
                node,
                (world.now() + est.duration.mul_f64(speed), est.charge),
            );
            let ticket = *next_ticket;
            *next_ticket += 1;
            let crowd = crate::place::crowding(exec, sched.executors()[on.ix()].used.cpu_milli);
            log.borrow_mut().push(
                world.now(),
                What::Start {
                    node: node.0,
                    on: on.ix(),
                    ticket,
                    raced,
                    cores: opts.cores,
                    est: (&est).into(),
                    ram_mb: in_ram.map(|(_, need)| need.dir_mb),
                },
            );
            live.entry(node).or_default().push(Live {
                ticket,
                on,
                started: world.now(),
                crowd,
                scratch,
            });
            let need = need_of(needs, plan, drvs, node);
            world.launch(Launch {
                node,
                on,
                ticket,
                crowd,
                raced,
                est,
                class,
                opts,
                need,
                request: request(&n.class),
                substitutable: Arc::clone(substitutable),
            });
        }
    }

    /// How long to wait for a run to end before the next round.
    pub fn tick(&self, world: &dyn World) -> Duration {
        let Core {
            sched,
            profiles,
            feeding,
            ..
        } = self;
        let feeding = *feeding;
        assert!(
            sched.running() > 0
                || (0..profiles.len()).any(|i| world.watched(ExecutorId::from_ix(i)))
                || up(sched).len() < profiles.len()
                || feeding,
            "scheduler admitted nothing and nothing runs"
        );
        // a watched machine's room and a straggler change with no job
        // ending, so the loop also wakes on a tick, and on a short one
        // while the evaluator may hand more over

        if feeding { FEED_TICK } else { TICK }
    }

    /// A run ended: drop it, take its win, requeue or fail the job; learn
    /// from it; re-rank.
    pub fn finish(&mut self, mut d: Done, world: &mut dyn World) {
        let Core {
            plan,
            drvs,
            profiles,
            history,
            holdings,
            quiet,
            sched,
            estimates,
            links,
            substitutable,
            report,
            total,
            finished,
            attempts,
            ram_failed,
            running,
            live,
            log,
            ..
        } = self;
        let (plan, drvs, history): (&mut Plan, &mut BTreeMap<DrvPath, Derivation>, &mut History) =
            (plan, drvs, history);
        let (profiles, holdings, quiet): (&[Profile], &Mutex<Holdings>, bool) =
            (profiles, holdings, *quiet);
        let log: &RefCell<Log> = log;
        let home = ExecutorId::from_ix(0);
        let n = plan.node(d.node);
        let exec = &profiles[d.on.ix()];
        let crowd_end = crate::place::crowding(exec, sched.executors()[d.on.ix()].used.cpu_milli);
        let ended = |e: Ending| What::Ended {
            node: d.node.0,
            on: d.on.ix(),
            ticket: d.ticket,
            ended: e,
        };
        let Some(i) = live
            .get(&d.node)
            .and_then(|v| v.iter().position(|l| l.ticket == d.ticket))
        else {
            // a run cancelled when its other run finished, and
            // released then
            log.borrow_mut().push(d.ended, ended(Ending::Cancelled));
            report.trace.push(trace_entry(n, exec, &d, true, crowd_end));
            return;
        };
        let runs = live.get_mut(&d.node).expect("live");
        let scratch = runs.remove(i).scratch;
        running[d.on.ix()].remove(&d.node);
        // Failed in RAM: most likely its scratch outgrew what it was given
        // there, and the build is not at fault. On this host it builds on
        // disk from now on, and in this run it does wherever it goes.
        let failed_in_ram = scratch == Scratch::Ram && matches!(d.result, Err(JobError::Failed(_)));
        if failed_in_ram {
            history.record_ram_refused(&crate::cost::subject(n, JobKind::Build), &exec.host);
            ram_failed.insert(d.node);
        }
        if !runs.is_empty()
            && let Err(e) = &d.result
        {
            // the other run may still finish it
            eprintln!(
                "[{:7.1}s] DROP  {} {} on {}: {}; its other runs go on",
                d.ended.as_secs_f64(),
                n.class.label(),
                n.class.name(),
                exec.name,
                e.message().lines().next().unwrap_or("")
            );
            log.borrow_mut().push(d.ended, ended(Ending::Dropped));
            sched.drop_run(d.node, d.on);
            report
                .trace
                .push(trace_entry(n, exec, &d, false, crowd_end));
            if matches!(e, JobError::Lost(_)) {
                for e in world.probe(&remote_up(sched)) {
                    let reopened = lose(e, sched, profiles, world, holdings, plan, drvs);
                    *total += reopened.len();
                    log.borrow_mut().push(
                        world.now(),
                        What::Lose {
                            on: e.ix(),
                            reopened: reopened.iter().map(|n| n.0).collect(),
                        },
                    );
                    report.lost.push(profiles[e.ix()].name.clone());
                }
            }
            return;
        }
        log.borrow_mut().push(d.ended, ended(ending(&d.result)));
        let mut won_by_race = false;
        for o in live.remove(&d.node).unwrap_or_default() {
            world.cancel(o.ticket);
            running[o.on.ix()].remove(&d.node);
            log.borrow_mut().push(
                d.ended,
                What::Stop {
                    node: d.node.0,
                    on: o.on.ix(),
                    ticket: o.ticket,
                    winner: d.on.ix(),
                },
            );
            eprintln!(
                "[{:7.1}s] stop  {} on {}: it finished first on {}",
                d.ended.as_secs_f64(),
                n.class.name(),
                profiles[o.on.ix()].name,
                exec.name
            );
            won_by_race |= d.raced;
        }
        if won_by_race {
            report.races_won += 1;
        }
        if let Err(JobError::Lost(why)) = &d.result {
            attempts[d.node.ix()] += 1;
            eprintln!(
                "[{:7.1}s] LOST  {} {} on {}: {}",
                d.ended.as_secs_f64(),
                n.class.label(),
                n.class.name(),
                exec.name,
                why.lines().next().unwrap_or("")
            );
            for e in world.probe(&remote_up(sched)) {
                let reopened = lose(e, sched, profiles, world, holdings, plan, drvs);
                *total += reopened.len();
                log.borrow_mut().push(
                    world.now(),
                    What::Lose {
                        on: e.ix(),
                        reopened: reopened.iter().map(|n| n.0).collect(),
                    },
                );
                report.lost.push(profiles[e.ix()].name.clone());
            }
            if attempts[d.node.ix()] < MAX_ATTEMPTS {
                log.borrow_mut().push(
                    d.ended,
                    What::Requeue {
                        node: d.node.0,
                        attempt: attempts[d.node.ix()],
                    },
                );
                sched.requeue(d.node);
                report.requeued += 1;
                return;
            }
            d.result = Err(JobError::Failed(format!(
                "{why} (lost {MAX_ATTEMPTS} times)"
            )));
        }
        if failed_in_ram {
            eprintln!(
                "[{:7.1}s] RAM   {} {} on {}: failed with its build dir in RAM, building it again on disk: {}",
                d.ended.as_secs_f64(),
                n.class.label(),
                n.class.name(),
                exec.name,
                d.result
                    .as_ref()
                    .err()
                    .map_or("", |e| e.message().lines().next().unwrap_or(""))
            );
            log.borrow_mut().push(
                d.ended,
                What::Requeue {
                    node: d.node.0,
                    attempt: attempts[d.node.ix()],
                },
            );
            sched.requeue(d.node);
            report.requeued += 1;
            return;
        }
        let wall = d.ended - d.started;
        let ok = d.result.is_ok();
        *finished += 1;
        if d.staged.copied_bytes > 0 {
            history.record_substitute(
                &format!("copy:{}", exec.host),
                d.staged.copied_bytes,
                d.staged.took,
            );
        }
        match &d.result {
            Ok(used) => {
                // as if it had had its charge: the machine's crowding
                // over its life, taken as the mean of start and end
                let crowd = (d.crowd + crowd_end) / 2.0;
                let built = wall.saturating_sub(d.staged.took).div_f64(crowd);
                match (&n.class, job_kind(&n.class)) {
                    (Class::Prefetch { .. }, _) => {
                        if let Ran::Prefetched { bytes } = used {
                            history.record_substitute(&exec.host, *bytes, wall);
                        }
                    }
                    (
                        Class::Substitute {
                            path,
                            download_bytes,
                            nar_bytes,
                            via,
                        },
                        _,
                    ) => {
                        // an import from the cache says nothing
                        // about the link
                        match via {
                            Via::Upstream => {
                                history.record_substitute(&exec.host, *download_bytes, wall)
                            }
                            // how fast this host unpacks, for the
                            // next prefetch-or-stream choice
                            Via::Cache => history.record_substitute(
                                &format!("unpack:{}", exec.host),
                                *nar_bytes,
                                wall,
                            ),
                        }
                        holdings
                            .lock()
                            .expect("holdings")
                            .mark(d.on, [path.clone()]);
                    }
                    (Class::Fetch { drv, .. } | Class::Build { drv, .. }, Some(kind)) => {
                        // History is kept in the seconds of a
                        // speed-1.0 machine, which is what every
                        // estimate is and what the placer scales by a
                        // host's probed speed. Raw times would make a
                        // job cost whatever the machine it last ran on
                        // was: luna at 800 MHz, or Callisto at three
                        // times that.
                        let speed = exec.speed;
                        let subject = Subject {
                            kind,
                            system: &n.system,
                            pname: &n.pname,
                            role: n.role.as_ref(),
                            shape: n.shape,
                        };
                        history.record_job(
                            &subject,
                            &Measured {
                                wall: built.div_f64(speed),
                                usage: used.usage().per_speed(speed),
                                scratch,
                            },
                        );
                        history.record_job_on(
                            &subject,
                            &exec.host,
                            &Measured {
                                wall: built,
                                usage: used.usage(),
                                scratch,
                            },
                        );
                        // against what the placer counted on, from
                        // the machine's own record: any other kind
                        // of estimate says how rough the guess was,
                        // which `Source::doubt` covers, not how
                        // steady the machine is
                        if matches!(kind, JobKind::Build)
                            && matches!(d.est.source, Source::OnHost(_))
                        {
                            let expected = d.est.duration.mul_f64(speed * d.crowd);
                            if expected >= Duration::from_secs(5) {
                                history.record_overrun(
                                    &exec.host,
                                    wall.saturating_sub(d.staged.took).as_secs_f64()
                                        / expected.as_secs_f64(),
                                );
                            }
                        }
                        // every output, not only the wanted ones: Nix
                        // builds them all, and a wanted output may
                        // refer to another (jq's `bin` to its `out`),
                        // which staging then looks for. Marking only
                        // `bin` failed the bench's last job with "no
                        // store holds jq-1.8.2" while Callisto had it.
                        let outs: BTreeSet<StorePath> = drvs[drv]
                            .outputs
                            .names()
                            .iter()
                            .filter_map(|o| drvs[drv].outputs.path(o).cloned())
                            .collect();
                        holdings
                            .lock()
                            .expect("holdings")
                            .mark(d.on, outs.iter().cloned());
                        if d.on != home && goes_home(plan, d.node, &outs) {
                            world.copy_home(outs, Arc::clone(substitutable));
                        }
                    }
                    _ => unreachable!("a fetch or build has a job kind"),
                }
                if !quiet {
                    let staged = if d.staged.copied + d.staged.substituted > 0 {
                        format!(
                            ", staged in {:.1}s: {} copied in {:.1}s, {} substituted in {:.1}s",
                            d.staged.took.as_secs_f64(),
                            d.staged.copied,
                            d.staged.copy_took.as_secs_f64(),
                            d.staged.substituted,
                            d.staged.substitute_took.as_secs_f64()
                        )
                    } else {
                        String::new()
                    };
                    eprintln!(
                        "[{:7.1}s] done  {:<10} {} in {:.1}s (expected {:.1}s{staged}) [{finished}/{total}]",
                        d.ended.as_secs_f64(),
                        n.class.label(),
                        n.class.name(),
                        wall.as_secs_f64(),
                        d.est.duration.as_secs_f64(),
                    );
                }
            }
            Err(e) => {
                eprintln!(
                    "[{:7.1}s] FAIL  {} {} on {}: {}",
                    d.ended.as_secs_f64(),
                    n.class.label(),
                    n.class.name(),
                    exec.name,
                    e.message()
                );
                report
                    .failed
                    .push((n.class.name().to_string(), e.message().to_string()));
            }
        }
        report
            .trace
            .push(trace_entry(n, exec, &d, false, crowd_end));
        log.borrow_mut()
            .push(d.ended, What::Done { node: d.node.0, ok });
        sched.complete(d.node, ok);
        // what this build measured is in history now: what is still
        // to run is costed again, and the critical path with it
        if ok && job_kind(&n.class).is_some() {
            *estimates = crate::cost::estimate_all(plan, history, links);
            sched.set_ranks(crate::cost::ranks(plan, |n| estimates[0][n.ix()].duration));
        }
    }

    /// Copies the roots home, and says how the run went.
    pub fn report(self, world: &mut dyn World) -> Report {
        let Core {
            plan,
            drvs,
            profiles,
            holdings,
            sched,
            substitutable,
            mut needs,
            mut report,
            log,
            ..
        } = self;

        if report.failed.is_empty() && profiles.len() > 1 {
            let roots: BTreeSet<StorePath> = plan.root_outputs.iter().cloned().collect();
            match world.copy_roots_home(&roots, &substitutable) {
                Ok(st) => report.return_home = st,
                Err(e) => report.failed.push(("copying the outputs home".into(), e)),
            }
        }
        report.skipped = (0..plan.nodes.len())
            .filter(|&i| sched.state(NodeId(i as u32)) == State::Done(Outcome::Skipped))
            .count();
        report.unwanted = (0..plan.nodes.len())
            .filter(|&i| sched.state(NodeId(i as u32)) == State::Done(Outcome::Unwanted))
            .count();
        report.wall = world.now();
        report.events = log.into_inner().events;
        let multi = profiles.len() > 1;
        report.plan = PlanRecord::of(
            plan,
            &mut |n| multi.then(|| need_of(&mut needs, plan, drvs, n)),
            &|n| wanted_outputs(plan, drvs, n),
            &holdings.lock().expect("holdings"),
        );
        report
    }
}

/// The run, from its plan to its report: every decision, with every effect
/// handed to `world`.
pub fn run(inputs: Inputs<'_>, world: &mut dyn World) -> Report {
    let mut core = Core::new(inputs, world);
    while !core.finished() {
        core.round(world);
        if core.finished() {
            break;
        }
        if let Some(d) = world.next_done(core.tick(world)) {
            core.finish(d, world);
        }
    }
    world.settle();
    core.report(world)
}

#[cfg(test)]
mod tests;
