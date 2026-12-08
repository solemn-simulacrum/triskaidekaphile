//! The command line. Everything it does is a call into the library.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use vanalles::cost::{self, Estimate, Lane, Source};
use vanalles::executor::{self, Executor, Query};
use vanalles::history::History;
use vanalles::plan::{self, Class, NodeId, Plan};
use vanalles::run::Driver;
use vanalles::sched::{self, ExecutorId};
use vanalles::store::{self, path::DrvPath};
use vanalles::worker::Transport;

const USAGE: &str = "\
usage: vanalles plan  [options] DRV...
       vanalles build [options] DRV...

options:
  --store URL       the store to plan against and build in (default: daemon)
                    daemon | unix:///socket | ssh-ng://host | /chroot/dir
  --net-slots N     concurrent network jobs (default 24)
  --history FILE    learned costs (default $XDG_STATE_HOME/vanalles/history.json)
  --trace FILE      write one JSON record per job (build only)
  --quiet           no per-job lines
";

struct Args {
    cmd: Cmd,
    store: String,
    net_slots: u32,
    history: PathBuf,
    trace: Option<PathBuf>,
    quiet: bool,
    drvs: Vec<DrvPath>,
}

#[derive(PartialEq)]
enum Cmd {
    Plan,
    Build,
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let cmd = match it.next().as_deref() {
        Some("plan") => Cmd::Plan,
        Some("build") => Cmd::Build,
        _ => return Err(USAGE.into()),
    };
    let mut a = Args {
        cmd,
        store: "daemon".into(),
        net_slots: 24,
        history: History::default_path(),
        trace: None,
        quiet: false,
        drvs: Vec::new(),
    };
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--store" => a.store = val("--store")?,
            "--net-slots" => {
                a.net_slots = val("--net-slots")?
                    .parse()
                    .map_err(|e| format!("--net-slots: {e}"))?
            }
            "--history" => a.history = val("--history")?.into(),
            "--trace" => a.trace = Some(val("--trace")?.into()),
            "--quiet" => a.quiet = true,
            "-h" | "--help" => return Err(USAGE.into()),
            s if s.starts_with('-') => return Err(format!("unknown option {s}\n\n{USAGE}")),
            s => a.drvs.push(DrvPath::parse(s).map_err(|e| e.to_string())?),
        }
    }
    if a.drvs.is_empty() {
        return Err(USAGE.into());
    }
    Ok(a)
}

fn open_executor(url: &str, net_slots: u32) -> Result<Executor, String> {
    let transport = Transport::parse(url)?;
    let cap = match url.strip_prefix("ssh-ng://") {
        Some(rest) => {
            let host = rest.split(['?', '/']).next().unwrap_or(rest);
            executor::ssh_capacity(host, net_slots)
                .ok_or_else(|| format!("cannot ask {host} for its cores and memory over ssh"))?
        }
        None => executor::local_capacity(net_slots),
    };
    Ok(Executor::new(url.to_string(), transport, cap))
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
    let src = match e.source {
        Source::Prior => "prior",
        Source::Learned => "learned",
    };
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
        "{} jobs: {} substitute ({}), {} fetch, {} build; {} derivations already valid",
        plan.nodes.len(),
        plan.count("substitute"),
        fmt_bytes(download),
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
            "  {:<10} {:<50} {}  rank {:>7.1}s",
            node.class.label(),
            node.class.name(),
            describe(&est(id)),
            rank[i].as_secs_f64()
        );
    }
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    match real_main(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("vanalles: {e}");
            ExitCode::FAILURE
        }
    }
}

fn real_main(args: Args) -> Result<ExitCode, String> {
    let exec = open_executor(&args.store, args.net_slots)?;
    let executors = [exec];
    let mut history = History::load(&args.history);

    let t = std::time::Instant::now();
    let drvs = store::load_closure(&args.drvs).map_err(|e| e.to_string())?;
    let plan =
        plan::plan(&drvs, &args.drvs, &mut Query(&executors[0])).map_err(|e| e.to_string())?;
    eprintln!(
        "planned {} derivations against {} in {:.2}s",
        drvs.len(),
        executors[0].name,
        t.elapsed().as_secs_f64()
    );

    let estimates: Vec<Vec<Estimate>> = executors
        .iter()
        .map(|e| {
            plan.nodes
                .iter()
                .map(|n| cost::estimate(n, &history, &e.name, e.cap))
                .collect()
        })
        .collect();
    let est = |n: NodeId, e: ExecutorId| estimates[e.ix()][n.ix()];
    let rank = cost::ranks(&plan, |n| estimates[0][n.ix()].duration);

    if args.cmd == Cmd::Plan {
        print_plan(&plan, &|n| estimates[0][n.ix()], &rank);
        return Ok(ExitCode::SUCCESS);
    }

    // temp roots on a connection held for the whole run, so nothing this
    // run produces is collected before its consumer reads it
    let mut roots = executors[0].checkout().map_err(|e| e.to_string())?;
    let mut keep: Vec<_> = plan.root_outputs.clone();
    for n in &plan.nodes {
        if let Class::Substitute { path, .. } = &n.class {
            keep.push(path.clone());
        }
    }
    roots.add_temp_roots(&keep).map_err(|e| e.to_string())?;

    let mut place = sched::first_fit(est);
    let report = Driver {
        plan: &plan,
        executors: &executors,
        history: &mut history,
        estimate: &est,
        place: &mut place,
        rank,
        quiet: args.quiet,
    }
    .run();
    drop(roots);

    if let Err(e) = history.save(&args.history) {
        eprintln!(
            "vanalles: cannot save history to {}: {e}",
            args.history.display()
        );
    }
    if let Some(p) = &args.trace {
        std::fs::write(
            p,
            serde_json::to_vec_pretty(&report.trace).expect("plain data"),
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
    if !report.failed.is_empty() {
        return Ok(ExitCode::FAILURE);
    }
    for p in &plan.root_outputs {
        println!("{p}");
    }
    Ok(ExitCode::SUCCESS)
}
