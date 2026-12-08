//! Drives the scheduler against real executors: each admitted job is one
//! `BuildPathsWithResults` on a pooled connection, on its own thread.
//!
//! The daemon is asked for one node at a time, and only once that node's
//! inputs are valid, so the ordering is vanalles's and the daemon never
//! discovers work on its own.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::cost::{Estimate, Lane};
use crate::executor::Executor;
use crate::history::{History, JobKind};
use crate::plan::{Class, NodeId, Plan};
use crate::sched::{Admission, ExecutorId, ExecutorView, Placement, Scheduler};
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
    pub cpu_s: Option<f64>,
    pub charge_cpu_milli: u32,
    pub expected_s: f64,
    pub ok: bool,
}

#[derive(Debug, Default)]
pub struct Report {
    pub trace: Vec<TraceEntry>,
    pub failed: Vec<(String, String)>,
    pub skipped: usize,
    pub wall: Duration,
}

struct Done {
    node: NodeId,
    on: ExecutorId,
    est: Estimate,
    started: Duration,
    ended: Duration,
    result: Result<Option<Duration>, String>,
}

fn job_kind(class: &Class) -> Option<JobKind> {
    match class {
        Class::Substitute { .. } => None,
        Class::Fetch { .. } => Some(JobKind::Fetch),
        Class::Build { .. } => Some(JobKind::Build),
    }
}

/// What to ask the daemon for one node.
fn request(plan: &Plan, node: NodeId) -> Vec<DerivedPath> {
    let n = plan.node(node);
    match &n.class {
        Class::Substitute { path, .. } => vec![DerivedPath::Opaque(path.clone())],
        Class::Fetch { drv, wanted } | Class::Build { drv, wanted } => vec![DerivedPath::Built {
            drv: drv.clone(),
            outputs: wanted.clone(),
        }],
    }
}

fn execute(
    exec: &Executor,
    opts: &Options,
    req: &[DerivedPath],
) -> Result<Option<Duration>, String> {
    let mut c = exec.checkout().map_err(|e| e.to_string())?;
    let run = |c: &mut worker::Connection| -> worker::Result<Result<Option<Duration>, String>> {
        c.set_options(opts)?;
        let before = c.children_cpu();
        let results = c.build_paths(req)?;
        // the daemon's own figure needs cgroups; the worker's reaped-children
        // time is the fallback (worker::procfs)
        let mut cpu = match (before, c.children_cpu()) {
            (Some(b), Some(a)) => Some(a.saturating_sub(b)),
            _ => None,
        };
        for r in &results {
            if !r.status.success() {
                return Ok(Err(format!("{:?}: {}", r.status, r.msg)));
            }
            cpu = r.cpu.or(cpu);
        }
        Ok(Ok(cpu))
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

pub struct Driver<'a> {
    pub plan: &'a Plan,
    pub executors: &'a [Executor],
    pub history: &'a mut History,
    pub estimate: &'a dyn Fn(NodeId, ExecutorId) -> Estimate,
    pub place: &'a mut dyn FnMut(NodeId, &[ExecutorView]) -> Placement,
    pub rank: Vec<Duration>,
    pub quiet: bool,
}

impl Driver<'_> {
    pub fn run(self) -> Report {
        let Driver {
            plan,
            executors,
            history,
            place,
            rank,
            quiet,
            ..
        } = self;
        let caps: Vec<_> = executors.iter().map(|e| e.cap).collect();
        let mut sched = Scheduler::new(plan, rank, &caps);
        let t0 = Instant::now();
        let (tx, rx) = mpsc::channel::<Done>();
        let mut report = Report::default();
        let total = plan.nodes.len();
        let mut finished = 0usize;

        thread::scope(|s| {
            while !sched.finished() {
                for Admission { node, on, est } in sched.admit(&mut *place) {
                    let exec = &executors[on.ix()];
                    let n = plan.node(node);
                    let opts = Options {
                        // the limit is the machine, the charge is the request
                        cores: u64::from(exec.cap.cpu_milli / 1000),
                        ..Options::default()
                    };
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
                    let req = request(plan, node);
                    let tx = tx.clone();
                    s.spawn(move || {
                        let started = t0.elapsed();
                        let result = execute(exec, &opts, &req);
                        let _ = tx.send(Done {
                            node,
                            on,
                            est,
                            started,
                            ended: t0.elapsed(),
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
                let n = plan.node(d.node);
                let exec = &executors[d.on.ix()];
                let wall = d.ended - d.started;
                let ok = d.result.is_ok();
                finished += 1;
                match &d.result {
                    Ok(cpu) => {
                        match (&n.class, job_kind(&n.class)) {
                            (Class::Substitute { download_bytes, .. }, _) => {
                                history.record_substitute(&exec.name, *download_bytes, wall)
                            }
                            (_, Some(kind)) => {
                                history.record_job(kind, &n.pname, &n.system, wall, *cpu)
                            }
                            _ => {}
                        }
                        if !quiet {
                            eprintln!(
                                "[{:7.1}s] done  {:<10} {} in {:.1}s (expected {:.1}s) [{finished}/{total}]",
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
                            "[{:7.1}s] FAIL  {} {}: {e}",
                            d.ended.as_secs_f64(),
                            n.class.label(),
                            n.class.name()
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
                    cpu_s: d
                        .result
                        .as_ref()
                        .ok()
                        .copied()
                        .flatten()
                        .map(|c| c.as_secs_f64()),
                    charge_cpu_milli: d.est.charge.cpu_milli,
                    expected_s: d.est.duration.as_secs_f64(),
                    ok,
                });
                sched.complete(d.node, ok);
            }
        });
        report.skipped = (0..plan.nodes.len())
            .filter(|&i| {
                sched.state(NodeId(i as u32))
                    == crate::sched::State::Done(crate::sched::Outcome::Skipped)
            })
            .count();
        report.wall = t0.elapsed();
        report
    }
}
