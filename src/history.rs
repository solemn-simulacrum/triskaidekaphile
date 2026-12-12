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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use serde::{Deserialize, Serialize};

use crate::store::shape::{Role, Shape};

const VERSION: u32 = 1;
/// Weight of a new sample. High, because a build changes between nixpkgs
/// revisions and the newest number is the best guess for the next one.
const ALPHA: f64 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub runs: u32,
    pub wall_s: f64,
    /// Builder CPU seconds (user + system).
    pub cpu_s: Option<f64>,
    /// Peak memory of the build's cgroup, page cache included, in MiB.
    #[serde(default)]
    pub peak_mem_mb: Option<f64>,
    /// Bytes read and written at the block layer, in MiB.
    #[serde(default)]
    pub io_mb: Option<f64>,
    /// Block-layer read and write operations.
    #[serde(default)]
    pub io_ops: Option<f64>,
}

/// What one finished job measured. Every field but `wall` depends on where
/// it ran (`crate::worker::cgroup`, `crate::worker::procfs`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Measured {
    pub wall: Duration,
    pub cpu: Option<Duration>,
    pub peak_mem: Option<u64>,
    pub io_bytes: Option<u64>,
    pub io_ops: Option<u64>,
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

    /// Average cores in use over the build's life.
    pub fn parallelism(&self) -> Option<f64> {
        let cpu = self.cpu_s?;
        (self.wall_s > 0.05).then(|| cpu / self.wall_s)
    }

    /// Average block-layer operations per second over the build's life.
    pub fn io_ops_per_s(&self) -> Option<f64> {
        let ops = self.io_ops?;
        (self.wall_s > 0.05).then(|| ops / self.wall_s)
    }

    fn update(&mut self, m: &Measured) {
        fn mix(old: Option<f64>, new: Option<f64>) -> Option<f64> {
            match (old, new) {
                (Some(o), Some(n)) => Some(ewma(o, n)),
                (o, n) => n.or(o),
            }
        }
        const MIB: f64 = (1 << 20) as f64;
        self.runs += 1;
        self.wall_s = ewma(self.wall_s, m.wall.as_secs_f64());
        self.cpu_s = mix(self.cpu_s, m.cpu.map(|c| c.as_secs_f64()));
        self.peak_mem_mb = mix(self.peak_mem_mb, m.peak_mem.map(|b| b as f64 / MIB));
        self.io_mb = mix(self.io_mb, m.io_bytes.map(|b| b as f64 / MIB));
        // block-layer writes are counted when writeback runs, which can be
        // after the job, in the next job's window on the same connection:
        // one run of an unpack build read 288 operations, the next 3,159.
        // So one sample may move the estimate by at most 4x.
        let ops = m.io_ops.map(|n| match self.io_ops {
            Some(old) => (n as f64).min(old * 4.0 + 10.0),
            None => n as f64,
        });
        self.io_ops = mix(self.io_ops, ops);
    }

    fn first(m: &Measured) -> Sample {
        const MIB: f64 = (1 << 20) as f64;
        Sample {
            runs: 1,
            wall_s: m.wall.as_secs_f64(),
            cpu_s: m.cpu.map(|c| c.as_secs_f64()),
            peak_mem_mb: m.peak_mem.map(|b| b as f64 / MIB),
            io_mb: m.io_bytes.map(|b| b as f64 / MIB),
            io_ops: m.io_ops.map(|n| n as f64),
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
    /// one slower run, refusing to build costs more.
    pub fn load(path: &Path) -> History {
        match fs::read(path) {
            Ok(b) => match serde_json::from_slice::<History>(&b) {
                Ok(h) if h.version == VERSION => h,
                _ => {
                    eprintln!(
                        "triskaidekaphile: ignoring {} (unreadable or old)",
                        path.display()
                    );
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

    /// How many cores the build keeps busy, from a host that measured its
    /// cpu: its exact key's record there, else its pname's. Over ssh a host
    /// reports wall time only, and the record without a host mixes those
    /// walls with cpu from other runs, so neither says it.
    pub fn measured_parallelism(&self, s: &Subject) -> Option<f64> {
        [exact_key(s), Some(pname_key(s))]
            .into_iter()
            .flatten()
            .find_map(|k| {
                let on = format!("{k}@");
                self.jobs
                    .range(on.clone()..)
                    .take_while(|(key, _)| key.starts_with(&on))
                    .find_map(|(_, sample)| sample.parallelism())
            })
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
            cpu: Some(s(cpu)),
            peak_mem: Some(512 << 20),
            io_bytes: Some(10 << 20),
            io_ops: Some(100),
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
                    cpu: Some(Duration::from_secs(cpu)),
                    ..Measured::default()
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
            ..Measured::default()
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
                ..Measured::default()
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
            cpu: Some(Duration::from_secs_f64(3361.77)),
            ..Measured::default()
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

    #[test]
    fn a_broken_file_is_an_empty_history() {
        let path =
            std::env::temp_dir().join(format!("triskaidekaphile-bad-{}.json", std::process::id()));
        fs::write(&path, b"{not json").unwrap();
        assert!(History::load(&path).jobs.is_empty());
        fs::remove_file(path).unwrap();
    }
}
