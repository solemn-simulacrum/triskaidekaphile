//! Drives the scheduler against real executors: each admitted job stages its
//! inputs on its executor, then is one `BuildPathsWithResults` on a pooled
//! connection, on its own thread.
//!
//! The daemon is asked for one node at a time, and only once that node's
//! inputs are valid, so the ordering is triskaidekaphile's and the daemon never
//! discovers work on its own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::cost::{Estimate, Lane, Resources, Source};
use crate::executor::Executor;
use crate::history::{History, JobKind, Measured, Subject};
use crate::place::{NodeInputs, Placer};
use crate::plan::{Class, NodeId, Plan, Via};
use crate::prefetch::{NarCache, NarInfo};
use crate::sched::{Admission, ExecutorId, Health, Outcome, Scheduler, State};
use crate::stage::{self, Holdings, Sources, Staged};
use crate::store::drv::Derivation;
use crate::store::path::{DrvPath, StorePath};
use crate::worker::{self, DerivedPath, Options};

/// One finished job, as `--trace` writes it.
#[derive(Debug, Clone, Serialize)]
pub struct TraceEntry {
    pub name: String,
    pub pname: String,
    pub class: &'static str,
    pub executor: String,
    pub start_s: f64,
    pub end_s: f64,
    /// Of `end_s - start_s`, the part spent getting inputs onto the executor.
    pub stage_s: f64,
    pub staged_paths: usize,
    pub cpu_s: Option<f64>,
    pub peak_mem_mb: Option<f64>,
    pub io_mb: Option<f64>,
    pub io_ops: Option<u64>,
    pub charge_cpu_milli: u32,
    pub charge_mem_mb: u32,
    pub expected_s: f64,
    pub ok: bool,
}

#[derive(Debug, Default)]
pub struct Report {
    pub trace: Vec<TraceEntry>,
    pub failed: Vec<(String, String)>,
    pub skipped: usize,
    pub wall: Duration,
    /// Copying the roots' outputs home from where they were built.
    pub return_home: Staged,
    /// Executors that stopped answering during the run.
    pub lost: Vec<String>,
    /// Jobs placed again after their connection broke.
    pub requeued: usize,
}

/// Whether `n`'s outputs will be wanted at home anyway: they are roots, or
/// a consumer is `preferLocalBuild` (a `linkFarm`, a `runCommandLocal`),
/// which runs where its inputs are cheapest to have, and that is home once
/// the rest of its inputs are there. Copying them home as soon as they are
/// built overlaps the copy with other work, instead of leaving every
/// remote output to cross at the end for the one job that gathers them.
fn goes_home(plan: &Plan, n: NodeId, outs: &BTreeSet<StorePath>) -> bool {
    outs.iter().any(|p| plan.root_outputs.contains(p))
        || plan.node(n).dependents.iter().any(|&d| plan.node(d).prefer_local)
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

/// Takes `e` out of the run. What only it held is gone, so every finished
/// job whose outputs are now nowhere, and that something still needs (an
/// unfinished job, or the caller as a root), is run again.
fn lose(
    e: ExecutorId,
    sched: &mut Scheduler,
    executors: &[Executor],
    holdings: &Mutex<Holdings>,
    plan: &Plan,
    drvs: &BTreeMap<DrvPath, Derivation>,
    t0: Instant,
) -> usize {
    sched.lose(e);
    let mut h = holdings.lock().expect("holdings");
    h.forget(e);
    let outputs = |n: NodeId| -> Vec<StorePath> {
        match &plan.node(n).class {
            Class::Fetch { drv, wanted } | Class::Build { drv, wanted } => wanted
                .iter()
                .filter_map(|o| drvs[drv].outputs.path(o).cloned())
                .collect(),
            // run at home, which is never lost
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
                        reopen.contains(d) || sched.state(*d) != State::Done(Outcome::Succeeded)
                    })
            })
            .collect();
        if more.is_empty() {
            break;
        }
        reopen.extend(more);
    }
    eprintln!(
        "[{:7.1}s] lost executor {}; {} finished jobs to run again",
        t0.elapsed().as_secs_f64(),
        executors[e.ix()].name,
        reopen.len()
    );
    sched.reopen(&reopen);
    reopen.len()
}

struct Done {
    node: NodeId,
    on: ExecutorId,
    est: Estimate,
    started: Duration,
    ended: Duration,
    staged: Staged,
    /// What the job used, `wall` left for the caller.
    result: Result<Measured, JobError>,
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
}

impl JobError {
    fn message(&self) -> &str {
        match self {
            JobError::Failed(m) | JobError::Lost(m) => m,
        }
    }
}

/// How often a spare machine's room is read again: its sampler's period.
const SPARE_TICK: Duration = Duration::from_secs(5);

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

fn build(exec: &Executor, opts: &Options, req: &[DerivedPath]) -> Result<Measured, JobError> {
    let mut c = exec
        .checkout_with(Some(opts))
        .map_err(|e| JobError::Lost(e.to_string()))?;
    let run = |c: &mut worker::Connection| -> worker::Result<Result<Measured, JobError>> {
        let mark = c.usage_mark();
        let before = c.children_cpu();
        let results = c.build_paths(req)?;
        let used = mark.and_then(|m| c.usage_since(m));
        // best first: the job's own cgroup, the daemon's figure (needs its
        // cgroups), the worker's reaped-children time (worker::procfs)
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
        Ok(Ok(Measured {
            wall: Duration::ZERO,
            cpu: used.map(|u| u.cpu).or(daemon).or(reaped),
            peak_mem: used.map(|u| u.peak_mem),
            io_bytes: used.map(|u| u.io_bytes),
            io_ops: used.map(|u| u.io_ops),
        }))
    };
    match run(&mut c) {
        Ok(r) => {
            exec.give_back(c);
            r
        }
        // a daemon-side error ends the op cleanly; an IO error may not have
        Err(e @ worker::Error::Daemon(_)) => {
            exec.give_back(c);
            Err(JobError::Failed(e.to_string()))
        }
        Err(e) => Err(JobError::Lost(e.to_string())),
    }
}

/// The NAR cache and what can be fetched into it.
pub struct Prefetching<'a> {
    pub cache: &'a NarCache,
    pub infos: &'a BTreeMap<StorePath, NarInfo>,
    pub agent: &'a ureq::Agent,
}

pub struct Driver<'a> {
    pub plan: &'a Plan,
    pub drvs: &'a BTreeMap<DrvPath, Derivation>,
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
        } = self;
        let prefetch = prefetch.as_ref();
        let caps: Vec<_> = executors.iter().map(|e| e.cap).collect();
        let mut sched = Scheduler::new(plan, rank, &caps);
        let holdings = Mutex::new(Holdings::new(executors.len()));
        let sources = Sources {
            executors,
            local,
            caches: Some(caches),
        };
        let sub_bytes: BTreeMap<StorePath, u64> = plan
            .nodes
            .iter()
            .filter_map(|n| match &n.class {
                Class::Substitute {
                    path,
                    download_bytes,
                    ..
                } => Some((path.clone(), *download_bytes)),
                _ => None,
            })
            .collect();
        let substitutable: BTreeSet<StorePath> = plan
            .nodes
            .iter()
            .filter_map(|n| match &n.class {
                Class::Substitute { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        let mut needs: BTreeMap<NodeId, Arc<BTreeSet<StorePath>>> = BTreeMap::new();
        let mut need_of = |node: NodeId| -> Arc<BTreeSet<StorePath>> {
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
        };
        let home = ExecutorId::from_ix(0);
        let mut estimates = estimates;
        let links: Vec<(&str, Resources)> = executors.iter().map(|e| (e.host.as_str(), e.cap)).collect();

        // what each store already holds of every node's inputs, so the
        // first placements cost real shipping and not a guess
        if executors.len() > 1 {
            let all: BTreeSet<StorePath> = (0..plan.nodes.len())
                .flat_map(|i| {
                    need_of(NodeId(i as u32))
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .collect();
            let all: Vec<StorePath> = all.into_iter().collect();
            // and how big each is, from the local daemon where the `.drv`
            // files and sources are: an unknown size is a 20 MiB guess, and
            // a few hundred sources guessed that way swamp the estimate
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
            for (i, e) in executors.iter().enumerate() {
                let valid = e.checkout().and_then(|mut c| {
                    let v = c.query_valid_paths(&all, false);
                    e.give_back(c);
                    v
                });
                match valid {
                    Ok(v) => holdings
                        .lock()
                        .expect("holdings")
                        .mark(ExecutorId::from_ix(i), v),
                    Err(err) => eprintln!("triskaidekaphile: asking {} what it holds: {err}", e.name),
                }
            }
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

        thread::scope(|s| {
            while !sched.finished() {
                // what each machine has free now, its owner's use and any
                // build over-running its charge taken out
                for (i, e) in executors.iter().enumerate() {
                    let id = ExecutorId::from_ix(i);
                    let used = sched.executors()[i].used;
                    sched.set_capacity(id, e.capacity(used));
                }
                let ends: Vec<Vec<(Duration, Resources)>> = running
                    .iter()
                    .map(|m| m.values().copied().collect())
                    .collect();
                // the placer asks for inputs only of nodes it is costing;
                // computing them needs `need_of`'s cache, so collect first
                let ready_inputs: BTreeMap<NodeId, Arc<BTreeSet<StorePath>>> =
                    if executors.len() > 1 {
                        (0..plan.nodes.len())
                            .map(|i| NodeId(i as u32))
                            .filter(|&n| sched.state(n) == State::Ready)
                            .map(|n| (n, need_of(n)))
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
                    executors,
                    history,
                    estimate: &est,
                    inputs: &inputs,
                    holdings: &holdings,
                    substitutable: &sub_bytes,
                    running: std::cell::RefCell::new(ends),
                    now: t0.elapsed(),
                    log: !quiet,
                };
                let admitted = sched.admit(|n, views| placer.place(n, views));
                for node in sched.take_nowhere() {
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
                    eprintln!("[{:7.1}s] FAIL  {} {}: {why}", t0.elapsed().as_secs_f64(), n.class.label(), n.class.name());
                    report.failed.push((n.class.name().to_string(), why));
                }
                for Admission { node, on, est } in admitted {
                    let exec = &executors[on.ix()];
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
                            n.class.label(),
                            n.class.name(),
                            exec.name
                        );
                    }
                    // in this host's seconds, as the placer's wait terms are
                    let speed = history.speed(&exec.host).unwrap_or(1.0);
                    running[on.ix()].insert(
                        node,
                        (t0.elapsed() + est.duration.mul_f64(speed), est.charge),
                    );
                    let need = need_of(node);
                    let req = request(&n.class);
                    let (tx, holdings, sources, substitutable) =
                        (tx.clone(), &holdings, &sources, &substitutable);
                    s.spawn(move || {
                        let started = t0.elapsed();
                        let (staged, result) = if let Class::Prefetch { path, .. } = &class {
                            let p = prefetch.expect("a prefetch node means prefetching is on");
                            let r = p
                                .cache
                                .fetch(path, &p.infos[path], p.agent)
                                .map(|bytes| Measured {
                                    io_bytes: Some(bytes),
                                    ..Measured::default()
                                })
                                .map_err(|e| JobError::Failed(format!("prefetch: {e}")));
                            (Staged::default(), r)
                        } else {
                            match stage::stage(sources, on, &need, substitutable, holdings) {
                                Ok(st) => (st, build(exec, &opts, &req)),
                                Err(e) => (
                                    Staged::default(),
                                    Err(JobError::Lost(format!("staging inputs: {e}"))),
                                ),
                            }
                        };
                        let _ = tx.send(Done {
                            node,
                            on,
                            est,
                            started,
                            ended: t0.elapsed(),
                            staged,
                            result,
                        });
                    });
                }
                if sched.finished() {
                    break;
                }
                // a watched machine's room changes with no job ending, so
                // the loop also wakes on its readings
                let mut d = if executors.iter().any(|e| e.watch.is_some()) {
                    match rx.recv_timeout(SPARE_TICK) {
                        Ok(d) => d,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(e) => panic!("job threads gone: {e}"),
                    }
                } else {
                    assert!(
                        sched.running() > 0,
                        "scheduler admitted nothing and nothing runs"
                    );
                    rx.recv().expect("a running job reports back")
                };
                running[d.on.ix()].remove(&d.node);
                let n = plan.node(d.node);
                let exec = &executors[d.on.ix()];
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
                    for e in find_lost(executors, &sched) {
                        total += lose(e, &mut sched, executors, &holdings, plan, drvs, t0);
                        report.lost.push(executors[e.ix()].name.clone());
                    }
                    if attempts[d.node.ix()] < MAX_ATTEMPTS {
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
                        &format!("copy:{}", exec.host),
                        d.staged.copied_bytes,
                        d.staged.took,
                    );
                }
                match &d.result {
                    Ok(used) => {
                        let built = wall.saturating_sub(d.staged.took);
                        match (&n.class, job_kind(&n.class)) {
                            (Class::Prefetch { .. }, _) => {
                                if let Some(bytes) = used.io_bytes {
                                    history.record_substitute(&exec.host, bytes, wall);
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
                            (
                                Class::Fetch { drv, .. } | Class::Build { drv, .. },
                                Some(kind),
                            ) => {
                                // History is kept in the seconds of a
                                // speed-1.0 machine, which is what every
                                // estimate is and what the placer scales by a
                                // host's speed. Recording raw times would let
                                // whichever host ran a job first define its
                                // cost, and every speed is measured against
                                // that.
                                let speed = history.speed(&exec.host).unwrap_or(1.0);
                                if let Source::Learned(tier) = d.est.source
                                    && tier.is_own()
                                {
                                    history.record_speed(&exec.host, built, d.est.duration);
                                }
                                let subject = Subject {
                                    kind,
                                    system: &n.system,
                                    pname: &n.pname,
                                    shape: n.shape,
                                };
                                history.record_job(
                                    &subject,
                                    &Measured {
                                        wall: built.div_f64(speed),
                                        cpu: used.cpu.map(|c| c.div_f64(speed)),
                                        ..*used
                                    },
                                );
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
                                        (&holdings, &sources, &substitutable);
                                    s.spawn(move || {
                                        if let Err(e) =
                                            stage::stage(sources, home, &outs, substitutable, holdings)
                                        {
                                            // the consumer's own staging tries again
                                            eprintln!("triskaidekaphile: copying outputs home early: {e}");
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
                            exec.name,
                            e.message()
                        );
                        report.failed.push((n.class.name().to_string(), e.message().to_string()));
                    }
                }
                report.trace.push(TraceEntry {
                    name: n.class.name().to_string(),
                    pname: n.pname.clone(),
                    class: n.class.label(),
                    executor: exec.name.clone(),
                    start_s: d.started.as_secs_f64(),
                    end_s: d.ended.as_secs_f64(),
                    stage_s: d.staged.took.as_secs_f64(),
                    staged_paths: d.staged.copied + d.staged.substituted,
                    cpu_s: d
                        .result
                        .as_ref()
                        .ok()
                        .and_then(|u| u.cpu)
                        .map(|c| c.as_secs_f64()),
                    peak_mem_mb: d
                        .result
                        .as_ref()
                        .ok()
                        .and_then(|u| u.peak_mem)
                        .map(|b| b as f64 / (1u64 << 20) as f64),
                    io_mb: d
                        .result
                        .as_ref()
                        .ok()
                        .and_then(|u| u.io_bytes)
                        .map(|b| b as f64 / (1u64 << 20) as f64),
                    io_ops: d.result.as_ref().ok().and_then(|u| u.io_ops),
                    charge_cpu_milli: d.est.charge.cpu_milli,
                    charge_mem_mb: d.est.charge.mem_mb,
                    expected_s: d.est.duration.as_secs_f64(),
                    ok,
                });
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
        report.wall = t0.elapsed();
        report
    }
}
