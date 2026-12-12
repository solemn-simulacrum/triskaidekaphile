//! What a machine has free right now, read from the machine.
//!
//! The placer charges each job an estimate and admits work while the
//! charges fit. On a machine that does nothing else that would be enough.
//! The machines of a real pool do other things: luna is a home server whose
//! services and other sessions keep 2-3 of its 8 cores busy, and a build
//! uses more than its average at times. On the wide bench, with charges
//! alone, luna "had room" for every job while it ran eleven builds on top of
//! its services, and Callisto sat idle for 48 of the run's 51 minutes.
//!
//! So a sampler runs on each machine and reports, every 5 s, the cpu in use
//! outside the Nix daemon (its owner's), the cpu the daemon's builds use, and
//! the memory a build could have. Builds run in `nix-daemon.service`'s cgroup
//! (unless Nix's `use-cgroups` moves them, which then reads as owner load),
//! which is how they are told apart.
//!
//! A build machine's room is its size minus its owner's average use, minus
//! whatever the builds use beyond what they were charged. A spare machine,
//! someone's desktop, lends less: its owner's highest use counts, and a core
//! and 2 GiB are always left to them.
//!
//! And the owner can say no. A desktop is someone's game or video call, and
//! "it got sluggish" should have an answer that takes one click: the sampler
//! reports a "nah" flag, and while it is up the machine lends nothing and
//! its runs move elsewhere (`crate::run`). Builds are pure, so stopping one
//! here and starting it over on another machine loses only the time spent.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::cost::Resources;

/// Prints, every 5 s (the first after 1 s): the cpu in use outside the Nix
/// daemon and the cpu its builds use, in thousandths of a core, the memory
/// a build could have, in MiB (`MemAvailable` plus what the daemon's builds
/// hold now), and 1 while its owner has said no (`NAH_FILE`), else 0.
///
/// It ends when its reader goes: a write to the closed pipe kills `awk`,
/// and the loop stops on that. Over ssh, nothing else stops it. Before
/// this, every sampler of the day was still running on Callisto, under
/// pid 1, the oldest for 13 hours.
///
/// With `TK_NOTIFY` set (spare machines), it also tells the owner when
/// builds start there, with a button that says no for an hour, if the
/// machine has `notify-send` and a session bus. It tells them again only
/// after builds have been gone for a minute, so a run is one notification.
///
/// While it runs, the machine is kept from suspending (a block inhibitor on
/// sleep and idle), so a desktop at its login screen does not take a run's
/// builds down with it, as saturn's GDM auto-suspend would have on
/// 2026-12-10. The inhibitor watches the sampler's pid rather than being
/// killed by it, since a local sampler is SIGKILLed and would leave it
/// behind. Over ssh, logind lets it block only with a polkit rule (nixconf
/// 2f9ac8e8 has one for wheel); without one it fails and nothing changes.
const SAMPLER: &str = r#"
systemd-inhibit --what=sleep:idle --mode=block --who=triskaidekaphile \
  --why="Building Nix jobs for ${TK_FROM:-another machine}" \
  sh -c "while kill -0 $$ 2>/dev/null; do sleep 5; done" </dev/null >/dev/null 2>&1 &
cg=/sys/fs/cgroup/system.slice/nix-daemon.service
rt=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}; nah_file=$rt/triskaidekaphile-nah
export DBUS_SESSION_BUS_ADDRESS=${DBUS_SESSION_BUS_ADDRESS:-unix:path=$rt/bus}
nah() { u=$(cat "$nah_file" 2>/dev/null) && [ "${u:-0}" -gt "$(date +%s)" ] 2>/dev/null && echo 1 || echo 0; }
builds() { ps -o comm= -p "$(find $cg -name cgroup.procs -exec cat {} + 2>/dev/null | paste -sd,)" 2>/dev/null | grep -vc '^nix-daemon$'; }
told=0; quiet=0
tell() {
  command -v notify-send >/dev/null || return 0
  ( a=$(notify-send -a triskaidekaphile -i system-run --action=nah="Stop, I need it" --wait \
        "Building Nix jobs for ${TK_FROM:-another machine}" \
        "If this machine got sluggish: stop them here and they move elsewhere. Or run: triskaidekaphile nah" 2>/dev/null)
    [ "$a" = nah ] && echo $(( $(date +%s) + 3600 )) > "$nah_file" ) </dev/null >/dev/null 2>&1 &
}
n=$(nproc); hz=$(getconf CLK_TCK 2>/dev/null || echo 100)
jiffies() { awk '/^cpu / { print $2+$3+$4+$5+$6+$7+$8+$9, $5+$6 }' /proc/stat; }
nixcpu() { awk '/^usage_usec/ { print $2 }' $cg/cpu.stat 2>/dev/null || echo 0; }
set -- $(jiffies); t0=$1; i0=$2; u0=$(nixcpu); d=1
while sleep $d; do
  set -- $(jiffies); t1=$1; i1=$2; u1=$(nixcpu)
  m=$(cat $cg/memory.current 2>/dev/null || echo 0)
  no=$(nah)
  if [ -n "$TK_NOTIFY" ]; then
    if [ "$(builds)" -gt 0 ]; then
      quiet=0; [ $told = 0 ] && [ $no = 0 ] && { told=1; tell; }
    else
      quiet=$((quiet + 1)); [ $quiet -ge 12 ] && told=0
    fi
  fi
  awk -v n=$n -v hz=$hz -v dt=$((t1 - t0)) -v di=$((i1 - i0)) -v du=$((u1 - u0)) -v m=$m -v no=$no '
    /^MemAvailable:/ { avail = $2 }
    END {
      if (dt <= 0) exit
      busy = (dt - di) / dt * n
      nix = du / 1e6 / (dt / n / hz)
      other = busy - nix; if (other < 0) other = 0
      printf "%d %d %d %d\n", other * 1000, nix * 1000, (avail + m / 1024) / 1024, no
    }' /proc/meminfo || exit 0
  t0=$t1; i0=$i1; u0=$u1; d=5
done
"#;

/// One reading of a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// Cpu in use outside the Nix daemon, in thousandths of a core.
    pub owner_cpu_milli: u32,
    /// Cpu the daemon's builds use, in thousandths of a core.
    pub build_cpu_milli: u32,
    /// Memory builds could have, in MiB.
    pub build_mem_mb: u32,
    /// The owner wants the machine back.
    pub nah: bool,
}

impl Reading {
    pub fn parse(line: &str) -> Option<Reading> {
        let mut it = line.split_whitespace();
        let r = Reading {
            owner_cpu_milli: it.next()?.parse().ok()?,
            build_cpu_milli: it.next()?.parse().ok()?,
            build_mem_mb: it.next()?.parse().ok()?,
            nah: match it.next()? {
                "0" => false,
                "1" => true,
                _ => return None,
            },
        };
        it.next().is_none().then_some(r)
    }
}

/// Where a machine's owner says no, in their runtime directory: the Unix
/// time until which it holds. `triskaidekaphile nah` writes it on the machine itself.
pub const NAH_FILE: &str = "triskaidekaphile-nah";

/// How a machine lends itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lending {
    /// A build machine: everything its owner does not use.
    All,
    /// Someone's machine: what they leave idle, at its least over the last
    /// readings, less a share always left to them.
    Spare,
}

/// Left to a spare machine's owner whatever their use: one core and 2 GiB,
/// so a build that starts in a quiet moment does not take the machine from
/// under them.
const OWNER_CPU_MILLI: u32 = 1000;
const OWNER_MEM_MB: u32 = 2048;

/// How many readings the room is taken over: 15 s. On a spare machine the
/// owner's use counts at its highest in that window, so it backs off within
/// one reading of the owner starting something and comes back only after a
/// quiet 15 s. On a build machine it is the average, since its services
/// come and go and none of them is someone at the keyboard.
const WINDOW: usize = 3;

/// How far a build machine's cpu is charged past what its owner leaves.
/// A build is charged its average parallelism, but builds alternate serial
/// phases (configure, linking, single-threaded tests) with bursts on every
/// core, and charges summed to the machine's size left cores idle: on the
/// wide bench, alone on luna, 4-5 builds ran where Nix ran 8 and finished
/// in 1,309 s against 1,598 s. Cpu is shared by time, so running over costs
/// little; memory is not, and is never overcommitted.
pub const CPU_OVERCOMMIT: f64 = 1.5;

/// The capacity to give the scheduler for a machine of size `total` with
/// `used` charged to the jobs running there, from its recent readings.
///
/// A build machine's cpu is what its owner leaves, times `CPU_OVERCOMMIT`,
/// and never so little that nothing of ours runs there: when another load
/// took all of luna for a while, a run sat idle for 200 s. A spare machine
/// lends strictly: its owner's highest recent use and a share always left
/// to them are taken out, and so is whatever the builds already there use
/// beyond their charges.
pub fn capacity(
    total: Resources,
    used: Resources,
    recent: &VecDeque<Reading>,
    lending: Lending,
) -> Resources {
    if recent.back().is_some_and(|r| r.nah) {
        return Resources {
            cpu_milli: 0,
            mem_mb: 0,
            ..total
        };
    }
    let Some(last) = recent.back() else {
        return match lending {
            // nothing read yet: a build machine is taken at its size, a
            // spare one lends nothing until it has been looked at
            Lending::All => overcommitted(total),
            Lending::Spare => Resources {
                cpu_milli: 0,
                mem_mb: 0,
                ..total
            },
        };
    };
    let n = recent.len() as u32;
    match lending {
        Lending::All => {
            let owner = recent.iter().map(|r| r.owner_cpu_milli).sum::<u32>() / n;
            let build_mem = recent.iter().map(|r| r.build_mem_mb).sum::<u32>() / n;
            let left = f64::from(total.cpu_milli.saturating_sub(owner));
            let mut cpu = (left * CPU_OVERCOMMIT) as u32;
            if used.cpu_milli == 0 {
                cpu = cpu.max(total.cpu_milli);
            }
            Resources {
                cpu_milli: cpu,
                mem_mb: total.mem_mb.min(build_mem),
                ..total
            }
        }
        Lending::Spare => {
            let owner = recent.iter().map(|r| r.owner_cpu_milli).max().unwrap_or(0);
            let build_mem = recent.iter().map(|r| r.build_mem_mb).min().unwrap_or(0);
            // builds using more than they were charged take that from the room
            let excess = last.build_cpu_milli.saturating_sub(used.cpu_milli);
            Resources {
                cpu_milli: total
                    .cpu_milli
                    .saturating_sub(owner + OWNER_CPU_MILLI + excess),
                mem_mb: total.mem_mb.min(build_mem.saturating_sub(OWNER_MEM_MB)),
                ..total
            }
        }
    }
}

/// A build machine not watched: its size, its cpu overcommitted.
pub fn overcommitted(total: Resources) -> Resources {
    Resources {
        cpu_milli: (f64::from(total.cpu_milli) * CPU_OVERCOMMIT) as u32,
        ..total
    }
}

/// The sampler running on a machine, and its latest readings.
pub struct Watch {
    recent: Arc<Mutex<VecDeque<Reading>>>,
    /// The sampler running now, if the machine answers.
    child: Arc<Mutex<Option<Child>>>,
    stopped: Arc<AtomicBool>,
}

/// How long after its sampler ended a machine is asked again. A laptop shut
/// or a desktop asleep is how a pool is, not a fault, and it comes back.
const SAMPLER_AGAIN: Duration = Duration::from_secs(15);

impl Watch {
    /// Starts the sampler with `argv` in front of it: `["sh", "-c"]` for this
    /// machine, or an ssh command line, and starts it again whenever it ends,
    /// until dropped. With `notify_for`, the machine's owner is told when
    /// builds for that host start there.
    pub fn start(argv: &[String], notify_for: Option<&str>) -> Watch {
        let script = match notify_for {
            // single quotes, so neither shell on the way expands the name
            Some(from) => format!(
                "TK_NOTIFY=1 TK_FROM='{}'\n{SAMPLER}",
                from.replace('\'', "")
            ),
            None => SAMPLER.to_string(),
        };
        let recent = Arc::new(Mutex::new(VecDeque::new()));
        let child = Arc::new(Mutex::new(None));
        let stopped = Arc::new(AtomicBool::new(false));
        let (feed, running, stop) = (recent.clone(), child.clone(), stopped.clone());
        let argv = argv.to_vec();
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let spawned = Command::new(&argv[0])
                    .args(&argv[1..])
                    .arg(&script)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn();
                if let Ok(mut c) = spawned {
                    let out = c.stdout.take().expect("piped");
                    *running.lock().expect("sampler") = Some(c);
                    // dropped while it spawned: Drop found nothing to kill
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    for line in BufReader::new(out).lines().map_while(Result::ok) {
                        if let Some(r) = Reading::parse(&line) {
                            let mut q = feed.lock().expect("readings");
                            q.push_back(r);
                            while q.len() > WINDOW {
                                q.pop_front();
                            }
                        }
                    }
                    if let Some(mut c) = running.lock().expect("sampler").take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }
                // the sampler ended: its last readings would go stale, so
                // they go, and the machine is taken as if never read
                feed.lock().expect("readings").clear();
                let again = Instant::now() + SAMPLER_AGAIN;
                while Instant::now() < again && !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(200));
                }
            }
            if let Some(mut c) = running.lock().expect("sampler").take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        });
        Watch {
            recent,
            child,
            stopped,
        }
    }

    pub fn capacity(&self, total: Resources, used: Resources, lending: Lending) -> Resources {
        capacity(total, used, &self.recent.lock().expect("readings"), lending)
    }

    /// The last reading, if the sampler is up.
    pub fn latest(&self) -> Option<Reading> {
        self.recent.lock().expect("readings").back().copied()
    }

    /// The owner has said no, as of the last reading.
    pub fn says_no(&self) -> bool {
        self.recent
            .lock()
            .expect("readings")
            .back()
            .is_some_and(|r| r.nah)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(mut c) = self.child.lock().expect("sampler").take() {
            let _ = c.kill();
            let _ = c.wait();
        }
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

    fn r(owner: u32, builds: u32, mem: u32) -> Reading {
        Reading {
            owner_cpu_milli: owner,
            build_cpu_milli: builds,
            build_mem_mb: mem,
            nah: false,
        }
    }

    fn used(cpu: u32) -> Resources {
        Resources {
            cpu_milli: cpu,
            ..Resources::default()
        }
    }

    #[test]
    fn reads_the_sampler() {
        assert_eq!(
            Reading::parse("1530 2000 9120 0"),
            Some(r(1530, 2000, 9120))
        );
        assert_eq!(
            Reading::parse("1530 2000 9120 1"),
            Some(Reading {
                nah: true,
                ..r(1530, 2000, 9120)
            })
        );
        assert_eq!(Reading::parse("1530 9120 0"), None);
        assert_eq!(Reading::parse("1530 1 9120 7"), None);
        assert_eq!(Reading::parse("1530 1 9120 0 0"), None);
        assert_eq!(Reading::parse("x 1 9120 0"), None);
    }

    #[test]
    fn an_owner_who_says_no_gets_the_whole_machine_back() {
        let q = VecDeque::from([
            r(100, 4000, 20000),
            Reading {
                nah: true,
                ..r(100, 4000, 20000)
            },
        ]);
        for lending in [Lending::All, Lending::Spare] {
            let cap = capacity(MACHINE, used(4000), &q, lending);
            assert_eq!((cap.cpu_milli, cap.mem_mb), (0, 0));
        }
    }

    #[test]
    fn a_busy_home_server_lends_what_its_services_leave_overcommitted() {
        // luna: 2 cores of services; 6 left, charged up to 9
        let q = VecDeque::from([r(2000, 3000, 20000)]);
        let cap = capacity(MACHINE, used(3000), &q, Lending::All);
        assert_eq!(cap.cpu_milli, 9000);
    }

    #[test]
    fn a_build_machine_taken_by_something_else_still_runs_one_job() {
        let q = VecDeque::from([r(8000, 0, 20000)]);
        assert_eq!(capacity(MACHINE, used(0), &q, Lending::All).cpu_milli, 8000);
        // and nothing more once it does
        assert_eq!(capacity(MACHINE, used(4000), &q, Lending::All).cpu_milli, 0);
    }

    #[test]
    fn builds_over_running_their_charge_take_from_a_desktops_room() {
        // charged 2 cores, really using 4: 8 - 0.1 - 1 - 2 over
        let q = VecDeque::from([r(100, 4000, 20000)]);
        let cap = capacity(MACHINE, used(2000), &q, Lending::Spare);
        assert_eq!(cap.cpu_milli, 8000 - 100 - 1000 - 2000);
    }

    #[test]
    fn an_idle_desktop_lends_all_but_the_owners_share() {
        let q = VecDeque::from([r(200, 0, 16000)]);
        let cap = capacity(MACHINE, used(0), &q, Lending::Spare);
        assert_eq!(cap.cpu_milli, 8000 - 200 - 1000);
        // capped at what the executor was described with
        assert_eq!(cap.mem_mb, 12000);
    }

    #[test]
    fn the_owner_starting_something_takes_a_desktops_room_at_once() {
        // quiet, then a compile of their own on six cores
        let q = VecDeque::from([r(100, 0, 14000), r(100, 0, 14000), r(6000, 0, 9000)]);
        let cap = capacity(MACHINE, used(0), &q, Lending::Spare);
        assert_eq!(cap.cpu_milli, 1000);
        assert_eq!(cap.mem_mb, 9000 - 2048);
        // where a build machine would average it out, and overcommit
        let cap = capacity(MACHINE, used(2000), &q, Lending::All);
        assert_eq!(cap.cpu_milli, ((8000 - 2066) as f64 * 1.5) as u32);
        // a desktop fully in use lends nothing
        let busy = VecDeque::from([r(8000, 0, 1000)]);
        let cap = capacity(MACHINE, used(0), &busy, Lending::Spare);
        assert_eq!((cap.cpu_milli, cap.mem_mb), (0, 0));
    }

    #[test]
    fn before_the_first_reading() {
        let none = VecDeque::new();
        assert_eq!(
            capacity(MACHINE, used(0), &none, Lending::All),
            overcommitted(MACHINE)
        );
        let cap = capacity(MACHINE, used(0), &none, Lending::Spare);
        assert_eq!((cap.cpu_milli, cap.mem_mb), (0, 0));
    }

    #[test]
    fn the_sampler_reads_this_machine() {
        let w = Watch::start(&["sh".into(), "-c".into()], None);
        let t = std::time::Instant::now();
        while w.recent.lock().unwrap().is_empty() {
            assert!(t.elapsed().as_secs() < 10, "no reading from the sampler");
            thread::sleep(std::time::Duration::from_millis(100));
        }
        let q = w.recent.lock().unwrap();
        assert!(q[0].build_mem_mb > 0);
    }

    /// A machine that is off now is asked again, and dropping the watch
    /// stops the asking.
    #[test]
    fn the_sampler_comes_back_and_stops_when_dropped() {
        let w = Watch::start(&["false".into()], None);
        thread::sleep(Duration::from_millis(300));
        assert!(w.recent.lock().unwrap().is_empty());
        let child = w.child.clone();
        let stopped = w.stopped.clone();
        drop(w);
        assert!(stopped.load(Ordering::Relaxed));
        assert!(child.lock().unwrap().is_none());
    }
}
