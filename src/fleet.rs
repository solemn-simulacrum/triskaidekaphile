//! What every machine is doing now, for `triskaidekaphile ps` and `top`.
//!
//! Two feeds per machine, each on its own thread:
//!
//! - its daemon's active builds (Determinate Nix's `QueryActiveBuilds`,
//!   `worker::active`), over the same transport a run would use, on one
//!   connection held open and asked once a second;
//! - its cpu, memory and pressure, from a small script that prints raw
//!   `/proc` snapshots once a second, locally or over ssh. The rates are
//!   worked out here from two snapshots, so the script holds no state and
//!   the arithmetic has tests.
//!
//! Unlike the run's sampler (`load`), nothing here keeps a machine awake or
//! tells its owner anything: looking is not borrowing.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::worker::active::{ActiveBuild, Process};
use crate::worker::{Connection, Transport};

/// Prints a snapshot a second, each ended by `end`: the `cpu` lines of
/// /proc/stat, MemTotal and MemAvailable, the `some avg10` of each
/// pressure file, and the cpu the Nix daemon's cgroup has used. It ends on
/// the first write after its reader goes.
const STATS: &str = r#"
cg=/sys/fs/cgroup/system.slice/nix-daemon.service
echo "host $(uname -n)"
while :; do
  grep '^cpu' /proc/stat
  grep -E '^(MemTotal|MemAvailable):' /proc/meminfo
  for r in cpu io memory; do echo "psi-$r $(head -n1 /proc/pressure/$r 2>/dev/null)"; done
  echo "nix $(awk '/^usage_usec/ { print $2 }' $cg/cpu.stat 2>/dev/null)"
  echo end || exit 0
  sleep 1
done
"#;

/// Linux reports /proc/stat in USER_HZ, which is 100 on every architecture.
const USER_HZ: f64 = 100.0;
/// How many stats readings a host keeps, for its graph.
pub const HISTORY: usize = 300;

/// A machine to watch.
#[derive(Debug, Clone)]
pub struct Target {
    /// The store URL, as the machines file has it.
    pub url: String,
    /// Shown in place of the URL: the host, or "local".
    pub label: String,
    /// Prefix that runs a shell command there.
    shell: Vec<String>,
    pub spare: bool,
}

impl Target {
    pub fn new(url: &str, spare: bool) -> Target {
        match crate::executor::ssh_host(url) {
            Some(host) => Target {
                url: url.to_string(),
                label: host.split('.').next().unwrap_or(&host).to_string(),
                shell: crate::worker::ssh_argv(&host),
                spare,
            },
            None => Target {
                url: url.to_string(),
                label: "local".into(),
                shell: vec!["sh".into(), "-c".into()],
                spare,
            },
        }
    }
}

/// One `/proc` snapshot, as the script printed it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    /// Total and idle (idle + iowait) jiffies: all cpus first, then each.
    cpus: Vec<(u64, u64)>,
    mem_total_kb: u64,
    mem_avail_kb: u64,
    /// `some avg10` of cpu, io and memory pressure, in percent.
    psi: [f32; 3],
    /// usage_usec of nix-daemon.service, when readable.
    nix_usec: Option<u64>,
}

impl Snapshot {
    fn line(&mut self, line: &str) {
        let mut f = line.split_whitespace();
        let Some(key) = f.next() else { return };
        if key.starts_with("cpu") {
            let v: Vec<u64> = f.filter_map(|x| x.parse().ok()).collect();
            if v.len() >= 5 {
                // user nice system idle iowait irq softirq steal: guest is
                // already inside user
                let total: u64 = v.iter().take(8).sum();
                self.cpus.push((total, v[3] + v[4]));
            }
            return;
        }
        match key {
            "MemTotal:" => self.mem_total_kb = f.next().and_then(|x| x.parse().ok()).unwrap_or(0),
            "MemAvailable:" => {
                self.mem_avail_kb = f.next().and_then(|x| x.parse().ok()).unwrap_or(0)
            }
            "psi-cpu" | "psi-io" | "psi-memory" => {
                let i = match key {
                    "psi-cpu" => 0,
                    "psi-io" => 1,
                    _ => 2,
                };
                self.psi[i] = f
                    .find_map(|x| x.strip_prefix("avg10="))
                    .and_then(|x| x.parse().ok())
                    .unwrap_or(0.0);
            }
            "nix" => self.nix_usec = f.next().and_then(|x| x.parse().ok()),
            _ => {}
        }
    }
}

/// A machine's load between two snapshots.
#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    /// Busy share of each cpu, 0 to 1.
    pub per_cpu: Vec<f32>,
    /// Cores busy in all.
    pub busy: f32,
    /// Cores the Nix daemon's builds used.
    pub nix: f32,
    pub mem_total_mb: u64,
    pub mem_used_mb: u64,
    /// `some avg10` of cpu, io and memory, in percent.
    pub psi: [f32; 3],
}

impl Stats {
    pub fn between(a: &Snapshot, b: &Snapshot) -> Option<Stats> {
        if a.cpus.len() != b.cpus.len() || b.cpus.len() < 2 {
            return None;
        }
        let share = |i: usize| {
            let (t0, i0) = a.cpus[i];
            let (t1, i1) = b.cpus[i];
            let dt = t1.saturating_sub(t0);
            if dt == 0 {
                return 0.0;
            }
            (1.0 - i1.saturating_sub(i0) as f64 / dt as f64).clamp(0.0, 1.0) as f32
        };
        let n = b.cpus.len() - 1;
        let per_cpu: Vec<f32> = (1..=n).map(share).collect();
        let busy = share(0) * n as f32;
        // the wall time between them, from the all-cpus line
        let secs = b.cpus[0].0.saturating_sub(a.cpus[0].0) as f64 / n as f64 / USER_HZ;
        let nix = match (a.nix_usec, b.nix_usec) {
            (Some(x), Some(y)) if secs > 0.0 => (y.saturating_sub(x) as f64 / 1e6 / secs) as f32,
            _ => 0.0,
        };
        Some(Stats {
            per_cpu,
            busy,
            nix: nix.min(n as f32),
            mem_total_mb: b.mem_total_kb / 1024,
            mem_used_mb: b.mem_total_kb.saturating_sub(b.mem_avail_kb) / 1024,
            psi: b.psi,
        })
    }

    pub fn cores(&self) -> usize {
        self.per_cpu.len()
    }
}

/// The daemon's builds, as far as it could say.
#[derive(Debug, Clone)]
pub enum Builds {
    /// Not asked yet.
    Pending,
    /// The daemon doesn't have `QueryActiveBuilds` (upstream Nix).
    Unsupported {
        daemon: String,
    },
    Known(Vec<Build>),
    /// The machine doesn't answer: shut, asleep, or off the network. A pool
    /// of people's machines is like that, so this is not an error.
    Away {
        why: String,
    },
}

/// An active build with the rates worked out from the last reading.
#[derive(Debug, Clone)]
pub struct Build {
    pub info: ActiveBuild,
    /// Cores in use, over the last second.
    pub cpu_rate: f32,
    /// Each process's cores in use, by pid.
    pub process_rates: BTreeMap<u32, f32>,
}

impl Build {
    pub fn age(&self, now: SystemTime) -> Duration {
        now.duration_since(self.info.started).unwrap_or_default()
    }

    /// Wedged: no live process for over a minute (`ActiveBuild::looks_wedged`;
    /// a build that has only just started may not have its processes yet).
    pub fn wedged(&self, now: SystemTime) -> bool {
        self.info.looks_wedged() && self.age(now) > Duration::from_secs(60)
    }

    /// Resident memory: the cgroup's, else the processes' summed (an
    /// overcount, shared pages count once per process).
    pub fn rss(&self) -> Option<u64> {
        self.info.rss.or_else(|| {
            self.info
                .processes
                .iter()
                .map(|p| p.rss)
                .sum::<Option<u64>>()
        })
    }

    /// What it's doing, in a few words: the busiest process that isn't a
    /// shell, or else the newest.
    pub fn doing(&self) -> Option<&Process> {
        let ps = &self.info.processes;
        let shellish = |p: &Process| {
            let a0 = p
                .argv
                .first()
                .map(|a| a.rsplit('/').next().unwrap_or(a))
                .unwrap_or("");
            matches!(
                a0,
                "bash" | "sh" | "make" | "ninja" | "xargs" | "env" | "sleep" | ""
            )
        };
        ps.iter()
            .filter(|p| !shellish(p))
            .max_by(|a, b| {
                let ra = self.process_rates.get(&a.pid).copied().unwrap_or(0.0);
                let rb = self.process_rates.get(&b.pid).copied().unwrap_or(0.0);
                ra.total_cmp(&rb).then(a.pid.cmp(&b.pid))
            })
            .or_else(|| ps.iter().max_by_key(|p| p.pid))
    }
}

/// Everything known about one machine.
#[derive(Debug, Clone)]
pub struct Host {
    pub target: Target,
    /// `uname -n` there, once the script said it.
    pub hostname: Option<String>,
    pub stats: Option<Stats>,
    /// Busy and Nix cores, oldest first.
    pub history: VecDeque<(f32, f32)>,
    pub builds: Builds,
    /// Something wrong here other than the machine being away, such as
    /// its sampler failing to start.
    pub error: Option<String>,
    pub daemon_version: Option<String>,
}

impl Host {
    pub fn new(target: Target) -> Host {
        Host {
            target,
            hostname: None,
            stats: None,
            history: VecDeque::new(),
            builds: Builds::Pending,
            error: None,
            daemon_version: None,
        }
    }

    pub fn name(&self) -> &str {
        self.hostname.as_deref().unwrap_or(&self.target.label)
    }
}

/// The watched machines, updated by their threads.
pub struct Fleet {
    pub hosts: Vec<Arc<Mutex<Host>>>,
    children: Vec<Arc<Mutex<Option<Child>>>>,
    /// Descriptions being taken of machines seen for the first time.
    remembering: Arc<AtomicUsize>,
}

impl Drop for Fleet {
    fn drop(&mut self) {
        for c in &self.children {
            if let Some(mut c) = c.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

impl Fleet {
    /// Starts watching: one stats feed and one builds feed per target,
    /// every `every`.
    pub fn watch(targets: Vec<Target>, every: Duration) -> Fleet {
        let mut hosts = Vec::new();
        let mut children = Vec::new();
        let remembering = Arc::new(AtomicUsize::new(0));
        for t in targets {
            let host = Arc::new(Mutex::new(Host::new(t.clone())));
            children.push(spawn_stats(&t, host.clone(), remembering.clone()));
            spawn_builds(&t, host.clone(), every);
            hosts.push(host);
        }
        Fleet {
            hosts,
            children,
            remembering,
        }
    }

    /// Whether a machine seen for the first time is still being described.
    pub fn remembering(&self) -> bool {
        self.remembering.load(Ordering::Relaxed) > 0
    }

    /// A copy of every host's state.
    pub fn snapshot(&self) -> Vec<Host> {
        self.hosts
            .iter()
            .map(|h| h.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .collect()
    }
}

/// How long after a machine's stats feed ended it is asked again: a laptop
/// that opens shows up in a `top` that was already running.
const STATS_AGAIN: Duration = Duration::from_secs(15);

fn spawn_stats(
    t: &Target,
    host: Arc<Mutex<Host>>,
    remembering: Arc<AtomicUsize>,
) -> Arc<Mutex<Option<Child>>> {
    let slot = Arc::new(Mutex::new(None));
    let held = slot.clone();
    let shell = t.shell.clone();
    let url = t.url.clone();
    thread::spawn(move || {
        let mut unknown =
            crate::executor::ssh_host(&url).filter(|h| crate::executor::remembered(h).is_none());
        loop {
            let child = Command::new(&shell[0])
                .args(&shell[1..])
                .arg(STATS)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(e) => {
                    host.lock().unwrap_or_else(|e| e.into_inner()).error =
                        Some(format!("stats: {e}"));
                    return;
                }
            };
            let out = child.stdout.take().expect("piped");
            *held.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
            let mut last: Option<Snapshot> = None;
            let mut cur = Snapshot::default();
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(name) = line.strip_prefix("host ") {
                    // the same machine can be watched over ssh and grpc at once
                    let via = if url.starts_with("grpc://") {
                        " (grpc)"
                    } else {
                        ""
                    };
                    host.lock().unwrap_or_else(|e| e.into_inner()).hostname =
                        Some(format!("{}{via}", name.trim()));
                    // A machine that is on rarely (a work laptop) may next
                    // be on in the middle of a run, which can only take it
                    // in if it was described before: so whoever sees it
                    // first remembers it.
                    if let Some(h) = unknown.take() {
                        remembering.fetch_add(1, Ordering::Relaxed);
                        let remembering = remembering.clone();
                        thread::spawn(move || {
                            let _ = crate::executor::describe_ssh(&h);
                            remembering.fetch_sub(1, Ordering::Relaxed);
                        });
                    }
                    continue;
                }
                if line != "end" {
                    cur.line(&line);
                    continue;
                }
                let snap = std::mem::take(&mut cur);
                if let Some(prev) = &last
                    && let Some(s) = Stats::between(prev, &snap)
                {
                    let mut h = host.lock().unwrap_or_else(|e| e.into_inner());
                    h.history.push_back((s.busy, s.nix));
                    while h.history.len() > HISTORY {
                        h.history.pop_front();
                    }
                    h.stats = Some(s);
                }
                last = Some(snap);
            }
            if let Some(mut c) = held.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            host.lock().unwrap_or_else(|e| e.into_inner()).stats = None;
            thread::sleep(STATS_AGAIN);
        }
    });
    slot
}

fn spawn_builds(t: &Target, host: Arc<Mutex<Host>>, every: Duration) {
    let url = t.url.clone();
    thread::spawn(move || {
        let mut conn: Option<Connection> = None;
        // last cpu reading per build and per process, for the rates
        let mut seen: BTreeMap<(u32, u32), (Instant, Duration)> = BTreeMap::new();
        let mut seen_proc: BTreeMap<u32, (Instant, Duration)> = BTreeMap::new();
        loop {
            let started = Instant::now();
            if conn.is_none() {
                match Transport::parse(&url)
                    .map_err(crate::worker::Error::Protocol)
                    .and_then(|t| Connection::open(&t))
                {
                    Ok(c) => {
                        c.mute();
                        host.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .daemon_version = Some(c.daemon_version.clone());
                        conn = Some(c);
                    }
                    Err(e) => {
                        host.lock().unwrap_or_else(|e| e.into_inner()).builds =
                            Builds::Away { why: e.to_string() };
                        thread::sleep(Duration::from_secs(5));
                        continue;
                    }
                }
            }
            let c = conn.as_mut().expect("opened");
            match c.query_active_builds() {
                Ok(None) => {
                    let daemon = c.daemon_version.clone();
                    host.lock().unwrap_or_else(|e| e.into_inner()).builds =
                        Builds::Unsupported { daemon };
                    // it won't learn the op while this connection lives
                    thread::sleep(Duration::from_secs(30));
                    conn = None;
                    continue;
                }
                Ok(Some(list)) => {
                    let now = Instant::now();
                    let builds = rates(list, now, &mut seen, &mut seen_proc);
                    let mut h = host.lock().unwrap_or_else(|e| e.into_inner());
                    h.builds = Builds::Known(builds);
                }
                Err(e) => {
                    host.lock().unwrap_or_else(|e| e.into_inner()).builds =
                        Builds::Away { why: e.to_string() };
                    conn = None;
                }
            }
            thread::sleep(every.saturating_sub(started.elapsed()));
        }
    });
}

/// Rates from the cpu each build and process used since the last reading.
/// What finished is forgotten.
fn rates(
    list: Vec<ActiveBuild>,
    now: Instant,
    seen: &mut BTreeMap<(u32, u32), (Instant, Duration)>,
    seen_proc: &mut BTreeMap<u32, (Instant, Duration)>,
) -> Vec<Build> {
    let rate = |prev: Option<&(Instant, Duration)>, cpu: Duration| match prev {
        Some((t, c)) if now > *t => {
            (cpu.saturating_sub(*c).as_secs_f64() / now.duration_since(*t).as_secs_f64()) as f32
        }
        _ => 0.0,
    };
    let mut next = BTreeMap::new();
    let mut next_proc = BTreeMap::new();
    let builds = list
        .into_iter()
        .map(|info| {
            let mut process_rates = BTreeMap::new();
            let mut summed = Duration::ZERO;
            for p in &info.processes {
                let cpu = p.cpu.unwrap_or_default() + p.children_cpu.unwrap_or_default();
                summed += cpu;
                process_rates.insert(p.pid, rate(seen_proc.get(&p.pid), cpu));
                next_proc.insert(p.pid, (now, cpu));
            }
            // the cgroup's, which counts exited processes too, else the
            // processes' own
            let cpu = info.cpu.unwrap_or(summed);
            let key = (info.nix_pid, info.main_pid);
            let cpu_rate = rate(seen.get(&key), cpu);
            next.insert(key, (now, cpu));
            Build {
                info,
                cpu_rate,
                process_rates,
            }
        })
        .collect();
    *seen = next;
    *seen_proc = next_proc;
    builds
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(lines: &str) -> Snapshot {
        let mut s = Snapshot::default();
        for l in lines.lines() {
            s.line(l.trim());
        }
        s
    }

    #[test]
    fn stats_from_two_snapshots() {
        // two cpus, one second (200 jiffies over 2 cpus at 100 Hz)
        let a = snap(
            "cpu  100 0 100 700 100 0 0 0 0 0
             cpu0 50 0 50 350 50 0 0 0 0 0
             cpu1 50 0 50 350 50 0 0 0 0 0
             MemTotal: 8388608 kB
             MemAvailable: 4194304 kB
             psi-cpu some avg10=1.50 avg60=0.00 avg300=0.00 total=0
             psi-io some avg10=20.00 avg60=0.00 avg300=0.00 total=0
             psi-memory
             nix 1000000",
        );
        let b = snap(
            "cpu  250 0 100 750 100 0 0 0 0 0
             cpu0 150 0 50 350 50 0 0 0 0 0
             cpu1 100 0 50 400 50 0 0 0 0 0
             MemTotal: 8388608 kB
             MemAvailable: 2097152 kB
             psi-cpu some avg10=2.00 avg60=0.00 avg300=0.00 total=0
             psi-io some avg10=20.00 avg60=0.00 avg300=0.00 total=0
             psi-memory
             nix 2000000",
        );
        let s = Stats::between(&a, &b).unwrap();
        assert_eq!(s.cores(), 2);
        assert_eq!(s.per_cpu, vec![1.0, 0.5]);
        assert!((s.busy - 1.5).abs() < 1e-6);
        // 1 s of cgroup cpu in 1 s
        assert!((s.nix - 1.0).abs() < 1e-6);
        assert_eq!((s.mem_total_mb, s.mem_used_mb), (8192, 6144));
        assert_eq!(s.psi, [2.0, 20.0, 0.0]);
    }

    #[test]
    fn no_stats_from_mismatched_snapshots() {
        let a = snap("cpu 1 0 0 1 0\ncpu0 1 0 0 1 0");
        let b = snap("cpu 2 0 0 2 0\ncpu0 1 0 0 1 0\ncpu1 1 0 0 1 0");
        assert!(Stats::between(&a, &b).is_none());
    }

    #[test]
    fn rates_follow_builds_and_forget_finished_ones() {
        let json = |cpu: f64| {
            format!(
                r#"[{{"type":"build","nixPid":1,"clientPid":null,"clientUid":null,"mainPid":2,
                "mainUser":{{"uid":30001,"name":"nixbld1"}},"cgroup":null,"startTime":0,
                "derivation":"jsfpay8di9h7wcn5gya0skj9s1ija7hc-x.drv","utime":{cpu},"stime":0,"rss":null,
                "processes":[{{"pid":2,"parentPid":1,"user":{{"uid":30001,"name":null}},"argv":["cc"],
                "utime":{cpu},"stime":0,"cutime":0,"cstime":0,"rss":10}}]}}]"#
            )
        };
        let (mut seen, mut seen_proc) = (BTreeMap::new(), BTreeMap::new());
        let t0 = Instant::now();
        let first = rates(
            crate::worker::active::parse(&json(1.0)).unwrap(),
            t0,
            &mut seen,
            &mut seen_proc,
        );
        assert_eq!(first[0].cpu_rate, 0.0);
        let t1 = t0 + Duration::from_secs(2);
        let second = rates(
            crate::worker::active::parse(&json(5.0)).unwrap(),
            t1,
            &mut seen,
            &mut seen_proc,
        );
        assert!((second[0].cpu_rate - 2.0).abs() < 1e-3);
        assert!((second[0].process_rates[&2] - 2.0).abs() < 1e-3);
        assert_eq!(second[0].doing().unwrap().argv[0], "cc");
        rates(Vec::new(), t1, &mut seen, &mut seen_proc);
        assert!(seen.is_empty() && seen_proc.is_empty());
    }
}
