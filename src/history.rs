//! What past runs measured, so the next run starts from costs instead of
//! guesses.
//!
//! Never keyed on a drv path: a drv path changes with every edit beneath
//! it, so its history is empty exactly when it is wanted. Three tiers
//! instead, asked in order:
//!
//! 1. kind, system, pname and shape (`crate::store::shape`): this
//!    derivation, but for its inputs' store paths and its version. When
//!    a dependency changes, every derivation above it gets a new drv path
//!    and an output no cache has, and it is still this build;
//! 2. kind, system, pname and role (`crate::store::shape::Role`): the same
//!    package built another way (other flags, another nixpkgs' recipe).
//!    The role keeps a package's vendor or `-env` step off its build's
//!    record;
//! 3. kind, system and shape: another package built the same way, such as
//!    the unpack build of a crate never seen.
//!
//! The lower two are coarse. Two unrelated derivations can share a pname or
//! a shape. That is fine for a prior and must not be treated as more.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use serde::{Deserialize, Serialize};

use crate::scratch::Scratch;
use crate::store::shape::{Role, Shape};
use crate::worker::usage::Usage;

/// 2: cpu and disk operations are kept with the wall time of the runs that
/// measured them (`Rate`). Version 1 files are migrated on load
/// (`v1::migrate`).
const VERSION: u32 = 2;
/// Weight of a new sample. High, because a build changes between nixpkgs
/// revisions and the newest number is the best guess for the next one.
const ALPHA: f64 = 0.5;

/// An amount a job used over its life, such as cpu seconds, with the wall
/// time of the very runs that measured it, so the two can be divided.
///
/// Not every run measures cpu: a remote host over ssh reports wall time
/// only. One wall time over every run, divided into cpu from some of them,
/// mixed one host's cpu with another's walls. In mixed-1, cockatrice read
/// 7,202 cpu-s over 1,562 s (4.6 cores) in its shared record and 5,466
/// over 1,396 (3.9) in luna's own. The fields are private so that no other
/// pairing can be made.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rate {
    runs: u32,
    total: f64,
    wall_s: f64,
}

impl Rate {
    fn first(total: f64, wall_s: f64) -> Rate {
        Rate {
            runs: 1,
            total,
            wall_s,
        }
    }

    fn update(&mut self, total: f64, wall_s: f64) {
        self.runs += 1;
        self.total = ewma(self.total, total);
        self.wall_s = ewma(self.wall_s, wall_s);
    }

    fn add(rate: Option<Rate>, total: Option<f64>, wall_s: f64) -> Option<Rate> {
        match (rate, total) {
            (Some(mut r), Some(t)) => {
                r.update(t, wall_s);
                Some(r)
            }
            (r, None) => r,
            (None, Some(t)) => Some(Rate::first(t, wall_s)),
        }
    }

    /// The amount per second of wall time, over the runs that measured it.
    pub fn per_s(&self) -> Option<f64> {
        (self.wall_s > 0.05).then(|| self.total / self.wall_s)
    }

    /// The amount, as in the runs that measured it.
    pub fn total(&self) -> f64 {
        self.total
    }

    /// The wall time of the runs that measured it.
    pub fn wall_s(&self) -> f64 {
        self.wall_s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub runs: u32,
    /// Over every run.
    pub wall_s: f64,
    /// Builder cpu seconds (user + system).
    pub cpu: Option<Rate>,
    /// Peak memory of the build's cgroup, page cache included, in MiB, of
    /// the runs with their build dir on disk.
    pub peak_mem_mb: Option<f64>,
    /// Bytes read and written at the block layer, in MiB, on disk.
    pub io_mb: Option<f64>,
    /// Block-layer read and write operations, on disk.
    pub io_ops: Option<Rate>,
    /// The runs with their build dir in RAM, kept apart: their memory peak
    /// counts the scratch tree, since tmpfs pages are charged to the build
    /// that wrote them, and their scratch never reached the block layer.
    /// Mixed in, a RAM run would raise a disk run's memory charge by its
    /// scratch and lower its disk operations by all of them. Wall and cpu
    /// time are the build's on that host either way, and are shared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram: Option<InRam>,
}

/// What runs with the build dir in RAM measured.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct InRam {
    pub runs: u32,
    /// Peak memory in MiB, scratch included: the higher of the newest run
    /// and the average, so one bigger run raises it at once. It bounds what
    /// the next run puts in the RAM dir, and a full tmpfs fails a build.
    pub peak_mem_mb: f64,
}

impl InRam {
    fn add(old: Option<InRam>, peak_mem_mb: Option<f64>) -> Option<InRam> {
        match (old, peak_mem_mb) {
            (Some(o), Some(p)) => Some(InRam {
                runs: o.runs + 1,
                peak_mem_mb: ewma(o.peak_mem_mb, p).max(p),
            }),
            (None, Some(p)) => Some(InRam {
                runs: 1,
                peak_mem_mb: p,
            }),
            (o, None) => o,
        }
    }
}

/// What one finished job measured. What besides `wall` depends on where it
/// ran (`crate::worker::usage`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measured {
    pub wall: Duration,
    pub usage: Usage,
    /// Where its build dir was, which says what its memory and disk
    /// figures count (`Sample::ram`).
    pub scratch: Scratch,
}

/// Which key a sample was found under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Exact,
    Pname,
    Shape,
}

/// What a job is, as history knows it.
#[derive(Debug, Clone, Copy)]
pub struct Subject<'a> {
    pub kind: JobKind,
    pub system: &'a str,
    pub pname: &'a str,
    pub role: Option<&'a Role>,
    pub shape: Option<Shape>,
}

impl Sample {
    pub fn wall(&self) -> Duration {
        Duration::from_secs_f64(self.wall_s)
    }

    /// Average cores in use over the build's life, from the runs that
    /// measured cpu.
    pub fn parallelism(&self) -> Option<f64> {
        self.cpu?.per_s()
    }

    /// Average block-layer operations per second over the build's life.
    pub fn io_ops_per_s(&self) -> Option<f64> {
        self.io_ops?.per_s()
    }

    fn update(&mut self, m: &Measured) {
        fn mix(old: Option<f64>, new: Option<f64>) -> Option<f64> {
            match (old, new) {
                (Some(o), Some(n)) => Some(ewma(o, n)),
                (o, n) => n.or(o),
            }
        }
        const MIB: f64 = (1 << 20) as f64;
        let wall = m.wall.as_secs_f64();
        self.runs += 1;
        self.wall_s = ewma(self.wall_s, wall);
        self.cpu = Rate::add(self.cpu, m.usage.cpu().map(|c| c.as_secs_f64()), wall);
        let peak = m.usage.peak_mem().map(|b| b as f64 / MIB);
        if m.scratch == Scratch::Ram {
            self.ram = InRam::add(self.ram, peak);
            return;
        }
        self.peak_mem_mb = mix(self.peak_mem_mb, peak);
        self.io_mb = mix(self.io_mb, m.usage.io_bytes().map(|b| b as f64 / MIB));
        // block-layer writes are counted when writeback runs, which can be
        // after the job, in the next job's window on the same connection:
        // one run of an unpack build read 288 operations, the next 3,159.
        // So one sample may move the estimate by at most 4x.
        let ops = m.usage.io_ops().map(|n| match self.io_ops {
            Some(old) => (n as f64).min(old.total * 4.0 + 10.0),
            None => n as f64,
        });
        self.io_ops = Rate::add(self.io_ops, ops, wall);
    }

    fn first(m: &Measured) -> Sample {
        const MIB: f64 = (1 << 20) as f64;
        let wall = m.wall.as_secs_f64();
        let peak = m.usage.peak_mem().map(|b| b as f64 / MIB);
        let on_disk = m.scratch == Scratch::Disk;
        Sample {
            runs: 1,
            wall_s: wall,
            cpu: m.usage.cpu().map(|c| Rate::first(c.as_secs_f64(), wall)),
            peak_mem_mb: peak.filter(|_| on_disk),
            io_mb: m
                .usage
                .io_bytes()
                .filter(|_| on_disk)
                .map(|b| b as f64 / MIB),
            io_ops: m
                .usage
                .io_ops()
                .filter(|_| on_disk)
                .map(|n| Rate::first(n as f64, wall)),
            ram: if on_disk {
                None
            } else {
                InRam::add(None, peak)
            },
        }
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
    /// Per host, the log of `OVERRUN_QUANTILE` of a build's time over what
    /// was expected for it there (`History::overrun`).
    #[serde(default)]
    overruns: BTreeMap<String, f64>,
    /// `KEY@HOST` of jobs a run of which failed there with its build dir
    /// in RAM. Per host: the RAM dirs differ in size, and a build that
    /// outgrew Callisto's may fit luna's.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    ram_refused: BTreeSet<String>,
}

/// What history knows of a job's memory, for whether its build dir fits in
/// RAM (`crate::scratch`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Footprint {
    /// Runs with the build dir in RAM peaked at this many MiB, scratch
    /// included.
    InRam(f64),
    /// Only runs on disk measured memory: their peak in MiB, which counts
    /// what of the scratch tree was still in the page cache.
    OnDisk(f64),
    /// No run measured its memory.
    Unknown,
    /// A run of it with its build dir in RAM failed on this host.
    Refused,
}

/// Which share of a host's builds should finish within `History::overrun`
/// times their estimate.
const OVERRUN_QUANTILE: f64 = 0.8;
/// How far, in log time, one build moves the estimate of that quantile.
const OVERRUN_STEP: f64 = 0.1;
/// A host not seen yet: about what the bench's machines measured.
const OVERRUN_PRIOR: f64 = 1.5;

/// The two kinds of job whose duration is a property of the derivation.
/// A substitute's duration is a property of the link, and is kept per
/// executor instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Fetch,
    Build,
}

fn kind_name(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Fetch => "fetch",
        JobKind::Build => "build",
    }
}

/// The package itself keeps the key it had before roles, so its records
/// carried over.
fn pname_key(s: &Subject) -> String {
    let base = format!("{}:{}:{}", kind_name(s.kind), s.system, s.pname);
    match s.role {
        None => base,
        Some(r) => format!("{base}:role:{r}"),
    }
}

/// No role: the shape already tells a vendor step from its build.
fn exact_key(s: &Subject) -> Option<String> {
    Some(format!(
        "{}:{}:{}:shape:{}",
        kind_name(s.kind),
        s.system,
        s.pname,
        s.shape?
    ))
}

fn shape_key(s: &Subject) -> Option<String> {
    Some(format!(
        "{}:{}:shape:{}",
        kind_name(s.kind),
        s.system,
        s.shape?
    ))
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
        base.join("triskaidekaphile/history.json")
    }

    /// A missing or unreadable file is an empty history: losing priors costs
    /// one slower run, refusing to build costs more. A version 1 file is
    /// migrated (`v1::migrate`), and says what it lost.
    pub fn load(path: &Path) -> History {
        let Ok(b) = fs::read(path) else {
            return History::default();
        };
        History::from_bytes(&b, path)
    }

    /// `load` of bytes already read from `path`.
    pub fn from_bytes(b: &[u8], path: &Path) -> History {
        #[derive(Deserialize)]
        struct Version {
            version: u32,
        }
        let read = match serde_json::from_slice::<Version>(b) {
            Ok(Version { version: VERSION }) => serde_json::from_slice::<History>(b).ok(),
            Ok(Version { version: 1 }) => {
                serde_json::from_slice::<v1::History>(b).ok().map(|old| {
                    let (h, report) = v1::migrate(old);
                    eprintln!(
                        "triskaidekaphile: {} from version 1: {report}",
                        path.display()
                    );
                    h
                })
            }
            _ => None,
        };
        read.unwrap_or_else(|| {
            eprintln!(
                "triskaidekaphile: ignoring {} (unreadable or unknown version)",
                path.display()
            );
            History::default()
        })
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

    /// The best sample for `s`: its pname's, else its shape's.
    pub fn job(&self, s: &Subject) -> Option<(&Sample, Tier)> {
        [
            (exact_key(s), Tier::Exact),
            (Some(pname_key(s)), Tier::Pname),
            (shape_key(s), Tier::Shape),
        ]
        .into_iter()
        .find_map(|(k, tier)| Some((self.jobs.get(&k?)?, tier)))
    }

    /// What a build of this history is like, for one never seen at all:
    /// the median parallelism and wall time over every package built
    /// (each once, by its pname key), counting builds of 10 s or more,
    /// whose parallelism says something about the build and not its fixed
    /// costs. `None` below three such builds.
    pub fn typical_build(&self, system: &str) -> Option<(f64, Duration)> {
        let prefix = format!("{}:{system}:", kind_name(JobKind::Build));
        let mut par = Vec::new();
        let mut wall = Vec::new();
        for (k, s) in &self.jobs {
            // a package's own pname key has nothing after the pname; role,
            // exact and shape keys do
            let Some(rest) = k.strip_prefix(&prefix) else {
                continue;
            };
            if rest.contains(':') || rest.contains('@') || s.wall_s < 10.0 {
                continue;
            }
            if let Some(p) = s.parallelism() {
                par.push(p);
                wall.push(s.wall_s);
            }
        }
        if par.len() < 3 {
            return None;
        }
        let median = |v: &mut Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        Some((median(&mut par), Duration::from_secs_f64(median(&mut wall))))
    }

    /// What `s` took on `host` itself, in that host's own seconds: its
    /// exact key, else its pname's. One speed per machine does not say how
    /// a build fares there. luna's cpu probes 1.6x faster than Callisto's,
    /// but its build directory is on a spinning disk shared with other work,
    /// and configure-heavy builds took 3-4x longer there (ram2:
    /// gnused 313 s for 75 s of cpu). Normalized by the probe, that read as
    /// "gnused is slow" and was predicted for Callisto too.
    pub fn job_on(&self, s: &Subject, host: &str) -> Option<(&Sample, Tier)> {
        [
            (exact_key(s), Tier::Exact),
            (Some(pname_key(s)), Tier::Pname),
        ]
        .into_iter()
        .find_map(|(k, tier)| Some((self.jobs.get(&format!("{}@{host}", k?))?, tier)))
    }

    /// How many cores `s` keeps busy on average, from the runs that
    /// measured its cpu: at each tier (exact, pname, shape), `host`'s own
    /// record first, then the shared one. Over ssh a host reports wall time
    /// only, so its own record may have no cpu while the shared one has
    /// the cpu of another host's runs over those runs' walls.
    pub fn cores(&self, s: &Subject, host: &str) -> Option<f64> {
        let on = |k: &Option<String>| k.as_ref().map(|k| format!("{k}@{host}"));
        let (exact, pname, shape) = (exact_key(s), Some(pname_key(s)), shape_key(s));
        [on(&exact), exact, on(&pname), pname, shape]
            .into_iter()
            .flatten()
            .find_map(|k| self.jobs.get(&k)?.parallelism())
    }

    /// What a run of `s` on `host` would need of RAM, by tier: its exact
    /// key, then its pname's, never its shape's (another package's build
    /// dir says nothing about this one's). Within a tier a run in RAM,
    /// here or elsewhere, beats a run on disk: its peak counted the
    /// scratch for certain. The build dir holds the same tree on any host,
    /// so another host's runs count.
    pub fn footprint(&self, s: &Subject, host: &str) -> Footprint {
        let tiers = [exact_key(s), Some(pname_key(s))];
        let tiers = tiers.iter().flatten();
        if tiers
            .clone()
            .any(|k| self.ram_refused.contains(&format!("{k}@{host}")))
        {
            return Footprint::Refused;
        }
        for k in tiers {
            let here = self.jobs.get(&format!("{k}@{host}"));
            let shared = self.jobs.get(k);
            let both = || here.into_iter().chain(shared);
            if let Some(r) = both().find_map(|s| s.ram) {
                return Footprint::InRam(r.peak_mem_mb);
            }
            if let Some(mb) = both().find_map(|s| s.peak_mem_mb) {
                return Footprint::OnDisk(mb);
            }
        }
        Footprint::Unknown
    }

    /// A run of `s` with its build dir in RAM failed on `host`: from now
    /// on it builds there on disk.
    pub fn record_ram_refused(&mut self, s: &Subject, host: &str) {
        for k in [exact_key(s), Some(pname_key(s))].into_iter().flatten() {
            self.ram_refused.insert(format!("{k}@{host}"));
        }
    }

    /// Every host with a record of its own.
    pub fn hosts(&self) -> std::collections::BTreeSet<&str> {
        self.jobs
            .keys()
            .filter_map(|k| k.split_once('@').map(|(_, h)| h))
            .collect()
    }

    /// How long builds take on `b` against `a`, from the packages both have
    /// built (pname keys, 10 s or more on both). `None` below three such
    /// packages.
    ///
    /// A cpu probe ranks machines by cpu alone, and builds are not all cpu.
    /// luna probes 1.6x faster than Callisto, but builds on a spinning disk
    /// shared with other work: Callisto built ncurses in 76-80 s and luna in
    /// 168-180 s, and the configure-heavy leaves both built took 2.3x as
    /// long on luna. Scaled by the probe, luna's record predicted 272 s for
    /// ncurses on Callisto, so it always went to luna, on the critical path.
    /// The packages both machines built say how they compare in fact.
    pub fn compare(&self, b: &str, a: &str) -> Option<Comparison> {
        let tail = format!("@{a}");
        let pairs: Vec<(f64, f64)> = self
            .jobs
            .iter()
            .filter_map(|(k, on_a)| {
                let key = k.strip_suffix(&tail)?;
                if key.contains(":shape:") || on_a.wall_s < 10.0 {
                    return None;
                }
                let on_b = self.jobs.get(&format!("{key}@{b}"))?;
                (on_b.wall_s >= 10.0).then_some((on_a.wall_s, on_b.wall_s))
            })
            .collect();
        Comparison::fit(&pairs)
    }

    /// Records one job as it ran on `host`, in that host's seconds.
    pub fn record_job_on(&mut self, s: &Subject, host: &str, m: &Measured) {
        for k in [exact_key(s), Some(pname_key(s))].into_iter().flatten() {
            self.jobs
                .entry(format!("{k}@{host}"))
                .and_modify(|x| x.update(m))
                .or_insert_with(|| Sample::first(m));
        }
    }

    /// Records one job under every tier's key.
    pub fn record_job(&mut self, s: &Subject, m: &Measured) {
        for k in [exact_key(s), Some(pname_key(s)), shape_key(s)]
            .into_iter()
            .flatten()
        {
            self.jobs
                .entry(k)
                .and_modify(|x| x.update(m))
                .or_insert_with(|| Sample::first(m));
        }
    }

    pub fn link(&self, executor: &str) -> Option<&Link> {
        self.links.get(executor)
    }

    /// How many times its estimate a build on `host` may take: four in five
    /// of its builds finish within it.
    ///
    /// Estimates are as good on one machine as another in the middle and
    /// not at the edge. Over the bench traces of 2026-12-10, builds took
    /// 1.10-1.16x their estimate at the median on luna, Callisto and
    /// saturn alike, and at the 90th percentile 3.1x on luna against 2.0x
    /// and 2.2x: its disk is shared with whatever else runs there. A plan
    /// that counts on a build finishing within its slack has to count on
    /// the edge. In `three5` r2, gnused, findutils and gnugrep went to luna
    /// with slack to spare and took 110-161 s, and the run waited on them.
    pub fn overrun(&self, host: &str) -> f64 {
        self.overruns.get(host).map_or(OVERRUN_PRIOR, |l| l.exp())
    }

    /// One build on `host` took `ratio` times what was expected. The
    /// quantile is tracked online: a step up when it ran over the current
    /// value, a smaller step down when not, so that it settles where
    /// `OVERRUN_QUANTILE` of builds stay under it. Never below 1.
    pub fn record_overrun(&mut self, host: &str, ratio: f64) {
        if !(ratio.is_finite() && ratio > 0.0) {
            return;
        }
        let q = self
            .overruns
            .entry(host.to_string())
            .or_insert(OVERRUN_PRIOR.ln());
        let step = if ratio.ln() > *q {
            OVERRUN_QUANTILE
        } else {
            OVERRUN_QUANTILE - 1.0
        };
        *q = (*q + OVERRUN_STEP * step).max(0.0);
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

/// How one machine's build times follow another's: b's time is a's raised
/// to a power, times a scale, fitted in log space over the packages both
/// built.
///
/// One ratio for every size was wrong where it mattered most. 16-27 s
/// packages took about as long on luna as on saturn, while the big
/// configure-heavy ones took twice as long on luna. With mostly small
/// packages in common, the median ratio said luna was as quick, and in
/// three1 r2 five of the longest builds started on luna and ran 170-190 s
/// where saturn took 70-80. Over 256 leave-one-out predictions from seven
/// bench sets' histories, the fit is off by 1.22x on average against 1.29x
/// for the median ratio, and by 1.51x against 1.75x at the 90th percentile.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Comparison {
    ln_scale: f64,
    power: f64,
}

/// The power is kept within 1/`POWER_MAX`..`POWER_MAX`, so a build far
/// bigger than any compared is not carried off by a slope fitted on a few
/// small ones. 1.5 fit the bench histories as well as 2 did.
const POWER_MAX: f64 = 1.5;

impl Comparison {
    /// The fit from `(a's time, b's time)` pairs in seconds; `None` below
    /// three.
    fn fit(pairs: &[(f64, f64)]) -> Option<Comparison> {
        if pairs.len() < 3 {
            return None;
        }
        let n = pairs.len() as f64;
        let (xs, ys): (Vec<f64>, Vec<f64>) = pairs.iter().map(|&(a, b)| (a.ln(), b.ln())).unzip();
        let mx = xs.iter().sum::<f64>() / n;
        let my = ys.iter().sum::<f64>() / n;
        let sxx: f64 = xs.iter().map(|x| (x - mx).powi(2)).sum();
        let sxy: f64 = xs.iter().zip(&ys).map(|(x, y)| (x - mx) * (y - my)).sum();
        // packages all the same size leave no slope to learn: one ratio
        let power = if sxx < 1e-9 {
            1.0
        } else {
            (sxy / sxx).clamp(1.0 / POWER_MAX, POWER_MAX)
        };
        Some(Comparison {
            ln_scale: my - power * mx,
            power,
        })
    }

    /// How long a build that took `on_a` there takes on b, to the
    /// millisecond: exp and ln don't give back 90 s exactly.
    pub fn carry(&self, on_a: Duration) -> Duration {
        let a = on_a.as_secs_f64().max(1e-3);
        let ms = ((self.ln_scale + self.power * a.ln()).exp() * 1000.0).round();
        Duration::from_millis(if ms.is_finite() { ms as u64 } else { u64::MAX })
    }
}

/// The version 1 file, and how it becomes version 2.
mod v1 {
    use std::collections::BTreeMap;
    use std::fmt;

    use serde::Deserialize;

    use super::{Link, Rate};

    #[derive(Deserialize)]
    pub struct History {
        jobs: BTreeMap<String, Sample>,
        links: BTreeMap<String, Link>,
        #[serde(default)]
        overruns: BTreeMap<String, f64>,
    }

    /// One wall time over every run, and cpu and disk operations over the
    /// runs that measured them, unpaired.
    #[derive(Deserialize, Clone, Copy)]
    struct Sample {
        runs: u32,
        wall_s: f64,
        cpu_s: Option<f64>,
        #[serde(default)]
        peak_mem_mb: Option<f64>,
        #[serde(default)]
        io_mb: Option<f64>,
        #[serde(default)]
        io_ops: Option<f64>,
    }

    /// What became of one measure (cpu, or disk operations) across the
    /// records that had it.
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub struct Fate {
        /// Every run measured it, as far as the host records say.
        pub paired: usize,
        /// Some runs did not: the amount is kept, and its wall time is
        /// rebuilt from the hosts' own records that measured it.
        pub repaired: usize,
        /// Some runs did not, and no host's own record measured it.
        pub dropped: usize,
        /// No host records to say (files from before them), kept as it was.
        pub unchecked: usize,
    }

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub struct Report {
        pub records: usize,
        /// Records without a host, the only ones whose measures can be
        /// unpaired.
        pub shared: usize,
        pub cpu: Fate,
        pub io_ops: Fate,
    }

    impl fmt::Display for Report {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let fate = |f: &mut fmt::Formatter<'_>, what: &str, x: Fate| {
                write!(
                    f,
                    "; {what} paired as it was on {}, re-paired from the hosts that \
                     measured it on {}, dropped on {}, unchecked on {}",
                    x.paired, x.repaired, x.dropped, x.unchecked
                )
            };
            write!(f, "{} records, {} shared", self.records, self.shared)?;
            fate(f, "cpu", self.cpu)?;
            fate(f, "disk operations", self.io_ops)
        }
    }

    /// The key a record without a host is shared by, and which host records
    /// feed it: an exact or pname key is fed by its own `@host` records, a
    /// shape key by the exact `@host` records of that shape.
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum Family<'a> {
        Key(&'a str),
        Shape { prefix: &'a str, shape: &'a str },
    }

    fn family(key: &str) -> Family<'_> {
        // kind:system:rest, and no part of a store name holds a colon
        let mut parts = key.splitn(3, ':');
        let (Some(kind), Some(system), Some(rest)) = (parts.next(), parts.next(), parts.next())
        else {
            return Family::Key(key);
        };
        match rest.strip_prefix("shape:") {
            Some(shape) => Family::Shape {
                prefix: &key[..kind.len() + system.len() + 1],
                shape,
            },
            None => Family::Key(key),
        }
    }

    /// Host records are kept as they were: a host measures cpu on every
    /// run or on none (luna's cgroups, or ssh's wall time only; over the
    /// bench and live histories, 5 of luna's 1,883 records had none). A
    /// shared record whose host records all measured is paired as it was.
    /// One whose host records disagree keeps its amount, in speed-1.0
    /// seconds, over a wall time rebuilt from the measuring hosts' own
    /// parallelism, which pairs within each host.
    pub fn migrate(old: History) -> (super::History, Report) {
        let mut fed: BTreeMap<Family, Vec<&Sample>> = BTreeMap::new();
        for (k, s) in &old.jobs {
            let Some((base, _host)) = k.split_once('@') else {
                continue;
            };
            fed.entry(Family::Key(base)).or_default().push(s);
            if let Some((head, shape)) = base.split_once(":shape:") {
                let prefix = head.rsplit_once(':').map_or(head, |(p, _)| p);
                fed.entry(Family::Shape { prefix, shape })
                    .or_default()
                    .push(s);
            }
        }
        let mut report = Report {
            records: old.jobs.len(),
            ..Report::default()
        };
        let mut jobs = BTreeMap::new();
        for (k, s) in &old.jobs {
            report.shared += usize::from(!k.contains('@'));
            let hosts = (!k.contains('@'))
                .then(|| fed.get(&family(k)).map(Vec::as_slice).unwrap_or_default());
            let cpu = pair(s, hosts, |s| s.cpu_s, &mut report.cpu);
            let io_ops = pair(s, hosts, |s| s.io_ops, &mut report.io_ops);
            jobs.insert(
                k.clone(),
                super::Sample {
                    runs: s.runs,
                    wall_s: s.wall_s,
                    cpu,
                    peak_mem_mb: s.peak_mem_mb,
                    io_mb: s.io_mb,
                    io_ops,
                    ram: None,
                },
            );
        }
        let h = super::History {
            version: super::VERSION,
            jobs,
            links: old.links,
            overruns: old.overruns,
            ram_refused: Default::default(),
        };
        (h, report)
    }

    /// `hosts` is `None` for a host's own record, else the host records
    /// that fed this shared one.
    fn pair(
        s: &Sample,
        hosts: Option<&[&Sample]>,
        amount: impl Fn(&Sample) -> Option<f64>,
        fate: &mut Fate,
    ) -> Option<Rate> {
        let total = amount(s)?;
        let as_it_was = Rate {
            runs: s.runs,
            total,
            wall_s: s.wall_s,
        };
        let Some(hosts) = hosts else {
            return Some(as_it_was);
        };
        if hosts.is_empty() {
            fate.unchecked += 1;
            return Some(as_it_was);
        }
        if hosts.iter().all(|h| amount(h).is_some()) {
            fate.paired += 1;
            return Some(as_it_was);
        }
        let (mut runs, mut weighted) = (0u32, 0.0);
        for h in hosts {
            if let Some(a) = amount(h).filter(|_| h.wall_s > 0.05) {
                runs += h.runs;
                weighted += f64::from(h.runs) * a / h.wall_s;
            }
        }
        let per_s = weighted / f64::from(runs.max(1));
        if runs == 0 || !(per_s.is_finite() && per_s > 0.0) {
            fate.dropped += 1;
            return None;
        }
        fate.repaired += 1;
        Some(Rate {
            runs: runs.min(s.runs),
            total,
            wall_s: total / per_s,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_slower_only_on_big_builds_is_compared_by_size() {
        // small packages as quick on b as on a, big ones twice as long: the
        // shape luna (b) has against saturn (a)
        let pairs = [
            (15.0, 15.0),
            (20.0, 19.0),
            (25.0, 24.0),
            (40.0, 75.0),
            (45.0, 80.0),
        ];
        let c = Comparison::fit(&pairs).unwrap();
        let ncurses = c.carry(Duration::from_secs(75)).as_secs_f64();
        assert!(ncurses > 120.0, "ncurses on b: {ncurses:.0} s");
        // a median ratio would have said under 1: 15/15, 19/20, 24/25 lead
        let small = c.carry(Duration::from_secs(15)).as_secs_f64();
        assert!(small < 20.0, "a small package on b: {small:.0} s");
    }

    #[test]
    fn a_host_whose_builds_often_run_long_has_a_longer_overrun() {
        let mut h = History::default();
        assert_eq!(h.overrun("new"), OVERRUN_PRIOR);
        // steady: 7 in 10 builds on time, 3 at 3x
        for i in 0..300 {
            h.record_overrun("luna", if i % 10 < 7 { 1.0 } else { 3.0 });
            h.record_overrun("saturn", 1.1);
        }
        let (luna, saturn) = (h.overrun("luna"), h.overrun("saturn"));
        assert!(luna > 2.0, "luna {luna:.2}");
        assert!((1.0..1.3).contains(&saturn), "saturn {saturn:.2}");
    }

    #[test]
    fn too_few_packages_in_common_say_nothing() {
        assert_eq!(Comparison::fit(&[(10.0, 20.0), (30.0, 60.0)]), None);
    }

    #[test]
    fn learns_and_survives_a_round_trip() {
        let dir =
            std::env::temp_dir().join(format!("triskaidekaphile-hist-{}", std::process::id()));
        let path = dir.join("h.json");
        let mut h = History::default();
        let s = Duration::from_secs;
        let rg = Subject {
            kind: JobKind::Build,
            system: "x86_64-linux",
            pname: "ripgrep",
            role: None,
            shape: Some(Shape(7)),
        };
        let m = |wall, cpu| Measured {
            wall: s(wall),
            usage: Usage::Cgroup(crate::worker::cgroup::Usage {
                cpu: s(cpu),
                peak_mem: 512 << 20,
                io_bytes: 10 << 20,
                io_ops: 100,
            }),
            scratch: crate::scratch::Scratch::Disk,
        };
        h.record_job(&rg, &m(10, 40));
        h.record_job(&rg, &m(20, 60));
        h.record_substitute("local", 100 << 20, s(2));
        h.save(&path).unwrap();
        let back = History::load(&path);
        let (j, tier) = back.job(&rg).unwrap();
        assert_eq!((j.runs, j.wall_s, tier), (2, 15.0, Tier::Exact));
        assert_eq!(j.parallelism(), Some(50.0 / 15.0));
        assert_eq!(j.peak_mem_mb, Some(512.0));
        let fetch = Subject {
            kind: JobKind::Fetch,
            ..rg
        };
        assert!(back.job(&fetch).is_none());
        assert_eq!(
            back.link("local").unwrap().bytes_per_s,
            50.0 * (1 << 20) as f64
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_typical_build_is_the_median_of_the_real_ones() {
        let mut h = History::default();
        let build = |pname: &'static str, wall: u64, cpu: u64, h: &mut History| {
            h.record_job(
                &Subject {
                    kind: JobKind::Build,
                    system: "x86_64-linux",
                    pname,
                    role: None,
                    shape: Some(Shape(wall)),
                },
                &Measured {
                    wall: Duration::from_secs(wall),
                    usage: Usage::daemon_cpu(Duration::from_secs(cpu)),
                    scratch: crate::scratch::Scratch::Disk,
                },
            );
        };
        build("a", 20, 40, &mut h);
        build("b", 100, 400, &mut h);
        assert_eq!(
            h.typical_build("x86_64-linux"),
            None,
            "two are not a typical build"
        );
        // too short to say anything about parallelism
        build("tiny", 2, 1, &mut h);
        assert_eq!(h.typical_build("x86_64-linux"), None);
        build("c", 60, 60, &mut h);
        // parallelism 2, 4, 1: median 2; walls 20, 100, 60: median 60
        assert_eq!(
            h.typical_build("x86_64-linux"),
            Some((2.0, Duration::from_secs(60)))
        );
        assert_eq!(h.typical_build("aarch64-linux"), None);
    }

    #[test]
    fn the_same_build_over_new_inputs_is_told_from_another_recipe() {
        // openssl twice, built two ways: a static build (shape 1) and the
        // usual one (shape 2). A new usual one, over a changed dependency,
        // has shape 2 again, and must get the usual one's cost, not the
        // two averaged under the pname
        let mut h = History::default();
        let usual = Subject {
            kind: JobKind::Build,
            system: "x86_64-linux",
            pname: "openssl",
            role: None,
            shape: Some(Shape(2)),
        };
        let wall = |secs| Measured {
            wall: Duration::from_secs(secs),
            usage: Usage::Unmeasured,
            scratch: crate::scratch::Scratch::Disk,
        };
        h.record_job(
            &Subject {
                shape: Some(Shape(1)),
                ..usual
            },
            &wall(300),
        );
        h.record_job(&usual, &wall(100));
        let (j, tier) = h.job(&usual).unwrap();
        assert_eq!((j.wall_s, tier), (100.0, Tier::Exact));
        // a third recipe never built has only the pname to go on
        let (_, tier) = h
            .job(&Subject {
                shape: Some(Shape(3)),
                ..usual
            })
            .unwrap();
        assert_eq!(tier, Tier::Pname);
    }

    #[test]
    fn an_unseen_pname_falls_back_to_its_shape() {
        let mut h = History::default();
        let seen = Subject {
            kind: JobKind::Build,
            system: "x86_64-linux",
            pname: "cargo-package-serde",
            role: None,
            shape: Some(Shape(42)),
        };
        h.record_job(
            &seen,
            &Measured {
                wall: Duration::from_secs(3),
                usage: Usage::Unmeasured,
                scratch: crate::scratch::Scratch::Disk,
            },
        );
        let unseen = Subject {
            pname: "cargo-package-tokio",
            ..seen
        };
        let (j, tier) = h.job(&unseen).unwrap();
        assert_eq!((j.wall_s, tier), (3.0, Tier::Shape));
        let other = Subject {
            pname: "x",
            shape: Some(Shape(1)),
            ..seen
        };
        assert!(h.job(&other).is_none());
    }

    const CALLISTO: &str = "ssh:callisto.tailaf2719.ts.net";

    fn cockatrice() -> Subject<'static> {
        Subject {
            kind: JobKind::Build,
            system: "x86_64-linux",
            pname: "cockatrice",
            role: None,
            shape: Some(Shape(0x3c46)),
        }
    }

    #[test]
    fn cpu_is_divided_by_the_walls_of_the_runs_that_measured_it() {
        // mixed-1's cockatrice: two runs on luna, whose cgroup measures
        // cpu, and two on Callisto over ssh, which measure wall time only
        let s = |secs: f64| Duration::from_secs_f64(secs);
        let runs = [
            ("local", 1103.156, Some(5473.2)),
            (CALLISTO, 1726.668, None),
            ("local", 1688.416, Some(5458.88)),
            (CALLISTO, 1800.553, None),
        ];
        let mut h = History::default();
        for (host, wall, cpu) in runs {
            let m = Measured {
                wall: s(wall),
                usage: cpu.map_or(Usage::Unmeasured, |c| Usage::daemon_cpu(s(c))),
                scratch: crate::scratch::Scratch::Disk,
            };
            h.record_job(&cockatrice(), &m);
            h.record_job_on(&cockatrice(), host, &m);
        }
        let (shared, _) = h.job(&cockatrice()).unwrap();
        let (luna, _) = h.job_on(&cockatrice(), "local").unwrap();
        // luna's own: 5,466 cpu-s over 1,396 s
        let p = luna.parallelism().unwrap();
        assert!((p - 5466.04 / 1395.786).abs() < 1e-3, "luna {p:.3}");
        // the shared record's wall time is every run's, its cpu luna's
        assert!(shared.wall_s > 1600.0, "{}", shared.wall_s);
        assert_eq!(shared.parallelism(), Some(p));
        // Callisto measured none, and is charged luna's 3.92
        assert_eq!(h.job_on(&cockatrice(), CALLISTO).unwrap().0.cpu, None);
        assert_eq!(h.cores(&cockatrice(), CALLISTO), Some(p));
    }

    #[test]
    fn a_host_record_says_its_own_parallelism_first() {
        let mut h = History::default();
        let m = |wall: u64, cpu: u64| Measured {
            wall: Duration::from_secs(wall),
            usage: Usage::daemon_cpu(Duration::from_secs(cpu)),
            scratch: crate::scratch::Scratch::Disk,
        };
        // 4 cores on luna, 8 on a bigger machine
        h.record_job(&cockatrice(), &m(100, 400));
        h.record_job_on(&cockatrice(), "local", &m(100, 400));
        h.record_job(&cockatrice(), &m(100, 800));
        h.record_job_on(&cockatrice(), "big", &m(100, 800));
        assert_eq!(h.cores(&cockatrice(), "local"), Some(4.0));
        assert_eq!(h.cores(&cockatrice(), "big"), Some(8.0));
        assert_eq!(h.cores(&cockatrice(), "new"), Some(6.0));
    }

    #[test]
    fn a_vendor_step_does_not_take_its_packages_record() {
        // crane's vendor step reads as pname `rhystic-tracker`, as the
        // Rust build does; mixed-1 recorded the build at 1,719 s on luna
        let vendor_role = Role::of("rhystic-tracker-1.9.3-vendor", "rhystic-tracker", None);
        let build = Subject {
            kind: JobKind::Build,
            system: "x86_64-linux",
            pname: "rhystic-tracker",
            role: None,
            shape: Some(Shape(1)),
        };
        let vendor = Subject {
            role: vendor_role.as_ref(),
            shape: Some(Shape(2)),
            ..build
        };
        let mut h = History::default();
        let m = Measured {
            wall: Duration::from_secs_f64(1719.385),
            usage: Usage::daemon_cpu(Duration::from_secs_f64(3361.77)),
            scratch: crate::scratch::Scratch::Disk,
        };
        h.record_job(&build, &m);
        h.record_job_on(&build, "local", &m);
        assert!(h.job(&vendor).is_none());
        assert!(h.job_on(&vendor, "local").is_none());
        // a new version of the build itself still finds it by pname
        let bumped = Subject {
            shape: Some(Shape(3)),
            ..build
        };
        assert_eq!(h.job_on(&bumped, "local").unwrap().1, Tier::Pname);
    }

    fn mixed_1() -> History {
        let old: v1::History = serde_json::from_str(include_str!(
            "../bench/results/2026-12-11-mixed-1/history.json"
        ))
        .unwrap();
        v1::migrate(old).0
    }

    #[test]
    fn a_v1_record_that_mixed_hosts_keeps_its_cpu_over_the_measuring_hosts_walls() {
        let h = mixed_1();
        let pname = Subject {
            shape: None,
            ..cockatrice()
        };
        let (shared, tier) = h.job(&pname).unwrap();
        assert_eq!(tier, Tier::Pname);
        // was 7,202 cpu-s over every run's 1,562 s, 4.61 cores; the cpu
        // stays and its wall comes from luna's own 5,466 over 1,396 s
        let cpu = shared.cpu.unwrap();
        assert!((cpu.total() - 7201.996).abs() < 1e-3);
        let p = shared.parallelism().unwrap();
        assert!((p - 5466.04 / 1395.786).abs() < 1e-3, "{p:.3}");
        assert_eq!(shared.wall_s, 1562.4854815142498);
        assert_eq!(h.cores(&pname, CALLISTO), Some(p));
    }

    #[test]
    fn every_bench_history_migrates() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("bench/results");
        let mut seen = 0;
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path().join("history.json");
            let Ok(text) = fs::read(&path) else {
                continue;
            };
            let old: v1::History = serde_json::from_slice(&text).unwrap();
            let raw: serde_json::Value = serde_json::from_slice(&text).unwrap();
            let (h, report) = v1::migrate(old);
            eprintln!("{}: {report}", path.display());
            assert_eq!(h.jobs.len(), report.records);
            // a re-paired record's parallelism is its measuring hosts'
            for (k, s) in &h.jobs {
                let was = &raw["jobs"][k];
                let Some(p) = s.parallelism() else {
                    continue;
                };
                let cpu = was["cpu_s"].as_f64().unwrap();
                let wall = was["wall_s"].as_f64().unwrap();
                let hosts: Vec<f64> = h
                    .jobs
                    .iter()
                    .filter(|(hk, _)| hk.split_once('@').is_some_and(|(b, _)| b == k))
                    .filter_map(|(_, hs)| hs.parallelism())
                    .collect();
                if (p - cpu / wall).abs() > 1e-9 && !k.contains(":shape:") {
                    let (lo, hi) = hosts
                        .iter()
                        .fold((f64::MAX, f64::MIN), |(l, h), &x| (l.min(x), h.max(x)));
                    assert!(
                        lo - 1e-9 <= p && p <= hi + 1e-9,
                        "{k}: {p} not in {hosts:?}"
                    );
                }
            }
            seen += 1;
        }
        assert!(seen >= 40, "{seen} histories");
    }

    #[test]
    fn a_broken_file_is_an_empty_history() {
        let path =
            std::env::temp_dir().join(format!("triskaidekaphile-bad-{}.json", std::process::id()));
        fs::write(&path, b"{not json").unwrap();
        assert!(History::load(&path).jobs.is_empty());
        fs::remove_file(path).unwrap();
    }
}
