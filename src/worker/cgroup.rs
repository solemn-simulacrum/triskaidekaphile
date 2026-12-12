//! A job's cpu, memory and disk, read from a cgroup triskaidekaphile owns.
//!
//! Every local `nix-daemon --stdio` child (a chroot store) goes into its own
//! cgroup, so everything it and its builders do is accounted there. A
//! connection runs one job at a time, so the difference across a job is that
//! job. This needs cgroup v2 with the `memory`, `io` and `cpu` controllers
//! delegated to the user, which systemd's user manager does. Without it,
//! nothing here is measured, and the cpu time falls back to `procfs`.
//!
//! The daemon reached over its socket runs builds in its own cgroup, as
//! root, so its jobs cannot be measured this way. With `use-cgroups` it puts
//! each build in a cgroup of its own and reports what that cgroup measured
//! (`usage::Reported`): the cpu time, and memory and disk only from a Nix
//! patched to read them.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const CONTROLLERS: [&str; 3] = ["cpu", "io", "memory"];

/// The directory all of this run's cgroups live in: next to the cgroup this
/// process runs in, since a cgroup with processes cannot have children with
/// controllers (cgroup v2's no-internal-process rule).
fn root() -> Option<&'static Path> {
    static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
    ROOT.get_or_init(|| {
        let own = fs::read_to_string("/proc/self/cgroup").ok()?;
        let own = own.lines().find_map(|l| l.strip_prefix("0::"))?;
        let parent = Path::new("/sys/fs/cgroup")
            .join(own.trim_start_matches('/'))
            .parent()?
            .to_path_buf();
        let enabled = fs::read_to_string(parent.join("cgroup.subtree_control")).ok()?;
        if !CONTROLLERS
            .iter()
            .all(|c| enabled.split_whitespace().any(|e| e == *c))
        {
            return None;
        }
        remove_stale(&parent);
        let dir = parent.join(format!("triskaidekaphile-{}", std::process::id()));
        fs::create_dir(&dir).ok()?;
        let enable: Vec<String> = CONTROLLERS.iter().map(|c| format!("+{c}")).collect();
        if fs::write(dir.join("cgroup.subtree_control"), enable.join(" ")).is_err() {
            let _ = fs::remove_dir(&dir);
            return None;
        }
        Some(dir)
    })
    .as_deref()
}

/// Removes this run's cgroup directory, ending anything still in it.
pub fn cleanup() {
    if let Some(dir) = root() {
        remove_tree(dir);
    }
}

/// The directories of earlier runs that were killed before `cleanup`.
fn remove_stale(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("triskaidekaphile-"))
        else {
            continue;
        };
        if !Path::new("/proc").join(pid).exists() {
            remove_tree(&e.path());
        }
    }
}

fn remove_tree(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.path().is_dir() {
                kill_and_remove(&e.path());
            }
        }
    }
    let _ = fs::remove_dir(dir);
}

/// `cgroup.kill` ends every process left in the cgroup: killing the daemon
/// child does not end what it started, and one orphan keeps the directory
/// busy. Removal waits a moment for the kernel to reap them.
fn kill_and_remove(dir: &Path) {
    let _ = fs::write(dir.join("cgroup.kill"), "1");
    for _ in 0..50 {
        if fs::remove_dir(dir).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// One process tree's cgroup.
#[derive(Debug)]
pub struct Cgroup {
    dir: PathBuf,
}

impl Cgroup {
    /// Moves `pid`, and everything it starts after, into a new cgroup.
    pub fn adopt(pid: u32) -> Option<Cgroup> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = root()?.join(format!("c{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&dir).ok()?;
        if fs::write(dir.join("cgroup.procs"), pid.to_string()).is_err() {
            let _ = fs::remove_dir(&dir);
            return None;
        }
        Some(Cgroup { dir })
    }

    /// Starts measuring one job.
    pub fn mark(&self) -> Option<Mark> {
        // memory.peak is reset per open file: what this fd reads later is
        // the peak since this write (Linux 6.12)
        let mut peak = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.dir.join("memory.peak"))
            .ok()?;
        peak.write_all(b"reset").ok()?;
        Some(Mark {
            baseline: fs::read_to_string(self.dir.join("memory.current"))
                .ok()?
                .trim()
                .parse()
                .ok()?,
            peak,
            io: self.io()?,
            cpu_usec: self.cpu_usec()?,
        })
    }

    /// What the cgroup used since `m`.
    pub fn since(&self, mut m: Mark) -> Option<Usage> {
        let mut s = String::new();
        m.peak.seek(SeekFrom::Start(0)).ok()?;
        m.peak.read_to_string(&mut s).ok()?;
        let io = self.io()?;
        Some(Usage {
            cpu: Duration::from_micros(self.cpu_usec()?.saturating_sub(m.cpu_usec)),
            // a reset peak starts at the current usage, which still holds
            // the page cache of earlier jobs on this connection; what this
            // job added is the rise above that
            peak_mem: s.trim().parse::<u64>().ok()?.saturating_sub(m.baseline),
            io_bytes: io.bytes.saturating_sub(m.io.bytes),
            io_ops: io.ops.saturating_sub(m.io.ops),
        })
    }

    fn cpu_usec(&self) -> Option<u64> {
        let s = fs::read_to_string(self.dir.join("cpu.stat")).ok()?;
        s.lines()
            .find_map(|l| l.strip_prefix("usage_usec "))?
            .trim()
            .parse()
            .ok()
    }

    fn io(&self) -> Option<Io> {
        Some(parse_io_stat(
            &fs::read_to_string(self.dir.join("io.stat")).ok()?,
        ))
    }
}

impl Drop for Cgroup {
    /// Runs after the connection has killed and reaped its daemon child.
    fn drop(&mut self) {
        kill_and_remove(&self.dir);
    }
}

pub struct Mark {
    baseline: u64,
    peak: File,
    io: Io,
    cpu_usec: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Io {
    bytes: u64,
    ops: u64,
}

/// One job's use of the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub cpu: Duration,
    /// Highest memory in use at once above what was in use when the job
    /// started, in bytes, page cache included.
    pub peak_mem: u64,
    /// Bytes read and written at the block layer, every device summed.
    pub io_bytes: u64,
    /// Read and write operations at the block layer.
    pub io_ops: u64,
}

/// `io.stat`: one line per device, `MAJ:MIN rbytes=N wbytes=N rios=N wios=N ...`.
fn parse_io_stat(s: &str) -> Io {
    let mut io = Io::default();
    for field in s.split_whitespace() {
        let Some((k, v)) = field.split_once('=') else {
            continue;
        };
        let v: u64 = v.parse().unwrap_or(0);
        match k {
            "rbytes" | "wbytes" => io.bytes += v,
            "rios" | "wios" => io.ops += v,
            _ => {}
        }
    }
    io
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_stat_sums_devices() {
        let s = "8:32 rbytes=10 wbytes=20 rios=1 wios=2 dbytes=99 dios=9\n8:16 rbytes=1 wbytes=2 rios=3 wios=4 dbytes=0 dios=0\n";
        assert_eq!(parse_io_stat(s), Io { bytes: 33, ops: 10 });
    }

    #[test]
    fn a_process_can_be_measured_when_cgroups_are_delegated() {
        // a child that burns cpu and allocates; skipped without delegation
        let mut child = std::process::Command::new("sh")
            .args(["-c", "read x; i=0; while [ $i -lt 200000 ]; do i=$((i+1)); done; head -c 50000000 /dev/zero | tail -c 1 >/dev/null"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let Some(cg) = Cgroup::adopt(child.id()) else {
            let _ = child.kill();
            let _ = child.wait();
            eprintln!("no delegated cgroup here; skipping");
            return;
        };
        let m = cg.mark().unwrap();
        child.stdin.take().unwrap().write_all(b"go\n").unwrap();
        child.wait().unwrap();
        let u = cg.since(m).unwrap();
        assert!(u.cpu > Duration::from_millis(50), "{u:?}");
        assert!(u.peak_mem > 0, "{u:?}");
        drop(cg);
    }
}
