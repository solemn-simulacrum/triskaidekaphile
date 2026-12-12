//! The command line. Everything it does is a call into the library.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use triskaidekaphile::cost::{self, Estimate, Lane};
use triskaidekaphile::executor::{self, Executor, Query};
use triskaidekaphile::history::History;
use triskaidekaphile::plan::{self, Class, NodeId, Plan};
use triskaidekaphile::run::Driver;
use triskaidekaphile::store::{self, path::DrvPath};
use triskaidekaphile::stream;
use triskaidekaphile::worker::Transport;

const USAGE: &str = "\
usage: triskaidekaphile plan   [options] DRV...
       triskaidekaphile build  [options] DRV...
       triskaidekaphile stream [options] < LINES
       triskaidekaphile nah [MINUTES]
       triskaidekaphile ps  [--store URL]... [--spare URL]...
       triskaidekaphile top [--store URL]... [--spare URL]...
       triskaidekaphile sim gates | SET... [--seeds N]

stream: build while an evaluator is still evaluating. Reads one JSON object
per line on stdin: {\"drv\": PATH} as each derivation is in the store,
{\"want\": PATH, \"outputs\": [...]} for each root, then {\"eof\": true}.
nix-eval-jobs lines ({\"attr\": ..., \"drvPath\": ...}) are roots too.
docs/research/evaluator-protocol.md has the protocol and the iets side.

sim: replay recorded bench sets against modelled machines with the real
decisions (docs/research/simulator.md); `sim --help` says more.

nah: on a machine lending itself to builds, stop them and lend nothing for
MINUTES (default 60; 0 lends again). What ran here starts over elsewhere.

options:
  --store URL       a store to build in; repeat for more executors. The first
                    is home: the plan is made against it and the outputs end
                    up there. With no --store or --spare, the machines file
                    is read ($TRISKAIDEKAPHILE_MACHINES, else
                    /etc/triskaidekaphile/machines: `store URL` and
                    `spare URL` lines); without one, daemon.
                    daemon | unix:///socket | ssh-ng://host[?remote-store=URL]
                    | grpc://host:port[?insecure=1] | /chroot/dir
                    (a grpc host is still described and sampled over ssh)
  --spare URL       a machine that lends only what its owner is not using
                    (a desktop): it gets a job when no --store executor can
                    start it now, within the cpu and memory free there,
                    measured every 5 s; repeatable
  --net-slots N     concurrent network jobs (default 24)
  --disk-iops N     disk operations per second each executor sustains
                    (default: 250 for a spinning disk under a local store,
                    else unlimited)
  --history FILE    learned costs (default $XDG_STATE_HOME/triskaidekaphile/history.json)
  --nar-cache DIR   keep prefetched NARs in DIR (default: a temporary directory)
  --no-prefetch     let the daemon download substitutes, references first
  --trace FILE      write the run's record: its plan, executors, every
                    decision and every job (src/record.rs)
  --quiet           no per-job lines
  --dry-run         stream only: plan what comes in and say what would
                    run and when it was known, but run nothing
";

struct Args {
    cmd: Cmd,
    stores: Vec<String>,
    spares: Vec<String>,
    net_slots: u32,
    disk_iops: Option<u32>,
    nar_cache: Option<PathBuf>,
    prefetch: bool,
    history: PathBuf,
    trace: Option<PathBuf>,
    quiet: bool,
    dry_run: bool,
    drvs: Vec<DrvPath>,
}

#[derive(PartialEq)]
enum Cmd {
    Plan,
    Build,
    /// The derivations come on stdin, while they are being made.
    Stream,
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let cmd = match it.next().as_deref() {
        Some("plan") => Cmd::Plan,
        Some("build") => Cmd::Build,
        Some("stream") => Cmd::Stream,
        _ => return Err(USAGE.into()),
    };
    let mut a = Args {
        cmd,
        stores: Vec::new(),
        spares: Vec::new(),
        net_slots: 24,
        disk_iops: None,
        nar_cache: None,
        prefetch: true,
        history: History::default_path(),
        trace: None,
        quiet: false,
        dry_run: false,
        drvs: Vec::new(),
    };
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--store" => a.stores.push(val("--store")?),
            "--spare" => a.spares.push(val("--spare")?),
            "--net-slots" => {
                a.net_slots = val("--net-slots")?
                    .parse()
                    .map_err(|e| format!("--net-slots: {e}"))?
            }
            "--disk-iops" => {
                a.disk_iops = Some(
                    val("--disk-iops")?
                        .parse()
                        .map_err(|e| format!("--disk-iops: {e}"))?,
                )
            }
            "--history" => a.history = val("--history")?.into(),
            "--nar-cache" => a.nar_cache = Some(val("--nar-cache")?.into()),
            "--no-prefetch" => a.prefetch = false,
            "--trace" => a.trace = Some(val("--trace")?.into()),
            "--quiet" => a.quiet = true,
            "--dry-run" => a.dry_run = true,
            "-h" | "--help" => return Err(USAGE.into()),
            s if s.starts_with('-') => return Err(format!("unknown option {s}\n\n{USAGE}")),
            s => a.drvs.push(DrvPath::parse(s).map_err(|e| e.to_string())?),
        }
    }
    match (&a.cmd, a.drvs.is_empty()) {
        (Cmd::Stream, false) => return Err("stream reads its derivations from stdin".into()),
        // stream never prefetches (`stream_main`), so the flags would be
        // ignored, and an ignored flag made update-8's RAM cache an A/A test
        (Cmd::Stream, _) if a.nar_cache.is_some() || !a.prefetch => {
            return Err(
                "stream never prefetches: --nar-cache and --no-prefetch are for build".into(),
            );
        }
        (Cmd::Plan | Cmd::Build, true) => return Err(USAGE.into()),
        _ => {}
    }
    // no machines on the command line: the machines file, if there is one
    // (a NixOS module writes it), so a plain `build DRV` uses the pool
    if a.stores.is_empty()
        && a.spares.is_empty()
        && let Some(m) =
            triskaidekaphile::machines::Machines::read(&triskaidekaphile::machines::default_path())?
    {
        a.stores = m.stores;
        a.spares = m.spares;
    }
    if a.stores.is_empty() {
        a.stores.push("daemon".into());
    }
    Ok(a)
}

/// An executor that answered: described (from memory if it was before,
/// described again in the background for the runs after), and through a
/// handshake with its daemon, so a store that cannot be reached is found
/// here and not in the middle of a run.
fn open_executor(url: &str, net_slots: u32, disk_iops: Option<u32>) -> Result<Executor, String> {
    let key = executor::described_as(url);
    let machine = match executor::known(&key) {
        executor::Known::Described(m) => {
            executor::describe_in_background(&key);
            m
        }
        executor::Known::Unanswered | executor::Known::Unknown => executor::describe(&key)?,
    };
    let e = executor_for(url, &machine, net_slots, disk_iops)?;
    let c = e.checkout().map_err(|err| format!("{url}: {err}"))?;
    e.give_back(c);
    Ok(e)
}

/// An executor for `machine` at `url`, not yet asked anything.
fn executor_for(
    url: &str,
    machine: &executor::Machine,
    net_slots: u32,
    disk_iops: Option<u32>,
) -> Result<Executor, String> {
    let transport = Transport::parse(url)?;
    // a remote disk is not asked about: it never binds
    let disk_iops = disk_iops.unwrap_or_else(|| match executor::ssh_host(url) {
        Some(_) => executor::SSD_IOPS,
        None => executor::disk_iops_under(&local_store_dir(url)),
    });
    let mut e = Executor::new(
        url.to_string(),
        transport,
        machine.capacity(net_slots, disk_iops),
        machine.platform.clone(),
    );
    e.profile.speed = machine.speed();
    e.profile.physical_cores = machine.physical_cores;
    if e.transport.builds_in_system_daemon() {
        e.profile.ram_dir = machine.ram_build_dir.clone();
    }
    Ok(e)
}

/// `, Nix 2.x, trusted`, or what is known of a machine not yet answered.
fn daemon_line(e: &Executor) -> String {
    if !e.reached {
        return ", as last described: it takes work once it answers".into();
    }
    match e.checkout() {
        Ok(c) => {
            let line = executor::hello(&c);
            e.give_back(c);
            line
        }
        Err(err) => format!(", unreachable: {err}"),
    }
}

/// How long a run waits at its start for a machine it has never described
/// (past home, which it always waits for). Nothing else is waited on: a
/// machine described before is planned for as it was and joins when its
/// handshake answers, and one that never answered is described in the
/// background, for the runs after it does.
const OPEN_GRACE: Duration = Duration::from_secs(3);

/// Every store at once. Home must answer.
fn open_executors(args: &Args) -> Result<Vec<Executor>, String> {
    let urls: Vec<(String, bool)> = args
        .stores
        .iter()
        .map(|u| (u.clone(), false))
        .chain(args.spares.iter().map(|u| (u.clone(), true)))
        .collect();
    let t0 = std::time::Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    /// How each store is come by.
    enum Opening {
        /// Planned for from memory; its handshake is under way.
        Remembered(Box<Executor>),
        /// Being described and opened on a thread of its own.
        Asked { waited_for: bool },
        /// Never answered: left out of this run.
        Left,
    }
    let mut openings = Vec::new();
    for (i, (url, _)) in urls.iter().enumerate() {
        let key = executor::described_as(url);
        let known = executor::known(&key);
        let opening = match known {
            executor::Known::Described(m) if i > 0 => {
                executor::describe_in_background(&key);
                let mut e = executor_for(url, &m, args.net_slots, args.disk_iops)?;
                e.reached = false;
                e.open_in_background();
                Opening::Remembered(Box::new(e))
            }
            executor::Known::Unanswered if i > 0 => {
                executor::describe_in_background(&key);
                eprintln!(
                    "triskaidekaphile: leaving out {url}: it has never answered \
                     (asking in the background; it is planned for once it does)"
                );
                Opening::Left
            }
            _ => {
                let (tx, url) = (tx.clone(), url.clone());
                let (net_slots, disk_iops) = (args.net_slots, args.disk_iops);
                // not scoped: a machine that never answers is left behind,
                // not waited on
                std::thread::spawn(move || {
                    let _ = tx.send((i, open_executor(&url, net_slots, disk_iops)));
                });
                Opening::Asked {
                    waited_for: i == 0 || known == executor::Known::Unknown,
                }
            }
        };
        openings.push(opening);
    }
    drop(tx);
    let mut opened: Vec<Option<Result<Executor, String>>> = urls.iter().map(|_| None).collect();
    let waited_for = |opened: &[Option<_>], i: usize| {
        opened[i].is_none() && matches!(openings[i], Opening::Asked { waited_for: true })
    };
    while (0..urls.len()).any(|i| waited_for(&opened, i)) {
        let wait = if waited_for(&opened, 0) {
            Duration::from_secs(3600)
        } else {
            match OPEN_GRACE.checked_sub(t0.elapsed()) {
                Some(left) => left,
                None => break,
            }
        };
        match rx.recv_timeout(wait) {
            Ok((i, r)) => opened[i] = Some(r),
            Err(_) => break,
        }
    }
    let mut executors = Vec::new();
    for (i, (((url, spare), r), opening)) in urls.iter().zip(opened).zip(openings).enumerate() {
        let e = match (opening, r) {
            (Opening::Left, _) => continue,
            (Opening::Remembered(e), _) => *e,
            (Opening::Asked { .. }, Some(Ok(e))) => e,
            (Opening::Asked { .. }, Some(Err(e))) if i == 0 => {
                return Err(format!("home store: {e}"));
            }
            (Opening::Asked { .. }, None) if i == 0 => return Err("home store: no answer".into()),
            (Opening::Asked { .. }, why) => {
                let why = match why {
                    Some(Err(e)) => e,
                    _ => format!("no answer in {} s", OPEN_GRACE.as_secs()),
                };
                executor::remember_unanswered(&executor::described_as(url));
                eprintln!(
                    "triskaidekaphile: leaving out {url}, never seen: {why} \
                     (not waited for again; it is planned for once it answers)"
                );
                continue;
            }
        };
        match watched(e, url, *spare) {
            Ok(e) => executors.push(e),
            Err(err) if i == 0 => return Err(format!("home store: {err}")),
            Err(err) => eprintln!("triskaidekaphile: leaving out {url}: {err}"),
        }
    }
    Ok(executors)
}

/// `e` with its load sampler and role. The sampler runs only where builds
/// run in nix-daemon.service, which is how it tells them from the owner's
/// work: the system daemon, or a host's over plain ssh.
fn watched(mut e: Executor, url: &str, spare: bool) -> Result<Executor, String> {
    let argv = match executor::ssh_host(url) {
        Some(host) if !url.contains("remote-store=") => {
            Some(triskaidekaphile::worker::ssh_argv(&host))
        }
        None if matches!(url, "daemon" | "local") || url.starts_with("unix://") => {
            Some(vec!["sh".into(), "-c".into()])
        }
        _ => None,
    };
    match argv {
        Some(argv) => {
            // a desktop's owner is told builds started there, and for whom
            let from = spare.then(|| {
                std::fs::read_to_string("/proc/sys/kernel/hostname")
                    .map(|h| h.trim().to_string())
                    .unwrap_or_default()
            });
            e.watch = Some(triskaidekaphile::load::Watch::start(&argv, from.as_deref()));
        }
        None if spare => {
            return Err(format!(
                "{url}: a spare machine must be its system daemon (no remote-store), \
                 whose builds can be told from its owner's work"
            ));
        }
        None => {}
    }
    if spare {
        e.profile.role = executor::Role::Spare;
    }
    Ok(e)
}

/// Where a local store's files are: a chroot store's root, else the store.
fn local_store_dir(url: &str) -> PathBuf {
    let root = url
        .strip_prefix("local?root=")
        .or_else(|| url.starts_with('/').then_some(url));
    match root {
        Some(r) => PathBuf::from(r.split('&').next().unwrap_or(r)),
        None => PathBuf::from("/nix/store"),
    }
}

fn fmt_bytes(b: u64) -> String {
    match b {
        b if b >= 1 << 30 => format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MiB", b as f64 / (1u64 << 20) as f64),
        b => format!("{:.1} KiB", b as f64 / 1024.0),
    }
}

fn describe(e: &Estimate) -> String {
    let lane = match e.lane {
        Lane::Net => "net".to_string(),
        Lane::Cpu => format!("cpu {:.2}", f64::from(e.charge.cpu_milli) / 1000.0),
    };
    let src = e.source.label();
    format!(
        "{lane:<9} mem {:>5}M  ~{:>7.1}s {src}",
        e.charge.mem_mb,
        e.duration.as_secs_f64()
    )
}

fn print_plan(plan: &Plan, est: &dyn Fn(NodeId) -> Estimate, rank: &[Duration]) {
    let download: u64 = plan
        .nodes
        .iter()
        .map(|n| match n.class {
            Class::Substitute { download_bytes, .. } => download_bytes,
            _ => 0,
        })
        .sum();
    println!(
        "{} jobs: {} substitute ({}), of them {} prefetched; {} fetch, {} build; {} derivations already valid",
        plan.nodes.len(),
        plan.count("substitute") + plan.count("import"),
        fmt_bytes(download),
        plan.count("prefetch"),
        plan.count("fetch"),
        plan.count("build"),
        plan.already_valid,
    );
    let path = cost::critical_path(plan, rank);
    let total: Duration = path.iter().map(|&n| est(n).duration).sum();
    println!("\ncritical path, ~{:.1}s:", total.as_secs_f64());
    for &n in &path {
        let node = plan.node(n);
        println!(
            "  {:<10} {:<50} {}",
            node.class.label(),
            node.class.name(),
            describe(&est(n))
        );
    }
    println!("\nall jobs, critical first:");
    let mut order: Vec<usize> = (0..plan.nodes.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(rank[i]));
    for i in order {
        let node = &plan.nodes[i];
        let id = NodeId(i as u32);
        println!(
            "  {:<10} {:<50} {}  rank {:>7.1}s  shape {}",
            node.class.label(),
            node.class.name(),
            describe(&est(id)),
            rank[i].as_secs_f64(),
            node.shape
                .map_or_else(|| "-".to_string(), |s| s.to_string())
        );
    }
}

/// The owner's "no": the time it holds until, in their runtime directory,
/// where the machine's load sampler reads it (`load::NAH_FILE`).
fn nah(minutes: Option<String>) -> Result<(), String> {
    let minutes: u64 = match minutes {
        Some(m) => m.parse().map_err(|e| format!("nah: {m}: {e}"))?,
        None => 60,
    };
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or("nah: XDG_RUNTIME_DIR is not set")?;
    let file = dir.join(triskaidekaphile::load::NAH_FILE);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    std::fs::write(&file, format!("{}\n", now + minutes * 60))
        .map_err(|e| format!("{}: {e}", file.display()))?;
    if minutes == 0 {
        eprintln!("lending this machine again");
    } else {
        eprintln!(
            "this machine lends nothing for {minutes} min; its builds move elsewhere within 5 s"
        );
    }
    Ok(())
}

/// The machines `ps` and `top` watch: `--store` and `--spare` URLs, else
/// the machines file, else this machine's daemon.
fn fleet_targets(rest: &[String]) -> Result<Vec<triskaidekaphile::fleet::Target>, String> {
    use triskaidekaphile::fleet::Target;
    let mut targets = Vec::new();
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        let spare = match a.as_str() {
            "--store" => false,
            "--spare" => true,
            _ => return Err(format!("unknown argument {a}\n\n{USAGE}")),
        };
        let url = it.next().ok_or_else(|| format!("{a} needs a URL"))?;
        targets.push(Target::new(url, spare));
    }
    if targets.is_empty()
        && let Some(m) =
            triskaidekaphile::machines::Machines::read(&triskaidekaphile::machines::default_path())?
    {
        targets.extend(m.stores.iter().map(|u| Target::new(u, false)));
        targets.extend(m.spares.iter().map(|u| Target::new(u, true)));
    }
    if targets.is_empty() {
        targets.push(Target::new("daemon", false));
    }
    Ok(targets)
}

/// `ps` and `top`.
fn watch(cmd: &str, rest: &[String]) -> Result<(), String> {
    use triskaidekaphile::fleet::{Builds, Fleet};
    let fleet = Fleet::watch(fleet_targets(rest)?, std::time::Duration::from_secs(1));
    if cmd == "top" {
        return triskaidekaphile::tui::top(fleet).map_err(|e| format!("top: {e}"));
    }
    // two readings make a rate: wait for every host's second answer, or
    // its failure, or for PS_WAIT
    let t = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(1300));
    // and for a machine seen for the first time to be described, a few
    // seconds more, once. One that has never answered is not waited for: a
    // machine shut for weeks would cost every ps the wait.
    let never_answered: BTreeSet<String> = fleet
        .snapshot()
        .iter()
        .filter(|h| {
            executor::known(&executor::described_as(&h.target.url)) == executor::Known::Unanswered
        })
        .map(|h| h.target.url.clone())
        .collect();
    let waiting = |fleet: &Fleet| {
        let left = t.elapsed();
        // its builds, and a second reading for its load
        let unread = |h: &triskaidekaphile::fleet::Host| match h.builds {
            Builds::Pending => !never_answered.contains(&h.target.url),
            Builds::Away { .. } => false,
            _ => h.stats.is_none(),
        };
        (left < triskaidekaphile::tui::PS_WAIT && fleet.snapshot().iter().any(unread))
            || (left < triskaidekaphile::tui::PS_WAIT * 3 && fleet.remembering())
    };
    while waiting(&fleet) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    print!(
        "{}",
        triskaidekaphile::tui::ps(
            &fleet.snapshot(),
            std::time::SystemTime::now(),
            triskaidekaphile::tui::terminal_width()
        )
    );
    Ok(())
}

/// When the process started, for a run's whole time.
static STARTED: std::sync::OnceLock<std::time::SystemTime> = std::sync::OnceLock::new();

fn main() -> ExitCode {
    STARTED.get_or_init(std::time::SystemTime::now);
    let argv: Vec<String> = std::env::args().collect();
    if let Some(cmd @ ("ps" | "top")) = argv.get(1).map(String::as_str) {
        return match watch(cmd, &argv[2..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.get(1).map(String::as_str) == Some("sim") {
        return match triskaidekaphile::sim::cli::main(&argv[2..]) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::from(2)
            }
        };
    }
    if std::env::args().nth(1).as_deref() == Some("nah") {
        return match nah(std::env::args().nth(2)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let lines = (args.cmd == Cmd::Stream).then(|| stream::Lines::read(std::io::stdin()));
    let code = match real_main(args, lines) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("triskaidekaphile: {e}");
            ExitCode::FAILURE
        }
    };
    // every connection, and so every daemon child, is gone by now
    triskaidekaphile::worker::cgroup::cleanup();
    code
}

fn real_main(args: Args, lines: Option<stream::Lines>) -> Result<ExitCode, String> {
    let executors = open_executors(&args)?;
    let local = open_executor("daemon", args.net_slots, args.disk_iops)?;
    for e in &executors {
        let c = e.profile.cap;
        eprintln!(
            "executor {}{}: {} threads on {} cores at speed {:.2}, {} MiB, {} net slots, {} disk ops/s, {}{}",
            e.profile.name,
            if e.profile.is_spare() { " (spare)" } else { "" },
            c.cpu_milli / 1000,
            e.profile.physical_cores,
            e.profile.speed,
            c.mem_mb,
            c.net_slots,
            c.disk_iops,
            e.profile
                .platform
                .systems
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(" "),
            daemon_line(e)
        );
    }
    // read once, so the record's digest names exactly what was loaded
    let history_read = std::fs::read(&args.history)
        .ok()
        .map(triskaidekaphile::record::HistoryRead::of);
    let mut history = match &history_read {
        Some(h) => History::from_bytes(&h.bytes, &args.history),
        None => History::default(),
    };
    let history_read = history_read.as_ref();

    let agent = triskaidekaphile::prefetch::agent();
    if let Some(lines) = lines {
        return stream_main(
            &args,
            lines,
            &executors,
            &local,
            &mut history,
            history_read,
            &agent,
        );
    }
    let t = std::time::Instant::now();
    let mut drvs = store::load_closure(&args.drvs).map_err(|e| e.to_string())?;
    let read = t.elapsed();
    // a home on this machine substitutes from this machine's nix.conf
    let subs = (executors[0].profile.host == "local")
        .then(|| triskaidekaphile::prefetch::daemon_substituters(&agent))
        .flatten();
    let caches = triskaidekaphile::prefetch::Caches::new(
        subs,
        &agent,
        triskaidekaphile::prefetch::Seen::load(&triskaidekaphile::prefetch::Seen::default_path()),
    );
    let mut q = executor::FastQuery {
        daemon: Query(&executors[0]),
        caches: &caches,
    };
    let mut plan = plan::plan(&drvs, &args.drvs, &mut q).map_err(|e| e.to_string())?;
    if let Err(e) = caches.save() {
        eprintln!("triskaidekaphile: cannot save the narinfo cache: {e}");
    }
    eprintln!("{}", narinfo_line(&caches));
    eprintln!(
        "planned {} derivations against {} in {:.2}s ({:.2}s reading them, {:.2}s asking the store)",
        drvs.len(),
        executors[0].profile.name,
        t.elapsed().as_secs_f64(),
        read.as_secs_f64(),
        (t.elapsed() - read).as_secs_f64()
    );

    // prefetching fills a cache the home daemon reads from disk, so home
    // must be on this machine
    let mut nar_cache = None;
    let mut infos = BTreeMap::new();
    if args.prefetch && executors[0].profile.host == "local" {
        let t = std::time::Instant::now();
        let home = &executors[0];
        let down = cost::download_rate(&history, &home.profile.host);
        let unpack = cost::unpack_rate(&history, &home.profile.host, home.profile.cap);
        // decide on the sizes the daemon reported, which are the narinfos'
        // FileSize, and only then ask for the narinfos of what was chosen:
        // when nothing is worth it, the run pays nothing
        let candidates: BTreeMap<_, _> = plan
            .nodes
            .iter()
            .filter_map(|n| match &n.class {
                Class::Substitute {
                    path,
                    download_bytes,
                    ..
                } => Some((path.clone(), *download_bytes)),
                _ => None,
            })
            .collect();
        // Not all of them: on a 5-host deploy, prefetching every substitute
        // took 479 s against 279 for the model's choice and 431 for none
        // (bench/results/2026-12-11-update-5, 2026-12-10-update-4)
        let worth = plan::worth_prefetching(&plan, &candidates, down, unpack);
        let paths: Vec<_> = worth.keys().cloned().collect();
        if !paths.is_empty() {
            let subs = triskaidekaphile::prefetch::configured(&agent);
            infos = triskaidekaphile::prefetch::lookup_all(&subs, &paths, &agent);
        }
        let sizes = infos
            .iter()
            .map(|(p, i)| (p.clone(), i.file_bytes))
            .collect();
        let n = plan::add_prefetches(&mut plan, &sizes);
        eprintln!(
            "prefetching {n} of {} substitutes ({} worth it, {} with a signed narinfo; \
             {:.1} MB/s down, {:.1} MB/s unpack; {:.2}s)",
            candidates.len(),
            worth.len(),
            infos.len(),
            down / 1e6,
            unpack / 1e6,
            t.elapsed().as_secs_f64()
        );
        if n > 0 && args.cmd == Cmd::Build {
            nar_cache = Some(
                triskaidekaphile::prefetch::NarCache::new(args.nar_cache.clone())
                    .map_err(|e| format!("NAR cache: {e}"))?,
            );
        }
    }

    let links: Vec<cost::Seat> = executors.iter().map(|e| e.profile.seat()).collect();
    let estimates: Vec<Vec<Estimate>> = cost::estimate_all(&plan, &history, &links);
    let rank = cost::ranks(&plan, |n| estimates[0][n.ix()].duration);

    if args.cmd == Cmd::Plan {
        print_plan(&plan, &|n| estimates[0][n.ix()], &rank);
        return Ok(ExitCode::SUCCESS);
    }

    // before anything runs, not when the first such job is reached
    let homeless: Vec<String> = plan
        .nodes
        .iter()
        .filter(|n| matches!(n.class, Class::Fetch { .. } | Class::Build { .. }))
        .filter(|n| {
            !executors
                .iter()
                .any(|e| e.profile.platform.can_build(&n.system, &n.features))
        })
        .map(|n| format!("{} ({})", n.class.name(), n.system))
        .collect();
    if !homeless.is_empty() {
        return Err(format!(
            "no executor can build {}: {}",
            if homeless.len() == 1 { "this" } else { "these" },
            homeless.join(", ")
        ));
    }

    // Temp roots on every store, on connections held for the whole run, so
    // a garbage collection mid-run takes nothing the run still reads: every
    // `.drv` it read and every output it may produce or copy. Roots and
    // substitutes alone were not enough: luna's root disk crossed `min-free`
    // during the ram2 bench, the daemon collected 44 GB, and two runs failed
    // with "failed to obtain derivation of mpfr-4.2.2.drv". A remote store
    // collects the same way, under inputs staged there.
    let mut keep: BTreeSet<store::path::StorePath> = plan.root_outputs.iter().cloned().collect();
    for (d, drv) in &drvs {
        keep.insert(d.path().clone());
        keep.extend(
            drv.outputs
                .names()
                .iter()
                .filter_map(|o| drv.outputs.path(o).cloned()),
        );
    }
    for n in &plan.nodes {
        if let Class::Substitute { path, .. } = &n.class {
            keep.insert(path.clone());
        }
    }
    let keep: Vec<store::path::StorePath> = keep.into_iter().collect();
    let mut roots = Vec::new();
    // one that joins later goes without: what it holds is only a cache to
    // this run, and a path collected under a job fails that job's staging,
    // which goes again
    for (i, e) in executors.iter().enumerate().filter(|(_, e)| e.reached) {
        let held = e
            .checkout()
            .and_then(|mut c| c.add_temp_roots(&keep).map(|()| c));
        match held {
            Ok(c) => roots.push(c),
            Err(err) if i == 0 => return Err(err.to_string()),
            Err(err) => eprintln!("triskaidekaphile: temp roots on {}: {err}", e.profile.name),
        }
    }

    let report = Driver {
        plan: &mut plan,
        drvs: &mut drvs,
        executors: &executors,
        local: &local,
        history: &mut history,
        estimates,
        caches: &caches,
        rank,
        quiet: args.quiet,
        prefetch: nar_cache
            .as_ref()
            .map(|cache| triskaidekaphile::run::Prefetching {
                cache,
                infos: &infos,
                agent: &agent,
            }),
        feed: None,
    }
    .run();
    drop(roots);
    finish(
        &args,
        &report,
        &plan,
        &executors,
        &mut history,
        history_read,
        &caches,
    )
}

/// Builds what an evaluator hands over on stdin while it evaluates
/// (`triskaidekaphile::stream`). No prefetching: whether a NAR is worth
/// fetching early is decided on the whole plan, which is not known yet.
fn stream_main(
    args: &Args,
    lines: stream::Lines,
    executors: &[Executor],
    local: &Executor,
    history: &mut History,
    history_read: Option<&triskaidekaphile::record::HistoryRead>,
    agent: &ureq::Agent,
) -> Result<ExitCode, String> {
    let subs = (executors[0].profile.host == "local")
        .then(|| triskaidekaphile::prefetch::daemon_substituters(agent))
        .flatten();
    let caches = triskaidekaphile::prefetch::Caches::new(
        subs,
        agent,
        triskaidekaphile::prefetch::Seen::load(&triskaidekaphile::prefetch::Seen::default_path()),
    );
    let links: Vec<cost::Seat> = executors.iter().map(|e| e.profile.seat()).collect();
    let mut plan = Plan::default();
    let mut drvs = BTreeMap::new();
    let estimates = cost::estimate_all(&plan, history, &links);
    let t0 = std::time::Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    if args.dry_run {
        return Ok(stream_dry(lines, executors, &caches, t0, tx, rx));
    }
    let (report, fed) = std::thread::scope(|s| {
        let (home, cache) = (&executors[0], &caches);
        let feeder = s.spawn(move || stream::feed(lines, home, cache, t0, tx));
        let report = Driver {
            plan: &mut plan,
            drvs: &mut drvs,
            executors,
            local,
            history: &mut *history,
            estimates,
            caches: &caches,
            rank: Vec::new(),
            quiet: args.quiet,
            prefetch: None,
            feed: Some(rx),
        }
        .run();
        (report, feeder.join().expect("the feed thread"))
    });
    // the run is over, so the temp roots can go
    drop(fed.roots);
    for why in &fed.failures {
        eprintln!("failed: {why}");
    }
    if report.unwanted > 0 {
        eprintln!(
            "{} planned job(s) were not needed by any root and did not run",
            report.unwanted
        );
    }
    let code = finish(
        args,
        &report,
        &plan,
        executors,
        history,
        history_read,
        &caches,
    )?;
    Ok(if fed.failures.is_empty() {
        code
    } else {
        ExitCode::FAILURE
    })
}

/// `stream --dry-run`: the feed alone, to see how much of the plan is known
/// before the evaluation ends and what planning costs, building nothing.
fn stream_dry(
    lines: stream::Lines,
    executors: &[Executor],
    caches: &triskaidekaphile::prefetch::Caches<'_>,
    t0: std::time::Instant,
    tx: std::sync::mpsc::Sender<stream::Growth>,
    rx: std::sync::mpsc::Receiver<stream::Growth>,
) -> ExitCode {
    let fed = std::thread::scope(|s| {
        let home = &executors[0];
        let caches_for_line = caches;
        let feeder = s.spawn(move || stream::feed(lines, home, caches, t0, tx));
        let mut plan = Plan::default();
        let mut first_run: Option<f64> = None;
        let mut runs_known = Vec::new();
        for g in rx.iter() {
            let at = t0.elapsed().as_secs_f64();
            for n in g.nodes {
                if matches!(n.class, Class::Build { .. } | Class::Fetch { .. }) {
                    first_run.get_or_insert(at);
                    runs_known.push((at, n.class.name().to_string()));
                }
                plan.append(n);
            }
            if let Some(unwanted) = g.last {
                let unwanted: BTreeSet<NodeId> = unwanted.into_iter().collect();
                let wanted_runs = (0..plan.nodes.len())
                    .filter(|&i| !unwanted.contains(&NodeId(i as u32)))
                    .filter(|&i| {
                        matches!(
                            plan.nodes[i].class,
                            Class::Build { .. } | Class::Fetch { .. }
                        )
                    })
                    .count();
                eprintln!(
                    "dry run: {} jobs planned, {} not needed; {} builds or fetches needed, the first known at {:.2}s",
                    plan.nodes.len(),
                    unwanted.len(),
                    wanted_runs,
                    first_run.unwrap_or_default()
                );
                eprintln!("{}", narinfo_line(caches_for_line));
                for (at, name) in &runs_known {
                    println!("{at:.3} {name}");
                }
                break;
            }
        }
        feeder.join().expect("the feed thread")
    });
    // what the caches said is as good for the next run as after a build
    if let Err(e) = caches.save() {
        eprintln!("triskaidekaphile: cannot save the narinfo cache: {e}");
    }
    for why in &fed.failures {
        eprintln!("failed: {why}");
    }
    if fed.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// What asking the caches cost so far.
fn narinfo_line(caches: &triskaidekaphile::prefetch::Caches<'_>) -> String {
    let st = caches.stats();
    format!(
        "narinfo: {} rounds, {} paths remembered, {} asked in {} requests ({:.2}s), {} left to the daemon",
        st.rounds,
        st.remembered,
        st.asked,
        st.requests,
        st.took.as_secs_f64(),
        st.unknown
    )
}

/// Saves what the run learned and says how it went.
fn finish(
    args: &Args,
    report: &triskaidekaphile::run::Report,
    plan: &Plan,
    executors: &[Executor],
    history: &mut History,
    history_read: Option<&triskaidekaphile::record::HistoryRead>,
    caches: &triskaidekaphile::prefetch::Caches<'_>,
) -> Result<ExitCode, String> {
    triskaidekaphile::telemetry::export(
        &triskaidekaphile::telemetry::Run {
            cmd: match args.cmd {
                Cmd::Stream => "stream",
                _ => "build",
            },
            purpose: triskaidekaphile::telemetry::Run::purpose_from_env(),
            started: *STARTED.get().expect("set in main"),
            ended: std::time::SystemTime::now(),
            executors: executors
                .iter()
                .map(|e| (e.profile.name.clone(), e.reached))
                .collect(),
            planned: plan.nodes.len(),
            history: history_read,
        },
        report,
    );
    if let Err(e) = caches.save() {
        eprintln!("triskaidekaphile: cannot save the narinfo cache: {e}");
    }
    if let Err(e) = history.save(&args.history) {
        eprintln!(
            "triskaidekaphile: cannot save history to {}: {e}",
            args.history.display()
        );
    }
    if let Some(p) = &args.trace {
        std::fs::write(
            p,
            serde_json::to_vec_pretty(&report.record(history_read)).expect("plain data"),
        )
        .map_err(|e| format!("{}: {e}", p.display()))?;
    }
    eprintln!(
        "{} jobs in {:.1}s, {} failed, {} skipped",
        report.trace.len(),
        report.wall.as_secs_f64(),
        report.failed.len(),
        report.skipped
    );
    if !report.joined.is_empty() {
        eprintln!("joined during the run: {}", report.joined.join(", "));
    }
    if !report.lost.is_empty() || report.requeued > 0 {
        eprintln!(
            "{} executor(s) stopped answering{}; {} job(s) placed again",
            report.lost.len(),
            if report.lost.is_empty() {
                String::new()
            } else {
                format!(" ({})", report.lost.join(", "))
            },
            report.requeued
        );
    }
    if report.withdrawn > 0 {
        eprintln!(
            "{} run(s) moved off a machine whose owner said no",
            report.withdrawn
        );
    }
    if report.races > 0 {
        eprintln!(
            "{} extra run(s) raced on other machines; {} finished first",
            report.races, report.races_won
        );
    }
    if report.return_home.copied > 0 {
        eprintln!(
            "copied {} paths ({}) home in {:.1}s",
            report.return_home.copied,
            fmt_bytes(report.return_home.copied_bytes),
            report.return_home.took.as_secs_f64()
        );
    }
    for (what, why) in &report.failed {
        eprintln!("failed: {what}: {}", why.lines().next().unwrap_or(""));
    }
    if !report.failed.is_empty() {
        return Ok(ExitCode::FAILURE);
    }
    for p in &plan.root_outputs {
        println!("{p}");
    }
    Ok(ExitCode::SUCCESS)
}
