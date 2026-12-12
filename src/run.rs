//! Drives the scheduler against real executors: each admitted job stages its
//! inputs on its executor, then is one `BuildPathsWithResults` on a pooled
//! connection, on its own thread.
//!
//! The daemon is asked for one node at a time, and only once that node's
//! inputs are valid, so the ordering is triskaidekaphile's and the daemon never
//! discovers work on its own.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::cost::{Estimate, Lane, Resources, Source};
use crate::executor::{Executor, Profile};
use crate::history::{History, JobKind, Measured, Subject};
use crate::place::{NodeInputs, Placer, Running};
use crate::plan::{Class, NodeId, Plan, Via};
use crate::prefetch::{NarCache, NarInfo};
use crate::record::{self, Ending, ExecutorRecord, Log, PlanRecord, What};
use crate::sched::{Admission, ExecutorId, Health, Outcome, Scheduler, State};
use crate::stage::{self, Holdings, Sources, Staged};
use crate::store::drv::Derivation;
use crate::store::path::{DrvPath, StorePath};
use crate::stream::Growth;
use crate::worker::usage::{self, Usage};
use crate::worker::{self, DerivedPath, Options};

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

/// The executors other than home that are up but no longer answer. Every
/// idle connection goes first: after one broke, the rest of a pool may be
/// just as dead, and a stale one would fail the retry too.
fn find_lost(executors: &[Executor], sched: &Scheduler) -> Vec<ExecutorId> {
    for e in executors {
        e.forget_idle();
    }
    let up: Vec<ExecutorId> = sched
        .executors()
        .iter()
        .skip(1)
        .filter(|v| v.health == Health::Up)
        .map(|v| v.id)
        .collect();
    thread::scope(|s| {
        let probes: Vec<_> = up
            .iter()
            .map(|&e| (e, s.spawn(move || executors[e.ix()].probe())))
            .collect();
        probes
            .into_iter()
            .filter_map(|(e, p)| (!p.join().expect("probe")).then_some(e))
            .collect()
    })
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
    executors: &[Executor],
    holdings: &Mutex<Holdings>,
    plan: &Plan,
    drvs: &BTreeMap<DrvPath, Derivation>,
    t0: Instant,
) -> BTreeSet<NodeId> {
    sched.lose(e);
    executors[e.ix()].went_away();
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
        t0.elapsed().as_secs_f64(),
        executors[e.ix()].profile.name,
        reopen.len()
    );
    sched.reopen(&reopen);
    reopen
}

struct Done {
    node: NodeId,
    on: ExecutorId,
    ticket: u64,
    /// `place::crowding` on its machine when it started.
    crowd: f64,
    raced: bool,
    est: Estimate,
    started: Duration,
    ended: Duration,
    staged: Staged,
    result: Result<Ran, JobError>,
}

/// What a job that finished did, wall time aside (the driver has that).
#[derive(Debug, Clone, Copy)]
enum Ran {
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
enum JobError {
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
    fn message(&self) -> &str {
        match self {
            JobError::Failed(m) | JobError::Lost(m) => m,
            JobError::Cancelled => "cancelled",
        }
    }
}

/// Stops one run of a job from the driver's thread, whether the run is
/// still staging (it then never starts its build) or already building (its
/// connection is cut, and the daemon kills the build).
#[derive(Clone)]
struct Cancel(Arc<Mutex<Cut>>);

enum Cut {
    Staging,
    Building(worker::Canceller),
    /// The run is over; a late cancel must not cut a pooled connection.
    Ended,
    Cancelled,
}

impl Cancel {
    fn new() -> Cancel {
        Cancel(Arc::new(Mutex::new(Cut::Staging)))
    }

    fn fire(&self) {
        let mut cut = self.0.lock().expect("cancel");
        if let Cut::Building(c) = &*cut {
            c.cancel();
        }
        if !matches!(*cut, Cut::Ended) {
            *cut = Cut::Cancelled;
        }
    }

    /// False if the run was cancelled before its build began.
    fn arm(&self, c: worker::Canceller) -> bool {
        let mut cut = self.0.lock().expect("cancel");
        match *cut {
            Cut::Cancelled => false,
            _ => {
                *cut = Cut::Building(c);
                true
            }
        }
    }

    /// Ends the run; true if it had been cancelled.
    fn end(&self) -> bool {
        let mut cut = self.0.lock().expect("cancel");
        let was = matches!(*cut, Cut::Cancelled);
        *cut = Cut::Ended;
        was
    }
}

fn trace_entry(
    n: &crate::plan::Node,
    exec: &Executor,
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
        executor: exec.profile.name.clone(),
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
    cancel: Cancel,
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

fn build(
    exec: &Executor,
    opts: &Options,
    req: &[DerivedPath],
    cancel: &Cancel,
) -> Result<Usage, JobError> {
    let mut c = exec
        .checkout_with(Some(opts))
        .map_err(|e| JobError::Lost(e.to_string()))?;
    if !cancel.arm(c.canceller()) {
        exec.give_back(c);
        return Err(JobError::Cancelled);
    }
    let (r, reusable) = build_on(&mut c, req);
    // ended before the connection goes back, so no late cancel cuts it in
    // the pool
    if cancel.end() {
        // whatever the cut connection made of it
        return Err(JobError::Cancelled);
    }
    if reusable {
        exec.give_back(c);
    }
    r
}

/// The build's result, and whether the connection is fit for another op.
fn build_on(c: &mut worker::Connection, req: &[DerivedPath]) -> (Result<Usage, JobError>, bool) {
    let run = |c: &mut worker::Connection| -> worker::Result<Result<Usage, JobError>> {
        let mark = c.usage_mark();
        let before = c.children_cpu();
        let results = c.build_paths(req)?;
        let used = mark.and_then(|m| c.usage_since(m));
        let reaped = match (before, c.children_cpu()) {
            (Some(b), Some(a)) => Some(a.saturating_sub(b)),
            _ => None,
        };
        let mut daemon = None;
        for r in &results {
            if !r.status.success() {
                return Ok(Err(JobError::Failed(format!("{:?}: {}", r.status, r.msg))));
            }
            daemon = r.cpu.or(daemon);
        }
        Ok(Ok(usage::best(used, daemon, reaped)))
    };
    match run(c) {
        Ok(r) => (r, true),
        // a daemon-side error ends the op cleanly; an IO error may not have
        Err(e @ worker::Error::Daemon(_)) => (Err(JobError::Failed(e.to_string())), true),
        Err(e) => (Err(JobError::Lost(e.to_string())), false),
    }
}

/// The NAR cache and what can be fetched into it.
pub struct Prefetching<'a> {
    pub cache: &'a NarCache,
    pub infos: &'a BTreeMap<StorePath, NarInfo>,
    pub agent: &'a ureq::Agent,
}

pub struct Driver<'a> {
    /// Grows while the run goes when `feed` is given.
    pub plan: &'a mut Plan,
    pub drvs: &'a mut BTreeMap<DrvPath, Derivation>,
    /// The first is home: where the plan was made and the roots must end up.
    pub executors: &'a [Executor],
    /// The local daemon, where the `.drv` files are. Never given work.
    pub local: &'a Executor,
    pub history: &'a mut History,
    /// Per executor, per node. Worked out again as jobs finish, so a run
    /// learns from its own first builds.
    pub estimates: Vec<Vec<Estimate>>,
    /// Asked by staging which paths a remote executor could substitute.
    pub caches: &'a crate::prefetch::Caches<'a>,
    pub rank: Vec<Duration>,
    pub quiet: bool,
    pub prefetch: Option<Prefetching<'a>>,
    /// More of the plan, while an evaluator still hands derivations over
    /// (`crate::stream`). The run ends when the plan is done and the last
    /// growth came.
    pub feed: Option<mpsc::Receiver<Growth>>,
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

/// What each store already holds of `paths`, and how big each is, so the
/// first placements cost real shipping and not a guess. The sizes come
/// from the local daemon, where the `.drv` files and sources are: an
/// unknown size is a 20 MiB guess, and a few hundred sources guessed that
/// way swamp the estimate.
fn survey(
    executors: &[Executor],
    which: &[ExecutorId],
    local: &Executor,
    holdings: &Mutex<Holdings>,
    paths: BTreeSet<StorePath>,
) {
    let all: Vec<StorePath> = paths.into_iter().collect();
    if all.is_empty() {
        return;
    }
    let infos = local.checkout().and_then(|mut c| {
        let v = c.query_path_infos(&all);
        local.give_back(c);
        v
    });
    match infos {
        Ok(v) => {
            let mut h = holdings.lock().expect("holdings");
            for (p, info) in all.iter().zip(v) {
                if let Some(info) = info {
                    h.learn(p.clone(), info);
                }
            }
        }
        Err(err) => eprintln!("triskaidekaphile: asking the local daemon for path sizes: {err}"),
    }
    for &id in which {
        let e = &executors[id.ix()];
        let valid = e.checkout().and_then(|mut c| {
            let v = c.query_valid_paths(&all, false);
            e.give_back(c);
            v
        });
        match valid {
            Ok(v) => holdings.lock().expect("holdings").mark(id, v),
            Err(err) => eprintln!(
                "triskaidekaphile: asking {} what it holds: {err}",
                e.profile.name
            ),
        }
    }
}

impl Driver<'_> {
    pub fn run(self) -> Report {
        let Driver {
            plan,
            drvs,
            executors,
            local,
            history,
            estimates,
            caches,
            rank,
            quiet,
            prefetch,
            mut feed,
        } = self;
        let prefetch = prefetch.as_ref();
        let caps: Vec<_> = executors.iter().map(|e| e.profile.cap).collect();
        let mut sched = Scheduler::new(plan, rank, &caps);
        // planned for from memory: up if its opening handshake has
        // answered by now, else away until it does
        for (i, e) in executors.iter().enumerate().filter(|(_, e)| !e.reached) {
            match e.answered() {
                Some(a) => eprintln!("executor {} answers{}", e.profile.name, a.hello),
                None => sched.lose(ExecutorId::from_ix(i)),
            }
        }
        let holdings = Mutex::new(Holdings::new(executors.len()));
        let sources = Sources {
            executors,
            local,
            caches: Some(caches),
        };
        let mut sub_bytes: BTreeMap<StorePath, u64> = substitutes(plan, 0).collect();
        // shared with the job threads, so replaced, not changed, as the
        // plan grows
        let mut substitutable: Arc<BTreeSet<StorePath>> =
            Arc::new(sub_bytes.keys().cloned().collect());
        let mut needs: BTreeMap<NodeId, Arc<BTreeSet<StorePath>>> = BTreeMap::new();
        let home = ExecutorId::from_ix(0);
        let mut estimates = estimates;
        let profiles: Vec<Profile> = executors.iter().map(|e| e.profile.clone()).collect();
        let links: Vec<crate::cost::Seat> = profiles.iter().map(Profile::seat).collect();

        if executors.len() > 1 {
            let all: BTreeSet<StorePath> = (0..plan.nodes.len())
                .flat_map(|i| {
                    need_of(&mut needs, plan, drvs, NodeId(i as u32))
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .collect();
            survey(executors, &up(&sched), local, &holdings, all);
        }

        let t0 = Instant::now();
        let (tx, rx) = mpsc::channel::<Done>();
        let mut report = Report::default();
        // grows when a lost executor's finished jobs are run again
        let mut total = plan.nodes.len();
        let mut finished = 0usize;
        let mut attempts = vec![0u32; plan.nodes.len()];
        let mut running: Vec<BTreeMap<NodeId, (Duration, Resources)>> =
            vec![BTreeMap::new(); executors.len()];
        let mut live: BTreeMap<NodeId, Vec<Live>> = BTreeMap::new();
        let mut next_ticket = 0u64;
        let log = RefCell::new(Log::default());
        report.executors = executors.iter().map(ExecutorRecord::of).collect();

        thread::scope(|s| {
            while !(sched.finished() && feed.is_none()) {
                // what the evaluator handed over since the last round
                if let Some(rx) = &feed {
                    let from = plan.nodes.len();
                    let mut unwanted: Option<Vec<NodeId>> = None;
                    loop {
                        match rx.try_recv() {
                            Ok(g) => {
                                assert_eq!(
                                    g.first as usize,
                                    plan.nodes.len(),
                                    "growths out of order"
                                );
                                log.borrow_mut().push(
                                    t0.elapsed(),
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
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => {
                                eprintln!(
                                    "triskaidekaphile: the evaluator's feed ended without a last growth"
                                );
                                unwanted = Some((0..plan.nodes.len() as u32).map(NodeId).collect());
                                break;
                            }
                        }
                    }
                    if plan.nodes.len() > from {
                        estimates = crate::cost::estimate_all(plan, history, &links);
                        sched.grow(
                            plan,
                            crate::cost::ranks(plan, |n| estimates[0][n.ix()].duration),
                        );
                        attempts.resize(plan.nodes.len(), 0);
                        total += plan.nodes.len() - from;
                        let new: Vec<(StorePath, u64)> = substitutes(plan, from).collect();
                        if !new.is_empty() {
                            let mut all = (*substitutable).clone();
                            all.extend(new.iter().map(|(p, _)| p.clone()));
                            substitutable = Arc::new(all);
                            sub_bytes.extend(new);
                        }
                        if executors.len() > 1 {
                            let paths: BTreeSet<StorePath> = (from..plan.nodes.len())
                                .flat_map(|i| {
                                    need_of(&mut needs, plan, drvs, NodeId(i as u32))
                                        .iter()
                                        .cloned()
                                        .collect::<Vec<_>>()
                                })
                                .collect();
                            survey(executors, &up(&sched), local, &holdings, paths);
                        }
                    }
                    if let Some(unwanted) = unwanted {
                        log.borrow_mut().push(
                            t0.elapsed(),
                            What::Unwanted {
                                nodes: unwanted.len() as u32,
                            },
                        );
                        sched.unwant(&unwanted);
                        feed = None;
                        if sched.finished() {
                            break;
                        }
                    }
                }
                // A machine that is away (shut, asleep, never on) is asked
                // now and then, off this thread, and takes work once it
                // answers: someone opening a laptop to help is how a pool
                // grows.
                for (i, e) in executors.iter().enumerate() {
                    let id = ExecutorId::from_ix(i);
                    if sched.executors()[i].health != Health::Away {
                        continue;
                    }
                    let Some(answer) = e.answered() else {
                        e.look_for();
                        continue;
                    };
                    sched.join(id);
                    log.borrow_mut().push(
                        t0.elapsed(),
                        What::Join {
                            on: i,
                            came_back: answer.came_back,
                        },
                    );
                    let all: BTreeSet<StorePath> = (0..plan.nodes.len())
                        .flat_map(|n| {
                            need_of(&mut needs, plan, drvs, NodeId(n as u32))
                                .iter()
                                .cloned()
                                .collect::<Vec<_>>()
                        })
                        .collect();
                    survey(executors, &[id], local, &holdings, all);
                    // one only slow to answer the opening handshake never
                    // went anywhere
                    if answer.came_back {
                        report.joined.push(e.profile.name.clone());
                    }
                    eprintln!(
                        "[{:7.1}s] {} answers{}; it takes work",
                        t0.elapsed().as_secs_f64(),
                        e.profile.name,
                        answer.hello
                    );
                }
                // what each machine has free now, its owner's use and any
                // build over-running its charge taken out
                for (i, e) in executors.iter().enumerate() {
                    let id = ExecutorId::from_ix(i);
                    if let Some(r) = e.watch.as_ref().and_then(|w| w.latest()) {
                        log.borrow_mut().reading(t0.elapsed(), id, r);
                    }
                    let used = sched.executors()[i].used;
                    sched.set_capacity(id, e.capacity(used));
                }
                // An owner who said no gets the machine back now, not when
                // its builds end: each run there is cut (its daemon kills
                // the build) and the job goes on elsewhere, raced or placed
                // again. Not an attempt against the job: nothing failed.
                for (i, e) in executors.iter().enumerate() {
                    let id = ExecutorId::from_ix(i);
                    if !e.owner_says_no() {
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
                        cut.cancel.fire();
                        running[id.ix()].remove(&node);
                        let elsewhere = !runs.is_empty();
                        log.borrow_mut().push(
                            t0.elapsed(),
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
                            t0.elapsed().as_secs_f64(),
                            plan.node(node).class.name(),
                            e.profile.name,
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
                let now = t0.elapsed();
                let mut raceable: Vec<(NodeId, Duration)> = Vec::new();
                if executors.len() > 1 {
                    for (&node, runs) in &live {
                        if !matches!(plan.node(node).class, Class::Build { .. }) {
                            continue;
                        }
                        let best = runs
                            .iter()
                            .filter_map(|l| {
                                let r = sched.runs(node).iter().find(|r| r.on == l.on)?;
                                let expected = r
                                    .est
                                    .duration
                                    .mul_f64(executors[l.on.ix()].profile.speed * l.crowd);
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
                let ready_inputs: BTreeMap<NodeId, Arc<BTreeSet<StorePath>>> =
                    if executors.len() > 1 {
                        (0..plan.nodes.len())
                            .map(|i| NodeId(i as u32))
                            .filter(|&n| sched.state(n) == State::Ready)
                            .chain(raceable.iter().map(|&(n, _)| n))
                            .map(|n| (n, need_of(&mut needs, plan, drvs, n)))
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
                    executors: &profiles,
                    history,
                    estimate: &est,
                    inputs: &inputs,
                    holdings: &holdings,
                    substitutable: &sub_bytes,
                    running: std::cell::RefCell::new(ends),
                    rank: &rank_of,
                    critical: sched.top_rank(),
                    now,
                    log: !quiet,
                    events: Some(&log),
                };
                let admitted = sched.admit(|n, views| placer.place(n, views));
                for node in sched.take_nowhere() {
                    log.borrow_mut()
                        .push(t0.elapsed(), What::Nowhere { node: node.0 });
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
                        t0.elapsed().as_secs_f64(),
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
                                    && executors[v.id.ix()]
                                        .profile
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
                            executors[on.ix()].profile.name,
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
                    let exec = &executors[on.ix()];
                    let n = plan.node(node);
                    let cores = if exec.profile.is_spare() {
                        // the owner's cores are not the build's to take
                        est.charge.cpu_milli.div_ceil(1000).max(1)
                    } else {
                        // the limit is the machine, the charge is the request
                        exec.profile.cap.cpu_milli / 1000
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
                        Some(p),
                    ) = (&n.class, prefetch)
                    {
                        opts.overrides
                            .push(("extra-substituters".into(), p.cache.url()));
                    }
                    // EXPERIMENT: home's builds in a RAM build dir
                    if on == home
                        && matches!(n.class, Class::Build { .. })
                        && let Ok(dir) = std::env::var("TRISKAIDEKAPHILE_HOME_BUILD_DIR")
                    {
                        opts.overrides.push(("build-dir".into(), dir));
                    }
                    let class = n.class.clone();
                    if !quiet {
                        let lane = match est.lane {
                            Lane::Net => "net".to_string(),
                            Lane::Cpu => {
                                format!("{:.1} cores", f64::from(est.charge.cpu_milli) / 1000.0)
                            }
                        };
                        eprintln!(
                            "[{:7.1}s] start {:<10} {} ({lane}) on {}",
                            t0.elapsed().as_secs_f64(),
                            if raced { "race" } else { n.class.label() },
                            n.class.name(),
                            exec.profile.name
                        );
                    }
                    // in this host's seconds, as the placer's wait terms are
                    let speed = exec.profile.speed;
                    running[on.ix()].insert(
                        node,
                        (t0.elapsed() + est.duration.mul_f64(speed), est.charge),
                    );
                    let ticket = next_ticket;
                    next_ticket += 1;
                    let crowd = crate::place::crowding(
                        &exec.profile,
                        sched.executors()[on.ix()].used.cpu_milli,
                    );
                    log.borrow_mut().push(
                        t0.elapsed(),
                        What::Start {
                            node: node.0,
                            on: on.ix(),
                            ticket,
                            raced,
                            cores: opts.cores,
                            est: (&est).into(),
                        },
                    );
                    let cancel = Cancel::new();
                    live.entry(node).or_default().push(Live {
                        ticket,
                        on,
                        started: t0.elapsed(),
                        crowd,
                        cancel: cancel.clone(),
                    });
                    let need = need_of(&mut needs, plan, drvs, node);
                    let req = request(&n.class);
                    let (tx, holdings, sources, substitutable) =
                        (tx.clone(), &holdings, &sources, Arc::clone(&substitutable));
                    s.spawn(move || {
                        let started = t0.elapsed();
                        let (staged, result) = if let Class::Prefetch { path, .. } = &class {
                            let p = prefetch.expect("a prefetch node means prefetching is on");
                            let r = p
                                .cache
                                .fetch(path, &p.infos[path], p.agent)
                                .map(|bytes| Ran::Prefetched { bytes })
                                .map_err(|e| JobError::Failed(format!("prefetch: {e}")));
                            (Staged::default(), r)
                        } else {
                            match stage::stage(sources, on, &need, &substitutable, holdings) {
                                Ok(st) => (st, build(exec, &opts, &req, &cancel).map(Ran::Daemon)),
                                Err(e) => (
                                    Staged::default(),
                                    Err(JobError::Lost(format!("staging inputs: {e}"))),
                                ),
                            }
                        };
                        let _ = tx.send(Done {
                            node,
                            on,
                            ticket,
                            crowd,
                            raced,
                            est,
                            started,
                            ended: t0.elapsed(),
                            staged,
                            result,
                        });
                    });
                }
                if sched.finished() && feed.is_none() {
                    break;
                }
                assert!(
                    sched.running() > 0
                        || executors.iter().any(|e| e.watch.is_some())
                        || up(&sched).len() < executors.len()
                        || feed.is_some(),
                    "scheduler admitted nothing and nothing runs"
                );
                // a watched machine's room and a straggler change with no job
                // ending, so the loop also wakes on a tick, and on a short one
                // while the evaluator may hand more over
                let tick = if feed.is_some() { FEED_TICK } else { TICK };
                let mut d = match rx.recv_timeout(tick) {
                    Ok(d) => d,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(e) => panic!("job threads gone: {e}"),
                };
                let n = plan.node(d.node);
                let exec = &executors[d.on.ix()];
                let crowd_end = crate::place::crowding(
                    &exec.profile,
                    sched.executors()[d.on.ix()].used.cpu_milli,
                );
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
                    continue;
                };
                let runs = live.get_mut(&d.node).expect("live");
                runs.remove(i);
                running[d.on.ix()].remove(&d.node);
                if !runs.is_empty()
                    && let Err(e) = &d.result
                {
                    // the other run may still finish it
                    eprintln!(
                        "[{:7.1}s] DROP  {} {} on {}: {}; its other runs go on",
                        d.ended.as_secs_f64(),
                        n.class.label(),
                        n.class.name(),
                        exec.profile.name,
                        e.message().lines().next().unwrap_or("")
                    );
                    log.borrow_mut().push(d.ended, ended(Ending::Dropped));
                    sched.drop_run(d.node, d.on);
                    report
                        .trace
                        .push(trace_entry(n, exec, &d, false, crowd_end));
                    if matches!(e, JobError::Lost(_)) {
                        for e in find_lost(executors, &sched) {
                            let reopened =
                                lose(e, &mut sched, executors, &holdings, plan, drvs, t0);
                            total += reopened.len();
                            log.borrow_mut().push(
                                t0.elapsed(),
                                What::Lose {
                                    on: e.ix(),
                                    reopened: reopened.iter().map(|n| n.0).collect(),
                                },
                            );
                            report.lost.push(executors[e.ix()].profile.name.clone());
                        }
                    }
                    continue;
                }
                log.borrow_mut().push(d.ended, ended(ending(&d.result)));
                let mut won_by_race = false;
                for o in live.remove(&d.node).unwrap_or_default() {
                    o.cancel.fire();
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
                        executors[o.on.ix()].profile.name,
                        exec.profile.name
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
                        exec.profile.name,
                        why.lines().next().unwrap_or("")
                    );
                    for e in find_lost(executors, &sched) {
                        let reopened = lose(e, &mut sched, executors, &holdings, plan, drvs, t0);
                        total += reopened.len();
                        log.borrow_mut().push(
                            t0.elapsed(),
                            What::Lose {
                                on: e.ix(),
                                reopened: reopened.iter().map(|n| n.0).collect(),
                            },
                        );
                        report.lost.push(executors[e.ix()].profile.name.clone());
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
                        continue;
                    }
                    d.result = Err(JobError::Failed(format!(
                        "{why} (lost {MAX_ATTEMPTS} times)"
                    )));
                }
                let wall = d.ended - d.started;
                let ok = d.result.is_ok();
                finished += 1;
                if d.staged.copied_bytes > 0 {
                    history.record_substitute(
                        &format!("copy:{}", exec.profile.host),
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
                                    history.record_substitute(&exec.profile.host, *bytes, wall);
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
                                    Via::Upstream => history.record_substitute(
                                        &exec.profile.host,
                                        *download_bytes,
                                        wall,
                                    ),
                                    // how fast this host unpacks, for the
                                    // next prefetch-or-stream choice
                                    Via::Cache => history.record_substitute(
                                        &format!("unpack:{}", exec.profile.host),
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
                                let speed = exec.profile.speed;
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
                                    },
                                );
                                history.record_job_on(
                                    &subject,
                                    &exec.profile.host,
                                    &Measured {
                                        wall: built,
                                        usage: used.usage(),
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
                                            &exec.profile.host,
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
                                    let (holdings, sources, substitutable) =
                                        (&holdings, &sources, Arc::clone(&substitutable));
                                    s.spawn(move || {
                                        if let Err(e) = stage::stage(
                                            sources,
                                            home,
                                            &outs,
                                            &substitutable,
                                            holdings,
                                        ) {
                                            // the consumer's own staging tries again
                                            eprintln!(
                                                "triskaidekaphile: copying outputs home early: {e}"
                                            );
                                        }
                                    });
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
                            exec.profile.name,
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
                    estimates = crate::cost::estimate_all(plan, history, &links);
                    sched.set_ranks(crate::cost::ranks(plan, |n| estimates[0][n.ix()].duration));
                }
            }
        });

        if report.failed.is_empty() && executors.len() > 1 {
            let roots: BTreeSet<StorePath> = plan.root_outputs.iter().cloned().collect();
            match stage::stage(&sources, home, &roots, &substitutable, &holdings) {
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
        report.wall = t0.elapsed();
        report.events = log.into_inner().events;
        let multi = executors.len() > 1;
        report.plan = PlanRecord::of(
            plan,
            &mut |n| multi.then(|| need_of(&mut needs, plan, drvs, n)),
            &|n| wanted_outputs(plan, drvs, n),
            &holdings.lock().expect("holdings"),
        );
        report
    }
}
