//! A run as data, for replaying it (`docs/research/simulator.md`): the plan
//! with its edges, the executors as the run saw them, which history it
//! read, every decision in order, and every job.
//!
//! The same document goes to `--trace` and to the state directory's
//! `runs/*.json`. Version 1 was `--trace`'s bare array of jobs.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Serialize;

use crate::cost::{Estimate, Lane, Resources};
use crate::executor::{Profile, Role};
use crate::load::Reading;
use crate::place::Terms;
use crate::plan::{Class, NodeId, Plan};
use crate::run::TraceEntry;
use crate::sched::ExecutorId;
use crate::stage::Holdings;
use crate::store::path::StorePath;

pub const VERSION: u32 = 2;

#[derive(Debug, Serialize)]
pub struct Record<'a> {
    pub version: u32,
    pub plan: &'a PlanRecord,
    pub executors: &'a [ExecutorRecord],
    /// sha256 of the history file as the run read it; `None` without one.
    pub history_sha256: Option<&'a str>,
    pub events: &'a [Event],
    pub jobs: &'a [TraceEntry],
}

/// The plan as it stood when the run ended: a stream's growths are in it,
/// and `Event`s say when each came.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PlanRecord {
    pub nodes: Vec<NodeRecord>,
    /// Nodes that make one of the plan's root outputs.
    pub roots: Vec<u32>,
    pub already_valid: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeRecord {
    pub id: u32,
    pub class: &'static str,
    pub name: String,
    pub pname: String,
    pub role: Option<String>,
    pub drv: Option<String>,
    pub shape: Option<String>,
    pub system: String,
    pub features: Vec<String>,
    pub parallel: bool,
    pub prefer_local: bool,
    pub deps: Vec<u32>,
    pub download_bytes: u64,
    pub nar_bytes: u64,
    pub file_bytes: u64,
    /// `None` where the run had one executor and never worked it out.
    pub need: Option<Need>,
}

/// What a build elsewhere would have to receive (`run::need_of`).
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Need {
    pub paths: usize,
    /// Of the paths some store reported a size for.
    pub bytes: u64,
    /// Paths no store reported a size for.
    pub unknown: usize,
}

impl PlanRecord {
    pub fn of(
        plan: &Plan,
        need: &mut dyn FnMut(NodeId) -> Option<std::sync::Arc<BTreeSet<StorePath>>>,
        outputs: &dyn Fn(NodeId) -> Vec<StorePath>,
        holdings: &Holdings,
    ) -> PlanRecord {
        let root_outputs: BTreeSet<&StorePath> = plan.root_outputs.iter().collect();
        let mut roots = Vec::new();
        let nodes = plan
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let id = NodeId(i as u32);
                if outputs(id).iter().any(|p| root_outputs.contains(p)) {
                    roots.push(id.0);
                }
                let need = need(id).map(|need| {
                    let sizes: Vec<Option<u64>> =
                        need.iter().map(|p| holdings.nar_size(p)).collect();
                    Need {
                        paths: need.len(),
                        bytes: sizes.iter().flatten().sum(),
                        unknown: sizes.iter().filter(|s| s.is_none()).count(),
                    }
                });
                let (download_bytes, nar_bytes, file_bytes) = match &n.class {
                    Class::Substitute {
                        download_bytes,
                        nar_bytes,
                        ..
                    } => (*download_bytes, *nar_bytes, 0),
                    Class::Prefetch { file_bytes, .. } => (0, 0, *file_bytes),
                    Class::Fetch { .. } | Class::Build { .. } => (0, 0, 0),
                };
                NodeRecord {
                    id: id.0,
                    class: n.class.label(),
                    name: n.class.name().to_string(),
                    pname: n.pname.clone(),
                    role: n.role.as_ref().map(|r| r.to_string()),
                    drv: n.class.drv().map(|d| d.to_string()),
                    shape: n.shape.map(|s| s.to_string()),
                    system: n.system.clone(),
                    features: n.features.iter().cloned().collect(),
                    parallel: n.parallel,
                    prefer_local: n.prefer_local,
                    deps: n.deps.iter().map(|d| d.0).collect(),
                    download_bytes,
                    nar_bytes,
                    file_bytes,
                    need,
                }
            })
            .collect();
        PlanRecord {
            nodes,
            roots,
            already_valid: plan.already_valid,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutorRecord {
    pub name: String,
    pub host: String,
    pub cap: Cap,
    pub physical_cores: u32,
    pub speed: f64,
    pub role: &'static str,
    pub systems: Vec<String>,
    pub features: Vec<String>,
    /// Answered before the run began; one that did not was planned for
    /// from memory, and a `join` event says when it came.
    pub reached: bool,
    /// Has a load sampler, whose readings are `reading` events.
    pub watched: bool,
}

impl ExecutorRecord {
    pub fn of(e: &Profile, reached: bool, watched: bool) -> ExecutorRecord {
        ExecutorRecord {
            name: e.name.clone(),
            host: e.host.clone(),
            cap: e.cap.into(),
            physical_cores: e.physical_cores,
            speed: e.speed,
            role: match e.role {
                Role::Dedicated => "dedicated",
                Role::Spare => "spare",
            },
            systems: e.platform.systems.iter().cloned().collect(),
            features: e.platform.features.iter().cloned().collect(),
            reached,
            watched,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Cap {
    pub cpu_milli: u32,
    pub mem_mb: u32,
    pub net_slots: u32,
    pub disk_iops: u32,
}

impl From<Resources> for Cap {
    fn from(r: Resources) -> Cap {
        Cap {
            cpu_milli: r.cpu_milli,
            mem_mb: r.mem_mb,
            net_slots: r.net_slots,
            disk_iops: r.disk_iops,
        }
    }
}

/// One decision, or one thing the run learned of the world, at `t` seconds
/// from the run's start.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Event {
    pub t: f64,
    #[serde(flatten)]
    pub what: What,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum What {
    /// The placer put a ready job on `on`; `terms` are every machine it
    /// weighed, empty for network work, which always goes home.
    Place {
        node: u32,
        on: usize,
        terms: Vec<Term>,
    },
    /// A run handed to its executor: staging, then the build.
    Start {
        node: u32,
        on: usize,
        ticket: u64,
        raced: bool,
        /// What the build was told it may use (`Options::cores`).
        cores: u64,
        est: Est,
        /// MiB of its machine's RAM dir it was given for its build dir;
        /// none on disk (`crate::scratch`).
        #[serde(skip_serializing_if = "Option::is_none")]
        ram_mb: Option<u32>,
    },
    /// A second run of a running job: a straggler's (`hedge: false`) or
    /// the critical path's head's.
    Race {
        node: u32,
        on: usize,
        hedge: bool,
        /// What its best run was expected to still need, in seconds.
        best_left: f64,
        here: f64,
    },
    /// A watched machine's sampler read something new.
    Reading {
        on: usize,
        owner_cpu_milli: u32,
        build_cpu_milli: u32,
        build_mem_mb: u32,
        nah: bool,
    },
    /// A machine away at the start, or lost, answered and takes work.
    Join { on: usize, came_back: bool },
    /// A machine stopped answering; `reopened` finished jobs run again.
    Lose { on: usize, reopened: Vec<u32> },
    /// The evaluator handed over nodes `first..first + nodes`.
    Growth { first: u32, nodes: u32 },
    /// The evaluation ended; these nodes no root needs.
    Unwanted { nodes: u32 },
    /// No machine that is up can build it.
    Nowhere { node: u32 },
    /// Cut because the machine's owner said no.
    Withdraw {
        node: u32,
        on: usize,
        ticket: u64,
        elsewhere: bool,
    },
    /// A run ended, the job's own outcome aside: `Done` says that.
    Ended {
        node: u32,
        on: usize,
        ticket: u64,
        ended: Ending,
    },
    /// A run stopped because another run of its job finished first.
    Stop {
        node: u32,
        on: usize,
        ticket: u64,
        winner: usize,
    },
    /// A job lost with its connection goes back to be placed again.
    Requeue { node: u32, attempt: u32 },
    /// The job is over.
    Done { node: u32, ok: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    Ok,
    Failed,
    Lost,
    /// Cut by its job's other run finishing, after it had been released.
    Cancelled,
    /// Failed or lost while another run of its job went on.
    Dropped,
}

/// One machine the placer weighed, in seconds on that machine.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Term {
    pub on: usize,
    /// `None`: no running job's end makes room.
    pub wait: Option<f64>,
    pub ship: f64,
    pub run: f64,
    pub harm: f64,
    pub slack: f64,
    pub risk: f64,
    pub fits: bool,
}

impl Term {
    pub fn of(on: ExecutorId, t: &Terms) -> Term {
        Term {
            on: on.ix(),
            wait: (t.wait < Duration::MAX / 8).then_some(t.wait.as_secs_f64()),
            ship: t.ship.as_secs_f64(),
            run: t.run.as_secs_f64(),
            harm: t.harm.as_secs_f64(),
            slack: t.slack.as_secs_f64(),
            risk: t.risk(),
            fits: t.fits,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Est {
    pub duration: f64,
    pub cpu_milli: u32,
    pub mem_mb: u32,
    pub lane: &'static str,
    pub source: &'static str,
}

impl From<&Estimate> for Est {
    fn from(e: &Estimate) -> Est {
        Est {
            duration: e.duration.as_secs_f64(),
            cpu_milli: e.charge.cpu_milli,
            mem_mb: e.charge.mem_mb,
            lane: lane(e.lane),
            source: e.source.label(),
        }
    }
}

pub fn lane(l: Lane) -> &'static str {
    match l {
        Lane::Net => "net",
        Lane::Cpu => "cpu",
    }
}

impl What {
    pub fn reading(on: ExecutorId, r: &Reading) -> What {
        What::Reading {
            on: on.ix(),
            owner_cpu_milli: r.owner_cpu_milli,
            build_cpu_milli: r.build_cpu_milli,
            build_mem_mb: r.build_mem_mb,
            nah: r.nah,
        }
    }
}

/// The run's decisions as they are made.
#[derive(Debug, Default)]
pub struct Log {
    pub events: Vec<Event>,
    /// Per executor, the last reading logged, so only changes are.
    last_reading: BTreeMap<usize, Reading>,
}

impl Log {
    pub fn push(&mut self, t: Duration, what: What) {
        self.events.push(Event {
            t: t.as_secs_f64(),
            what,
        });
    }

    /// Logs `r` unless it is what `on` last read.
    pub fn reading(&mut self, t: Duration, on: ExecutorId, r: Reading) {
        if self.last_reading.insert(on.ix(), r) != Some(r) {
            self.push(t, What::reading(on, &r));
        }
    }
}

/// The history file as the run read it: the record names it by digest,
/// and a live run keeps a copy (`telemetry`).
pub struct HistoryRead {
    pub sha256: String,
    pub bytes: Vec<u8>,
}

impl HistoryRead {
    pub fn of(bytes: Vec<u8>) -> HistoryRead {
        HistoryRead {
            sha256: sha256(&bytes),
            bytes,
        }
    }
}

impl crate::run::Report {
    pub fn record<'a>(&'a self, history: Option<&'a HistoryRead>) -> Record<'a> {
        Record {
            version: VERSION,
            plan: &self.plan,
            executors: &self.executors,
            history_sha256: history.map(|h| h.sha256.as_str()),
            events: &self.events,
            jobs: &self.trace,
        }
    }
}

/// Lower-case hex sha256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_is_its_time_and_kind_beside_its_fields() {
        let e = Event {
            t: 1.5,
            what: What::Join {
                on: 2,
                came_back: true,
            },
        };
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            serde_json::json!({ "t": 1.5, "kind": "join", "on": 2, "came_back": true })
        );
    }

    #[test]
    fn a_reading_is_logged_when_it_changes() {
        let r = Reading {
            owner_cpu_milli: 300,
            build_cpu_milli: 0,
            build_mem_mb: 9000,
            nah: false,
        };
        let (a, b) = (ExecutorId::from_ix(0), ExecutorId::from_ix(1));
        let mut log = Log::default();
        log.reading(Duration::from_secs(5), a, r);
        log.reading(Duration::from_secs(10), a, r);
        log.reading(Duration::from_secs(10), b, r);
        log.reading(Duration::from_secs(15), a, Reading { nah: true, ..r });
        let at: Vec<(f64, &What)> = log.events.iter().map(|e| (e.t, &e.what)).collect();
        assert_eq!(
            at,
            [
                (5.0, &What::reading(a, &r)),
                (10.0, &What::reading(b, &r)),
                (15.0, &What::reading(a, &Reading { nah: true, ..r })),
            ]
        );
    }
}
