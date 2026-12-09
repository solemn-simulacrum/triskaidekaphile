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
    pub platform: Platform,
    pub role: Role,
    idle: Mutex<Vec<Connection>>,
}

/// What a machine is in the pool.
pub enum Role {
    /// A build machine: all of `cap` is for builds.
    Dedicated,
    /// Someone's machine that lends what they are not using. It gets a job
    /// only when no dedicated executor can start it now, and only within
    /// the room the watch reads.
    Spare(crate::spare::Watch),
}

/// What a machine can build: Nix's `system` and `extra-platforms`, and its
/// `system-features`, as its own nix.conf says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Platform {
    pub systems: BTreeSet<String>,
    pub features: BTreeSet<String>,
}

impl Platform {
    pub fn new(systems: &[&str], features: &[&str]) -> Platform {
        Platform {
            systems: systems.iter().map(|s| s.to_string()).collect(),
            features: features.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// As Nix decides it for a remote builder: the system matches (or the
    /// derivation is `builtin`, which every Nix runs itself), and every
    /// required feature is offered.
    pub fn can_build(&self, system: &str, features: &BTreeSet<String>) -> bool {
        (system == "builtin" || self.systems.contains(system)) && features.is_subset(&self.features)
    }
}

impl Executor {
    pub fn new(name: String, transport: Transport, cap: Resources, platform: Platform) -> Executor {
        let host = match name.strip_prefix("ssh-ng://") {
            Some(rest) => format!("ssh:{}", rest.split(['?', '/']).next().unwrap_or(rest)),
            None => "local".to_string(),
        };
        Executor {
            name,
            host,
            transport,
            cap,
            platform,
            role: Role::Dedicated,
            idle: Mutex::new(Vec::new()),
        }
    }

    pub fn is_spare(&self) -> bool {
        matches!(self.role, Role::Spare(_))
    }

    /// What builds may fill now: all of it on a dedicated machine, what the
    /// owner leaves on a spare one.
    pub fn room(&self) -> Resources {
        match &self.role {
            Role::Dedicated => self.cap,
            Role::Spare(w) => w.room(),
        }
    }

    pub fn checkout(&self) -> worker::Result<Connection> {
        self.checkout_with(None)
    }

    /// An idle connection whose options are `opts`, or a new one that gets
    /// them before anything else. Matching matters for more than the round
    /// trip: a daemon worker reads its substituter list once, at first use,
    /// so a connection that has asked a substituter anything can never be
    /// pointed at triskaidekaphile' NAR cache afterwards.
    pub fn checkout_with(&self, opts: Option<&Options>) -> worker::Result<Connection> {
        {
            let mut idle = self.idle.lock().expect("pool");
            if let Some(i) = idle.iter().position(|c| c.options() == opts) {
                return Ok(idle.swap_remove(i));
            }
        }
        let mut c = match opts {
            Some(o) if self.host != "local" => Connection::open(&self.transport.with_cores(o.cores))?,
            _ => Connection::open(&self.transport)?,
        };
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

    /// Closes every idle connection. After a connection to this store broke,
    /// the idle ones may be just as dead (the daemon or the machine went
    /// away), and handing one out would fail the next job too.
    pub fn forget_idle(&self) {
        self.idle.lock().expect("pool").clear();
    }

    /// Whether a new connection gets through its handshake. A new one, since
    /// an idle one says nothing about the machine now; over ssh this is
    /// bounded by `worker::SSH_OPTIONS`' connect timeout.
    pub fn probe(&self) -> bool {
        Connection::open(&self.transport).is_ok()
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

/// A plan's questions with the substituters asked directly, where that gives
/// the daemon's answer sooner (`crate::prefetch::ask_all`). Validity, and
/// any path a substituter did not answer for, still go to the daemon.
pub struct FastQuery<'a> {
    pub daemon: Query<'a>,
    /// `None` when the daemon's substituters cannot all be asked from here.
    pub subs: Option<Vec<crate::prefetch::Substituter>>,
    pub agent: &'a ureq::Agent,
    pub seen: crate::prefetch::Seen,
}

impl StoreQuery for FastQuery<'_> {
    type Error = worker::Error;

    fn valid(&mut self, paths: &[StorePath]) -> worker::Result<BTreeSet<StorePath>> {
        self.daemon.valid(paths)
    }

    fn substitutable(
        &mut self,
        paths: &[StorePath],
    ) -> worker::Result<BTreeMap<StorePath, Substitutable>> {
        let Some(subs) = &self.subs else {
            return self.daemon.substitutable(paths);
        };
        let mut found = BTreeMap::new();
        let mut ask = Vec::new();
        for p in paths {
            match self.seen.get(p) {
                Some(Some(info)) => {
                    found.insert(p.clone(), info);
                }
                Some(None) => {}
                None => ask.push(p.clone()),
            }
        }
        let mut unknown = Vec::new();
        for (p, a) in crate::prefetch::ask_all(subs, &ask, self.agent) {
            match a {
                crate::prefetch::Answer::Cached(info) => {
                    self.seen.put(&p, Some(&info));
                    found.insert(p, info);
                }
                crate::prefetch::Answer::Nowhere => self.seen.put(&p, None),
                crate::prefetch::Answer::Unknown => unknown.push(p),
            }
        }
        // the daemon's answer, which is not remembered as a miss: a
        // substituter that did not answer may still have it
        for (p, info) in self.daemon.substitutable(&unknown)? {
            self.seen.put(&p, Some(&info));
            found.insert(p, info);
        }
        Ok(found)
    }
}

/// The share of a machine's memory triskaidekaphile will plan to fill.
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

/// One shell command for everything triskaidekaphile asks a machine, so an ssh
/// executor costs one connection to describe. `nix config show` prints every
/// setting as `key = value`, which is how Nix's own view of what the machine
/// builds is read, not guessed.
const DESCRIBE: &str = "echo \"cores $(nproc)\"; grep MemTotal /proc/meminfo; \
    echo \"arch $(uname -m)\"; \
    nix config show 2>/dev/null | grep -E '^(system|extra-platforms|system-features) = '";

/// A machine as triskaidekaphile plans for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    pub cores: u32,
    pub mem_kb: u64,
    pub platform: Platform,
}

impl Machine {
    /// From `DESCRIBE`'s output. A machine whose Nix cannot say its system
    /// (`nix config show` needs the `nix-command` feature) builds for its
    /// own architecture, as a Linux machine, which is what Nix would default
    /// to there.
    pub fn parse(text: &str) -> Option<Machine> {
        let mut cores = None;
        let mut arch = None;
        let mut platform = Platform::default();
        for line in text.lines() {
            if let Some(n) = line.strip_prefix("cores ") {
                cores = n.trim().parse().ok();
            } else if let Some(a) = line.strip_prefix("arch ") {
                arch = Some(a.trim().to_string());
            } else if let Some((k, v)) = line.split_once(" = ") {
                let words = v.split_whitespace().map(str::to_string);
                match k {
                    "system" | "extra-platforms" => platform.systems.extend(words),
                    "system-features" => platform.features.extend(words),
                    _ => {}
                }
            }
        }
        if platform.systems.is_empty() {
            platform.systems.insert(format!("{}-linux", arch?));
        }
        Some(Machine {
            cores: cores?,
            mem_kb: parse_mem_total_kb(text)?,
            platform,
        })
    }

    pub fn capacity(&self, net_slots: u32, disk_iops: u32) -> Resources {
        Resources {
            cpu_milli: self.cores * 1000,
            mem_mb: ((self.mem_kb / 1024) as f64 * MEM_SHARE) as u32,
            net_slots,
            disk_iops,
        }
    }
}

/// This machine.
pub fn describe_local() -> Result<Machine, String> {
    let out = Command::new("sh")
        .args(["-c", DESCRIBE])
        .output()
        .map_err(|e| format!("describing this machine: {e}"))?;
    Machine::parse(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| "cannot read this machine's cores and memory".into())
}

/// An ssh host, over the same ssh, with the same options, the store uses.
pub fn describe_ssh(host: &str) -> Result<Machine, String> {
    let mut argv = worker::ssh_argv(host);
    argv.push(DESCRIBE.into());
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .map_err(|e| format!("ssh {host}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "ssh {host}: {}",
            err.lines().last().unwrap_or("failed")
        ));
    }
    Machine::parse(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| format!("{host} did not say its cores and memory"))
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
    fn describes_a_machine() {
        let out = "cores 8\nMemTotal:       16253632 kB\narch x86_64\n\
                   extra-platforms = i686-linux\n\
                   system = x86_64-linux\n\
                   system-features = benchmark big-parallel kvm nixos-test\n";
        let m = Machine::parse(out).unwrap();
        assert_eq!(m.cores, 8);
        assert_eq!(m.mem_kb, 16253632);
        assert_eq!(
            m.platform,
            Platform::new(
                &["i686-linux", "x86_64-linux"],
                &["benchmark", "big-parallel", "kvm", "nixos-test"]
            )
        );
        // a Nix without `nix config show`: its own architecture, no features
        let m = Machine::parse("cores 4\nMemTotal: 1024 kB\narch aarch64\n").unwrap();
        assert_eq!(m.platform, Platform::new(&["aarch64-linux"], &[]));
        assert_eq!(Machine::parse("MemTotal: 1024 kB\n"), None);
    }

    #[test]
    fn what_a_platform_builds() {
        let p = Platform::new(&["x86_64-linux"], &["kvm"]);
        let none = BTreeSet::new();
        let kvm = BTreeSet::from(["kvm".to_string()]);
        let big = BTreeSet::from(["big-parallel".to_string()]);
        assert!(p.can_build("x86_64-linux", &none));
        assert!(p.can_build("x86_64-linux", &kvm));
        assert!(p.can_build("builtin", &none));
        assert!(!p.can_build("aarch64-linux", &none));
        assert!(!p.can_build("x86_64-linux", &big));
    }

    #[test]
    fn reads_mem_total() {
        let m = "8\nMemTotal:       32617044 kB\nMemFree: 1 kB\n";
        assert_eq!(parse_mem_total_kb(m), Some(32617044));
        assert_eq!(parse_mem_total_kb("nothing"), None);
    }
}
