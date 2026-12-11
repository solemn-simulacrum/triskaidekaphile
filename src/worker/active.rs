//! What a daemon is building now: Determinate Nix's `QueryActiveBuilds`
//! (op 48, the `queryActiveBuilds` feature), the data behind `nix ps`.
//! The reply is one JSON string (src/libstore/active-builds.cc); durations
//! are seconds as floats, and a field the daemon couldn't read is null.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde::Deserialize;

use crate::store::path::{DrvPath, StorePath};

pub const FEATURE: &str = "queryActiveBuilds";

#[derive(Debug, Clone, PartialEq)]
pub struct ActiveBuild {
    pub derivation: DrvPath,
    /// The daemon worker running it.
    pub nix_pid: u32,
    /// The client that asked, when the daemon knows (not over ssh).
    pub client_pid: Option<u32>,
    pub client_uid: Option<u32>,
    /// The builder: the root of `processes`.
    pub main_pid: u32,
    pub user: User,
    pub cgroup: Option<PathBuf>,
    pub started: SystemTime,
    /// User and system time of the whole cgroup, when it has one.
    pub cpu: Option<Duration>,
    /// Resident memory of the whole cgroup, in bytes.
    pub rss: Option<u64>,
    pub processes: Vec<Process>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub user: User,
    pub argv: Vec<String>,
    /// Its own user and system time.
    pub cpu: Option<Duration>,
    /// What its reaped children used.
    pub children_cpu: Option<Duration>,
    pub rss: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct User {
    pub uid: u32,
    pub name: Option<String>,
}

impl User {
    pub fn label(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.uid.to_string())
    }
}

impl ActiveBuild {
    /// A zombie builder with a worker that never reaps it is a wedged
    /// build: Determinate Nix 3.24.5 deadlocks in the fork that cleans up a
    /// cancelled build (docs/explanation/executors.md). The builder's own
    /// process is the tree's root; with no processes left at all, there is
    /// nothing running and nothing will finish.
    pub fn looks_wedged(&self) -> bool {
        self.processes.is_empty() || self.processes.iter().all(|p| p.argv.is_empty())
    }

    /// The processes as a tree in depth-first order, with each one's depth,
    /// children in pid order. Processes whose parent isn't in the build are
    /// roots.
    pub fn tree(&self) -> Vec<(usize, &Process)> {
        let pids: std::collections::BTreeSet<u32> = self.processes.iter().map(|p| p.pid).collect();
        let mut roots: Vec<&Process> = self
            .processes
            .iter()
            .filter(|p| !pids.contains(&p.parent) || p.parent == p.pid)
            .collect();
        roots.sort_by_key(|p| p.pid);
        let mut out = Vec::with_capacity(self.processes.len());
        let mut stack: Vec<(usize, &Process)> = roots.into_iter().rev().map(|p| (0, p)).collect();
        while let Some((depth, p)) = stack.pop() {
            out.push((depth, p));
            let mut kids: Vec<&Process> = self
                .processes
                .iter()
                .filter(|c| c.parent == p.pid && c.pid != p.pid)
                .collect();
            kids.sort_by_key(|c| c.pid);
            stack.extend(kids.into_iter().rev().map(|c| (depth + 1, c)));
        }
        out
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawBuild {
    #[serde(rename = "type")]
    kind: String,
    nix_pid: u32,
    client_pid: Option<u32>,
    client_uid: Option<u32>,
    main_pid: u32,
    main_user: User,
    cgroup: Option<PathBuf>,
    start_time: f64,
    derivation: String,
    #[serde(default)]
    utime: Option<f64>,
    #[serde(default)]
    stime: Option<f64>,
    #[serde(default)]
    rss: Option<u64>,
    processes: Vec<RawProcess>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawProcess {
    pid: u32,
    parent_pid: u32,
    user: User,
    argv: Vec<String>,
    #[serde(default)]
    utime: Option<f64>,
    #[serde(default)]
    stime: Option<f64>,
    #[serde(default)]
    cutime: Option<f64>,
    #[serde(default)]
    cstime: Option<f64>,
    #[serde(default)]
    rss: Option<u64>,
}

/// User plus system time, when the daemon read either.
fn cpu(user: Option<f64>, system: Option<f64>) -> Option<Duration> {
    match (user, system) {
        (None, None) => None,
        (u, s) => Some(Duration::from_secs_f64(
            u.unwrap_or(0.0).max(0.0) + s.unwrap_or(0.0).max(0.0),
        )),
    }
}

pub fn parse(json: &str) -> Result<Vec<ActiveBuild>, String> {
    let raw: Vec<RawBuild> =
        serde_json::from_str(json).map_err(|e| format!("active builds: {e}"))?;
    raw.into_iter()
        .map(|b| {
            if b.kind != "build" {
                return Err(format!("active builds: an entry of type {:?}", b.kind));
            }
            // a base name from Determinate Nix 3.24.5, a full path elsewhere
            let derivation = if b.derivation.contains('/') {
                DrvPath::parse(&b.derivation)
            } else {
                StorePath::from_base_name(&b.derivation).and_then(DrvPath::new)
            }
            .map_err(|e| format!("active builds: {e}"))?;
            Ok(ActiveBuild {
                derivation,
                nix_pid: b.nix_pid,
                client_pid: b.client_pid,
                client_uid: b.client_uid,
                main_pid: b.main_pid,
                user: b.main_user,
                cgroup: b.cgroup,
                started: SystemTime::UNIX_EPOCH + Duration::from_secs_f64(b.start_time.max(0.0)),
                cpu: cpu(b.utime, b.stime),
                rss: b.rss,
                processes: b
                    .processes
                    .into_iter()
                    .map(|p| Process {
                        pid: p.pid,
                        parent: p.parent_pid,
                        user: p.user,
                        argv: p.argv,
                        cpu: cpu(p.utime, p.stime),
                        children_cpu: cpu(p.cutime, p.cstime),
                        rss: p.rss,
                    })
                    .collect(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // `nix ps --json` on luna (Determinate Nix 3.24.5) during a runCommand
    // that spins a subshell beside `sleep 40`: the same JSON as op 48's reply
    const SAMPLE: &str = include_str!("../../tests/data/active-builds.json");

    #[test]
    fn parses_a_real_reply() {
        let b = &parse(SAMPLE).unwrap()[0];
        assert_eq!(b.derivation.name(), "tk-top-sample-1796985949");
        assert_eq!(b.user.label(), "nixbld1");
        assert_eq!(b.main_pid, 1314924);
        assert!(b.cpu.unwrap() > Duration::from_secs(9));
        // the cgroup's memory wasn't readable, the processes' was
        assert_eq!(b.rss, None);
        assert_eq!(b.processes[0].rss, Some(4083712));
        assert!(!b.looks_wedged());
    }

    #[test]
    fn tree_is_depth_first_from_the_builder() {
        let b = &parse(SAMPLE).unwrap()[0];
        let t: Vec<(usize, u32)> = b.tree().iter().map(|(d, p)| (*d, p.pid)).collect();
        assert_eq!(t, vec![(0, 1314924), (1, 1314928), (1, 1314929)]);
    }

    #[test]
    fn a_full_store_path_parses_too() {
        let json = SAMPLE.replace(r#""derivation":""#, r#""derivation":"/nix/store/"#);
        assert_eq!(
            parse(&json).unwrap()[0].derivation.name(),
            "tk-top-sample-1796985949"
        );
    }

    #[test]
    fn a_builder_with_no_live_process_looks_wedged() {
        // what `nix ps` showed for the deadlocked cleanups: a zombie, no argv
        let mut b = parse(SAMPLE).unwrap().remove(0);
        b.processes.truncate(1);
        b.processes[0].argv.clear();
        assert!(b.looks_wedged());
    }

    #[test]
    fn refuses_other_entry_types() {
        assert!(parse(&SAMPLE.replace(r#""type":"build""#, r#""type":"substitution""#)).is_err());
    }
}
