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
    /// CPU time only.
    Cpu { cpu: Duration, by: CpuSource },
    /// A local `nix-daemon --stdio` child (a chroot store) in a cgroup of
    /// triskaidekaphile's own: everything the worker and its builders did.
    Cgroup(cgroup::Usage),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuSource {
    /// The build's own cgroup on the daemon's machine, as the daemon reports
    /// it (`BuildResult::cpu`). Any transport to a daemon with `use-cgroups`:
    /// the only figure there is from ssh-ng and grpc.
    Daemon,
    /// The local daemon worker's reaped children (`super::procfs`): the
    /// socket, when the daemon does not report.
    Reaped,
}

impl Usage {
    pub fn cpu(&self) -> Option<Duration> {
        match self {
            Usage::Unmeasured => None,
            Usage::Cpu { cpu, .. } => Some(*cpu),
            Usage::Cgroup(u) => Some(u.cpu),
        }
    }

    pub fn peak_mem(&self) -> Option<u64> {
        self.cgroup().map(|u| u.peak_mem)
    }

    pub fn io_bytes(&self) -> Option<u64> {
        self.cgroup().map(|u| u.io_bytes)
    }

    pub fn io_ops(&self) -> Option<u64> {
        self.cgroup().map(|u| u.io_ops)
    }

    fn cgroup(&self) -> Option<&cgroup::Usage> {
        match self {
            Usage::Cgroup(u) => Some(u),
            _ => None,
        }
    }

    /// As a host of speed 1.0 would have used it: CPU time scales with the
    /// host's speed, memory and disk do not.
    pub fn per_speed(self, speed: f64) -> Usage {
        match self {
            Usage::Unmeasured => Usage::Unmeasured,
            Usage::Cpu { cpu, by } => Usage::Cpu {
                cpu: cpu.div_f64(speed),
                by,
            },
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
            Usage::Cpu {
                by: CpuSource::Daemon,
                ..
            } => "daemon",
            Usage::Cpu {
                by: CpuSource::Reaped,
                ..
            } => "reaped",
            Usage::Cgroup(_) => "cgroup",
        }
    }
}

#[cfg(test)]
impl Usage {
    /// CPU as a remote daemon reports it, for tests that need only that.
    pub fn daemon_cpu(cpu: Duration) -> Usage {
        Usage::Cpu {
            cpu,
            by: CpuSource::Daemon,
        }
    }
}

/// Picks the best source a job reached: triskaidekaphile's own cgroup has
/// everything, the daemon's figure is the build's own cgroup, and reaped
/// children miss what a builder leaves unreaped.
pub fn best(
    cgroup: Option<cgroup::Usage>,
    daemon: Option<Duration>,
    reaped: Option<Duration>,
) -> Usage {
    match (cgroup, daemon, reaped) {
        (Some(u), _, _) => Usage::Cgroup(u),
        (None, Some(cpu), _) => Usage::Cpu {
            cpu,
            by: CpuSource::Daemon,
        },
        (None, None, Some(cpu)) => Usage::Cpu {
            cpu,
            by: CpuSource::Reaped,
        },
        (None, None, None) => Usage::Unmeasured,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn a_remote_build_has_cpu_and_nothing_it_did_not_measure() {
        let u = best(None, Some(14 * S), None);
        assert_eq!(u.cpu(), Some(14 * S));
        assert_eq!((u.peak_mem(), u.io_bytes(), u.io_ops()), (None, None, None));
        assert_eq!(u.source(), "daemon");
    }

    #[test]
    fn the_daemons_figure_beats_reaped_children_and_a_cgroup_beats_both() {
        assert_eq!(best(None, Some(3 * S), Some(2 * S)).cpu(), Some(3 * S));
        let cg = cgroup::Usage {
            cpu: 4 * S,
            peak_mem: 1,
            io_bytes: 2,
            io_ops: 3,
        };
        assert_eq!(best(Some(cg), Some(3 * S), Some(2 * S)), Usage::Cgroup(cg));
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
}
