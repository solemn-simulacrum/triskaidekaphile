//! A client of the Nix worker protocol (libstore/worker-protocol.hh).
//!
//! One `Connection` type over three transports: the daemon's unix socket,
//! the stdio of a child that runs `nix-daemon --stdio`, or a stream of
//! nix-grpc-store's `Connect` tunnel (`grpc`). ssh-ng is the second one with
//! `ssh HOST` in front, and so is a chroot store served by a local
//! `nix-daemon --stdio --store DIR`.
//!
//! A connection is serial: one op, then the daemon's `STDERR_*` stream, then
//! the reply. Concurrency is more connections, which is what the scheduler
//! wants anyway, because each connection is its own daemon worker process with
//! its own build slots.

pub mod active;
pub mod cgroup;
pub mod grpc;
pub mod procfs;
pub mod usage;
pub mod wire;

use std::collections::VecDeque;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::store::path::{DrvPath, OutputName, StorePath};
use wire::*;

const WORKER_MAGIC_1: u64 = 0x6e69_7863;
const WORKER_MAGIC_2: u64 = 0x6478_696f;

const STDERR_NEXT: u64 = 0x6f6c_6d67;
const STDERR_READ: u64 = 0x6461_7461;
const STDERR_WRITE: u64 = 0x6461_7416;
const STDERR_LAST: u64 = 0x616c_7473;
const STDERR_ERROR: u64 = 0x6378_7470;
const STDERR_START_ACTIVITY: u64 = 0x5354_5254;
const STDERR_STOP_ACTIVITY: u64 = 0x5354_4f50;
const STDERR_RESULT: u64 = 0x5253_4c54;
/// A result as named fields (`stringly-results`, Determinate Nix).
const STDERR_RESULT_STRINGLY: u64 = 0x5253_4c4e;

/// The newest minor version this client speaks.
const LATEST_MINOR: u64 = 38;
/// Older daemons send `BuildResult` without the fields read here. Nix 2.20
/// and later speak 1.35; nothing older is worth the branches.
const MIN_MINOR: u64 = 35;
/// Protocol features this client can use.
const FEATURES: &[&str] = &[active::FEATURE, STRINGLY_RESULTS];
/// The daemon forwards results that are only named fields, among them the
/// `nix.build.result` each building goal logs (`Built`).
const STRINGLY_RESULTS: &str = "stringly-results";

#[derive(Clone, Copy)]
#[repr(u64)]
enum Op {
    AddTempRoot = 11,
    SetOptions = 19,
    QueryPathInfo = 26,
    QuerySubstitutablePathInfos = 30,
    QueryValidPaths = 31,
    NarFromPath = 38,
    AddMultipleToStore = 44,
    BuildPathsWithResults = 46,
    /// Determinate Nix's, behind the `queryActiveBuilds` feature
    QueryActiveBuilds = 48,
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Protocol(String),
    /// The daemon answered the op with an error.
    Daemon(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "daemon connection: {e}"),
            Error::Protocol(m) => write!(f, "worker protocol: {m}"),
            Error::Daemon(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Where a store is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    Unix(PathBuf),
    /// A child whose stdin and stdout speak the protocol.
    Stdio {
        argv: Vec<String>,
    },
    /// A nix-grpc-store server, whose `Connect` hands the stream to the
    /// daemon's own `processConnection`: as the socket is, not as the ssh
    /// proxy is, so `SetOptions` takes effect there.
    Grpc(grpc::Endpoint),
}

impl Transport {
    /// `daemon`, `unix:///path`,
    /// `ssh-ng://[user@]host[?remote-program=CMD&remote-store=URL]`,
    /// `grpc://host:port[?insecure=1]` (`grpc::Endpoint::parse`),
    /// or a local store URL (`/dir`, `local?root=/dir`) served through
    /// `nix-daemon --stdio`.
    pub fn parse(url: &str) -> std::result::Result<Transport, String> {
        if url == "daemon" || url == "local" {
            return Ok(Transport::Unix(default_socket()));
        }
        if let Some(rest) = url.strip_prefix("grpc://") {
            return grpc::Endpoint::parse(rest)
                .map(Transport::Grpc)
                .map_err(|e| format!("'{url}': {e}"));
        }
        if let Some(p) = url.strip_prefix("unix://") {
            return Ok(Transport::Unix(PathBuf::from(p)));
        }
        if let Some(rest) = url.strip_prefix("ssh-ng://") {
            let (host, query) = rest.split_once('?').unwrap_or((rest, ""));
            let host = host.trim_end_matches('/');
            // ssh would read a leading '-' as an option, in the user or host
            let after_user = host.rsplit('@').next().unwrap_or(host);
            if after_user.is_empty()
                || host.starts_with('-')
                || after_user.starts_with('-')
                || host.starts_with('@')
            {
                return Err(format!("'{url}': bad ssh host"));
            }
            // As a user, `nix-daemon --stdio` is a client of the host's
            // daemon, not a pipe to it: our SetOptions stays in that proxy,
            // which forwards only its own command-line overrides. Without
            // this, the host offloads our builds to its build pool, and two
            // pool members can hand one build back and forth, each holding
            // its output lock (seen between luna and saturn). The quotes
            // are for the remote shell ssh runs the command in.
            let mut program: Vec<String> = ["nix-daemon", "--option", "builders", "''"]
                .map(String::from)
                .into();
            let mut store = Vec::new();
            for kv in query.split('&').filter(|s| !s.is_empty()) {
                match kv.split_once('=') {
                    // ssh-store.cc: the remote command, which always gets
                    // `--stdio` appended
                    Some(("remote-program", v)) => {
                        program = percent_decode(v)
                            .split_whitespace()
                            .map(str::to_string)
                            .collect();
                    }
                    Some(("remote-store", v)) => {
                        store = vec!["--store".to_string(), percent_decode(v)];
                    }
                    _ => return Err(format!("'{url}': unknown parameter '{kv}'")),
                }
            }
            if program.is_empty() {
                return Err(format!("'{url}': empty remote-program"));
            }
            let mut argv = ssh_argv(host);
            argv.extend(program);
            argv.extend(store);
            argv.push("--stdio".into());
            return Ok(Transport::Stdio { argv });
        }
        if url.starts_with('/') || url.starts_with("local?") {
            return Ok(Transport::Stdio {
                argv: vec![
                    "nix-daemon".into(),
                    "--stdio".into(),
                    "--store".into(),
                    url.into(),
                ],
            });
        }
        Err(format!("'{url}' is not a store this client can reach"))
    }
}

/// Options every ssh connection to an executor gets, so that a machine that
/// is gone shows up as an error rather than a hang: no prompt can wait for a
/// password, an unreachable host fails within 10 s, and a host that vanishes
/// mid-build (asleep, off the network) drops the connection after 30 s
/// without an answer to ssh's keepalives, even while the build itself says
/// nothing.
pub const SSH_OPTIONS: [&str; 8] = [
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ServerAliveInterval=10",
    "-o",
    "ServerAliveCountMax=3",
];

/// `ssh [options] HOST -x --`, for a remote command to follow.
pub fn ssh_argv(host: &str) -> Vec<String> {
    let mut argv = vec!["ssh".to_string()];
    argv.extend(SSH_OPTIONS.map(String::from));
    argv.extend([host.to_string(), "-x".into(), "--".into()]);
    argv
}

impl Transport {
    /// The same store, with `o`'s `cores` and `substitute` on the daemon's
    /// command line. A user's `nix-daemon --stdio` over ssh is a client of
    /// the host's daemon and keeps `SetOptions` to itself (the `builders`
    /// override above is there for the same reason), so a build there sees
    /// the host's own settings unless the proxy is started with them:
    /// measured, a build sent `cores = 6` over the protocol on an 8-core
    /// host ran with `NIX_BUILD_CORES=8`. A socket and a grpc stream reach
    /// the daemon's `processConnection` itself, where `SetOptions` applies,
    /// so they stay as they are.
    pub fn with_options(&self, o: &Options) -> Transport {
        match self {
            Transport::Stdio { argv } if argv.last().is_some_and(|a| a == "--stdio") => {
                let mut argv = argv.clone();
                let at = argv.len() - 1;
                let mut opts = vec!["--option".to_string(), "cores".into(), o.cores.to_string()];
                // the proxy forwards its command line only (see `parse`)
                if let Some((_, ttl)) = o
                    .overrides
                    .iter()
                    .find(|(k, _)| k == "narinfo-cache-negative-ttl")
                {
                    opts.extend([
                        "--option".to_string(),
                        "narinfo-cache-negative-ttl".into(),
                        ttl.clone(),
                    ]);
                }
                if !o.substitute {
                    opts.extend(["--option".to_string(), "substitute".into(), "false".into()]);
                }
                // the proxy sends the host's daemon every setting its command
                // line overrode (`RemoteStore::setOptions`), and `build-dir`
                // is one of them (`LocalSettings`)
                if let Some(dir) = &o.build_dir {
                    opts.extend(["--option".to_string(), "build-dir".into(), dir.clone()]);
                }
                argv.splice(at..at, opts);
                Transport::Stdio { argv }
            }
            other => other.clone(),
        }
    }

    /// Whether builds through this store run in the machine's own daemon,
    /// as root with build users, which can use a build dir only root may
    /// write: a socket, a grpc stream (it tunnels to the socket), or ssh to
    /// the host's daemon. Not a chroot store, here or behind ssh
    /// (`remote-store=`), whose `nix-daemon --stdio` builds as the user.
    pub fn builds_in_system_daemon(&self) -> bool {
        match self {
            Transport::Unix(_) | Transport::Grpc(_) => true,
            Transport::Stdio { argv } => argv[0] == "ssh" && !argv.iter().any(|a| a == "--store"),
        }
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%' && i + 2 < b.len() + 1)
            .then(|| std::str::from_utf8(b.get(i + 1..i + 3)?).ok())
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(c) => {
                out.push(c);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `TRISKAIDEKAPHILE_LOG=1` prints what the daemons say: which substituter a path
/// came from, what a build printed.
fn log_daemon() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("TRISKAIDEKAPHILE_LOG").is_some_and(|v| v == "1"))
}

/// uds-remote-store.cc:getDaemonSocketPath.
pub fn default_socket() -> PathBuf {
    if let Some(p) = std::env::var_os("NIX_DAEMON_SOCKET_PATH").filter(|v| !v.is_empty()) {
        return p.into();
    }
    match std::env::var_os("NIX_STATE_DIR").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d).join("daemon-socket/socket"),
        None => PathBuf::from("/nix/var/nix/daemon-socket/socket"),
    }
}

/// What `SetOptions` sends. triskaidekaphile sets these per job: the daemon worker
/// behind one connection builds one thing at a time, with the cores this
/// job was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub max_jobs: u64,
    /// `NIX_BUILD_CORES` for the build; 0 means every core.
    pub cores: u64,
    pub substitute: bool,
    /// `build-dir`: where the build's scratch tree goes, or the daemon's
    /// own setting when `None`. A restricted setting: a daemon that does
    /// not trust us ignores it with a warning and builds where it always
    /// does, so `crate::run` refuses to send it to one.
    pub build_dir: Option<String>,
    pub overrides: Vec<(String, String)>,
}

impl Options {
    /// The settings sent by name: the overrides, then `build-dir`.
    pub fn named(&self) -> impl Iterator<Item = (&str, &str)> {
        self.overrides
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .chain(self.build_dir.as_deref().map(|d| ("build-dir", d)))
    }
}

impl Default for Options {
    fn default() -> Self {
        Options {
            max_jobs: 1,
            cores: 0,
            substitute: true,
            build_dir: None,
            overrides: vec![
                // triskaidekaphile places builds, so the daemon must not hand
                // them to its own remote builders behind our back
                ("builders".into(), String::new()),
                // triskaidekaphile asked the caches itself just now; a miss
                // the daemon remembers from up to an hour ago (Nix's
                // default) would fail a substitution the plan rests on. A
                // CI push after a first miss did that to a whole `tri build`.
                ("narinfo-cache-negative-ttl".into(), "0".into()),
            ],
        }
    }
}

/// A `DerivedPath` in the legacy string form `BuildPathsWithResults` takes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum DerivedPath {
    Opaque(StorePath),
    Built {
        drv: DrvPath,
        outputs: BTreeSet<OutputName>,
    },
}

impl DerivedPath {
    fn wire(&self) -> String {
        match self {
            DerivedPath::Opaque(p) => p.full(),
            DerivedPath::Built { drv, outputs } if outputs.is_empty() => format!("{drv}!*"),
            DerivedPath::Built { drv, outputs } => {
                let names: Vec<&str> = outputs.iter().map(OutputName::as_str).collect();
                format!("{drv}!{}", names.join(","))
            }
        }
    }
}

/// common-protocol.cc:buildResultStatusTable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildStatus {
    Built,
    Substituted,
    AlreadyValid,
    PermanentFailure,
    InputRejected,
    OutputRejected,
    TransientFailure,
    CachedFailure,
    TimedOut,
    MiscFailure,
    DependencyFailed,
    LogLimitExceeded,
    NotDeterministic,
    ResolvesToAlreadyValid,
    NoSubstituters,
}

impl BuildStatus {
    fn from_wire(n: u64) -> Option<BuildStatus> {
        use BuildStatus::*;
        Some(match n {
            0 => Built,
            1 => Substituted,
            2 => AlreadyValid,
            3 => PermanentFailure,
            4 => InputRejected,
            5 => OutputRejected,
            6 => TransientFailure,
            7 => CachedFailure,
            8 => TimedOut,
            9 => MiscFailure,
            10 => DependencyFailed,
            11 => LogLimitExceeded,
            12 => NotDeterministic,
            13 => ResolvesToAlreadyValid,
            14 => NoSubstituters,
            _ => return None,
        })
    }

    pub fn success(self) -> bool {
        use BuildStatus::*;
        matches!(
            self,
            Built | Substituted | AlreadyValid | ResolvesToAlreadyValid
        )
    }
}

#[derive(Debug, Clone)]
pub struct BuildResult {
    pub status: BuildStatus,
    pub msg: String,
    /// What the build's own cgroup on the daemon's machine (`use-cgroups`)
    /// says it used. Its CPU time divided by wall time is the build's
    /// average parallelism, which is what the cpu request is learned from.
    ///
    /// The reply's own fields for CPU (protocol 1.37) are empty in Nix 2.35:
    /// `DerivationTrampolineGoal`, the goal that answers a `drv^outputs`
    /// request, makes a fresh `BuildResult` from its subgoals' outcome only,
    /// dropping the times the building goal measured. That goal's full
    /// result is also logged as `nix.build.result`, which reaches a client
    /// that negotiated `stringly-results`, through the ssh proxy too: the
    /// proxy is itself such a client of the host's daemon, and logs on what
    /// it is told. Memory and disk are only ever in the logged result (the
    /// wire format has no field for them). So this is the logged result,
    /// with the reply's CPU if it has one, else the reply's CPU alone.
    pub reported: Option<usage::Reported>,
}

/// `UnkeyedValidPathInfo`: what a store knows about a valid path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathInfo {
    pub deriver: String,
    pub nar_hash: String,
    pub references: Vec<StorePath>,
    pub registration_time: u64,
    pub nar_size: u64,
    pub ultimate: bool,
    pub sigs: Vec<String>,
    pub ca: String,
}

/// What `QuerySubstitutablePathInfos` says about one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Substitutable {
    /// Including the path itself when it refers to itself.
    pub references: Vec<StorePath>,
    pub download_size: u64,
    pub nar_size: u64,
}

/// Cuts a connection from another thread, so an op blocked on it returns
/// an IO error. The daemon at the other end notices its client gone (Nix's
/// `MonitorFdHup` on the connection) and kills the builds it was running for
/// it: that is what frees a cancelled build's output lock.
#[derive(Clone)]
pub struct Canceller(Cut);

#[derive(Clone)]
enum Cut {
    Socket(Arc<UnixStream>),
    /// Shared with the connection, which takes the child out before reaping
    /// it, so a kill never reaches a reused pid.
    Child(Arc<Mutex<Option<Child>>>),
    Grpc(grpc::Call),
}

impl Canceller {
    pub fn cancel(&self) {
        match &self.0 {
            Cut::Socket(s) => {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            // SIGTERM, not `Child::kill`'s SIGKILL: Nix turns SIGTERM into an
            // interrupt that kills its builds on the way out (a local
            // `nix-daemon --stdio`), and ssh exits on it closing the session
            // (a remote one, which then sees its client gone). A SIGKILLed
            // local daemon leaves its builder running, holding the lock.
            Cut::Child(c) => {
                if let Some(c) = c.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    let _ = Command::new("kill")
                        .args(["-TERM", &c.id().to_string()])
                        .stderr(Stdio::null())
                        .status();
                }
            }
            Cut::Grpc(call) => call.cancel(),
        }
    }
}

pub struct Connection {
    to: BufWriter<Box<dyn Write + Send>>,
    from: BufReader<Box<dyn Read + Send>>,
    /// What ends this connection: the socket, the child, or the call.
    cut: Cut,
    /// The process serving this connection, when it runs on this machine.
    worker_pid: Option<u32>,
    /// The cgroup of a local `nix-daemon --stdio` child and its builders.
    /// Declared after `child`'s owner fields are dropped in `Drop`, so the
    /// tree has exited when it is removed.
    cgroup: Option<cgroup::Cgroup>,
    pub minor: u64,
    pub daemon_version: String,
    pub trusted: Option<bool>,
    /// Protocol features both ends offered (1.38 and later).
    pub features: BTreeSet<String>,
    options: Option<Options>,
    /// The last `STDERR_NEXT` lines, kept for an error message.
    pub log_tail: Vec<String>,
    /// What each derivation used, from the `nix.build.result`s logged
    /// during the current op, keyed by the drv's file name.
    built: BTreeMap<String, usage::Reported>,
    /// What a child transport (ssh) writes to stderr.
    child_stderr: Option<Arc<ChildStderr>>,
}

/// A child transport's stderr: kept for the error when the handshake
/// fails, and passed through afterwards unless muted, so a watcher drawing
/// a screen isn't drawn over.
#[derive(Default)]
struct ChildStderr {
    tail: Mutex<VecDeque<String>>,
    live: AtomicBool,
}

impl ChildStderr {
    fn follow(self: Arc<Self>, from: impl Read + Send + 'static) {
        use std::io::BufRead;
        std::thread::spawn(move || {
            for line in BufReader::new(from).lines().map_while(|l| l.ok()) {
                if self.live.load(Ordering::Relaxed) {
                    eprintln!("{line}");
                }
                let mut tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
                tail.push_back(line);
                if tail.len() > 4 {
                    tail.pop_front();
                }
            }
        });
    }

    fn said(&self) -> String {
        let tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
        tail.iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.to.flush();
        match &self.cut {
            Cut::Socket(_) => {}
            Cut::Child(child) => {
                let child = child.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(mut c) = child {
                    // ssh exits on EOF of its stdin, which `to` holds; replace
                    // it first, and kill as well in case the remote end lingers
                    self.to = BufWriter::new(Box::new(io::sink()));
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
            // the task would otherwise wait on a server that has nothing
            // more to say
            Cut::Grpc(call) => call.cancel(),
        }
    }
}

impl Connection {
    /// Stops passing the transport's stderr through, for a caller that
    /// owns the screen.
    pub fn mute(&self) {
        if let Some(t) = &self.child_stderr {
            t.live.store(false, Ordering::Relaxed);
        }
    }

    pub fn open(t: &Transport) -> Result<Connection> {
        // Opening a socket connection is serialised so the one new
        // nix-daemon process that appears is ours; see `procfs`.
        static FORKS: Mutex<()> = Mutex::new(());
        let mut fork_guard = None;
        let mut child = None;
        let mut child_stderr = None;
        let (to, from, cut): (Box<dyn Write + Send>, Box<dyn Read + Send>, _) = match t {
            Transport::Unix(p) => {
                let guard = FORKS.lock().unwrap_or_else(|e| e.into_inner());
                fork_guard = Some((guard, procfs::daemon_pids()));
                let s = UnixStream::connect(p).map_err(|e| {
                    Error::Io(io::Error::new(e.kind(), format!("{}: {e}", p.display())))
                })?;
                let cut = Cut::Socket(Arc::new(s.try_clone()?));
                (Box::new(s.try_clone()?), Box::new(s), cut)
            }
            Transport::Grpc(ep) => {
                let s = grpc::connect(ep)?;
                (Box::new(s.to), Box::new(s.from), Cut::Grpc(s.call))
            }
            Transport::Stdio { argv } => {
                let mut c = Command::new(&argv[0])
                    .args(&argv[1..])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| {
                        Error::Io(io::Error::new(e.kind(), format!("{}: {e}", argv[0])))
                    })?;
                let tail = Arc::new(ChildStderr::default());
                tail.clone().follow(c.stderr.take().expect("piped"));
                child_stderr = Some(tail);
                let i = c.stdin.take().expect("piped");
                let o = c.stdout.take().expect("piped");
                child = Some(c.id());
                (
                    Box::new(i),
                    Box::new(o),
                    Cut::Child(Arc::new(Mutex::new(Some(c)))),
                )
            }
        };
        let mut c = Connection {
            to: BufWriter::with_capacity(1 << 16, to),
            from: BufReader::with_capacity(1 << 16, from),
            worker_pid: match t {
                Transport::Stdio { argv } if argv[0] == "nix-daemon" => child,
                _ => None,
            },
            // before the handshake, so nothing it does escapes accounting
            cgroup: match t {
                Transport::Stdio { argv } if argv[0] == "nix-daemon" => {
                    child.and_then(cgroup::Cgroup::adopt)
                }
                _ => None,
            },
            cut,
            minor: 0,
            daemon_version: String::new(),
            trusted: None,
            features: BTreeSet::new(),
            options: None,
            log_tail: Vec::new(),
            built: BTreeMap::new(),
            child_stderr,
        };
        if let Err(e) = c.handshake().and_then(|()| c.stderr_loop()) {
            return Err(match c.child_stderr.take() {
                Some(t) => {
                    // the child has exited or is about to; give its last
                    // words a moment to arrive
                    drop(c);
                    std::thread::sleep(Duration::from_millis(50));
                    match t.said() {
                        said if said.is_empty() => e,
                        // what ssh says (host down, key refused) is the
                        // reason; the protocol error is only its echo
                        said => Error::Io(io::Error::other(said)),
                    }
                }
                None => e,
            });
        }
        if let Some(t) = &c.child_stderr {
            t.live.store(true, Ordering::Relaxed);
        }
        if let Some((_guard, before)) = fork_guard {
            let new: Vec<u32> = procfs::daemon_pids().difference(&before).copied().collect();
            if let [pid] = new[..] {
                c.worker_pid = Some(pid);
            }
        }
        Ok(c)
    }

    /// A handle that cuts this connection from another thread.
    pub fn canceller(&self) -> Canceller {
        Canceller(self.cut.clone())
    }

    /// CPU time of every builder this connection's worker has reaped so far,
    /// when the worker runs on this machine.
    pub fn children_cpu(&self) -> Option<Duration> {
        procfs::children_cpu(self.worker_pid?)
    }

    /// The options last sent, `None` before any were.
    pub fn options(&self) -> Option<&Options> {
        self.options.as_ref()
    }

    /// Starts measuring the next op, when this connection has a cgroup.
    pub fn usage_mark(&self) -> Option<cgroup::Mark> {
        self.cgroup.as_ref()?.mark()
    }

    pub fn usage_since(&self, m: cgroup::Mark) -> Option<cgroup::Usage> {
        self.cgroup.as_ref()?.since(m)
    }

    /// worker-protocol-connection.cc:BasicClientConnection::handshake.
    fn handshake(&mut self) -> Result<()> {
        write_u64(&mut self.to, WORKER_MAGIC_1)?;
        write_u64(&mut self.to, (1 << 8) | LATEST_MINOR)?;
        self.to.flush()?;
        if read_u64(&mut self.from)? != WORKER_MAGIC_2 {
            return Err(Error::Protocol("not a nix daemon".into()));
        }
        let v = read_u64(&mut self.from)?;
        if v >> 8 != 1 {
            return Err(Error::Protocol(format!("daemon major version {}", v >> 8)));
        }
        self.minor = (v & 0xff).min(LATEST_MINOR);
        if self.minor < MIN_MINOR {
            return Err(Error::Protocol(format!(
                "daemon speaks 1.{}, this client needs 1.{MIN_MINOR}",
                self.minor
            )));
        }
        if self.minor >= 38 {
            // the features both ends name are the ones in use
            write_strs(&mut self.to, FEATURES)?;
            self.to.flush()?;
            self.features = read_strings(&mut self.from)?
                .into_iter()
                .filter(|f| FEATURES.contains(&f.as_str()))
                .collect();
        }
        // obsolete CPU affinity, obsolete reserve-space
        write_u64(&mut self.to, 0)?;
        write_u64(&mut self.to, 0)?;
        self.to.flush()?;
        self.daemon_version = read_string(&mut self.from)?;
        self.trusted = match read_u64(&mut self.from)? {
            0 => None,
            1 => Some(true),
            2 => Some(false),
            n => return Err(Error::Protocol(format!("trusted flag {n}"))),
        };
        Ok(())
    }

    fn op(&mut self, op: Op) -> Result<()> {
        write_u64(&mut self.to, op as u64)?;
        Ok(())
    }

    /// Drains the daemon's log stream up to `STDERR_LAST`, after which the
    /// op's reply follows.
    fn stderr_loop(&mut self) -> Result<()> {
        self.to.flush()?;
        self.log_tail.clear();
        loop {
            match read_u64(&mut self.from)? {
                STDERR_LAST => return Ok(()),
                STDERR_NEXT => {
                    let line = read_string(&mut self.from)?;
                    if log_daemon() {
                        eprintln!("daemon: {}", line.trim_end());
                    }
                    if self.log_tail.len() == 20 {
                        self.log_tail.remove(0);
                    }
                    self.log_tail.push(line.trim_end().to_string());
                }
                STDERR_START_ACTIVITY => {
                    read_u64(&mut self.from)?; // id
                    read_u64(&mut self.from)?; // level
                    read_u64(&mut self.from)?; // type
                    let text = read_string(&mut self.from)?;
                    if log_daemon() && !text.is_empty() {
                        eprintln!("daemon: {text}");
                    }
                    self.skip_fields()?;
                    read_u64(&mut self.from)?; // parent
                }
                STDERR_STOP_ACTIVITY => {
                    read_u64(&mut self.from)?;
                }
                STDERR_RESULT => {
                    read_u64(&mut self.from)?; // activity
                    let ty = read_u64(&mut self.from)?;
                    if log_daemon() {
                        let n = read_u64(&mut self.from)?;
                        for _ in 0..n {
                            match read_u64(&mut self.from)? {
                                0 => eprintln!("daemon result {ty}: {}", read_u64(&mut self.from)?),
                                1 | 2 => eprintln!(
                                    "daemon result {ty}: {}",
                                    String::from_utf8_lossy(&read_bytes(&mut self.from)?)
                                ),
                                t => return Err(Error::Protocol(format!("field type {t}"))),
                            }
                        }
                    } else {
                        self.skip_fields()?;
                    }
                }
                STDERR_RESULT_STRINGLY => {
                    read_u64(&mut self.from)?; // activity
                    let n = read_u64(&mut self.from)?;
                    for _ in 0..n {
                        let key = read_string(&mut self.from)?;
                        let value = match read_u64(&mut self.from)? {
                            0 => {
                                read_u64(&mut self.from)?;
                                continue;
                            }
                            1 | 2 => read_bytes(&mut self.from)?,
                            t => return Err(Error::Protocol(format!("field type {t}"))),
                        };
                        if log_daemon() {
                            eprintln!("daemon result {key}: {}", String::from_utf8_lossy(&value));
                        }
                        if key == "nix.build.result"
                            && let Some(b) = Built::parse(&value)
                        {
                            self.built
                                .entry(b.drv)
                                .and_modify(|r| *r = r.and(b.used))
                                .or_insert(b.used);
                        }
                    }
                }
                STDERR_ERROR => return Err(self.read_error()?),
                STDERR_READ | STDERR_WRITE => {
                    return Err(Error::Protocol(
                        "daemon asked for a data stream; none is offered".into(),
                    ));
                }
                other => return Err(Error::Protocol(format!("message type {other:#x}"))),
            }
        }
    }

    fn skip_fields(&mut self) -> Result<()> {
        let n = read_u64(&mut self.from)?;
        for _ in 0..n {
            match read_u64(&mut self.from)? {
                0 => drop(read_u64(&mut self.from)?),
                // 2 is JSON, sent as a string
                1 | 2 => drop(read_bytes(&mut self.from)?),
                t => return Err(Error::Protocol(format!("field type {t}"))),
            }
        }
        Ok(())
    }

    /// serialise.cc:readError, protocol >= 1.26.
    fn read_error(&mut self) -> Result<Error> {
        let ty = read_string(&mut self.from)?;
        if ty != "Error" {
            return Err(Error::Protocol(format!("error type '{ty}'")));
        }
        read_u64(&mut self.from)?; // level
        read_string(&mut self.from)?; // name
        let mut msg = read_string(&mut self.from)?;
        read_u64(&mut self.from)?; // have position
        let traces = read_u64(&mut self.from)?;
        for _ in 0..traces {
            read_u64(&mut self.from)?;
            msg.push_str("\n  … ");
            msg.push_str(&read_string(&mut self.from)?);
        }
        Ok(Error::Daemon(msg))
    }

    /// remote-store.cc:setOptions. Skipped when nothing changed, so a pooled
    /// connection pays for it only when the next job wants other cores.
    pub fn set_options(&mut self, o: &Options) -> Result<()> {
        if self.options.as_ref() == Some(o) {
            return Ok(());
        }
        self.op(Op::SetOptions)?;
        for v in [
            0,                       // keep-failed
            0,                       // keep-going
            0,                       // try-fallback
            3,                       // verbosity: lvlInfo
            o.max_jobs,              // max-jobs
            0,                       // max-silent-time
            1,                       // obsolete use-build-hook
            7,                       // build verbosity: lvlVomit, i.e. no build log on stderr
            0,                       // obsolete log type
            0,                       // obsolete print build trace
            o.cores,                 // cores
            u64::from(o.substitute), // use substitutes
        ] {
            write_u64(&mut self.to, v)?;
        }
        write_u64(&mut self.to, o.named().count() as u64)?;
        for (k, v) in o.named() {
            write_bytes(&mut self.to, k.as_bytes())?;
            write_bytes(&mut self.to, v.as_bytes())?;
        }
        self.stderr_loop()?;
        self.options = Some(o.clone());
        Ok(())
    }

    /// Keeps `paths` from being collected while this connection is open.
    /// Pipelined, as `query_path_infos`: one op per path, and one round
    /// trip each made rooting a run's ~2,000 paths on Callisto take 6.9 s
    /// of every run.
    pub fn add_temp_roots(&mut self, paths: &[StorePath]) -> Result<()> {
        // a reply is a few bytes, so a chunk's never fills the pipe
        const CHUNK: usize = 1024;
        for chunk in paths.chunks(CHUNK) {
            for p in chunk {
                self.op(Op::AddTempRoot)?;
                write_bytes(&mut self.to, p.full().as_bytes())?;
            }
            for _ in chunk {
                self.stderr_loop()?;
                read_u64(&mut self.from)?;
            }
        }
        Ok(())
    }

    /// The subset of `paths` the store holds. With `substitute`, the daemon
    /// first fetches what its substituters have (daemon.cc:performOp), which
    /// is how a remote store is told to get its own inputs.
    /// The builds the daemon is running now, with their processes, from
    /// every client (`nix ps`). `None` when the daemon can't say: upstream
    /// Nix, or a Determinate Nix older than the feature.
    pub fn query_active_builds(&mut self) -> Result<Option<Vec<active::ActiveBuild>>> {
        if !self.features.contains(active::FEATURE) {
            return Ok(None);
        }
        self.op(Op::QueryActiveBuilds)?;
        self.stderr_loop()?;
        let json = read_string(&mut self.from)?;
        active::parse(&json).map(Some).map_err(Error::Protocol)
    }

    pub fn query_valid_paths(
        &mut self,
        paths: &[StorePath],
        substitute: bool,
    ) -> Result<BTreeSet<StorePath>> {
        self.op(Op::QueryValidPaths)?;
        let full: Vec<String> = paths.iter().map(StorePath::full).collect();
        write_strs(&mut self.to, &full)?;
        write_u64(&mut self.to, u64::from(substitute))?;
        self.stderr_loop()?;
        self.read_path_set()
    }

    fn read_path_set(&mut self) -> Result<BTreeSet<StorePath>> {
        read_strings(&mut self.from)?
            .iter()
            .map(|s| StorePath::parse(s).map_err(|e| Error::Protocol(e.0)))
            .collect()
    }

    /// The subset of `paths` some substituter of this store has, with sizes.
    /// The daemon asks its substituters (and its narinfo cache) one path at
    /// a time, so callers spread large sets over several connections.
    pub fn query_substitutable(
        &mut self,
        paths: &[StorePath],
    ) -> Result<BTreeMap<StorePath, Substitutable>> {
        self.op(Op::QuerySubstitutablePathInfos)?;
        // a StorePathCAMap: each path with an empty content address
        write_u64(&mut self.to, paths.len() as u64)?;
        for p in paths {
            write_bytes(&mut self.to, p.full().as_bytes())?;
            write_bytes(&mut self.to, b"")?;
        }
        self.stderr_loop()?;
        let n = read_u64(&mut self.from)?;
        let mut out = BTreeMap::new();
        for _ in 0..n {
            let p = read_string(&mut self.from)?;
            let p = StorePath::parse(&p).map_err(|e| Error::Protocol(e.0))?;
            read_string(&mut self.from)?; // deriver
            let references = read_strings(&mut self.from)?
                .iter()
                .map(|s| StorePath::parse(s).map_err(|e| Error::Protocol(e.0)))
                .collect::<Result<Vec<_>>>()?;
            let download_size = read_u64(&mut self.from)?;
            let nar_size = read_u64(&mut self.from)?;
            out.insert(
                p,
                Substitutable {
                    references,
                    download_size,
                    nar_size,
                },
            );
        }
        Ok(out)
    }

    /// `QueryPathInfo` for each path, pipelined: the requests go out in
    /// chunks before the replies are read, so a batch over ssh costs a few
    /// round trips instead of one per path. `None` where the store lacks it.
    pub fn query_path_infos(&mut self, paths: &[StorePath]) -> Result<Vec<Option<PathInfo>>> {
        // small enough that the replies of a chunk never fill the pipe
        // while we are still writing it
        const CHUNK: usize = 128;
        let mut out = Vec::with_capacity(paths.len());
        for chunk in paths.chunks(CHUNK) {
            for p in chunk {
                self.op(Op::QueryPathInfo)?;
                write_bytes(&mut self.to, p.full().as_bytes())?;
            }
            for _ in chunk {
                self.stderr_loop()?;
                out.push(self.read_path_info()?);
            }
        }
        Ok(out)
    }

    pub fn query_path_info(&mut self, path: &StorePath) -> Result<Option<PathInfo>> {
        Ok(self
            .query_path_infos(std::slice::from_ref(path))?
            .pop()
            .flatten())
    }

    fn read_path_info(&mut self) -> Result<Option<PathInfo>> {
        if !read_bool(&mut self.from)? {
            return Ok(None);
        }
        let r = &mut self.from;
        let deriver = read_string(r)?;
        let nar_hash = read_string(r)?;
        let references = read_strings(r)?
            .iter()
            .map(|s| StorePath::parse(s).map_err(|e| Error::Protocol(e.0)))
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(PathInfo {
            deriver,
            nar_hash,
            references,
            registration_time: read_u64(r)?,
            nar_size: read_u64(r)?,
            ultimate: read_bool(r)?,
            sigs: read_strings(r)?,
            ca: read_string(r)?,
        }))
    }

    /// Copies `items` from the store behind `self` into the store behind
    /// `to` in one `AddMultipleToStore` stream, each NAR read with
    /// `NarFromPath` and passed straight through. `items` must come
    /// references first. The destination must trust this client, since an
    /// input-addressed path built elsewhere carries no signature it would
    /// accept.
    pub fn copy_many_to(
        &mut self,
        to: &mut Connection,
        items: &[(StorePath, PathInfo)],
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        to.op(Op::AddMultipleToStore)?;
        write_u64(&mut to.to, 0)?; // repair
        write_u64(&mut to.to, 1)?; // don't check signatures; a trusted client only
        let mut sink = FramedSink::new(&mut to.to);
        write_u64(&mut sink, items.len() as u64)?;
        for (path, info) in items {
            // ValidPathInfo with its path first, the layout the stream fixes
            write_bytes(&mut sink, path.full().as_bytes())?;
            write_bytes(&mut sink, info.deriver.as_bytes())?;
            write_bytes(&mut sink, info.nar_hash.as_bytes())?;
            let refs: Vec<String> = info.references.iter().map(StorePath::full).collect();
            write_strs(&mut sink, &refs)?;
            write_u64(&mut sink, info.registration_time)?;
            write_u64(&mut sink, info.nar_size)?;
            write_u64(&mut sink, u64::from(info.ultimate))?;
            write_strs(&mut sink, &info.sigs)?;
            write_bytes(&mut sink, info.ca.as_bytes())?;

            let t = std::time::Instant::now();
            self.op(Op::NarFromPath)?;
            write_bytes(&mut self.to, path.full().as_bytes())?;
            self.stderr_loop()?;
            let answered = t.elapsed();
            io::copy(&mut (&mut self.from).take(info.nar_size), &mut sink)?;
            // a stall shows here: in the source answering, or in the stream,
            // which blocks while the destination is not reading
            if log_daemon() {
                eprintln!(
                    "copy {path}: {} bytes, source answered in {answered:.2?}, streamed in {:.2?}",
                    info.nar_size,
                    t.elapsed() - answered
                );
            }
        }
        let t = std::time::Instant::now();
        sink.finish()?;
        let r = to.stderr_loop();
        if log_daemon() {
            eprintln!(
                "copy of {} paths: destination finished {:.2?} after the last byte",
                items.len(),
                t.elapsed()
            );
        }
        r
    }

    /// `BuildPathsWithResults` in normal mode.
    pub fn build_paths(&mut self, paths: &[DerivedPath]) -> Result<Vec<BuildResult>> {
        self.built.clear();
        self.op(Op::BuildPathsWithResults)?;
        let wire: Vec<String> = paths.iter().map(DerivedPath::wire).collect();
        write_strs(&mut self.to, &wire)?;
        write_u64(&mut self.to, 0)?;
        self.stderr_loop()?;
        let n = read_u64(&mut self.from)?;
        (0..n).map(|_| self.read_build_result()).collect()
    }

    /// worker-protocol.cc:Serialise<KeyedBuildResult>.
    fn read_build_result(&mut self) -> Result<BuildResult> {
        let r = &mut self.from;
        let answers = read_string(r)?;
        let raw = read_u64(r)?;
        let status = BuildStatus::from_wire(raw)
            .ok_or_else(|| Error::Protocol(format!("build status {raw}")))?;
        let msg = read_string(r)?;
        read_u64(r)?; // times built
        read_bool(r)?; // non-deterministic
        read_u64(r)?; // start time
        read_u64(r)?; // stop time
        let mut cpu = None;
        if self.minor >= 37 {
            let mut total = Duration::ZERO;
            let mut any = false;
            for _ in 0..2 {
                match read_u64(r)? {
                    0 => {}
                    1 => {
                        total += Duration::from_micros(read_u64(r)?);
                        any = true;
                    }
                    t => return Err(Error::Protocol(format!("optional tag {t}"))),
                }
            }
            cpu = any.then_some(total);
        }
        let outputs = read_u64(r)?;
        for _ in 0..outputs {
            read_string(r)?; // DrvOutput
            read_bytes(r)?; // Realisation as JSON
        }
        let logged = self.built.get(drv_file(&answers)).copied();
        if log_daemon() {
            eprintln!(
                "daemon reply 1.{} {answers}: cpu in reply {cpu:?}, logged {logged:?}",
                self.minor
            );
        }
        let reported = match (logged, cpu) {
            (Some(l), Some(cpu)) => Some(usage::Reported { cpu, ..l }),
            (Some(l), None) => Some(l),
            (None, cpu) => cpu.map(usage::Reported::cpu_only),
        };
        Ok(BuildResult {
            status,
            msg,
            reported,
        })
    }
}

/// What a building goal's `nix.build.result` says it used. Substitutions
/// log the same result without CPU times, and are not taken.
#[derive(Debug, PartialEq, Eq)]
struct Built {
    /// The drv's file name, which is how a reply's derived path is matched.
    drv: String,
    used: usage::Reported,
}

impl Built {
    fn parse(json: &[u8]) -> Option<Built> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Logged {
            path: serde_json::Value,
            cpu_user: Option<u64>,
            cpu_system: Option<u64>,
            // only from a Nix patched to read them (nixconf's
            // nix-src pin), and only when the daemon could enable the
            // memory and io controllers for its builds
            memory_peak: Option<u64>,
            block_io: Option<BlockIo>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct BlockIo {
            read_bytes: u64,
            write_bytes: u64,
            read_ops: u64,
            write_ops: u64,
        }
        let l: Logged = serde_json::from_slice(json).ok()?;
        // `DerivedPath::Built` as JSON: `{"drvPath": ..., "outputs": [...]}`,
        // where `drvPath` is a store path, or once more an object for a
        // dynamic derivation (never asked for here)
        let drv = l.path.get("drvPath")?.as_str()?;
        Some(Built {
            drv: drv_file(drv).to_string(),
            used: usage::Reported {
                cpu: Duration::from_micros(l.cpu_user? + l.cpu_system?),
                peak_mem: l.memory_peak,
                disk: l.block_io.map(|io| usage::Disk {
                    bytes: io.read_bytes + io.write_bytes,
                    ops: io.read_ops + io.write_ops,
                }),
            },
        })
    }
}

/// `/nix/store/x.drv!out` or `x.drv` to `x.drv`.
fn drv_file(path: &str) -> &str {
    let p = path.split(['!', '^']).next().unwrap_or(path);
    p.rsplit('/').next().unwrap_or(p)
}

/// serialise.hh:FramedSink: data as frames, each its length (no padding) and
/// its bytes, closed by an empty frame, so the daemon finds the end without
/// parsing what is inside.
struct FramedSink<'a, W: Write> {
    to: &'a mut W,
    buf: Vec<u8>,
}

impl<'a, W: Write> FramedSink<'a, W> {
    const FRAME: usize = 1 << 20;

    fn new(to: &'a mut W) -> Self {
        FramedSink {
            to,
            buf: Vec::with_capacity(Self::FRAME),
        }
    }

    fn send(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            write_u64(self.to, self.buf.len() as u64)?;
            self.to.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        self.send()?;
        write_u64(self.to, 0)?;
        self.to.flush()
    }
}

impl<W: Write> Write for FramedSink<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(Self::FRAME - self.buf.len());
        self.buf.extend_from_slice(&data[..n]);
        if self.buf.len() == Self::FRAME {
            self.send()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_length_prefixed_and_closed_by_an_empty_one() {
        let mut out = Vec::new();
        let mut s = FramedSink::new(&mut out);
        s.write_all(b"abc").unwrap();
        s.write_all(b"de").unwrap();
        s.finish().unwrap();
        let mut expect = 5u64.to_le_bytes().to_vec();
        expect.extend_from_slice(b"abcde");
        expect.extend_from_slice(&0u64.to_le_bytes());
        assert_eq!(out, expect);
    }

    #[test]
    fn transports_from_urls() {
        assert_eq!(
            Transport::parse("daemon"),
            Ok(Transport::Unix(default_socket()))
        );
        assert_eq!(
            Transport::parse("unix:///tmp/s"),
            Ok(Transport::Unix("/tmp/s".into()))
        );
        let Ok(Transport::Stdio { argv }) =
            Transport::parse("ssh-ng://saturn.example?remote-store=local%3Froot%3D/x")
        else {
            panic!()
        };
        assert_eq!(
            argv,
            [
                "ssh",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "saturn.example",
                "-x",
                "--",
                "nix-daemon",
                "--option",
                "builders",
                "''",
                "--store",
                "local?root=/x",
                "--stdio"
            ]
        );
        let Ok(Transport::Stdio { argv }) = Transport::parse("/tmp/chroot") else {
            panic!()
        };
        assert_eq!(argv, ["nix-daemon", "--stdio", "--store", "/tmp/chroot"]);
    }

    #[test]
    fn a_remote_program_replaces_nix_daemon() {
        let Ok(Transport::Stdio { argv }) = Transport::parse(
            "ssh-ng://bob@h?remote-program=nix-daemon%20--option%20build-dir%20/b&remote-store=/s",
        ) else {
            panic!()
        };
        assert_eq!(
            argv,
            [
                "ssh",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "bob@h",
                "-x",
                "--",
                "nix-daemon",
                "--option",
                "build-dir",
                "/b",
                "--store",
                "/s",
                "--stdio"
            ]
        );
    }

    #[test]
    fn cores_and_substitute_go_on_the_remote_command_line() {
        let o = Options {
            cores: 6,
            ..Options::default()
        };
        let t = Transport::parse("ssh-ng://h").unwrap().with_options(&o);
        let Transport::Stdio { argv } = t else {
            panic!()
        };
        assert_eq!(
            argv[argv.len() - 7..],
            [
                "--option",
                "cores",
                "6",
                "--option",
                "narinfo-cache-negative-ttl",
                "0",
                "--stdio"
            ]
        );
        let o = Options {
            substitute: false,
            ..o
        };
        let Transport::Stdio { argv } = Transport::parse("ssh-ng://h").unwrap().with_options(&o)
        else {
            panic!()
        };
        assert_eq!(
            argv[argv.len() - 10..],
            [
                "--option",
                "cores",
                "6",
                "--option",
                "narinfo-cache-negative-ttl",
                "0",
                "--option",
                "substitute",
                "false",
                "--stdio"
            ]
        );
        let unix = Transport::Unix("/s".into());
        assert_eq!(unix.with_options(&o), unix);
        let grpc = Transport::parse("grpc://h:50051?insecure=1").unwrap();
        assert_eq!(grpc.with_options(&o), grpc);
    }

    #[test]
    fn a_build_dir_goes_on_the_command_line_and_in_set_options() {
        let o = Options {
            build_dir: Some("/nix/var/nix/builds-ram".into()),
            ..Options::default()
        };
        let Transport::Stdio { argv } = Transport::parse("ssh-ng://h").unwrap().with_options(&o)
        else {
            panic!()
        };
        assert_eq!(
            argv[argv.len() - 4..],
            [
                "--option",
                "build-dir",
                "/nix/var/nix/builds-ram",
                "--stdio"
            ]
        );
        assert_eq!(
            o.named().last(),
            Some(("build-dir", "/nix/var/nix/builds-ram"))
        );
        assert!(Options::default().named().all(|(k, _)| k != "build-dir"));
    }

    #[test]
    fn only_the_system_daemon_builds_as_root() {
        let root = |url: &str| Transport::parse(url).unwrap().builds_in_system_daemon();
        assert!(root("daemon"));
        assert!(root("ssh-ng://h"));
        assert!(root("grpc://h:50051?insecure=1"));
        assert!(!root("/tmp/chroot"));
        assert!(!root("ssh-ng://h?remote-store=/s"));
    }

    #[test]
    fn grpc_stores_from_urls() {
        assert_eq!(
            Transport::parse("grpc://127.0.0.1:50051?insecure=1"),
            Ok(Transport::Grpc(grpc::Endpoint {
                host: "127.0.0.1".into(),
                port: 50051,
                tls: grpc::Tls::Off,
            }))
        );
        assert!(matches!(
            Transport::parse("grpc://saturn.example:50051"),
            Ok(Transport::Grpc(grpc::Endpoint {
                tls: grpc::Tls::On {
                    ca: None,
                    client: None
                },
                ..
            }))
        ));
        let Err(e) = Transport::parse("grpc://saturn.example") else {
            panic!()
        };
        assert!(e.contains("port"), "{e}");
    }

    #[test]
    fn an_ssh_host_is_never_an_option() {
        assert!(Transport::parse("ssh-ng://bob@-oProxyCommand=x").is_err());
        assert!(Transport::parse("ssh-ng://-oProxyCommand=x").is_err());
        assert!(Transport::parse("ssh-ng://").is_err());
        assert!(Transport::parse("http://x").is_err());
    }

    /// A connection past its handshake that reads `reply` and writes nowhere.
    fn scripted(reply: Vec<u8>, minor: u64) -> Connection {
        Connection {
            to: BufWriter::new(Box::new(io::sink())),
            from: BufReader::new(Box::new(io::Cursor::new(reply))),
            cut: Cut::Child(Arc::new(Mutex::new(None))),
            worker_pid: None,
            cgroup: None,
            minor,
            daemon_version: String::new(),
            trusted: None,
            features: BTreeSet::new(),
            options: None,
            log_tail: Vec::new(),
            built: BTreeMap::new(),
            child_stderr: None,
        }
    }

    // As Callisto's ssh proxy sent it for a salted 4-core busy loop
    // (Determinate Nix 3.24.5, 2026-12-12).
    const LOGGED: &str = r#"{"builtOutputs":{"out":{"outPath":"94h4akjlqk7696ibzv3q3w3bg9ipgn4b-tk-busy-p1797072516","signatures":[]}},"cpuSystem":7826,"cpuUser":14055447,"path":{"drvPath":"r90qgy6ly0r39b97gnfxnqfi7gycg5w9-tk-busy-p1797072516.drv","outputs":["*"]},"startTime":1797072520,"status":"Built","stopTime":1797072523,"success":true,"timesBuilt":1}"#;
    const DRV: &str = "/nix/store/r90qgy6ly0r39b97gnfxnqfi7gycg5w9-tk-busy-p1797072516.drv";

    #[test]
    fn a_logged_build_result_names_its_drv_and_cpu() {
        assert_eq!(
            Built::parse(LOGGED.as_bytes()),
            Some(Built {
                drv: "r90qgy6ly0r39b97gnfxnqfi7gycg5w9-tk-busy-p1797072516.drv".into(),
                used: usage::Reported::cpu_only(Duration::from_micros(14_055_447 + 7_826)),
            })
        );
        // a substitution logs the same result, without cpu
        let substituted = r#"{"path":"/nix/store/x-y","status":"Substituted","success":true,"timesBuilt":0,"startTime":0,"stopTime":0}"#;
        assert_eq!(Built::parse(substituted.as_bytes()), None);
    }

    #[test]
    fn cpu_comes_from_the_logged_result_when_the_reply_has_none() {
        let mut r = Vec::new();
        let w = &mut r;
        // a JSON field in an ordinary result, which this feature also allows
        write_u64(w, STDERR_RESULT).unwrap();
        write_u64(w, 7).unwrap();
        write_u64(w, 106).unwrap();
        write_u64(w, 1).unwrap();
        write_u64(w, 2).unwrap();
        write_bytes(w, b"{}").unwrap();
        write_u64(w, STDERR_RESULT_STRINGLY).unwrap();
        write_u64(w, 7).unwrap();
        write_u64(w, 2).unwrap();
        write_bytes(w, b"nix.build.result").unwrap();
        write_u64(w, 2).unwrap();
        write_bytes(w, LOGGED.as_bytes()).unwrap();
        write_bytes(w, b"other").unwrap();
        write_u64(w, 0).unwrap();
        write_u64(w, 1).unwrap();
        write_u64(w, STDERR_LAST).unwrap();
        // one KeyedBuildResult at 1.38: Built, no cpu in the reply itself
        write_u64(w, 1).unwrap();
        write_bytes(w, format!("{DRV}!out").as_bytes()).unwrap();
        for n in [0, 0, 1, 0, 1797072520, 1797072523, 0, 0, 0] {
            write_u64(w, n).unwrap();
        }
        let mut c = scripted(r, 38);
        let drv = DrvPath::parse(DRV).unwrap();
        let results = c
            .build_paths(&[DerivedPath::Built {
                drv,
                outputs: [OutputName::new("out").unwrap()].into(),
            }])
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, BuildStatus::Built);
        assert_eq!(
            results[0].reported,
            Some(usage::Reported::cpu_only(Duration::from_micros(
                14_055_447 + 7_826
            )))
        );
    }

    // As the patched daemon (nixconf's nix-src patch) logged it in
    // nix-src's cgroups VM test: a build holding ~200 MB that writes 50 MB
    // with fsync, read by a client through the daemon (2026-12-12).
    const LOGGED_PATCHED: &str = r#"{"blockIo":{"readBytes":0,"readOps":0,"writeBytes":52428800,"writeOps":13},"builtOutputs":{"out":{"outPath":"rjy9xgkn9c1d7vkfnymw92h7sj4hbpnd-measure","signatures":[]}},"cpuSystem":498495,"cpuUser":326773,"memoryPeak":202735616,"path":{"drvPath":"i4n4dmp1sda08sn06vhy7brvkc2s48gg-measure.drv","outputs":["*"]},"startTime":1797074855,"status":"Built","stopTime":1797074857,"success":true,"timesBuilt":1}"#;
    const PATCHED_DRV: &str = "/nix/store/i4n4dmp1sda08sn06vhy7brvkc2s48gg-measure.drv";

    #[test]
    fn a_patched_daemons_logged_result_has_memory_and_disk() {
        let mut r = Vec::new();
        let w = &mut r;
        write_u64(w, STDERR_RESULT_STRINGLY).unwrap();
        write_u64(w, 9).unwrap();
        write_u64(w, 1).unwrap();
        write_bytes(w, b"nix.build.result").unwrap();
        write_u64(w, 2).unwrap();
        write_bytes(w, LOGGED_PATCHED.as_bytes()).unwrap();
        write_u64(w, STDERR_LAST).unwrap();
        // one KeyedBuildResult at 1.38: Built, no cpu in the reply itself
        write_u64(w, 1).unwrap();
        write_bytes(w, format!("{PATCHED_DRV}!out").as_bytes()).unwrap();
        for n in [0, 0, 1, 0, 1797074855, 1797074857, 0, 0, 0] {
            write_u64(w, n).unwrap();
        }
        let mut c = scripted(r, 38);
        let results = c
            .build_paths(&[DerivedPath::Built {
                drv: DrvPath::parse(PATCHED_DRV).unwrap(),
                outputs: [OutputName::new("out").unwrap()].into(),
            }])
            .unwrap();
        assert_eq!(
            results[0].reported,
            Some(usage::Reported {
                cpu: Duration::from_micros(326_773 + 498_495),
                peak_mem: Some(202_735_616),
                disk: Some(usage::Disk {
                    bytes: 52_428_800,
                    ops: 13,
                }),
            })
        );
        // and so the job's Usage says the daemon measured all three
        let u = usage::best(None, results[0].reported, None);
        assert_eq!(u.source(), "daemon");
        assert_eq!(u.peak_mem(), Some(202_735_616));
        assert_eq!((u.io_bytes(), u.io_ops()), (Some(52_428_800), Some(13)));
    }

    #[test]
    fn derived_paths_in_legacy_form() {
        let drv = DrvPath::parse("/nix/store/hjhpvczn6syp7ak8fp7imhdz9drgxviw-x.drv").unwrap();
        let all = DerivedPath::Built {
            drv: drv.clone(),
            outputs: BTreeSet::new(),
        };
        assert!(all.wire().ends_with("x.drv!*"));
        let some = DerivedPath::Built {
            drv,
            outputs: [
                OutputName::new("out").unwrap(),
                OutputName::new("dev").unwrap(),
            ]
            .into(),
        };
        assert!(some.wire().ends_with("x.drv!dev,out"));
    }
}
