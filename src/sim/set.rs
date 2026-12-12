//! A recorded bench set, read for replay: each round's jobs and executors,
//! and the set's plan.
//!
//! Version 1 records (`--trace` before `crate::record`) name each job but
//! carry no edges, profiles or readings. Their plan comes from the pinned
//! expression (`bench/sim/dag_from_expr.py`, kept under `bench/sim/dags/`),
//! and their executors from the round's log header, which `build` prints
//! as it starts. A version 2 record carries its executors itself.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::cost::Resources;
use crate::executor::{Platform, Profile};

/// One round of a set, as `bench/pool.sh` names its files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Round {
    /// Run first, from an empty history, and not compared.
    Warmup,
    Nth(u32),
}

impl Round {
    fn parse(tag: &str) -> Option<Round> {
        match tag {
            "warmup" => Some(Round::Warmup),
            _ => tag.strip_prefix('r')?.parse().ok().map(Round::Nth),
        }
    }

    pub fn tag(self) -> String {
        match self {
            Round::Warmup => "warmup".into(),
            Round::Nth(n) => format!("r{n}"),
        }
    }
}

/// How a recorded run of a job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Ok,
    /// Its other run finished first.
    Cancelled,
    /// Failed, or lost with its machine.
    Failed,
}

/// One run of a job as recorded.
#[derive(Debug, Clone)]
pub struct Job {
    pub name: String,
    pub pname: String,
    pub build: bool,
    /// Index into the round's `profiles`.
    pub on: usize,
    pub start: f64,
    pub end: f64,
    pub stage: f64,
    /// Measured cpu-seconds, where the executor measured any.
    pub cpu: Option<f64>,
    pub ended: Ended,
    pub raced: bool,
}

impl Job {
    /// Its time with its inputs in place: what the executor model predicts.
    pub fn built(&self) -> f64 {
        self.end - self.start - self.stage
    }
}

#[derive(Debug, Clone)]
pub struct RecordedRun {
    pub round: Round,
    /// The first is home.
    pub profiles: Vec<Profile>,
    pub jobs: Vec<Job>,
    /// The last job's end, on the run's own clock (after planning).
    pub makespan: f64,
    /// What started at once, before anything ended: (job, executor).
    pub first_round: Vec<(String, usize)>,
    /// The first round's placements as the log printed them, in order.
    pub first_places: Vec<Placed>,
}

/// One `place` line: where a job went and each machine's `run` term.
#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub name: String,
    pub on: usize,
    /// (executor, run seconds as printed), for every machine weighed.
    pub runs: Vec<(usize, f64)>,
}

/// `place NAME: local=wait 0.0+ship 0.0+run 33.1 *ssh:HOST=wait …` lines
/// before the run's first timed line.
fn first_places(log: &str, profiles: &[Profile]) -> Vec<Placed> {
    let mut out = Vec::new();
    for line in log.lines() {
        if line.starts_with('[') {
            break;
        }
        let Some(rest) = line.strip_prefix("place ") else {
            continue;
        };
        let Some((name, terms)) = rest.split_once(": ") else {
            continue;
        };
        let mut p = Placed {
            name: name.to_string(),
            on: usize::MAX,
            runs: Vec::new(),
        };
        // a machine's terms run up to the next `HOST=`; they have spaces
        let mut split: Vec<String> = Vec::new();
        for w in terms.split(' ') {
            match split.last_mut() {
                Some(t) if !w.contains('=') => {
                    t.push(' ');
                    t.push_str(w);
                }
                _ => split.push(w.to_string()),
            }
        }
        for t in split.iter().filter(|t| t.contains('=')) {
            let (host, parts) = t.split_once('=').unwrap_or_default();
            let chosen = host.starts_with('*');
            let host = host.trim_start_matches('*');
            let Some(i) = profiles.iter().position(|e| e.host == host) else {
                continue;
            };
            if chosen {
                p.on = i;
            }
            if let Some(run) = parts
                .split('+')
                .find_map(|x| x.strip_prefix("run "))
                .and_then(|x| x.split(' ').next()?.parse().ok())
            {
                p.runs.push((i, run));
            }
        }
        if p.on != usize::MAX {
            out.push(p);
        }
    }
    out
}

/// A node of the set's plan.
#[derive(Debug, Clone)]
pub struct DagNode {
    pub name: String,
    pub pname: String,
    pub deps: Vec<String>,
    pub prefer_local: bool,
    pub parallel: bool,
    pub features: Vec<String>,
    /// Nix's own reading, where it differs in kind: a structured-attrs
    /// derivation, whose attributes are in `__json`, which
    /// triskaidekaphile's reader does not open (`store/drv.rs`).
    pub nix: Option<Attrs>,
}

/// What a scheduler reads of a derivation besides its edges.
#[derive(Debug, Clone, PartialEq)]
pub struct Attrs {
    pub prefer_local: bool,
    pub parallel: bool,
    pub features: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Set {
    pub name: String,
    pub dir: PathBuf,
    /// Topological: every node after its dependencies, ties by name.
    pub dag: Vec<DagNode>,
    pub runs: Vec<RecordedRun>,
    /// Nix's machines file for its rounds, from `env.txt`.
    pub nix_machines: Vec<NixMachine>,
    /// Nix's rounds, where it ran: `nix-pool-full` or `nix-pool`.
    pub nix_runs: Vec<NixRun>,
}

/// A line of Nix's machines file.
#[derive(Debug, Clone, PartialEq)]
pub struct NixMachine {
    /// The host, as the executors' names have it.
    pub host: String,
    pub max_jobs: u32,
    pub speed_factor: f64,
}

/// One of Nix's rounds: its wall time, and the order and machine its
/// builds started on (`building '…' on '…'`, or at home).
#[derive(Debug, Clone)]
pub struct NixRun {
    pub round: Round,
    pub variant: String,
    pub wall: f64,
    /// (derivation name, remote host or `None` for home), in log order.
    pub builds: Vec<(String, Option<String>)>,
}

/// The repository's root, where `bench/` is.
pub fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn jobs_of(v: &Value) -> Option<&Vec<Value>> {
    match v {
        Value::Array(a) => Some(a),
        Value::Object(o) => o.get("jobs")?.as_array(),
        _ => None,
    }
}

/// `executor NAME: 8 threads on 4 cores at speed 0.55, 25426 MiB, 24 net
/// slots, 100000 disk ops/s, SYSTEMS…, VERSION, trusted`.
fn profile_line(line: &str, features: &[&str]) -> Option<Profile> {
    let rest = line.strip_prefix("executor ")?;
    let (name, rest) = rest.split_once(": ")?;
    let fields: Vec<&str> = rest.split(", ").collect();
    let words =
        |i: usize| -> Vec<&str> { fields.get(i).map_or(vec![], |f| f.split(' ').collect()) };
    let head = words(0);
    let threads: u32 = head.first()?.parse().ok()?;
    // `8 threads on 4 cores at speed 0.55`; before physical cores were
    // probed, `8 cores at speed 0.54`, from machines (luna, Callisto,
    // saturn) that all run two threads a core
    let (cores, speed) = match head.get(1) {
        Some(&"threads") => (head.get(3)?.parse().ok()?, head.get(7)?.parse().ok()?),
        _ => ((threads / 2).max(1), head.get(4)?.parse().ok()?),
    };
    let mem_mb: u32 = words(1).first()?.parse().ok()?;
    let net_slots: u32 = words(2).first()?.parse().ok()?;
    let disk_iops: u32 = words(3).first()?.parse().ok()?;
    let systems = words(4);
    let mut p = Profile::new(
        name.to_string(),
        Resources {
            cpu_milli: threads * 1000,
            mem_mb,
            net_slots,
            disk_iops,
        },
        Platform::new(&systems, features),
    );
    p.speed = speed;
    p.physical_cores = cores;
    Some(p)
}

fn profile_record(e: &Value) -> Option<Profile> {
    let s = |k: &str| e.get(k).and_then(Value::as_str);
    let u = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).map(|x| x as u32);
    let cap = e.get("cap")?;
    let strs = |k: &str| -> Vec<&str> {
        e.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    };
    let mut p = Profile::new(
        s("name")?.to_string(),
        Resources {
            cpu_milli: u(cap, "cpu_milli")?,
            mem_mb: u(cap, "mem_mb")?,
            net_slots: u(cap, "net_slots")?,
            disk_iops: u(cap, "disk_iops")?,
        },
        Platform::new(&strs("systems"), &strs("features")),
    );
    p.host = s("host")?.to_string();
    p.physical_cores = u(e, "physical_cores")?;
    p.speed = e.get("speed")?.as_f64()?;
    if s("role") == Some("spare") {
        p.role = crate::executor::Role::Spare;
    }
    Some(p)
}

/// `[    0.0s] start build      NAME (1.0 cores) on EXECUTOR`, up to the
/// first line that is not a start or a placement.
fn first_round(log: &str, profiles: &[Profile]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for line in log.lines().filter(|l| l.starts_with('[')) {
        let Some((t, rest)) = line[1..].split_once("s] ") else {
            continue;
        };
        let words: Vec<&str> = rest.split_whitespace().collect();
        if t.trim() != "0.0" || words.first() != Some(&"start") {
            break;
        }
        let (Some(name), Some(on)) = (words.get(2), words.last()) else {
            continue;
        };
        if let Some(i) = profiles.iter().position(|p| p.name == *on) {
            out.push((name.to_string(), i));
        }
    }
    out
}

fn read_dag(file: &Path, pnames: &BTreeMap<String, String>) -> Result<Vec<DagNode>, String> {
    let v: Value = serde_json::from_slice(
        &std::fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?,
    )
    .map_err(|e| format!("{}: {e}", file.display()))?;
    let attrs = v["attrs"]
        .as_object()
        .ok_or_else(|| format!("{}: no attrs (rerun dag_from_expr.py)", file.display()))?;
    let edges = v["edges"].as_object().cloned().unwrap_or_default();
    let mut nodes: BTreeMap<String, DagNode> = BTreeMap::new();
    for (name, a) in attrs {
        let strs = |x: &Value| -> Vec<String> {
            x.as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        };
        nodes.insert(
            name.clone(),
            DagNode {
                name: name.clone(),
                pname: pnames.get(name).cloned().unwrap_or_else(|| name.clone()),
                deps: edges.get(name).map(strs).unwrap_or_default(),
                prefer_local: a["prefer_local"].as_bool().unwrap_or(false),
                parallel: a["parallel"].as_bool().unwrap_or(false),
                features: strs(&a["features"]),
                nix: a.get("nix").filter(|x| x.is_object()).map(|x| Attrs {
                    prefer_local: x["prefer_local"].as_bool().unwrap_or(false),
                    parallel: x["parallel"].as_bool().unwrap_or(false),
                    features: strs(&x["features"]),
                }),
            },
        );
    }
    // Kahn's, smallest name first, so node ids are the same on every load
    let mut order = Vec::new();
    let mut done: BTreeSet<String> = BTreeSet::new();
    while done.len() < nodes.len() {
        let next = nodes
            .values()
            .find(|n| !done.contains(&n.name) && n.deps.iter().all(|d| done.contains(d)))
            .ok_or_else(|| format!("{}: the DAG has a cycle", file.display()))?;
        done.insert(next.name.clone());
        order.push(next.clone());
    }
    Ok(order)
}

/// Which pinned expression a set built: its plan is that expression's DAG.
fn dag_file(set: &str) -> PathBuf {
    let which = if set.contains("-mixed-") {
        "mixed"
    } else {
        "wide"
    };
    repo().join(format!("bench/sim/dags/{which}.json"))
}

fn nix_machines(env: &str) -> Vec<NixMachine> {
    env.lines()
        .map(|l| l.strip_prefix("pool: ").unwrap_or(l))
        .filter(|l| l.starts_with("ssh-ng://") || l.starts_with("ssh://"))
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let url = f.first()?;
            let host = url.split("://").nth(1)?;
            let host = host.rsplit('@').next()?.to_string();
            Some(NixMachine {
                host,
                max_jobs: f.get(3)?.parse().ok()?,
                speed_factor: f.get(4)?.parse().ok()?,
            })
        })
        .collect()
}

fn nix_builds(log: &str) -> Vec<(String, Option<String>)> {
    log.lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("building '")?;
            let (drv, rest) = rest.split_once('\'')?;
            let name = drv
                .rsplit('/')
                .next()?
                .split_once('-')?
                .1
                .strip_suffix(".drv")?
                .to_string();
            // a remote build's line names the machine; its later line,
            // without one, is the remote's own log starting
            match rest.strip_prefix(" on '") {
                Some(m) => {
                    let host = m.split("://").nth(1)?.trim_end_matches("'...");
                    Some((name, Some(host.rsplit('@').next()?.to_string())))
                }
                None => Some((name, None)),
            }
        })
        .fold(Vec::new(), |mut acc, (name, host)| {
            // keep each build's first line: its remote one if it has one
            if !acc
                .iter()
                .any(|(n, _): &(String, Option<String>)| *n == name)
            {
                acc.push((name, host));
            }
            acc
        })
}

impl Set {
    /// Reads `bench/results/<name>` (or a path), its triskaidekaphile-pool
    /// rounds, and Nix's.
    pub fn load(name_or_dir: &str) -> Result<Set, String> {
        let dir = if Path::new(name_or_dir).is_dir() {
            PathBuf::from(name_or_dir)
        } else {
            repo().join("bench/results").join(name_or_dir)
        };
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("no set name")?
            .to_string();
        let mut runs = Vec::new();
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        let mut pnames: BTreeMap<String, String> = BTreeMap::new();
        let mut features: BTreeSet<String> = BTreeSet::new();
        let dag_path = dag_file(&name);
        if let Ok(b) = std::fs::read(&dag_path)
            && let Ok(v) = serde_json::from_slice::<Value>(&b)
            && let Some(a) = v["attrs"].as_object()
        {
            for x in a.values() {
                for f in x["features"].as_array().into_iter().flatten() {
                    features.extend(f.as_str().map(String::from));
                }
            }
        }
        let features: Vec<&str> = features.iter().map(String::as_str).collect();
        let mut nix_runs = Vec::new();
        let times = std::fs::read_to_string(dir.join("times.tsv")).unwrap_or_default();
        for f in &entries {
            let file = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if let Some(tag) = file
                .strip_suffix("-nix-pool-full.log")
                .or(file.strip_suffix("-nix-pool.log"))
            {
                let variant = file[tag.len() + 1..file.len() - 4].to_string();
                let Some(round) = Round::parse(tag) else {
                    continue;
                };
                let wall = times
                    .lines()
                    .map(|l| l.split('\t').collect::<Vec<_>>())
                    .find(|c| c.len() > 3 && c[0] == tag && c[1] == variant && c[3] == "ok")
                    .and_then(|c| c[2].parse().ok());
                let Some(wall) = wall else { continue };
                let log = std::fs::read_to_string(f).map_err(|e| format!("{file}: {e}"))?;
                nix_runs.push(NixRun {
                    round,
                    variant,
                    wall,
                    builds: nix_builds(&log),
                });
                continue;
            }
            let Some(tag) = file.strip_suffix("-triskaidekaphile-pool.json") else {
                continue;
            };
            let Some(round) = Round::parse(tag) else {
                continue;
            };
            let v: Value =
                serde_json::from_slice(&std::fs::read(f).map_err(|e| format!("{file}: {e}"))?)
                    .map_err(|e| format!("{file}: {e}"))?;
            let log = std::fs::read_to_string(f.with_extension("log")).unwrap_or_default();
            let profiles: Vec<Profile> = match v.get("executors").and_then(Value::as_array) {
                Some(es) if !es.is_empty() => es.iter().filter_map(profile_record).collect(),
                _ => log
                    .lines()
                    .filter_map(|l| profile_line(l, &features))
                    .collect(),
            };
            if profiles.is_empty() {
                return Err(format!("{file}: no executors in the record or its log"));
            }
            let raw = jobs_of(&v).ok_or_else(|| format!("{file}: no jobs"))?;
            let mut jobs = Vec::new();
            for j in raw {
                let s = |k: &str| j[k].as_str().unwrap_or("").to_string();
                let f = |k: &str| j[k].as_f64().unwrap_or(0.0);
                let exec = s("executor");
                let on = profiles
                    .iter()
                    .position(|p| p.name == exec)
                    .ok_or_else(|| {
                        format!("{file}: job on {exec}, which the header does not describe")
                    })?;
                let b = |k: &str| j[k].as_bool().unwrap_or(false);
                pnames.insert(s("name"), s("pname"));
                jobs.push(Job {
                    name: s("name"),
                    pname: s("pname"),
                    build: s("class") == "build",
                    on,
                    start: f("start_s"),
                    end: f("end_s"),
                    stage: f("stage_s"),
                    cpu: j["cpu_s"].as_f64(),
                    ended: match (b("ok"), b("cancelled")) {
                        (_, true) => Ended::Cancelled,
                        (true, false) => Ended::Ok,
                        (false, false) => Ended::Failed,
                    },
                    raced: b("raced"),
                });
            }
            let makespan = jobs.iter().map(|j| j.end).fold(0.0, f64::max);
            let first_round = first_round(&log, &profiles);
            let first_places = first_places(&log, &profiles);
            runs.push(RecordedRun {
                round,
                profiles,
                jobs,
                makespan,
                first_round,
                first_places,
            });
        }
        runs.sort_by_key(|r| r.round);
        nix_runs.sort_by_key(|r| r.round);
        let dag = read_dag(&dag_path, &pnames)?;
        let env = std::fs::read_to_string(dir.join("env.txt")).unwrap_or_default();
        Ok(Set {
            name,
            dir,
            dag,
            runs,
            nix_machines: nix_machines(&env),
            nix_runs,
        })
    }

    /// The sets built from the same expression on the same machines in the
    /// same days, whose records a replay of this one may borrow: the other
    /// wide sets of 10 December with rounds. mixed-1 has none.
    pub fn siblings(&self) -> Vec<Set> {
        if !self.name.contains("-wide-") {
            return Vec::new();
        }
        super::gates::wide_sets()
            .iter()
            .filter(|n| **n != self.name)
            .filter_map(|n| Set::load(n).ok())
            .filter(|s| s.runs.len() >= 3)
            .collect()
    }

    /// The truth for replaying this set with `leave_out` held out: fitted
    /// on its other rounds, borrowing what only its siblings timed.
    pub fn truth(&self, leave_out: Option<Round>, siblings: &[Set]) -> super::truth::Truth {
        let mut t = super::truth::Truth::fit(self, leave_out);
        let others: Vec<super::truth::Truth> = siblings
            .iter()
            .map(|s| super::truth::Truth::fit(s, None))
            .collect();
        t.borrow(&others);
        t
    }

    /// The rounds compared against: all but the warm-up.
    pub fn rounds(&self) -> impl Iterator<Item = &RecordedRun> {
        self.runs.iter().filter(|r| r.round != Round::Warmup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_header_is_a_profile() {
        let p = profile_line(
            "executor ssh-ng://callisto.example: 8 threads on 4 cores at speed 0.95, 12697 MiB, 24 net slots, 100000 disk ops/s, i686-linux x86_64-linux, 2.35.6, trusted",
            &[],
        )
        .unwrap();
        assert_eq!(p.host, "ssh:callisto.example");
        assert_eq!(
            (p.cap.cpu_milli, p.physical_cores, p.cap.mem_mb),
            (8000, 4, 12697)
        );
        assert_eq!(p.speed, 0.95);
        assert!(p.platform.can_build("x86_64-linux", &BTreeSet::new()));
    }

    #[test]
    fn nix_logs_name_the_machine_once() {
        let log = "building '/nix/store/aaaa-bzip2-1.0.8.drv' on 'ssh-ng://nix-ssh@saturn.example'...\n\
                   building '/nix/store/aaaa-bzip2-1.0.8.drv'...\n\
                   building '/nix/store/bbbb-triskaidekaphile-wide.drv'...\n";
        assert_eq!(
            nix_builds(log),
            vec![
                (
                    "bzip2-1.0.8".to_string(),
                    Some("saturn.example".to_string())
                ),
                ("triskaidekaphile-wide".to_string(), None)
            ]
        );
    }
}
