//! What past runs measured, so the next run starts from costs instead of
//! guesses.
//!
//! Keyed on class, pname and system, never on a drv path: a drv path
//! changes with every edit beneath it, so its history is empty exactly when
//! it is wanted. Two unrelated derivations can share a pname. That is fine for
//! a prior and must not be treated as more.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;
/// Weight of a new sample. High, because a build changes between nixpkgs
/// revisions and the newest number is the best guess for the next one.
const ALPHA: f64 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub runs: u32,
    pub wall_s: f64,
    /// Builder CPU seconds (user + system), when the daemon reported them.
    pub cpu_s: Option<f64>,
}

impl Sample {
    pub fn wall(&self) -> Duration {
        Duration::from_secs_f64(self.wall_s)
    }

    /// Average cores in use over the build's life.
    pub fn parallelism(&self) -> Option<f64> {
        let cpu = self.cpu_s?;
        (self.wall_s > 0.05).then(|| cpu / self.wall_s)
    }
}

/// What one executor's link to the substituters carried.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub runs: u32,
    pub bytes_per_s: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct History {
    version: u32,
    jobs: BTreeMap<String, Sample>,
    links: BTreeMap<String, Link>,
    /// Per host: a build's wall time there over the time history expected.
    /// Below 1 is faster than the average machine this history saw.
    #[serde(default)]
    speed: BTreeMap<String, f64>,
}

/// The two kinds of job whose duration is a property of the derivation.
/// A substitute's duration is a property of the link, and is kept per
/// executor instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Fetch,
    Build,
}

fn key(kind: JobKind, pname: &str, system: &str) -> String {
    let k = match kind {
        JobKind::Fetch => "fetch",
        JobKind::Build => "build",
    };
    format!("{k}:{system}:{pname}")
}

fn ewma(old: f64, new: f64) -> f64 {
    old * (1.0 - ALPHA) + new * ALPHA
}

impl History {
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("vanalles/history.json")
    }

    /// A missing or unreadable file is an empty history: losing priors costs
    /// one slower run, refusing to build costs more.
    pub fn load(path: &Path) -> History {
        match fs::read(path) {
            Ok(b) => match serde_json::from_slice::<History>(&b) {
                Ok(h) if h.version == VERSION => h,
                _ => {
                    eprintln!("vanalles: ignoring {} (unreadable or old)", path.display());
                    History::default()
                }
            },
            Err(_) => History::default(),
        }
    }

    /// Written to a temporary name and renamed, so a crash leaves the old file.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        let mut me = self.clone();
        me.version = VERSION;
        fs::write(&tmp, serde_json::to_vec_pretty(&me).expect("plain data"))?;
        fs::rename(tmp, path)
    }

    pub fn job(&self, kind: JobKind, pname: &str, system: &str) -> Option<&Sample> {
        self.jobs.get(&key(kind, pname, system))
    }

    pub fn record_job(
        &mut self,
        kind: JobKind,
        pname: &str,
        system: &str,
        wall: Duration,
        cpu: Option<Duration>,
    ) {
        let wall_s = wall.as_secs_f64();
        let cpu_s = cpu.map(|c| c.as_secs_f64());
        self.jobs
            .entry(key(kind, pname, system))
            .and_modify(|s| {
                s.runs += 1;
                s.wall_s = ewma(s.wall_s, wall_s);
                s.cpu_s = match (s.cpu_s, cpu_s) {
                    (Some(o), Some(n)) => Some(ewma(o, n)),
                    (o, n) => n.or(o),
                };
            })
            .or_insert(Sample {
                runs: 1,
                wall_s,
                cpu_s,
            });
    }

    pub fn speed(&self, host: &str) -> Option<f64> {
        self.speed.get(host).copied()
    }

    /// One build on `host` took `wall` where history expected `expected`.
    pub fn record_speed(&mut self, host: &str, wall: Duration, expected: Duration) {
        // short builds are dominated by fixed costs, not by the machine
        if expected < Duration::from_secs(5) || wall.is_zero() {
            return;
        }
        let ratio = wall.as_secs_f64() / expected.as_secs_f64();
        self.speed
            .entry(host.to_string())
            .and_modify(|s| *s = ewma(*s, ratio))
            .or_insert(ratio);
    }

    pub fn link(&self, executor: &str) -> Option<&Link> {
        self.links.get(executor)
    }

    /// One substitute's bytes over its wall time. Small downloads are
    /// latency, not bandwidth, so they are left out.
    pub fn record_substitute(&mut self, executor: &str, bytes: u64, wall: Duration) {
        if bytes < 1 << 20 || wall.is_zero() {
            return;
        }
        let bps = bytes as f64 / wall.as_secs_f64();
        self.links
            .entry(executor.to_string())
            .and_modify(|l| {
                l.runs += 1;
                l.bytes_per_s = ewma(l.bytes_per_s, bps);
            })
            .or_insert(Link {
                runs: 1,
                bytes_per_s: bps,
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_and_survives_a_round_trip() {
        let dir = std::env::temp_dir().join(format!("vanalles-hist-{}", std::process::id()));
        let path = dir.join("h.json");
        let mut h = History::default();
        let s = Duration::from_secs;
        h.record_job(
            JobKind::Build,
            "ripgrep",
            "x86_64-linux",
            s(10),
            Some(s(40)),
        );
        h.record_job(
            JobKind::Build,
            "ripgrep",
            "x86_64-linux",
            s(20),
            Some(s(60)),
        );
        h.record_substitute("local", 100 << 20, s(2));
        h.save(&path).unwrap();
        let back = History::load(&path);
        let j = back.job(JobKind::Build, "ripgrep", "x86_64-linux").unwrap();
        assert_eq!(j.runs, 2);
        assert_eq!(j.wall_s, 15.0);
        assert_eq!(j.parallelism(), Some(50.0 / 15.0));
        assert!(
            back.job(JobKind::Fetch, "ripgrep", "x86_64-linux")
                .is_none()
        );
        assert_eq!(
            back.link("local").unwrap().bytes_per_s,
            50.0 * (1 << 20) as f64
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_broken_file_is_an_empty_history() {
        let path = std::env::temp_dir().join(format!("vanalles-bad-{}.json", std::process::id()));
        fs::write(&path, b"{not json").unwrap();
        assert!(History::load(&path).jobs.is_empty());
        fs::remove_file(path).unwrap();
    }
}
