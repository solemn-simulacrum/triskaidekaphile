//! What a job used besides wall time, said by how it was measured.
//!
//! Each source reaches only some executors: triskaidekaphile's own cgroup
//! only a local `nix-daemon --stdio` child, the worker's reaped children only
//! a daemon on this machine, the daemon's report any daemon that runs builds
//! in cgroups. So the variant is also which kind of executor measured it, and
//! a field no source reached is absent rather than a zero or a borrowed
//! figure.

use std::time::Duration;

use super::cgroup;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Usage {
    /// No source reached the job: a daemon that reports no CPU (no
    /// `use-cgroups`, or a Nix that logs no `nix.build.result`) on another
    /// machine, or a substitution, which has no builder.
    Unmeasured,
    /// The local daemon worker's reaped children (`super::procfs`): CPU time
    /// only, on the socket when the daemon does not report.
    Reaped(Duration),
    /// The build's own cgroup on the daemon's machine, as the daemon reports
    /// it. Any transport to a daemon with `use-cgroups`: the only figures
    /// there are from ssh-ng and grpc.
    Daemon(Reported),
    /// A local `nix-daemon --stdio` child (a chroot store) in a cgroup of
    /// triskaidekaphile's own: everything the worker and its builders did.
    Cgroup(cgroup::Usage),
}

/// What a daemon says one build used, read from the build's cgroup just
/// before Nix removes it. CPU comes from every Nix that reports at all;
/// memory and disk only from one patched to read them (nixconf carries
/// the patch), and only where the daemon could enable the `memory` and `io`
/// controllers for its builds' cgroups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reported {
    pub cpu: Duration,
    /// `memory.peak` of the build's cgroup, in bytes: page cache and tmpfs
    /// the build wrote included. The cgroup is new for the build, so this is
    /// already the build's own peak, unlike a reused connection's cgroup.
    pub peak_mem: Option<u64>,
    pub disk: Option<Disk>,
}

/// `io.stat` of the build's cgroup, every device summed. Writes still in
/// the page cache when the build ended are not in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Disk {
    pub bytes: u64,
    pub ops: u64,
}

impl Reported {
    pub fn cpu_only(cpu: Duration) -> Reported {
        Reported {
            cpu,
            peak_mem: None,
            disk: None,
        }
    }

    /// Two reports for one derivation (built more than once in an op):
    /// time and disk add up, memory peaks do not. What one of them lacks
    /// the pair lacks, since half of it would read as all of it.
    pub fn and(self, other: Reported) -> Reported {
        Reported {
            cpu: self.cpu + other.cpu,
            peak_mem: self.peak_mem.zip(other.peak_mem).map(|(a, b)| a.max(b)),
            disk: self.disk.zip(other.disk).map(|(a, b)| Disk {
                bytes: a.bytes + b.bytes,
                ops: a.ops + b.ops,
            }),
        }
    }
}

impl Usage {
    pub fn cpu(&self) -> Option<Duration> {
        match self {
            Usage::Unmeasured => None,
            Usage::Reaped(cpu) => Some(*cpu),
            Usage::Daemon(r) => Some(r.cpu),
            Usage::Cgroup(u) => Some(u.cpu),
        }
    }

    pub fn peak_mem(&self) -> Option<u64> {
        match self {
            Usage::Daemon(r) => r.peak_mem,
            Usage::Cgroup(u) => Some(u.peak_mem),
            Usage::Unmeasured | Usage::Reaped(_) => None,
        }
    }

    pub fn io_bytes(&self) -> Option<u64> {
        self.disk().map(|d| d.bytes)
    }

    pub fn io_ops(&self) -> Option<u64> {
        self.disk().map(|d| d.ops)
    }

    fn disk(&self) -> Option<Disk> {
        match self {
            Usage::Daemon(r) => r.disk,
            Usage::Cgroup(u) => Some(Disk {
                bytes: u.io_bytes,
                ops: u.io_ops,
            }),
            Usage::Unmeasured | Usage::Reaped(_) => None,
        }
    }

    /// As a host of speed 1.0 would have used it: CPU time scales with the
    /// host's speed, memory and disk do not.
    pub fn per_speed(self, speed: f64) -> Usage {
        match self {
            Usage::Unmeasured => Usage::Unmeasured,
            Usage::Reaped(cpu) => Usage::Reaped(cpu.div_f64(speed)),
            Usage::Daemon(r) => Usage::Daemon(Reported {
                cpu: r.cpu.div_f64(speed),
                ..r
            }),
            Usage::Cgroup(u) => Usage::Cgroup(cgroup::Usage {
                cpu: u.cpu.div_f64(speed),
                ..u
            }),
        }
    }

    /// The name a trace gives the source.
    pub fn source(&self) -> &'static str {
        match self {
            Usage::Unmeasured => "none",
            Usage::Reaped(_) => "reaped",
            Usage::Daemon(_) => "daemon",
            Usage::Cgroup(_) => "cgroup",
        }
    }
}

#[cfg(test)]
impl Usage {
    /// CPU as a remote daemon reports it, for tests that need only that.
    pub fn daemon_cpu(cpu: Duration) -> Usage {
        Usage::Daemon(Reported::cpu_only(cpu))
    }
}

/// Picks the best source a job reached: triskaidekaphile's own cgroup has
/// everything, the daemon's figure is the build's own cgroup, and reaped
/// children miss what a builder leaves unreaped.
pub fn best(
    cgroup: Option<cgroup::Usage>,
    daemon: Option<Reported>,
    reaped: Option<Duration>,
) -> Usage {
    match (cgroup, daemon, reaped) {
        (Some(u), _, _) => Usage::Cgroup(u),
        (None, Some(r), _) => Usage::Daemon(r),
        (None, None, Some(cpu)) => Usage::Reaped(cpu),
        (None, None, None) => Usage::Unmeasured,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn a_remote_build_has_cpu_and_nothing_it_did_not_measure() {
        let u = best(None, Some(Reported::cpu_only(14 * S)), None);
        assert_eq!(u.cpu(), Some(14 * S));
        assert_eq!((u.peak_mem(), u.io_bytes(), u.io_ops()), (None, None, None));
        assert_eq!(u.source(), "daemon");
    }

    #[test]
    fn the_daemons_figure_beats_reaped_children_and_a_cgroup_beats_both() {
        let daemon = Some(Reported::cpu_only(3 * S));
        assert_eq!(best(None, daemon, Some(2 * S)).cpu(), Some(3 * S));
        let cg = cgroup::Usage {
            cpu: 4 * S,
            peak_mem: 1,
            io_bytes: 2,
            io_ops: 3,
        };
        assert_eq!(best(Some(cg), daemon, Some(2 * S)), Usage::Cgroup(cg));
        assert_eq!(best(None, None, None), Usage::Unmeasured);
    }

    #[test]
    fn speed_scales_cpu_only() {
        let cg = cgroup::Usage {
            cpu: 4 * S,
            peak_mem: 100,
            io_bytes: 200,
            io_ops: 300,
        };
        let u = Usage::Cgroup(cg).per_speed(2.0);
        assert_eq!(u, Usage::Cgroup(cgroup::Usage { cpu: 2 * S, ..cg }));
        assert_eq!(Usage::Unmeasured.per_speed(2.0), Usage::Unmeasured);
    }

    #[test]
    fn a_patched_daemon_reports_memory_and_disk_and_each_may_be_missing() {
        let r = Reported {
            cpu: 2 * S,
            peak_mem: Some(210 << 20),
            disk: Some(Disk {
                bytes: 50 << 20,
                ops: 400,
            }),
        };
        let u = best(None, Some(r), Some(S));
        assert_eq!(u.source(), "daemon");
        assert_eq!(u.peak_mem(), Some(210 << 20));
        assert_eq!((u.io_bytes(), u.io_ops()), (Some(50 << 20), Some(400)));
        // no io controller on the build's cgroup: memory without disk
        let u = Usage::Daemon(Reported { disk: None, ..r });
        assert_eq!(u.peak_mem(), Some(210 << 20));
        assert_eq!((u.io_bytes(), u.io_ops()), (None, None));
        assert_eq!(
            u.per_speed(2.0),
            Usage::Daemon(Reported {
                cpu: S,
                disk: None,
                ..r
            })
        );
    }

    #[test]
    fn two_reports_add_time_and_disk_and_keep_the_higher_peak() {
        let a = Reported {
            cpu: S,
            peak_mem: Some(100),
            disk: Some(Disk { bytes: 10, ops: 1 }),
        };
        let b = Reported {
            cpu: 2 * S,
            peak_mem: Some(300),
            disk: Some(Disk { bytes: 5, ops: 2 }),
        };
        assert_eq!(
            a.and(b),
            Reported {
                cpu: 3 * S,
                peak_mem: Some(300),
                disk: Some(Disk { bytes: 15, ops: 3 }),
            }
        );
        // one round without disk: the sum of the other is not the total
        let b = Reported { disk: None, ..b };
        assert_eq!(a.and(b).disk, None);
        assert_eq!(a.and(b).peak_mem, Some(300));
    }
}
