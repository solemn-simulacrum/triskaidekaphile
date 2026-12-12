//! An executor is a store the worker protocol can reach, with the machine
//! behind it. It holds a pool of open connections, since each one is a
//! daemon worker that does one thing at a time.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::cost::Resources;
use crate::plan::StoreQuery;
use crate::store::path::StorePath;
use crate::worker::{self, Connection, Options, Substitutable, Transport};

/// What a machine is, as plain data: all the placer and the estimates
/// read of it, so they can run against machines that are only described.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    /// The URL it was given.
    pub name: String,
    /// The machine, which is what a link measurement belongs to: two chroot
    /// stores on one host share its network.
    pub host: String,
    pub cap: Resources,
    /// Physical cores (`Machine::physical_cores`), for how crowded it is.
    pub physical_cores: u32,
    pub platform: Platform,
    /// A build's time here over its time on a speed-1.0 machine, from the
    /// probe (`Machine::speed`).
    pub speed: f64,
    pub role: Role,
    /// The RAM build dir a build here may be given (`crate::scratch`):
    /// only where the machine has one and this store's builds run in its
    /// own daemon (`Transport::builds_in_system_daemon`).
    pub ram_dir: Option<RamDir>,
}

/// A build dir in RAM that a machine offers: a tmpfs at
/// `ram_build_dir_path()`, which nixconf declares on every build-pool
/// member at a quarter of its RAM. Nix's own `build-dir` stays on disk, so
/// only builds triskaidekaphile sends there use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RamDir {
    pub path: String,
    /// Its free space when the machine was described, in MiB: the most a
    /// run puts there at once. Builds of another run on the machine at the
    /// same time are not seen; one that then runs out of room fails, and
    /// is built again on disk (`crate::drive`).
    pub free_mb: u32,
}

/// Where a machine's RAM build dir is looked for. Nix refuses a build dir
/// below anything world-writable, which rules out `/tmp` and `/dev/shm`;
/// `/nix/var/nix` is root's.
pub const RAM_BUILD_DIR: &str = "/nix/var/nix/builds-ram";

/// `RAM_BUILD_DIR`, or what `TRISKAIDEKAPHILE_RAM_BUILD_DIR` names: another
/// path, to try a machine whose tmpfs is elsewhere, or `off`, for every
/// build on disk (a bench's baseline).
pub fn ram_build_dir_path() -> Option<String> {
    match std::env::var("TRISKAIDEKAPHILE_RAM_BUILD_DIR") {
        Ok(v) if v == "off" => None,
        // it goes into a shell command line, here and over ssh
        Ok(p)
            if p.starts_with('/')
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/_.-".contains(&b)) =>
        {
            Some(p)
        }
        _ => Some(RAM_BUILD_DIR.to_string()),
    }
}

impl Profile {
    /// `host` names the machine for history: `ssh:HOST` for a remote one,
    /// whether its store is reached over ssh-ng or grpc, so the two
    /// transports to one machine share what was learned there (link speeds,
    /// overrun, job times). `ssh-ng://user@h` keeps its `user@`, as it
    /// always has, so only `ssh-ng://h` and `grpc://h:PORT` meet.
    pub fn new(name: String, cap: Resources, platform: Platform) -> Profile {
        let host = match ssh_host(&name) {
            Some(h) => format!("ssh:{h}"),
            None => "local".to_string(),
        };
        Profile {
            name,
            host,
            physical_cores: cap.cpu_milli / 1000,
            cap,
            platform,
            speed: 1.0,
            role: Role::Dedicated,
            ram_dir: None,
        }
    }

    pub fn is_spare(&self) -> bool {
        self.role == Role::Spare
    }

    pub fn seat(&self) -> crate::cost::Seat<'_> {
        crate::cost::Seat {
            host: &self.host,
            cap: self.cap,
            speed: self.speed,
        }
    }
}

/// A machine as the run reaches it: its `Profile`, and the connections,
/// sampler and asking-after that go with it.
pub struct Executor {
    pub profile: Profile,
    pub transport: Transport,
    /// The machine's load, read from it. `None` where builds do not run in
    /// `nix-daemon.service` (a chroot store), which would read as its
    /// owner's: there the charges are all there is.
    pub watch: Option<crate::load::Watch>,
    /// Whether it answered before the run began. One planned for from its
    /// remembered description is asked off the run's thread instead, and
    /// takes work when it answers.
    pub reached: bool,
    idle: Mutex<Vec<Connection>>,
    gate: Gate,
    look: Arc<Mutex<Look>>,
}

/// The run's asking after a machine that is away.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Look {
    /// Last asked at `since`, or never.
    Waiting { since: Option<Instant> },
    /// A probe is out: the run's opening handshake, or a later look.
    Asking { opening: bool },
    /// It answered, and the driver has yet to take it.
    Answered(Answer),
}

/// What a machine that was not up said when it answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// `, Nix 2.x, trusted`.
    pub hello: String,
    /// Whether it answered a later look, not the opening handshake: it was
    /// found away and came back, which is a machine joining the run.
    pub came_back: bool,
}

/// How often a machine that is away is asked whether it is back.
pub const LOOK_EVERY: Duration = Duration::from_secs(15);

/// How many new ssh connections to one machine may be mid-handshake at
/// once. sshd's default `MaxStartups 10:30:100` starts dropping
/// unauthenticated connections past 10, and a run's start opens one per
/// job: in three1 and three2, about 20 to saturn at t=0, one was reset, the
/// probe that followed was reset too, and saturn was out of the run with 19
/// of its builds still going. Six leaves room for other clients, such as
/// Nix's own build hook.
const HANDSHAKES: usize = 6;

/// Lets at most `max` callers through at once.
struct Gate {
    inside: Mutex<usize>,
    left: Condvar,
    max: usize,
}

impl Gate {
    fn new(max: usize) -> Gate {
        Gate {
            inside: Mutex::new(0),
            left: Condvar::new(),
            max,
        }
    }

    fn pass<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Leave<'a>(&'a Gate);
        impl Drop for Leave<'_> {
            fn drop(&mut self) {
                *self.0.inside.lock().expect("gate") -= 1;
                self.0.left.notify_one();
            }
        }
        {
            let mut n = self
                .left
                .wait_while(self.inside.lock().expect("gate"), |n| *n >= self.max)
                .expect("gate");
            *n += 1;
        }
        let _leave = Leave(self);
        f()
    }
}

/// What a machine is in the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// A build machine: whatever its owner's services leave is for builds.
    Dedicated,
    /// Someone's machine that lends what they are not using. It gets a job
    /// only when no dedicated executor can start it now, and only within
    /// what its watch reads as idle.
    Spare,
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

/// The ssh host behind a store URL, for what the worker protocol cannot
/// say about a machine: `describe_ssh` and its load sampler run a shell
/// there. An ssh-ng store's own host; a grpc store's host too, since gRPC
/// offers no shell, which is the one thing a grpc executor still needs ssh
/// for. `None` for a store on this machine.
pub fn ssh_host(url: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("ssh-ng://") {
        return Some(rest.split(['?', '/']).next().unwrap_or(rest).to_string());
    }
    match Transport::parse(url) {
        Ok(Transport::Grpc(ep)) => Some(ep.host),
        _ => None,
    }
}

/// How many handshakes `Executor::open` lets through at once. The limit is
/// sshd's (`HANDSHAKES`). A socket has none, and neither does grpc: a new
/// connection there is a new stream on the host's one HTTP/2 connection,
/// a HEADERS frame with no TCP, TLS or ssh handshake of its own, so
/// nothing at the far end counts unauthenticated starts.
fn handshake_limit(t: &Transport) -> usize {
    match t {
        Transport::Stdio { argv } if argv[0] == "ssh" => HANDSHAKES,
        Transport::Stdio { .. } | Transport::Unix(_) | Transport::Grpc(_) => usize::MAX,
    }
}

impl Executor {
    pub fn new(name: String, transport: Transport, cap: Resources, platform: Platform) -> Executor {
        let gate = Gate::new(handshake_limit(&transport));
        Executor {
            profile: Profile::new(name, cap, platform),
            transport,
            watch: None,
            reached: true,
            idle: Mutex::new(Vec::new()),
            gate,
            look: Arc::new(Mutex::new(Look::Waiting { since: None })),
        }
    }

    /// The run's handshake with a machine it planned for from memory,
    /// off the caller's thread: a machine that is up answers in a few
    /// hundred milliseconds, while waiting out one that is shut would cost
    /// every run its connect timeout.
    pub fn open_in_background(&self) {
        *self.look.lock().expect("look") = Look::Asking { opening: true };
        self.ask(true);
    }

    /// Asks, without waiting, whether the machine answers, unless it was
    /// asked within `LOOK_EVERY` or a probe is still out. Off a thread of
    /// its own, so a run that ends isn't held up by a machine's connect
    /// timeout.
    pub fn look_for(&self) {
        let mut look = self.look.lock().expect("look");
        match *look {
            Look::Waiting { since } if since.is_none_or(|t| t.elapsed() >= LOOK_EVERY) => {}
            _ => return,
        }
        *look = Look::Asking { opening: false };
        drop(look);
        self.ask(false);
    }

    fn ask(&self, opening: bool) {
        let (back, transport) = (self.look.clone(), self.transport.clone());
        thread::spawn(move || {
            let answer = Connection::open(&transport).ok().map(|c| Answer {
                hello: hello(&c),
                came_back: !opening,
            });
            *back.lock().expect("look") = match answer {
                Some(a) => Look::Answered(a),
                None => Look::Waiting {
                    since: Some(Instant::now()),
                },
            };
        });
    }

    /// What the machine said, if it answered since last asked; each answer
    /// is taken once.
    pub fn answered(&self) -> Option<Answer> {
        let mut look = self.look.lock().expect("look");
        if !matches!(*look, Look::Answered(_)) {
            return None;
        }
        match std::mem::replace(&mut *look, Look::Waiting { since: None }) {
            Look::Answered(a) => Some(a),
            _ => unreachable!("matched above"),
        }
    }

    /// It stopped answering (or never did): its idle connections go, and
    /// it is next asked after `LOOK_EVERY`.
    pub fn went_away(&self) {
        self.forget_idle();
        *self.look.lock().expect("look") = Look::Waiting {
            since: Some(Instant::now()),
        };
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
            Some(o) if self.profile.host != "local" => {
                self.open(&self.transport.with_options(o))?
            }
            _ => self.open(&self.transport)?,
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

    fn open(&self, t: &Transport) -> worker::Result<Connection> {
        self.gate.pass(|| Connection::open(t))
    }

    /// Whether a new connection gets through its handshake. A new one, since
    /// an idle one says nothing about the machine now; over ssh this is
    /// bounded by `worker::SSH_OPTIONS`' connect timeout.
    ///
    /// A connection reset or refused at once is tried again, twice, after
    /// 1 s and 2 s: sshd sheds a burst of handshakes that way, and one
    /// such reset took saturn out of a run. One that took longer is a
    /// machine that does not answer, and waiting on it again would hold up
    /// every job whose executor is being checked.
    pub fn probe(&self) -> bool {
        for pause in [0, 1, 2] {
            thread::sleep(Duration::from_secs(pause));
            let t = Instant::now();
            if self.open(&self.transport).is_ok() {
                return true;
            }
            if t.elapsed() > Duration::from_secs(3) {
                return false;
            }
        }
        false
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
pub struct FastQuery<'a, 'c> {
    pub daemon: Query<'a>,
    pub caches: &'a crate::prefetch::Caches<'c>,
}

impl StoreQuery for FastQuery<'_, '_> {
    type Error = worker::Error;

    fn valid(&mut self, paths: &[StorePath]) -> worker::Result<BTreeSet<StorePath>> {
        self.daemon.valid(paths)
    }

    fn substitutable(
        &mut self,
        paths: &[StorePath],
    ) -> worker::Result<BTreeMap<StorePath, Substitutable>> {
        use crate::prefetch::Answer;
        let mut found = BTreeMap::new();
        let mut unknown = Vec::new();
        for (p, a) in self.caches.ask(paths) {
            match a {
                Answer::Cached(info) => {
                    found.insert(p, info);
                }
                Answer::Nowhere => {}
                Answer::Unknown => unknown.push(p),
            }
        }
        // the daemon's answer, which is not remembered as a miss: a
        // substituter that did not answer may still have it
        for (p, info) in self.daemon.substitutable(&unknown)? {
            self.caches.remember(&p, &info);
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
///
/// It also times a fixed loop of awk arithmetic, three times, for a speed
/// probe: luna, pinned at 800 MHz by its governor, takes 667 ms where
/// Callisto takes 225 ms, and its builds were that much slower.
const DESCRIBE: &str = "echo \"cores $(nproc)\"; grep MemTotal /proc/meminfo; \
    echo \"physical $( (cat /sys/devices/system/cpu/cpu[0-9]*/topology/core_cpus_list 2>/dev/null \
      || cat /sys/devices/system/cpu/cpu[0-9]*/topology/thread_siblings_list 2>/dev/null) | sort -u | wc -l)\"; \
    echo \"arch $(uname -m)\"; \
    nix config show 2>/dev/null | grep -E '^(system|extra-platforms|system-features) = '; \
    for i in 1 2 3; do s=$(date +%s%N); awk 'BEGIN { for (i = 0; i < 2000000; i++) x += i * i }'; \
    e=$(date +%s%N); echo \"probe $(( (e - s) / 1000000 ))\"; done";

/// `DESCRIBE`, then the RAM build dir at `dir` with its free bytes, if it
/// is a tmpfs: anything else there is a disk, or nothing.
fn describe_script(dir: Option<&str>) -> String {
    let Some(dir) = dir else {
        return DESCRIBE.to_string();
    };
    format!(
        "{DESCRIBE}; d={dir}; set -- $(stat -f -c '%T %S %a' \"$d\" 2>/dev/null); \
         [ \"$1\" = tmpfs ] && echo \"ram-build-dir $d $(( $2 * $3 ))\"; true"
    )
}

/// The probe time of a speed-1.0 machine, in milliseconds: about a current
/// desktop core. Estimates and history are in that machine's seconds.
const PROBE_MS_AT_SPEED_1: f64 = 250.0;

/// A machine as triskaidekaphile plans for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    /// Threads, as `nproc` counts them.
    pub cores: u32,
    /// Cores, each thread sibling set counted once; `cores` where sysfs
    /// does not say.
    pub physical_cores: u32,
    pub mem_kb: u64,
    pub platform: Platform,
    /// The fastest of the probe's runs, in milliseconds.
    pub probe_ms: Option<u32>,
    pub ram_build_dir: Option<RamDir>,
}

impl Machine {
    /// From `DESCRIBE`'s output. A machine whose Nix cannot say its system
    /// (`nix config show` needs the `nix-command` feature) builds for its
    /// own architecture, as a Linux machine, which is what Nix would default
    /// to there.
    pub fn parse(text: &str) -> Option<Machine> {
        let mut cores = None;
        let mut physical: Option<u32> = None;
        let mut arch = None;
        let mut probe_ms: Option<u32> = None;
        let mut platform = Platform::default();
        let mut ram_build_dir = None;
        let looked_for = ram_build_dir_path();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("ram-build-dir ") {
                // a description remembered from a run that looked elsewhere
                // says nothing about where this one looks
                ram_build_dir = rest
                    .split_once(' ')
                    .filter(|(path, _)| looked_for.as_deref() == Some(*path))
                    .and_then(|(path, free)| {
                        Some(RamDir {
                            path: path.to_string(),
                            free_mb: u32::try_from(free.trim().parse::<u64>().ok()? >> 20).ok()?,
                        })
                    });
            } else if let Some(n) = line.strip_prefix("cores ") {
                cores = n.trim().parse().ok();
            } else if let Some(n) = line.strip_prefix("physical ") {
                physical = n.trim().parse().ok();
            } else if let Some(a) = line.strip_prefix("arch ") {
                arch = Some(a.trim().to_string());
            } else if let Some(ms) = line
                .strip_prefix("probe ")
                .and_then(|m| m.trim().parse().ok())
            {
                probe_ms = Some(probe_ms.map_or(ms, |p: u32| p.min(ms)));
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
        let cores = cores?;
        Some(Machine {
            cores,
            physical_cores: physical
                .filter(|&p| (1..=cores).contains(&p))
                .unwrap_or(cores),
            mem_kb: parse_mem_total_kb(text)?,
            platform,
            probe_ms,
            ram_build_dir,
        })
    }

    /// How long a build takes here relative to a speed-1.0 machine: 2.0 is
    /// twice as long. 1.0 when the probe did not run.
    pub fn speed(&self) -> f64 {
        self.probe_ms
            .map_or(1.0, |ms| f64::from(ms.max(1)) / PROBE_MS_AT_SPEED_1)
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
        .args(["-c", &describe_script(ram_build_dir_path().as_deref())])
        .output()
        .map_err(|e| format!("describing this machine: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let m = Machine::parse(&text).ok_or("cannot read this machine's cores and memory")?;
    remember(THIS_MACHINE, &text);
    Ok(m)
}

/// An ssh host, over the same ssh, with the same options, the store uses.
pub fn describe_ssh(host: &str) -> Result<Machine, String> {
    let mut argv = worker::ssh_argv(host);
    argv.push(describe_script(ram_build_dir_path().as_deref()));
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
    let text = String::from_utf8_lossy(&out.stdout);
    let m =
        Machine::parse(&text).ok_or_else(|| format!("{host} did not say its cores and memory"))?;
    remember(host, &text);
    Ok(m)
}

/// `, Nix 2.x, trusted`. Copying an unsigned path in and adding a
/// substituter both need `trusted`.
pub fn hello(c: &Connection) -> String {
    let trust = match c.trusted {
        Some(true) => "trusted",
        Some(false) => "NOT trusted",
        None => "trust unknown",
    };
    format!(", {}, {trust}", c.daemon_version)
}

/// What the machines file names this machine by, in `remembered_path`.
pub const THIS_MACHINE: &str = "localhost";

/// Which remembered description `url` is planned from: its ssh (or grpc)
/// host, or this machine's for a store on it.
pub fn described_as(url: &str) -> String {
    ssh_host(url).unwrap_or_else(|| THIS_MACHINE.into())
}

/// Describes the machine `described_as` names, now, and remembers it.
pub fn describe(key: &str) -> Result<Machine, String> {
    if key == THIS_MACHINE {
        describe_local()
    } else {
        describe_ssh(key)
    }
}

/// What a run knows of a machine before asking it anything.
#[derive(Debug, Clone, PartialEq)]
pub enum Known {
    /// Described before: the run plans for it as it was then.
    Described(Machine),
    /// Named, waited for once, and never answered: a laptop that is shut,
    /// or a machine since retired. Not waited for again.
    Unanswered,
    /// Never asked.
    Unknown,
}

/// Written in place of a description for a machine that never answered.
const UNANSWERED: &str = "unanswered\n";

pub fn known(key: &str) -> Known {
    Known::read(remembered_path(key).and_then(|p| std::fs::read_to_string(p).ok()))
}

impl Known {
    fn read(text: Option<String>) -> Known {
        match text {
            Some(t) if t == UNANSWERED => Known::Unanswered,
            Some(t) => Machine::parse(&t).map_or(Known::Unknown, Known::Described),
            None => Known::Unknown,
        }
    }
}

/// Marks a machine never described as having not answered, unless a
/// description got there first (it answered after all, just late).
pub fn remember_unanswered(key: &str) {
    if let Some(p) = remembered_path(key) {
        let _ = p.parent().map(std::fs::create_dir_all);
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
            .and_then(|mut f| std::io::Write::write_all(&mut f, UNANSWERED.as_bytes()));
    }
}

/// Keeps `text`, a machine's DESCRIBE output, for the runs after this one.
/// Through a rename: a run that exits mid-write, which a background
/// description may well see, leaves the old description, not half of one.
fn remember(key: &str, text: &str) {
    let Some(p) = remembered_path(key) else {
        return;
    };
    let _ = p.parent().map(std::fs::create_dir_all);
    let tmp = p.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, text.as_bytes()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

/// Describes the machine again, off the caller's thread and once a
/// process, for the runs after this one: the run itself goes on from what
/// it remembered. A run that ends first leaves the description as it was.
pub fn describe_in_background(key: &str) {
    static ASKED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    if !ASKED.lock().expect("asked").insert(key.to_string()) {
        return;
    }
    let key = key.to_string();
    thread::spawn(move || {
        let _ = describe(&key);
    });
}

/// Where a machine's last description is kept: a machine that is off when
/// a run starts is planned for as it was last seen, and joins the run when
/// it answers.
fn remembered_path(host: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(
        base.join("triskaidekaphile/machines")
            .join(host.replace('/', "_")),
    )
}

/// An ssh host as it was last described, if it ever was.
pub fn remembered(host: &str) -> Option<Machine> {
    match known(host) {
        Known::Described(m) => Some(m),
        Known::Unanswered | Known::Unknown => None,
    }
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
    fn twenty_connections_at_once_go_through_the_gate_six_at_a_time() {
        let gate = Gate::new(HANDSHAKES);
        let inside = std::sync::atomic::AtomicUsize::new(0);
        let most = std::sync::atomic::AtomicUsize::new(0);
        thread::scope(|s| {
            for _ in 0..20 {
                s.spawn(|| {
                    gate.pass(|| {
                        use std::sync::atomic::Ordering::SeqCst;
                        let n = inside.fetch_add(1, SeqCst) + 1;
                        most.fetch_max(n, SeqCst);
                        thread::sleep(Duration::from_millis(20));
                        inside.fetch_sub(1, SeqCst);
                    })
                });
            }
        });
        assert_eq!(most.into_inner(), HANDSHAKES);
    }

    fn executor(url: &str) -> Executor {
        let cap = Resources {
            cpu_milli: 8000,
            mem_mb: 8000,
            net_slots: 4,
            disk_iops: SSD_IOPS,
        };
        Executor::new(
            url.into(),
            Transport::parse(url).unwrap(),
            cap,
            Platform::default(),
        )
    }

    #[test]
    fn a_grpc_executor_shares_its_ssh_twins_history() {
        let ssh = executor("ssh-ng://saturn.example");
        let grpc = executor("grpc://saturn.example:50051?insecure=1");
        assert_eq!(ssh.profile.host, "ssh:saturn.example");
        assert_eq!(grpc.profile.host, ssh.profile.host);
        assert_eq!(
            executor("grpc://[fd00::1]:50051").profile.host,
            "ssh:fd00::1"
        );
        assert_eq!(
            executor("ssh-ng://bob@h?remote-store=/s").profile.host,
            "ssh:bob@h"
        );
        assert_eq!(executor("daemon").profile.host, "local");
        assert_eq!(executor("/tmp/chroot").profile.host, "local");
    }

    #[test]
    fn describe_and_the_sampler_reach_a_grpc_host_over_ssh() {
        assert_eq!(
            ssh_host("grpc://saturn.example:50051?insecure=1").as_deref(),
            Some("saturn.example")
        );
        assert_eq!(
            ssh_host("ssh-ng://bob@h/?remote-store=/s").as_deref(),
            Some("bob@h")
        );
        assert_eq!(ssh_host("daemon"), None);
        assert_eq!(ssh_host("unix:///s"), None);
    }

    /// A machine that does not answer is asked off the caller's thread,
    /// then not again until `LOOK_EVERY` has passed.
    #[test]
    fn an_away_machine_is_asked_now_and_then() {
        let e = Executor::new(
            "unix:///nonexistent/daemon-socket".into(),
            Transport::parse("unix:///nonexistent/daemon-socket").unwrap(),
            Resources::default(),
            Platform::default(),
        );
        e.went_away();
        e.look_for();
        assert!(matches!(*e.look.lock().unwrap(), Look::Waiting { .. }));
        *e.look.lock().unwrap() = Look::Waiting { since: None };
        e.look_for();
        let t = Instant::now();
        while matches!(*e.look.lock().unwrap(), Look::Asking { .. }) {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "the probe never came back"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(e.answered().is_none());
        let asked = e.look.lock().unwrap().clone();
        e.look_for();
        assert_eq!(
            *e.look.lock().unwrap(),
            asked,
            "asked again within LOOK_EVERY"
        );

        let back = Answer {
            hello: ", Nix 2.35, trusted".into(),
            came_back: true,
        };
        *e.look.lock().unwrap() = Look::Answered(back.clone());
        assert_eq!(e.answered(), Some(back));
        assert!(e.answered().is_none(), "one answer, taken once");
    }

    /// What is kept of a machine reads back as what it was: a description,
    /// a machine that never answered, or (unreadable) nothing known.
    #[test]
    fn a_machine_is_known_by_what_was_kept() {
        assert_eq!(Known::read(None), Known::Unknown);
        assert_eq!(Known::read(Some(UNANSWERED.into())), Known::Unanswered);
        assert_eq!(Known::read(Some("half a descr".into())), Known::Unknown);
        let text = "cores 8\nMemTotal: 16000000 kB\nphysical 4\narch x86_64\nprobe 250\n";
        assert!(
            matches!(Known::read(Some(text.into())), Known::Described(m) if m.physical_cores == 4)
        );
    }

    #[test]
    fn only_ssh_is_gated() {
        let limit = |u: &str| handshake_limit(&Transport::parse(u).unwrap());
        assert_eq!(limit("ssh-ng://h"), HANDSHAKES);
        assert_eq!(limit("ssh-ng://h?remote-store=/s"), HANDSHAKES);
        assert_eq!(limit("grpc://h:1?insecure=1"), usize::MAX);
        assert_eq!(limit("daemon"), usize::MAX);
        assert_eq!(limit("/tmp/chroot"), usize::MAX);
    }

    #[test]
    fn describes_a_machine() {
        let out = "cores 8\nMemTotal:       16253632 kB\narch x86_64\n\
                   extra-platforms = i686-linux\n\
                   system = x86_64-linux\n\
                   system-features = benchmark big-parallel kvm nixos-test\n";
        let m = Machine::parse(out).unwrap();
        assert_eq!(
            (m.cores, m.physical_cores),
            (8, 8),
            "no sysfs: as many cores as threads"
        );
        assert_eq!(m.speed(), 1.0);
        let m = Machine::parse(&format!("{out}physical 4\n")).unwrap();
        assert_eq!((m.cores, m.physical_cores), (8, 4));
        let m = Machine::parse(&format!("{out}physical 0\n")).unwrap();
        assert_eq!(
            m.physical_cores, 8,
            "a count that makes no sense is not taken"
        );
        let probed = format!("{out}probe 700\nprobe 667\nprobe 690\n");
        let m = Machine::parse(&probed).unwrap();
        assert_eq!(m.probe_ms, Some(667));
        assert!((m.speed() - 2.668).abs() < 1e-9);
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
    fn a_ram_build_dir_is_taken_only_where_this_run_looks() {
        let base = "cores 8\nMemTotal: 16253632 kB\narch x86_64\n";
        assert_eq!(Machine::parse(base).unwrap().ram_build_dir, None);
        let with = format!("{base}ram-build-dir {RAM_BUILD_DIR} 4160749568\n");
        assert_eq!(
            Machine::parse(&with).unwrap().ram_build_dir,
            Some(RamDir {
                path: RAM_BUILD_DIR.into(),
                free_mb: 3968
            })
        );
        let elsewhere = format!("{base}ram-build-dir /run/tk-nix-build 4160749568\n");
        assert_eq!(Machine::parse(&elsewhere).unwrap().ram_build_dir, None);
    }

    #[test]
    fn the_describe_script_reports_a_tmpfs_and_nothing_else() {
        let out = |dir: &str| {
            let o = Command::new("sh")
                .args(["-c", &describe_script(Some(dir))])
                .output()
                .unwrap();
            assert!(o.status.success());
            String::from_utf8(o.stdout).unwrap()
        };
        assert!(!out("/nonexistent").contains("ram-build-dir"));
        assert!(!out("/nix/store").contains("ram-build-dir"));
        // /dev/shm is a tmpfs everywhere this runs
        let shm = out("/dev/shm");
        let line = shm
            .lines()
            .find(|l| l.starts_with("ram-build-dir /dev/shm "))
            .unwrap();
        assert!(line.rsplit(' ').next().unwrap().parse::<u64>().unwrap() > 0);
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
