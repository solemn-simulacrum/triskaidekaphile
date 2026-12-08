//! An executor is a store the worker protocol can reach, with the machine
//! behind it. It holds a pool of open connections, since each one is a
//! daemon worker that does one thing at a time.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::thread;

use crate::cost::Resources;
use crate::plan::StoreQuery;
use crate::store::path::StorePath;
use crate::worker::{self, Connection, Options, Substitutable, Transport};

pub struct Executor {
    /// The URL it was given.
    pub name: String,
    /// The machine, which is what a link measurement belongs to: two chroot
    /// stores on one host share its network.
    pub host: String,
    pub transport: Transport,
    pub cap: Resources,
    idle: Mutex<Vec<Connection>>,
}

impl Executor {
    pub fn new(name: String, transport: Transport, cap: Resources) -> Executor {
        let host = match name.strip_prefix("ssh-ng://") {
            Some(rest) => format!("ssh:{}", rest.split(['?', '/']).next().unwrap_or(rest)),
            None => "local".to_string(),
        };
        Executor {
            name,
            host,
            transport,
            cap,
            idle: Mutex::new(Vec::new()),
        }
    }

    pub fn checkout(&self) -> worker::Result<Connection> {
        self.checkout_with(None)
    }

    /// An idle connection whose options are `opts`, or a new one that gets
    /// them before anything else. Matching matters for more than the round
    /// trip: a daemon worker reads its substituter list once, at first use,
    /// so a connection that has asked a substituter anything can never be
    /// pointed at vanalles' NAR cache afterwards.
    pub fn checkout_with(&self, opts: Option<&Options>) -> worker::Result<Connection> {
        {
            let mut idle = self.idle.lock().expect("pool");
            if let Some(i) = idle.iter().position(|c| c.options() == opts) {
                return Ok(idle.swap_remove(i));
            }
        }
        let mut c = Connection::open(&self.transport)?;
        if let Some(o) = opts {
            c.set_options(o)?;
        }
        Ok(c)
    }

    /// Only a connection whose last op ended cleanly comes back; one that
    /// failed mid-reply may be out of step with the daemon.
    pub fn give_back(&self, c: Connection) {
        self.idle.lock().expect("pool").push(c);
    }

    /// Runs `f` over `items` split across up to `width` connections at once.
    fn fan_out<T: Sync, R: Send>(
        &self,
        items: &[T],
        width: usize,
        f: impl Fn(&mut Connection, &[T]) -> worker::Result<R> + Sync,
    ) -> worker::Result<Vec<R>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let chunk = items.len().div_ceil(width).max(16);
        thread::scope(|s| {
            let handles: Vec<_> = items
                .chunks(chunk)
                .map(|part| {
                    let f = &f;
                    s.spawn(move || {
                        let mut c = self.checkout()?;
                        let r = f(&mut c, part)?;
                        self.give_back(c);
                        Ok(r)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("query thread"))
                .collect()
        })
    }
}

/// A plan's questions answered by one executor, the slow one in parallel.
pub struct Query<'a>(pub &'a Executor);

/// The daemon asks substituters one path at a time, so a wave of a few
/// thousand paths goes out over this many connections.
const QUERY_WIDTH: usize = 16;

impl StoreQuery for Query<'_> {
    type Error = worker::Error;

    fn valid(&mut self, paths: &[StorePath]) -> worker::Result<BTreeSet<StorePath>> {
        let parts = self
            .0
            .fan_out(paths, 1, |c, p| c.query_valid_paths(p, false))?;
        Ok(parts.into_iter().flatten().collect())
    }

    fn substitutable(
        &mut self,
        paths: &[StorePath],
    ) -> worker::Result<BTreeMap<StorePath, Substitutable>> {
        let parts = self
            .0
            .fan_out(paths, QUERY_WIDTH, |c, p| c.query_substitutable(p))?;
        Ok(parts.into_iter().flatten().collect())
    }
}

/// The share of a machine's memory vanalles will plan to fill.
const MEM_SHARE: f64 = 0.8;

/// Disk operations per second a spinning disk sustains under mixed small
/// reads and writes, and a figure for flash that never binds.
pub const HDD_IOPS: u32 = 250;
pub const SSD_IOPS: u32 = 100_000;

/// The disk under `path` on this machine: `HDD_IOPS` when the block device
/// says it is rotational, `SSD_IOPS` otherwise or when it cannot tell.
pub fn disk_iops_under(path: &Path) -> u32 {
    rotational(path).map_or(SSD_IOPS, |r| if r { HDD_IOPS } else { SSD_IOPS })
}

/// From the longest mount point above `path` to its source device's
/// `queue/rotational`. Mountinfo, not `st_dev`, because btrfs reports a
/// device number of its own for every subvolume.
fn rotational(path: &Path) -> Option<bool> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let path = std::fs::canonicalize(path)
        .ok()
        .or_else(|| path.parent().map(Path::to_path_buf))?;
    let (_, source) = mountinfo
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            let mount = *f.get(4)?;
            let sep = f.iter().position(|x| *x == "-")?;
            let source = *f.get(sep + 2)?;
            path.starts_with(mount).then_some((mount.len(), source))
        })
        .max_by_key(|(len, _)| *len)?;
    let dev = source.strip_prefix("/dev/")?;
    let block = Path::new("/sys/class/block").join(dev);
    // a partition has no queue of its own; its disk is the parent directory
    let queue = [
        block.join("queue/rotational"),
        block.join("../queue/rotational"),
    ];
    let r = queue.iter().find_map(|q| std::fs::read_to_string(q).ok())?;
    Some(r.trim() == "1")
}

/// What this machine has: every core and most of its memory, and the disk
/// under `store` (the logical store, or a chroot store's directory).
pub fn local_capacity(net_slots: u32, store: &Path) -> Resources {
    let cores = thread::available_parallelism().map_or(1, |n| n.get() as u32);
    let mem_kb = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| parse_mem_total_kb(&m))
        .unwrap_or(8 << 20);
    Resources {
        cpu_milli: cores * 1000,
        mem_mb: ((mem_kb / 1024) as f64 * MEM_SHARE) as u32,
        net_slots,
        disk_iops: disk_iops_under(store),
    }
}

/// What an ssh host has, asked once over the same ssh the store uses.
pub fn ssh_capacity(host: &str, net_slots: u32) -> Option<Resources> {
    let out = Command::new("ssh")
        .args([host, "-x", "--", "nproc; cat /proc/meminfo"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let cores: u32 = text.lines().next()?.trim().parse().ok()?;
    let mem_kb = parse_mem_total_kb(&text)?;
    Some(Resources {
        cpu_milli: cores * 1000,
        mem_mb: ((mem_kb / 1024) as f64 * MEM_SHARE) as u32,
        net_slots,
        // not asked over ssh yet: a remote disk never binds
        disk_iops: SSD_IOPS,
    })
}

fn parse_mem_total_kb(meminfo: &str) -> Option<u64> {
    meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_mem_total() {
        let m = "8\nMemTotal:       32617044 kB\nMemFree: 1 kB\n";
        assert_eq!(parse_mem_total_kb(m), Some(32617044));
        assert_eq!(parse_mem_total_kb("nothing"), None);
    }
}
