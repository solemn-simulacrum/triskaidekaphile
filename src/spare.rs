//! Machines that lend what their owner is not using.
//!
//! A dedicated build machine gives a build everything it has. A desktop can
//! contribute too, but only what is idle: the moment its owner compiles,
//! plays or opens a hundred tabs, triskaidekaphile should stop starting work there.
//! So a spare executor's room is not its size but what is free on it, read
//! every few seconds from the machine itself.
//!
//! What is free is the machine minus what everything except Nix's builds
//! uses. On a systemd machine, builds run in `nix-daemon.service`'s cgroup
//! (unless Nix's `use-cgroups` moves them, which then reads as owner load),
//! so their cpu and memory can be told from the owner's. Builds already
//! running there are triskaidekaphile' own charges, so counting them as busy would
//! shrink the room as it fills.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::cost::Resources;

/// Prints, every 5 s (the first after 1 s), the cpu in use outside the Nix
/// daemon, in thousandths of a core, and the memory a build could have, in
/// MiB: `MemAvailable` plus what the daemon's builds hold now.
const SAMPLER: &str = r#"
cg=/sys/fs/cgroup/system.slice/nix-daemon.service
n=$(nproc); hz=$(getconf CLK_TCK 2>/dev/null || echo 100)
jiffies() { awk '/^cpu / { print $2+$3+$4+$5+$6+$7+$8+$9, $5+$6 }' /proc/stat; }
nixcpu() { awk '/^usage_usec/ { print $2 }' $cg/cpu.stat 2>/dev/null || echo 0; }
set -- $(jiffies); t0=$1; i0=$2; u0=$(nixcpu); d=1
while sleep $d; do
  set -- $(jiffies); t1=$1; i1=$2; u1=$(nixcpu)
  m=$(cat $cg/memory.current 2>/dev/null || echo 0)
  awk -v n=$n -v hz=$hz -v dt=$((t1 - t0)) -v di=$((i1 - i0)) -v du=$((u1 - u0)) -v m=$m '
    /^MemAvailable:/ { avail = $2 }
    END {
      if (dt <= 0) exit
      busy = (dt - di) / dt * n
      nix = du / 1e6 / (dt / n / hz)
      other = busy - nix; if (other < 0) other = 0
      printf "%d %d\n", other * 1000, (avail + m / 1024) / 1024
    }' /proc/meminfo
  t0=$t1; i0=$i1; u0=$u1; d=5
done
"#;

/// One reading of a spare machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// Cpu the owner is using, in thousandths of a core.
    pub owner_cpu_milli: u32,
    /// Memory builds could have, in MiB.
    pub build_mem_mb: u32,
}

impl Reading {
    pub fn parse(line: &str) -> Option<Reading> {
        let mut it = line.split_whitespace();
        let r = Reading {
            owner_cpu_milli: it.next()?.parse().ok()?,
            build_mem_mb: it.next()?.parse().ok()?,
        };
        it.next().is_none().then_some(r)
    }
}

/// Left to the owner whatever their use: one core and 2 GiB, so a build
/// that starts in a quiet moment does not take the machine from under them.
const OWNER_CPU_MILLI: u32 = 1000;
const OWNER_MEM_MB: u32 = 2048;

/// How many readings the room is taken over: 15 s. The owner's use counts at
/// its highest in that window, so triskaidekaphile backs off within one reading of
/// the owner starting something and comes back only after a quiet 15 s.
const WINDOW: usize = 3;

/// The room builds may fill on a machine of size `total`, given its recent
/// readings. Nothing before the first reading.
pub fn room(total: Resources, recent: &VecDeque<Reading>) -> Resources {
    let Some(owner_cpu) = recent.iter().map(|r| r.owner_cpu_milli).max() else {
        return Resources {
            cpu_milli: 0,
            mem_mb: 0,
            ..total
        };
    };
    let build_mem = recent.iter().map(|r| r.build_mem_mb).min().unwrap_or(0);
    Resources {
        cpu_milli: total
            .cpu_milli
            .saturating_sub(owner_cpu)
            .saturating_sub(OWNER_CPU_MILLI),
        mem_mb: total
            .mem_mb
            .min(build_mem.saturating_sub(OWNER_MEM_MB)),
        ..total
    }
}

/// The sampler running on a spare machine, and its latest readings.
pub struct Watch {
    total: Resources,
    recent: Arc<Mutex<VecDeque<Reading>>>,
    child: Mutex<Child>,
}

impl Watch {
    /// Starts the sampler with `argv` in front of it: `["sh", "-c"]` for this
    /// machine, or an ssh command line.
    pub fn start(argv: &[String], total: Resources) -> std::io::Result<Watch> {
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .arg(SAMPLER)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let out = child.stdout.take().expect("piped");
        let recent = Arc::new(Mutex::new(VecDeque::new()));
        let feed = recent.clone();
        thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(r) = Reading::parse(&line) {
                    let mut q = feed.lock().expect("readings");
                    q.push_back(r);
                    while q.len() > WINDOW {
                        q.pop_front();
                    }
                }
            }
            // the sampler ended: no readings means no room, so a machine
            // that went away stops getting work even before a job fails
            feed.lock().expect("readings").clear();
        });
        Ok(Watch {
            total,
            recent,
            child: Mutex::new(child),
        })
    }

    pub fn room(&self) -> Resources {
        room(self.total, &self.recent.lock().expect("readings"))
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut c = self.child.lock().expect("sampler");
        let _ = c.kill();
        let _ = c.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MACHINE: Resources = Resources {
        cpu_milli: 8000,
        mem_mb: 12000,
        net_slots: 24,
        disk_iops: 100_000,
    };

    fn r(cpu: u32, mem: u32) -> Reading {
        Reading {
            owner_cpu_milli: cpu,
            build_mem_mb: mem,
        }
    }

    #[test]
    fn reads_the_sampler() {
        assert_eq!(Reading::parse("1530 9120"), Some(r(1530, 9120)));
        assert_eq!(Reading::parse("1530"), None);
        assert_eq!(Reading::parse("1530 9120 7"), None);
        assert_eq!(Reading::parse("x 9120"), None);
    }

    #[test]
    fn an_idle_desktop_lends_all_but_the_owners_share() {
        let q = VecDeque::from([r(200, 16000)]);
        let room = room(MACHINE, &q);
        assert_eq!(room.cpu_milli, 8000 - 200 - 1000);
        // capped at what the executor was described with
        assert_eq!(room.mem_mb, 12000);
    }

    #[test]
    fn the_owner_starting_something_takes_the_room_at_once() {
        // quiet, then a compile of their own on six cores
        let q = VecDeque::from([r(100, 14000), r(100, 14000), r(6000, 9000)]);
        let room = room(MACHINE, &q);
        assert_eq!(room.cpu_milli, 1000);
        assert_eq!(room.mem_mb, 9000 - 2048);
        // a machine fully in use lends nothing
        let busy = VecDeque::from([r(8000, 1000)]);
        assert_eq!(super::room(MACHINE, &busy).cpu_milli, 0);
        assert_eq!(super::room(MACHINE, &busy).mem_mb, 0);
    }

    #[test]
    fn nothing_is_lent_before_the_first_reading() {
        let room = room(MACHINE, &VecDeque::new());
        assert_eq!((room.cpu_milli, room.mem_mb), (0, 0));
    }

    #[test]
    fn the_sampler_reads_this_machine() {
        let w = Watch::start(&["sh".into(), "-c".into()], MACHINE).unwrap();
        let t = std::time::Instant::now();
        while w.recent.lock().unwrap().is_empty() {
            assert!(t.elapsed().as_secs() < 10, "no reading from the sampler");
            thread::sleep(std::time::Duration::from_millis(100));
        }
        let q = w.recent.lock().unwrap();
        assert!(q[0].build_mem_mb > 0);
    }
}
