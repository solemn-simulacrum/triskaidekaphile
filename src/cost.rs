//! What a job is expected to take, and from which budget.
//!
//! A job asks for a resource vector, as a Kubernetes pod requests cpu and
//! memory. The request starts pessimistic and is learned from history: a
//! build's cpu request becomes its measured average parallelism. The limit
//! is the machine: a build is always told it may use every core
//! (`NIX_BUILD_CORES`), because a request learned while capped at N cores
//! could never grow past N.

use std::collections::BTreeMap;
use std::ops::{Add, Sub};
use std::time::Duration;

use crate::history::{Comparison, History, JobKind, Sample, Subject, Tier};
use crate::plan::{Class, Node, NodeId, Plan, Via};

/// Which budget a job is charged to. Network work (substitutes, and fetches
/// that are not CPU-bound) holds a network slot and no cpu; CPU work holds
/// cpu and no slot. Memory is charged in both. This is what lets 500
/// downloads run under one big compile instead of behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Net,
    Cpu,
}

/// A point in the resource space every executor has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Resources {
    pub cpu_milli: u32,
    pub mem_mb: u32,
    pub net_slots: u32,
    /// Block-layer operations per second. On a spinning disk this, not
    /// bandwidth, is what runs out: a crate unpack build moves about a
    /// megabyte but issues about 30 operations a second, and 27 of them at
    /// once slowed everything on the disk (docs/explanation/history.md).
    pub disk_iops: u32,
}

impl Resources {
    /// True when `self` more fits under `cap` in every dimension.
    pub fn fits(self, used: Resources, cap: Resources) -> bool {
        used.cpu_milli + self.cpu_milli <= cap.cpu_milli
            && used.mem_mb + self.mem_mb <= cap.mem_mb
            && used.net_slots + self.net_slots <= cap.net_slots
            && used.disk_iops + self.disk_iops <= cap.disk_iops
    }

    /// What is left of `self` after `o`, none where `o` is more: a spare
    /// machine's room can drop below what already runs there.
    pub fn saturating_sub(self, o: Resources) -> Resources {
        Resources {
            cpu_milli: self.cpu_milli.saturating_sub(o.cpu_milli),
            mem_mb: self.mem_mb.saturating_sub(o.mem_mb),
            net_slots: self.net_slots.saturating_sub(o.net_slots),
            disk_iops: self.disk_iops.saturating_sub(o.disk_iops),
        }
    }

    /// No request may exceed the machine, or it would never be admitted.
    pub fn clamp_to(self, cap: Resources) -> Resources {
        Resources {
            cpu_milli: self.cpu_milli.min(cap.cpu_milli),
            mem_mb: self.mem_mb.min(cap.mem_mb),
            net_slots: self.net_slots.min(cap.net_slots),
            disk_iops: self.disk_iops.min(cap.disk_iops),
        }
    }
}

impl Add for Resources {
    type Output = Resources;
    fn add(self, o: Resources) -> Resources {
        Resources {
            cpu_milli: self.cpu_milli + o.cpu_milli,
            mem_mb: self.mem_mb + o.mem_mb,
            net_slots: self.net_slots + o.net_slots,
            disk_iops: self.disk_iops + o.disk_iops,
        }
    }
}

impl Sub for Resources {
    type Output = Resources;
    fn sub(self, o: Resources) -> Resources {
        Resources {
            cpu_milli: self.cpu_milli - o.cpu_milli,
            mem_mb: self.mem_mb - o.mem_mb,
            net_slots: self.net_slots - o.net_slots,
            disk_iops: self.disk_iops - o.disk_iops,
        }
    }
}

/// Where a number came from, for the plan printout and for judging the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Prior,
    /// A build never seen, charged as the median build of this history
    /// (`History::typical_build`).
    Typical,
    /// A substitute's duration from the host's measured bandwidth.
    Link,
    /// From past jobs, found under this tier of key.
    Learned(Tier),
    /// From past jobs on this very host, found under this tier of key.
    OnHost(Tier),
    /// From past jobs on another host, scaled by how the two compare.
    Peer(Tier),
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Prior => "prior",
            Source::Typical => "typical",
            Source::Link => "link",
            Source::Learned(Tier::Exact) => "learned:exact",
            Source::Learned(Tier::Pname) => "learned:pname",
            Source::Learned(Tier::Shape) => "learned:shape",
            Source::OnHost(Tier::Exact) => "here:exact",
            Source::OnHost(Tier::Pname) => "here:pname",
            Source::OnHost(Tier::Shape) => "here:shape",
            Source::Peer(Tier::Exact) => "peer:exact",
            Source::Peer(Tier::Pname) => "peer:pname",
            Source::Peer(Tier::Shape) => "peer:shape",
        }
    }

    /// How many times its estimate a job may take, for where the estimate
    /// came from, when it is weighed against another machine's.
    ///
    /// The placer takes the cheapest of several estimates, and the
    /// cheapest of several guesses is most often the one that guessed low.
    /// Every bad pick of the day's bench sets was a machine that had never
    /// built the package beating one that had: ncurses on luna from a
    /// peer's record at 57, 63 and 56 s, taking 182, 128 and 91 s, and on
    /// Callisto from the shared record at 60 s, taking 136 s, while
    /// saturn's own record said 75 s and it took 72-81 s. 2x is about the
    /// median of those misses. Only the weighing changes: a job with slack
    /// still goes to an untried machine when even twice its estimate fits
    /// in the slack, so machines still learn new packages.
    pub fn doubt(self) -> f64 {
        match self {
            Source::OnHost(_) | Source::Link => 1.0,
            Source::Peer(_) => 1.5,
            Source::Learned(_) | Source::Typical | Source::Prior => 2.0,
        }
    }
}

/// How much faster than elsewhere a build is assumed to go on a machine
/// that never ran it, at most. luna's spinning, shared build disk made
/// configure-heavy builds 3-4x slower than on Callisto's SSD.
const UNTRIED_BEST: f64 = 4.0;

/// An executor as the estimates see it.
#[derive(Debug, Clone, Copy)]
pub struct Seat<'a> {
    /// Its link name, which keys its bandwidth and its own history.
    pub host: &'a str,
    pub cap: Resources,
    /// Its probed speed: seconds here per speed-1.0 second.
    pub speed: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    pub lane: Lane,
    /// What the job is charged while it runs, already clamped to the machine.
    pub charge: Resources,
    pub duration: Duration,
    pub source: Source,
}

/// The priors. Each is a guess on the slow side, so a cold run oversizes
/// jobs (less overlap) rather than oversubscribing the machine.
pub mod prior {
    use std::time::Duration;
    pub const BUILD: Duration = Duration::from_secs(60);
    pub const TINY_BUILD: Duration = Duration::from_secs(1);
    pub const FETCH: Duration = Duration::from_secs(10);
    /// Fixed cost of a substitute: narinfo, connection, registration.
    pub const SUBSTITUTE_BASE: Duration = Duration::from_millis(300);
    pub const LINK_BYTES_PER_S: f64 = 25e6;
    /// NAR bytes per second the daemon unpacks into the store: decompress,
    /// hash, write. CPU-bound in the daemon on luna's spinning disk, at
    /// 20-36 MB/s for llvm and rustc; flash and a faster CPU do more.
    pub const UNPACK_BYTES_PER_S_HDD: f64 = 30e6;
    pub const UNPACK_BYTES_PER_S: f64 = 150e6;
    /// Memory is not measured yet (docs/explanation/measurement.md), so a
    /// build's memory follows its cpu request: a GiB per core, the usual
    /// rule of thumb for compiles. A flat 2 GiB per build capped the
    /// crate unpack builds (0.27 cores each) at twelve at once on the bench
    /// (docs/explanation/history.md). Remove once peak memory is learned.
    pub const MEM_MB_PER_CORE: u32 = 1024;
    pub const SMALL_MEM_MB: u32 = 256;
    /// Disk operations per second, before any are measured. A substitute
    /// writes its NAR into the store; a fetch writes one file.
    pub const SUBSTITUTE_IOPS: u32 = 20;
    pub const FETCH_IOPS: u32 = 5;
    pub const BUILD_IOPS: u32 = 30;
    pub const PARALLEL_BUILD_IOPS: u32 = 150;
    pub const TINY_BUILD_IOPS: u32 = 10;
    /// A fetch averaging more than half a core goes to the cpu lane.
    pub const FETCH_CPU_LANE_CORES: f64 = 0.5;
}

/// Every node's cost on every executor, each given by its link name and
/// capacity. The typical build is worked out once per system, not once per
/// node: it walks the whole history.
pub fn estimate_all(plan: &Plan, h: &History, executors: &[Seat]) -> Vec<Vec<Estimate>> {
    let mut typical: BTreeMap<&str, Option<(f64, Duration)>> = BTreeMap::new();
    for n in &plan.nodes {
        typical
            .entry(n.system.as_str())
            .or_insert_with(|| h.typical_build(&n.system));
    }
    executors
        .iter()
        .map(|seat| {
            let peers: Vec<(&str, Comparison)> = h
                .hosts()
                .into_iter()
                .filter(|&a| a != seat.host)
                .filter_map(|a| Some((a, h.compare(seat.host, a)?)))
                .collect();
            plan.nodes
                .iter()
                .map(|n| estimate_with(n, h, typical[n.system.as_str()], seat, &peers))
                .collect()
        })
        .collect()
}

/// The cost of `node` on a machine with capacity `cap`. `link` names the
/// executor whose measured bandwidth applies to a substitute.
pub fn estimate(node: &Node, h: &History, link: &str, cap: Resources) -> Estimate {
    let seat = Seat {
        host: link,
        cap,
        speed: 1.0,
    };
    estimate_with(node, h, h.typical_build(&node.system), &seat, &[])
}

/// Durations are in speed-1.0 seconds, as everywhere: the placer scales
/// them by the host's speed. A host's own record is divided by its speed
/// here so that scaling gives back exactly what it measured.
/// `peers` are the other hosts with records, and how long builds take on
/// this one against each (`History::compare`).
fn estimate_with(
    node: &Node,
    h: &History,
    typical: Option<(f64, Duration)>,
    seat: &Seat,
    peers: &[(&str, Comparison)],
) -> Estimate {
    let (link, cap) = (seat.host, seat.cap);
    let all_cores = cap.cpu_milli;
    let est = match &node.class {
        Class::Substitute {
            download_bytes,
            via: Via::Upstream,
            ..
        } => {
            let (bps, source) = link_rate(h, link);
            Estimate {
                lane: Lane::Net,
                charge: Resources {
                    cpu_milli: 0,
                    mem_mb: prior::SMALL_MEM_MB / 2,
                    net_slots: 1,
                    disk_iops: prior::SUBSTITUTE_IOPS,
                },
                duration: prior::SUBSTITUTE_BASE
                    + Duration::from_secs_f64(*download_bytes as f64 / bps),
                source,
            }
        }
        Class::Prefetch { file_bytes, .. } => {
            let (bps, source) = link_rate(h, link);
            Estimate {
                lane: Lane::Net,
                // the file lands in the cache directory, not the store's disk
                charge: Resources {
                    cpu_milli: 0,
                    mem_mb: 64,
                    net_slots: 1,
                    disk_iops: 0,
                },
                duration: prior::SUBSTITUTE_BASE
                    + Duration::from_secs_f64(*file_bytes as f64 / bps),
                source,
            }
        }
        Class::Substitute {
            nar_bytes,
            via: Via::Cache,
            ..
        } => Estimate {
            source: Source::Link,
            // decompress from local disk and unpack into the store
            lane: Lane::Cpu,
            charge: Resources {
                cpu_milli: 500,
                mem_mb: prior::SMALL_MEM_MB / 2,
                net_slots: 0,
                disk_iops: prior::SUBSTITUTE_IOPS,
            },
            duration: Duration::from_millis(100)
                + Duration::from_secs_f64(*nar_bytes as f64 / unpack_rate(h, link, cap)),
        },
        Class::Fetch { .. } => {
            let past = h.job(&subject(node, JobKind::Fetch));
            let cores = h.cores(&subject(node, JobKind::Fetch), link).unwrap_or(0.0);
            let duration = past.map_or(prior::FETCH, |(s, _)| s.wall());
            let source = past.map_or(Source::Prior, |(_, t)| Source::Learned(t));
            let mem_mb = learned_mem(past.map(|(s, _)| s)).unwrap_or(prior::SMALL_MEM_MB);
            let disk_iops = learned_iops(past.map(|(s, _)| s)).unwrap_or(prior::FETCH_IOPS);
            if cores > prior::FETCH_CPU_LANE_CORES {
                Estimate {
                    lane: Lane::Cpu,
                    charge: Resources {
                        cpu_milli: (cores * 1000.0) as u32,
                        mem_mb,
                        net_slots: 0,
                        disk_iops,
                    },
                    duration,
                    source,
                }
            } else {
                Estimate {
                    lane: Lane::Net,
                    charge: Resources {
                        cpu_milli: 0,
                        mem_mb,
                        net_slots: 1,
                        disk_iops,
                    },
                    duration,
                    source,
                }
            }
        }
        Class::Build { .. } => {
            let me = subject(node, JobKind::Build);
            let on_host = h.job_on(&me, link);
            // never built here, but on a host this one compares with: its
            // time there times how the two compare, the quickest such guess
            let via_peer = peers
                .iter()
                .filter_map(|&(a, compared)| {
                    let (s, tier) = h.job_on(&me, a)?;
                    Some((tier, compared.carry(s.wall())))
                })
                .min_by_key(|&(_, d)| d);
            let past = on_host.or_else(|| h.job(&me));
            // from the runs that measured cpu, wherever they ran: a host
            // that reports wall time only (ssh) still gets the build's
            // parallelism, where one core for it packed mixed-1's two
            // ~2,000 s builds onto Callisto together
            let cores = h.cores(&me, link);
            // never below a quarter core: an idle-looking build still needs
            // a slot to make progress
            let charge = |cores: f64| ((cores * 1000.0) as u32).max(250);
            let (cpu_milli, duration, source) = match (past, via_peer) {
                (Some((s, tier)), _) if on_host.is_some() => (
                    charge(cores.unwrap_or(1.0)),
                    s.wall().div_f64(seat.speed),
                    Source::OnHost(tier),
                ),
                (_, Some((tier, here))) => (
                    charge(cores.unwrap_or(1.0)),
                    here.div_f64(seat.speed),
                    Source::Peer(tier),
                ),
                (past, None) => match past {
                    // Never built here: what was learned elsewhere, but no worse
                    // than its cpu work on one busy core. A build that stalled
                    // on another machine's disk (parallelism under 1) is assumed
                    // not to stall here, so an untried machine gets tried, and
                    // its first build puts its own record in place of the guess.
                    // Not more than `UNTRIED_BEST` better than it was, though:
                    // a build can wait on other things than a disk (sleeps in a
                    // test, the network), and leaves that slept 60 s on no cpu
                    // were costed at 0 s on a machine that never ran them.
                    Some((s, tier)) if s.parallelism().is_some_and(|p| p < 1.0) => {
                        let cpu = s.cpu.expect("it has a parallelism");
                        (
                            1000,
                            Duration::from_secs_f64(cpu.total().max(cpu.wall_s() / UNTRIED_BEST)),
                            Source::Learned(tier),
                        )
                    }
                    // a build that reported no cpu time keeps the prior's
                    // request but gets its learned duration
                    Some((s, tier)) => (
                        charge(cores.unwrap_or(if node.parallel {
                            all_cores as f64 / 1000.0
                        } else {
                            1.0
                        })),
                        s.wall(),
                        Source::Learned(tier),
                    ),
                    None if node.prefer_local => (250, prior::TINY_BUILD, Source::Prior),
                    // A build never seen costs what builds here typically do.
                    // Without that, a parallel one asks for the whole machine,
                    // and a cold run builds one at a time per machine where Nix
                    // runs eight, each on every core.
                    None => match typical {
                        Some((cores, wall)) => (
                            ((cores * 1000.0) as u32).clamp(1000, all_cores),
                            wall,
                            Source::Typical,
                        ),
                        None if node.parallel => (all_cores, prior::BUILD, Source::Prior),
                        None => (1000, prior::BUILD, Source::Prior),
                    },
                },
            };
            let mem_mb = learned_mem(past.map(|(s, _)| s)).unwrap_or_else(|| {
                (cpu_milli * prior::MEM_MB_PER_CORE / 1000).max(prior::SMALL_MEM_MB)
            });
            let disk_iops = learned_iops(past.map(|(s, _)| s)).unwrap_or(if node.prefer_local {
                prior::TINY_BUILD_IOPS
            } else if node.parallel {
                prior::PARALLEL_BUILD_IOPS
            } else {
                prior::BUILD_IOPS
            });
            Estimate {
                lane: Lane::Cpu,
                charge: Resources {
                    cpu_milli,
                    mem_mb,
                    net_slots: 0,
                    disk_iops,
                },
                duration,
                source,
            }
        }
    };
    Estimate {
        charge: est.charge.clamp_to(cap),
        ..est
    }
}

/// NAR bytes per second `host` unpacks, measured on imports from the NAR
/// cache, or a prior from its disk.
pub fn unpack_rate(h: &History, host: &str, cap: Resources) -> f64 {
    match h.link(&format!("unpack:{host}")) {
        Some(l) => l.bytes_per_s,
        None if cap.disk_iops <= crate::executor::HDD_IOPS => prior::UNPACK_BYTES_PER_S_HDD,
        None => prior::UNPACK_BYTES_PER_S,
    }
}

/// Bytes per second one download gets on `host`'s link, measured or not.
pub fn download_rate(h: &History, host: &str) -> f64 {
    link_rate(h, host).0
}

fn link_rate(h: &History, link: &str) -> (f64, Source) {
    match h.link(link) {
        Some(l) => (l.bytes_per_s, Source::Link),
        None => (prior::LINK_BYTES_PER_S, Source::Prior),
    }
}

pub fn subject(node: &Node, kind: JobKind) -> Subject<'_> {
    Subject {
        kind,
        system: &node.system,
        pname: &node.pname,
        role: node.role.as_ref(),
        shape: node.shape,
    }
}

/// A measured peak plus a quarter for headroom: a peak is a high-water mark
/// of one run, and the next run may reach a little higher.
fn learned_mem(s: Option<&Sample>) -> Option<u32> {
    let mb = s?.peak_mem_mb?;
    Some(((mb * 1.25) as u32).max(64))
}

/// A measured average rate of disk operations, rounded up.
fn learned_iops(s: Option<&Sample>) -> Option<u32> {
    Some(s?.io_ops_per_s()?.ceil() as u32)
}

/// The longest expected path from each node to a root, the node itself
/// included (the "upward rank" of HEFT). Running the highest rank first is
/// critical-path-first: the chain that bounds the makespan never waits behind
/// work that has slack.
pub fn ranks(plan: &Plan, duration: impl Fn(NodeId) -> Duration) -> Vec<Duration> {
    let n = plan.nodes.len();
    let mut rank = vec![Duration::ZERO; n];
    // Kahn's order from the roots down: a node is ranked once every
    // dependent is
    let mut left: Vec<usize> = plan.nodes.iter().map(|n| n.dependents.len()).collect();
    let mut todo: Vec<usize> = (0..n).filter(|&i| left[i] == 0).collect();
    while let Some(i) = todo.pop() {
        let node = &plan.nodes[i];
        let after = node
            .dependents
            .iter()
            .map(|d| rank[d.ix()])
            .max()
            .unwrap_or_default();
        rank[i] = after + duration(NodeId(i as u32));
        for d in &node.deps {
            left[d.ix()] -= 1;
            if left[d.ix()] == 0 {
                todo.push(d.ix());
            }
        }
    }
    rank
}

/// The chain of nodes behind the highest rank, from first to run to the root.
pub fn critical_path(plan: &Plan, rank: &[Duration]) -> Vec<NodeId> {
    let Some(start) = (0..plan.nodes.len())
        .filter(|&i| plan.nodes[i].deps.is_empty())
        .max_by_key(|&i| rank[i])
    else {
        return Vec::new();
    };
    let mut path = vec![NodeId(start as u32)];
    let mut at = start;
    while let Some(next) = plan.nodes[at]
        .dependents
        .iter()
        .max_by_key(|d| rank[d.ix()])
    {
        path.push(*next);
        at = next.ix();
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{
        plan,
        tests::{FakeStore, Graph},
    };
    use crate::worker::usage::Usage;

    const CAP: Resources = Resources {
        cpu_milli: 8000,
        mem_mb: 16000,
        net_slots: 16,
        disk_iops: 100_000,
    };

    #[test]
    fn admission_needs_room_in_every_dimension() {
        let used = Resources {
            cpu_milli: 7000,
            mem_mb: 1000,
            net_slots: 16,
            disk_iops: 0,
        };
        let small_cpu = Resources {
            cpu_milli: 1000,
            mem_mb: 100,
            net_slots: 0,
            disk_iops: 0,
        };
        let one_slot = Resources {
            cpu_milli: 0,
            mem_mb: 100,
            net_slots: 1,
            disk_iops: 0,
        };
        assert!(small_cpu.fits(used, CAP));
        assert!(!one_slot.fits(used, CAP), "network is full");
        assert!(!(small_cpu + small_cpu).fits(used, CAP), "cpu is full");
    }

    #[test]
    fn a_cold_parallel_build_asks_for_the_machine_and_learns_down() {
        let mut g = Graph::default();
        let d = g.add("big", false, &[]);
        g.drvs.get_mut(&d).unwrap().parallel = true;
        let p = plan(&g.drvs, &[d], &mut FakeStore::default()).unwrap();
        let n = &p.nodes[0];
        let mut h = History::default();
        let cold = estimate(n, &h, "local", CAP);
        assert_eq!(
            (cold.lane, cold.charge.cpu_milli, cold.source),
            (Lane::Cpu, 8000, Source::Prior)
        );
        h.record_job(
            &subject(n, JobKind::Build),
            &crate::history::Measured {
                wall: Duration::from_secs(100),
                usage: Usage::Cgroup(crate::worker::cgroup::Usage {
                    cpu: Duration::from_secs(300),
                    peak_mem: 800 << 20,
                    io_bytes: 0,
                    io_ops: 0,
                }),
                scratch: crate::scratch::Scratch::Disk,
            },
        );
        let warm = estimate(n, &h, "local", CAP);
        assert_eq!(
            (
                warm.charge.cpu_milli,
                warm.charge.mem_mb,
                warm.duration,
                warm.source
            ),
            (
                3000,
                1000,
                Duration::from_secs(100),
                Source::Learned(Tier::Exact)
            )
        );
    }

    #[test]
    fn a_host_predicts_from_its_own_record_and_an_untried_one_from_cpu_work() {
        // gnused on luna's shared spinning disk: 300 s for 75 s of cpu
        let mut g = Graph::default();
        let d = g.add("gnused", false, &[]);
        let p = plan(&g.drvs, &[d], &mut FakeStore::default()).unwrap();
        let n = &p.nodes[0];
        let mut h = History::default();
        let (luna, callisto) = (
            Seat {
                host: "local",
                cap: CAP,
                speed: 0.5,
            },
            Seat {
                host: "callisto",
                cap: CAP,
                speed: 1.0,
            },
        );
        let s = subject(n, JobKind::Build);
        let raw = crate::history::Measured {
            wall: Duration::from_secs(300),
            usage: Usage::daemon_cpu(Duration::from_secs(75)),
            scratch: crate::scratch::Scratch::Disk,
        };
        // as the driver records it: normalized by speed, and raw for the host
        h.record_job(
            &s,
            &crate::history::Measured {
                wall: raw.wall.div_f64(luna.speed),
                usage: raw.usage.per_speed(luna.speed),
                scratch: crate::scratch::Scratch::Disk,
            },
        );
        h.record_job_on(&s, luna.host, &raw);
        let typical = h.typical_build(&n.system);
        let here = estimate_with(n, &h, typical, &luna, &[]);
        assert_eq!(here.source, Source::OnHost(Tier::Exact));
        assert_eq!(here.duration.mul_f64(luna.speed), Duration::from_secs(300));
        // Callisto never built it: 150 s of speed-1.0 cpu on one core, not
        // the 600 s luna's disk made of it
        let there = estimate_with(n, &h, typical, &callisto, &[]);
        assert_eq!(there.source, Source::Learned(Tier::Exact));
        assert_eq!(there.duration, Duration::from_secs(150));
        assert_eq!(there.charge.cpu_milli, 1000);
    }

    #[test]
    fn a_host_that_measures_no_cpu_borrows_the_builds_parallelism_from_elsewhere() {
        // mixed-1: cockatrice used 4.6 cores on luna, where its cgroup is
        // measured. Over ssh Callisto reports wall time only, so its own
        // record had no cpu and the build was charged one core there: both
        // ~2,000 s builds were packed onto Callisto as two one-core jobs.
        let mut g = Graph::default();
        let d = g.add("cockatrice", false, &[]);
        let p = plan(&g.drvs, &[d], &mut FakeStore::default()).unwrap();
        let n = &p.nodes[0];
        let mut h = History::default();
        let s = subject(n, JobKind::Build);
        let on_luna = crate::history::Measured {
            wall: Duration::from_secs(1000),
            usage: Usage::daemon_cpu(Duration::from_secs(4600)),
            scratch: crate::scratch::Scratch::Disk,
        };
        h.record_job(&s, &on_luna);
        h.record_job_on(&s, "local", &on_luna);
        let on_callisto = crate::history::Measured {
            wall: Duration::from_secs(1700),
            usage: Usage::Unmeasured,
            scratch: crate::scratch::Scratch::Disk,
        };
        h.record_job(&s, &on_callisto);
        h.record_job_on(&s, "callisto", &on_callisto);
        let callisto = Seat {
            host: "callisto",
            cap: CAP,
            speed: 1.0,
        };
        let there = estimate_with(n, &h, h.typical_build(&n.system), &callisto, &[]);
        assert_eq!(there.source, Source::OnHost(Tier::Exact));
        assert_eq!(there.duration, Duration::from_secs(1700));
        assert_eq!(there.charge.cpu_milli, 4600);
    }

    #[test]
    fn mixed_1s_history_charges_its_long_builds_luna_s_parallelism_on_callisto() {
        // the version 1 file, migrated as `History::load` does: its shared
        // cockatrice record read 7,202 cpu-s over 1,562 s (4.61 cores) and
        // luna's own 5,466 over 1,396 (3.92)
        let path = std::env::temp_dir().join(format!(
            "triskaidekaphile-mixed-1-{}.json",
            std::process::id()
        ));
        std::fs::write(
            &path,
            include_str!("../bench/results/2026-12-11-mixed-1/history.json"),
        )
        .unwrap();
        let h = History::load(&path);
        std::fs::remove_file(&path).unwrap();
        let mut g = Graph::default();
        let names = ["cockatrice", "rhystic-tracker"];
        let roots: Vec<_> = names.iter().map(|n| g.add(n, false, &[])).collect();
        let p = plan(&g.drvs, &roots, &mut FakeStore::default()).unwrap();
        let callisto = Seat {
            host: "ssh:callisto.tailaf2719.ts.net",
            cap: CAP,
            speed: 1.0,
        };
        let charge = |name: &str| {
            let n = p.nodes.iter().find(|n| n.pname == name).unwrap();
            let e = estimate_with(n, &h, h.typical_build(&n.system), &callisto, &[]);
            (e.charge.cpu_milli, e.source)
        };
        assert_eq!(charge("cockatrice"), (3916, Source::OnHost(Tier::Pname)));
        assert_eq!(
            charge("rhystic-tracker"),
            (1955, Source::OnHost(Tier::Pname))
        );
    }

    #[test]
    fn a_vendor_step_is_not_costed_as_the_build_it_vendors_for() {
        // mixed-1 recorded rhystic-tracker's Rust build at 1,719 s on luna;
        // crane's vendor step reads as the same pname and was planned at
        // that, which doubled the critical path
        let mut g = Graph::default();
        let vendor = g.add("rhystic-tracker-1.9.3-vendor", false, &[]);
        let build = g.add("rhystic-tracker-1.9.3", false, &[&vendor]);
        for (d, version) in [(&vendor, None), (&build, Some("1.9.3"))] {
            let drv = g.drvs.get_mut(d).unwrap();
            drv.pname = "rhystic-tracker".into();
            drv.role = crate::store::shape::Role::of(&drv.name, &drv.pname, version);
        }
        let p = plan(&g.drvs, &[build], &mut FakeStore::default()).unwrap();
        let node = |role: bool| p.nodes.iter().find(|n| n.role.is_some() == role).unwrap();
        let mut h = History::default();
        let m = crate::history::Measured {
            wall: Duration::from_secs_f64(1719.385),
            usage: Usage::daemon_cpu(Duration::from_secs_f64(3361.77)),
            scratch: crate::scratch::Scratch::Disk,
        };
        let s = subject(node(false), JobKind::Build);
        h.record_job(&s, &m);
        h.record_job_on(&s, "local", &m);
        let luna = Seat {
            host: "local",
            cap: CAP,
            speed: 1.0,
        };
        let e = |n: &Node| estimate_with(n, &h, h.typical_build(&n.system), &luna, &[]);
        assert_eq!(e(node(false)).source, Source::OnHost(Tier::Exact));
        let v = e(node(true));
        assert_eq!((v.source, v.duration), (Source::Prior, prior::BUILD));
    }

    #[test]
    fn a_package_new_to_a_host_is_costed_by_how_it_compares_with_another() {
        // three leaves built on luna and on Callisto, each twice as fast on
        // Callisto; ncurses only ever on luna
        let mut g = Graph::default();
        let leaves: Vec<_> = ["a", "b", "c"]
            .iter()
            .map(|n| g.add(n, false, &[]))
            .collect();
        let big = g.add("ncurses", false, &[]);
        let mut roots = leaves.clone();
        roots.push(big.clone());
        let p = plan(&g.drvs, &roots, &mut FakeStore::default()).unwrap();
        let node = |name: &str| p.nodes.iter().find(|n| n.pname == name).unwrap();
        let mut h = History::default();
        let m = |wall: u64| crate::history::Measured {
            wall: Duration::from_secs(wall),
            usage: Usage::daemon_cpu(Duration::from_secs(wall)),
            scratch: crate::scratch::Scratch::Disk,
        };
        for name in ["a", "b", "c", "ncurses"] {
            let s = subject(node(name), JobKind::Build);
            h.record_job(&s, &m(360));
            h.record_job_on(&s, "local", &m(180));
        }
        for name in ["a", "b", "c"] {
            h.record_job_on(&subject(node(name), JobKind::Build), "callisto", &m(90));
        }
        let to_callisto = h.compare("callisto", "local").unwrap();
        assert_eq!(
            to_callisto.carry(Duration::from_secs(180)),
            Duration::from_secs(90)
        );
        let to_luna = h.compare("local", "callisto").unwrap();
        assert_eq!(
            to_luna.carry(Duration::from_secs(90)),
            Duration::from_secs(180)
        );
        // Callisto probes slower (speed 1 against luna's 0.5), which alone
        // would put ncurses at 360 s there
        let seats = [
            Seat {
                host: "local",
                cap: CAP,
                speed: 0.5,
            },
            Seat {
                host: "callisto",
                cap: CAP,
                speed: 1.0,
            },
        ];
        let all = estimate_all(&p, &h, &seats);
        let ix = p.nodes.iter().position(|n| n.pname == "ncurses").unwrap();
        assert_eq!(all[0][ix].duration.mul_f64(0.5), Duration::from_secs(180));
        assert_eq!(all[1][ix].source, Source::Peer(Tier::Exact));
        assert_eq!(all[1][ix].duration, Duration::from_secs(90));
    }

    #[test]
    fn a_fetch_that_burns_cpu_moves_to_the_cpu_lane() {
        let mut g = Graph::default();
        let d = g.add("vendor", true, &[]);
        let p = plan(&g.drvs, &[d], &mut FakeStore::default()).unwrap();
        let mut h = History::default();
        assert_eq!(estimate(&p.nodes[0], &h, "local", CAP).lane, Lane::Net);
        h.record_job(
            &subject(&p.nodes[0], JobKind::Fetch),
            &crate::history::Measured {
                wall: Duration::from_secs(10),
                usage: Usage::daemon_cpu(Duration::from_secs(20)),
                scratch: crate::scratch::Scratch::Disk,
            },
        );
        let e = estimate(&p.nodes[0], &h, "local", CAP);
        assert_eq!(
            (e.lane, e.charge.cpu_milli, e.charge.net_slots),
            (Lane::Cpu, 2000, 0)
        );
    }

    #[test]
    fn rank_follows_the_longest_chain() {
        let mut g = Graph::default();
        let a = g.add("a", false, &[]);
        let b = g.add("b", false, &[&a]);
        let c = g.add("c", false, &[]);
        let root = g.add("root", false, &[&b, &c]);
        let p = plan(&g.drvs, &[root], &mut FakeStore::default()).unwrap();
        let secs = |id: NodeId| {
            Duration::from_secs(match p.node(id).pname.as_str() {
                "a" => 10,
                "b" => 10,
                "c" => 15,
                _ => 1,
            })
        };
        let r = ranks(&p, secs);
        let id = |name: &str| p.nodes.iter().position(|n| n.pname == name).unwrap();
        assert_eq!(r[id("a")], Duration::from_secs(21));
        assert_eq!(r[id("c")], Duration::from_secs(16));
        let names: Vec<&str> = critical_path(&p, &r)
            .iter()
            .map(|i| p.node(*i).pname.as_str())
            .collect();
        assert_eq!(names, ["a", "b", "root"]);
    }
}
