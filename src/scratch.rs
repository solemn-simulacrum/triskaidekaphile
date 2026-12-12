//! Whether a build's scratch tree (Nix's `build-dir`) goes in RAM.
//!
//! On luna, under load from other sessions, a build dir in RAM made
//! configure-heavy builds about 2.4x faster (bench set `ram1`); its build dir
//! is a btrfs on a spinning disk shared with other work. But tmpfs is RAM,
//! no machine of the pool has swap, and a full tmpfs fails the build with
//! ENOSPC. So a build goes there only when history says it fits with room
//! to spare, and when it does not know, the build stays on disk.
//!
//! What history knows comes from the daemon's report of the build's cgroup
//! (`memoryPeak`), and what it counts depends on where the build dir was:
//!
//! - **In RAM**, the peak counts every tmpfs page the build wrote, since
//!   tmpfs is charged to the writer's cgroup. It is an upper bound of the
//!   scratch tree, and the next run's need.
//! - **On disk**, the peak counts the page cache of what the build wrote,
//!   unless the kernel reclaimed it. On luna, three builds peaked within 6%
//!   of their peaks in RAM: gnused 74.9 MB on disk against 73.9 in RAM,
//!   ncurses 610 against 576, pcre2 1,128 against 1,132. Under memory
//!   pressure it can count less. So a first run in RAM is given twice its
//!   peak on disk.
//!
//! Block-IO writes are no bound at all: gnused wrote 6.5 MB on disk for a
//! 20 MB scratch tree, since luna's btrfs compresses with zstd and a file
//! deleted before writeback is never written.
//!
//! A run that fails in RAM is not a failed build: it is built again on
//! disk, and history keeps it on disk on that host from then on
//! (`History::record_ram_refused`).

use crate::history::Footprint;

/// Where a run's build dir is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scratch {
    /// The daemon's own `build-dir`.
    #[default]
    Disk,
    /// The machine's RAM dir (`executor::RamDir`).
    Ram,
}

/// What a run with its build dir in RAM takes, in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InRam {
    /// Of the machine's RAM dir.
    pub dir_mb: u32,
    /// Its memory charge, which counts the scratch.
    pub mem_mb: u32,
}

/// A peak is a high-water mark of one run, and the next may reach a little
/// higher: as `cost::learned_mem` has it.
const HEADROOM: f64 = 1.25;

/// A first run in RAM, known only from runs on disk, may need this many
/// times its peak there: as much again for page cache the kernel took back.
const FIRST_IN_RAM: f64 = 2.0;

/// Below this a peak says more about the measurement than the build.
const MIN_MB: f64 = 64.0;

/// What a run needs in RAM from what history knows of the build, with
/// `disk_mem_mb` its charge on disk. `None`: it stays on disk.
///
/// The peak bounds the scratch tree, so it is what the RAM dir is asked
/// for, and the memory charge is at least that: the scratch is memory now.
/// It over-asks the RAM dir by the build's own memory, and a build then
/// goes to disk that would have fit. That is the side to err on: a build
/// on disk is slower, one in a full RAM dir fails.
pub fn need(known: Footprint, disk_mem_mb: u32) -> Option<InRam> {
    let mb = match known {
        Footprint::InRam(peak) => peak * HEADROOM,
        Footprint::OnDisk(peak) => peak * FIRST_IN_RAM * HEADROOM,
        Footprint::Unknown | Footprint::Refused => return None,
    };
    let mb = mb.max(MIN_MB).ceil();
    if !mb.is_finite() || mb > f64::from(u32::MAX) {
        return None;
    }
    let mb = mb as u32;
    Some(InRam {
        dir_mb: mb,
        mem_mb: mb.max(disk_mem_mb),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{History, Measured, Subject};
    use crate::sched::{Admission, ExecutorId, Scheduler};
    use crate::worker::usage::{Reported, Usage};
    use std::time::Duration;

    const MIB: u64 = 1 << 20;

    fn subject() -> Subject<'static> {
        Subject {
            kind: crate::history::JobKind::Build,
            system: "x86_64-linux",
            pname: "gnused",
            role: None,
            shape: None,
        }
    }

    fn run(peak_mb: u64, scratch: Scratch) -> Measured {
        Measured {
            wall: Duration::from_secs(50),
            usage: Usage::Daemon(Reported {
                cpu: Duration::from_secs(40),
                peak_mem: Some(peak_mb * MIB),
                disk: None,
            }),
            scratch,
        }
    }

    #[test]
    fn what_history_knows_decides_the_need() {
        assert_eq!(need(Footprint::Unknown, 1000), None, "never measured");
        assert_eq!(need(Footprint::Refused, 1000), None, "failed in RAM here");
        // known from RAM: its peak and a quarter, at least the disk charge
        assert_eq!(
            need(Footprint::InRam(800.0), 100),
            Some(InRam {
                dir_mb: 1000,
                mem_mb: 1000
            })
        );
        assert_eq!(
            need(Footprint::InRam(800.0), 4000),
            Some(InRam {
                dir_mb: 1000,
                mem_mb: 4000
            })
        );
        // known from disk only: twice that
        assert_eq!(
            need(Footprint::OnDisk(800.0), 1000),
            Some(InRam {
                dir_mb: 2000,
                mem_mb: 2000
            })
        );
        assert_eq!(need(Footprint::OnDisk(1.0), 0).unwrap().dir_mb, 64);
    }

    #[test]
    fn a_run_in_ram_is_not_mixed_with_runs_on_disk() {
        let s = subject();
        let mut h = History::default();
        assert_eq!(h.footprint(&s, "local"), Footprint::Unknown);
        h.record_job(&s, &run(75, Scratch::Disk));
        h.record_job_on(&s, "local", &run(75, Scratch::Disk));
        assert_eq!(h.footprint(&s, "local"), Footprint::OnDisk(75.0));
        // a much bigger peak in RAM (a scratch tree of 3 GiB) leaves the
        // disk peak, and the disk charge with it, as it was
        h.record_job(&s, &run(3000, Scratch::Ram));
        h.record_job_on(&s, "local", &run(3000, Scratch::Ram));
        assert_eq!(h.footprint(&s, "local"), Footprint::InRam(3000.0));
        let (sample, _) = h.job_on(&s, "local").unwrap();
        assert_eq!(sample.peak_mem_mb, Some(75.0));
        assert_eq!(sample.runs, 2);
        // another host never ran it in RAM: the shared record's RAM run
        // still bounds its scratch
        assert_eq!(h.footprint(&s, "ssh:callisto"), Footprint::InRam(3000.0));
        // a smaller run in RAM lowers the bound slowly, a bigger one at once
        h.record_job(&s, &run(1000, Scratch::Ram));
        assert_eq!(h.footprint(&s, "ssh:callisto"), Footprint::InRam(2000.0));
        h.record_job(&s, &run(5000, Scratch::Ram));
        assert_eq!(h.footprint(&s, "ssh:callisto"), Footprint::InRam(5000.0));
    }

    #[test]
    fn a_failure_in_ram_keeps_that_host_on_disk() {
        let s = subject();
        let mut h = History::default();
        h.record_job(&s, &run(75, Scratch::Disk));
        h.record_ram_refused(&s, "ssh:callisto");
        assert_eq!(h.footprint(&s, "ssh:callisto"), Footprint::Refused);
        assert_eq!(h.footprint(&s, "local"), Footprint::OnDisk(75.0));
        // and it survives a save
        let dir = std::env::temp_dir().join(format!("tk-scratch-{}", std::process::id()));
        let path = dir.join("history.json");
        h.save(&path).unwrap();
        let back = History::load(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(back.footprint(&s, "ssh:callisto"), Footprint::Refused);
    }

    /// One build admitted on one machine with 8 GiB of memory.
    fn admitted(disk_mem_mb: u32) -> (Scheduler, Admission) {
        use crate::cost::{Estimate, Lane, Resources, Source};
        use crate::plan::{
            plan,
            tests::{FakeStore, Graph},
        };
        let mut g = Graph::default();
        let d = g.add("gnused", false, &[]);
        let p = plan(&g.drvs, &[d], &mut FakeStore::default()).unwrap();
        let cap = Resources {
            cpu_milli: 8000,
            mem_mb: 8192,
            net_slots: 8,
            disk_iops: 1000,
        };
        let est = Estimate {
            lane: Lane::Cpu,
            charge: Resources {
                cpu_milli: 1000,
                mem_mb: disk_mem_mb,
                net_slots: 0,
                disk_iops: 10,
            },
            duration: Duration::from_secs(50),
            source: Source::Prior,
        };
        let mut s = Scheduler::new(&p, vec![Duration::ZERO], &[cap]);
        let a = s.admit(|_, views| crate::sched::Placement::Run {
            on: views[0].id,
            est,
        });
        (s, a[0])
    }

    #[test]
    fn it_goes_in_ram_only_where_the_dir_and_the_memory_have_room() {
        let home = ExecutorId::from_ix(0);
        // fits: the charge grows to the need, and the RAM dir is taken
        let (mut s, a) = admitted(1000);
        let fits = InRam {
            dir_mb: 2000,
            mem_mb: 2000,
        };
        assert!(s.scratch_in_ram(a.node, home, fits, 4000));
        assert_eq!(s.executors()[0].used.mem_mb, 2000);
        assert_eq!(s.ram_used(home), 2000);
        s.complete(a.node, true);
        assert_eq!((s.executors()[0].used.mem_mb, s.ram_used(home)), (0, 0));
        // the RAM dir is too small: on disk, charged as on disk
        let (mut s, a) = admitted(1000);
        assert!(!s.scratch_in_ram(a.node, home, fits, 1999));
        assert_eq!((s.executors()[0].used.mem_mb, s.ram_used(home)), (1000, 0));
        // the memory is short
        let (mut s, a) = admitted(1000);
        let big = InRam {
            dir_mb: 4000,
            mem_mb: 9000,
        };
        assert!(!s.scratch_in_ram(a.node, home, big, 8000));
        assert_eq!((s.executors()[0].used.mem_mb, s.ram_used(home)), (1000, 0));
    }
}
