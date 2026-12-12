//! Drives the scheduler against real executors: each admitted job stages its
//! inputs on its executor, then is one `BuildPathsWithResults` on a pooled
//! connection, on its own thread. The decisions are `crate::drive`'s; this
//! is the world they act on.
//!
//! The daemon is asked for one node at a time, and only once that node's
//! inputs are valid, so the ordering is triskaidekaphile's and the daemon never
//! discovers work on its own.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::cost::Estimate;
use crate::drive::{self, Done, Feed, Inputs, JobError, Launch, Ran};
use crate::executor::{Answer, Executor, Profile};
use crate::history::History;
use crate::load::Reading;
use crate::plan::{Class, Plan};
use crate::prefetch::{NarCache, NarInfo};
use crate::sched::ExecutorId;
use crate::stage::{self, Holdings, Sources, Staged};
use crate::store::drv::Derivation;
use crate::store::path::{DrvPath, StorePath};
use crate::stream::Growth;
use crate::worker::usage::{self, Usage};
use crate::worker::{self, DerivedPath, Options};

pub use crate::drive::{Report, TraceEntry};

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

fn build(
    exec: &Executor,
    opts: &Options,
    req: &[DerivedPath],
    cancel: &Cancel,
) -> Result<Usage, JobError> {
    let mut c = exec
        .checkout_with(Some(opts))
        .map_err(|e| JobError::Lost(e.to_string()))?;
    // A daemon that does not trust us ignores `build-dir` with a warning
    // and builds on disk, and history would file that run under RAM. A
    // failure in RAM puts the build back on disk there instead.
    if opts.build_dir.is_some() && c.trusted != Some(true) {
        exec.give_back(c);
        return Err(JobError::Failed(format!(
            "{} does not trust this user, so it would not take a build dir",
            exec.profile.name
        )));
    }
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
            daemon = r.reported.or(daemon);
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
            feed,
        } = self;
        let holdings = Mutex::new(Holdings::new(executors.len()));
        let sources = Sources {
            executors,
            local,
            caches: Some(caches),
        };
        let profiles: Vec<Profile> = executors.iter().map(|e| e.profile.clone()).collect();
        let inputs = Inputs {
            plan,
            drvs,
            profiles: &profiles,
            history,
            estimates,
            rank,
            quiet,
            nar_cache: prefetch.as_ref().map(|p| p.cache.url()),
            feeding: feed.is_some(),
            holdings: &holdings,
        };
        thread::scope(|s| {
            let (tx, rx) = mpsc::channel();
            let mut world = RealWorld {
                s,
                executors,
                local,
                sources: &sources,
                holdings: &holdings,
                prefetch: prefetch.as_ref(),
                feed,
                t0: Instant::now(),
                tx,
                rx,
                cancels: BTreeMap::new(),
                threads: Vec::new(),
            };
            drive::run(inputs, &mut world)
        })
    }
}

/// The executors, a thread per run, and the channel the runs end on.
struct RealWorld<'scope, 'env> {
    s: &'scope thread::Scope<'scope, 'env>,
    executors: &'env [Executor],
    local: &'env Executor,
    sources: &'env Sources<'env>,
    holdings: &'env Mutex<Holdings>,
    prefetch: Option<&'env Prefetching<'env>>,
    feed: Option<mpsc::Receiver<Growth>>,
    t0: Instant,
    tx: mpsc::Sender<Done>,
    rx: mpsc::Receiver<Done>,
    /// Each run still going, by ticket.
    cancels: BTreeMap<u64, Cancel>,
    threads: Vec<thread::ScopedJoinHandle<'scope, ()>>,
}

impl drive::World for RealWorld<'_, '_> {
    fn start(&mut self) {
        self.t0 = Instant::now();
    }

    fn now(&self) -> Duration {
        self.t0.elapsed()
    }

    fn reached(&self, e: ExecutorId) -> bool {
        self.executors[e.ix()].reached
    }

    fn watched(&self, e: ExecutorId) -> bool {
        self.executors[e.ix()].watch.is_some()
    }

    fn answered(&mut self, e: ExecutorId) -> Option<Answer> {
        self.executors[e.ix()].answered()
    }

    fn look_for(&mut self, e: ExecutorId) {
        self.executors[e.ix()].look_for();
    }

    fn readings(&self, e: ExecutorId) -> Option<VecDeque<Reading>> {
        self.executors[e.ix()].watch.as_ref().map(|w| w.readings())
    }

    /// Every idle connection goes first: after one broke, the rest of a
    /// pool may be just as dead, and a stale one would fail the retry too.
    fn probe(&mut self, up: &[ExecutorId]) -> Vec<ExecutorId> {
        let executors = self.executors;
        for e in executors {
            e.forget_idle();
        }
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

    fn survey(&mut self, on: &[ExecutorId], paths: BTreeSet<StorePath>) {
        survey(self.executors, on, self.local, self.holdings, paths);
    }

    fn went_away(&mut self, e: ExecutorId) {
        self.executors[e.ix()].went_away();
    }

    fn launch(&mut self, l: Launch) {
        let cancel = Cancel::new();
        self.cancels.insert(l.ticket, cancel.clone());
        let (tx, holdings, sources, prefetch, t0) = (
            self.tx.clone(),
            self.holdings,
            self.sources,
            self.prefetch,
            self.t0,
        );
        let exec = &self.executors[l.on.ix()];
        self.threads.retain(|t| !t.is_finished());
        self.threads.push(self.s.spawn(move || {
            let Launch {
                node,
                on,
                ticket,
                crowd,
                raced,
                est,
                class,
                opts,
                need,
                request: req,
                substitutable,
            } = l;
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
        }));
    }

    fn cancel(&mut self, ticket: u64) {
        if let Some(c) = self.cancels.remove(&ticket) {
            c.fire();
        }
    }

    fn copy_home(&mut self, outs: BTreeSet<StorePath>, substitutable: Arc<BTreeSet<StorePath>>) {
        let (holdings, sources) = (self.holdings, self.sources);
        let home = ExecutorId::from_ix(0);
        self.threads.push(self.s.spawn(move || {
            if let Err(e) = stage::stage(sources, home, &outs, &substitutable, holdings) {
                // the consumer's own staging tries again
                eprintln!("triskaidekaphile: copying outputs home early: {e}");
            }
        }));
    }

    fn copy_roots_home(
        &mut self,
        roots: &BTreeSet<StorePath>,
        substitutable: &BTreeSet<StorePath>,
    ) -> Result<Staged, String> {
        stage::stage(
            self.sources,
            ExecutorId::from_ix(0),
            roots,
            substitutable,
            self.holdings,
        )
    }

    /// The receiver goes once the feed is over, as the run asks no more.
    fn feed(&mut self) -> Feed {
        let Some(rx) = &self.feed else {
            return Feed::Ended;
        };
        match rx.try_recv() {
            Ok(g) => {
                if g.last.is_some() {
                    self.feed = None;
                }
                Feed::Growth(g)
            }
            Err(mpsc::TryRecvError::Empty) => Feed::Empty,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.feed = None;
                Feed::Ended
            }
        }
    }

    fn next_done(&mut self, tick: Duration) -> Option<Done> {
        match self.rx.recv_timeout(tick) {
            Ok(d) => {
                self.cancels.remove(&d.ticket);
                Some(d)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(e) => panic!("job threads gone: {e}"),
        }
    }

    fn settle(&mut self) {
        for t in self.threads.drain(..) {
            if let Err(p) = t.join() {
                std::panic::resume_unwind(p);
            }
        }
    }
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
