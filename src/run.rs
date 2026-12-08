//! Drives the scheduler against real executors: each admitted job stages its
//! inputs on its executor, then is one `BuildPathsWithResults` on a pooled
//! connection, on its own thread.
//!
//! The daemon is asked for one node at a time, and only once that node's
//! inputs are valid, so the ordering is vanalles's and the daemon never
//! discovers work on its own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::cost::{Estimate, Lane, Resources, Source};
use crate::executor::Executor;
use crate::history::{History, JobKind, Measured, Subject, Tier};
use crate::place::{NodeInputs, Placer};
use crate::plan::{Class, NodeId, Plan, Via};
use crate::prefetch::{NarCache, NarInfo};
use crate::sched::{Admission, ExecutorId, Outcome, Scheduler, State};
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
}

struct Done {
    node: NodeId,
    on: ExecutorId,
    est: Estimate,
    started: Duration,
    ended: Duration,
    staged: Staged,
    /// What the job used, `wall` left for the caller.
    result: Result<Measured, String>,
}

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
        // not the daemon's: vanalles downloads it (`crate::prefetch`)
        Class::Prefetch { .. } => Vec::new(),
        Class::Fetch { drv, wanted } | Class::Build { drv, wanted } => vec![DerivedPath::Built {
            drv: drv.clone(),
            outputs: wanted.clone(),
        }],
    }
}

fn build(exec: &Executor, opts: &Options, req: &[DerivedPath]) -> Result<Measured, String> {
    let mut c = exec.checkout_with(Some(opts)).map_err(|e| e.to_string())?;
    let run = |c: &mut worker::Connection| -> worker::Result<Result<Measured, String>> {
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
                return Ok(Err(format!("{:?}: {}", r.status, r.msg)));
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
            Err(e.to_string())
        }
        Err(e) => Err(e.to_string()),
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
    pub estimates: &'a [Vec<Estimate>],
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
            rank,
            quiet,
            prefetch,
        } = self;
        let prefetch = prefetch.as_ref();
        let caps: Vec<_> = executors.iter().map(|e| e.cap).collect();
        let mut sched = Scheduler::new(plan, rank, &caps);
        let holdings = Mutex::new(Holdings::new(executors.len()));
        let sources = Sources { executors, local };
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
        let est = |n: NodeId, e: ExecutorId| estimates[e.ix()][n.ix()];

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
                Err(err) => eprintln!("vanalles: asking the local daemon for path sizes: {err}"),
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
                    Err(err) => eprintln!("vanalles: asking {} what it holds: {err}", e.name),
                }
            }
        }

        let t0 = Instant::now();
        let (tx, rx) = mpsc::channel::<Done>();
        let mut report = Report::default();
        let total = plan.nodes.len();
        let mut finished = 0usize;
        let mut running: Vec<BTreeMap<NodeId, (Duration, Resources)>> =
            vec![BTreeMap::new(); executors.len()];

        thread::scope(|s| {
            while !sched.finished() {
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
                for Admission { node, on, est } in admitted {
                    let exec = &executors[on.ix()];
                    let n = plan.node(node);
                    let mut opts = Options {
                        // the limit is the machine, the charge is the request
                        cores: u64::from(exec.cap.cpu_milli / 1000),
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
                    running[on.ix()].insert(node, (t0.elapsed() + est.duration, est.charge));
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
                                .map_err(|e| format!("prefetch: {e}"));
                            (Staged::default(), r)
                        } else {
                            match stage::stage(sources, on, &need, substitutable, holdings) {
                                Ok(st) => (st, build(exec, &opts, &req)),
                                Err(e) => (Staged::default(), Err(format!("staging inputs: {e}"))),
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
                assert!(
                    sched.running() > 0,
                    "scheduler admitted nothing and nothing runs"
                );
                let d = rx.recv().expect("a running job reports back");
                running[d.on.ix()].remove(&d.node);
                let n = plan.node(d.node);
                let exec = &executors[d.on.ix()];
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
                                Class::Fetch { drv, wanted } | Class::Build { drv, wanted },
                                Some(kind),
                            ) => {
                                // only a pname's own history says how fast
                                // this host is; a shape's is a cohort average
                                if d.est.source == Source::Learned(Tier::Pname) {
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
                                        wall: built,
                                        ..*used
                                    },
                                );
                                let outs = wanted
                                    .iter()
                                    .filter_map(|o| drvs[drv].outputs.path(o).cloned());
                                holdings.lock().expect("holdings").mark(d.on, outs);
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
                            "[{:7.1}s] FAIL  {} {} on {}: {e}",
                            d.ended.as_secs_f64(),
                            n.class.label(),
                            n.class.name(),
                            exec.name
                        );
                        report.failed.push((n.class.name().to_string(), e.clone()));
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
            }
        });

        if report.failed.is_empty() && executors.len() > 1 {
            let roots: BTreeSet<StorePath> = plan.root_outputs.iter().cloned().collect();
            let home = ExecutorId::from_ix(0);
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
