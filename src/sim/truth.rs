//! How long a job really takes on a host, fitted from recorded runs and
//! never shown to the scheduler, whose beliefs are `History`'s. A truth
//! taken from the scheduler's own cost model would only validate itself.
//!
//! A job's solo time on a host is the median over the recorded runs of its
//! time there with the contention beside it taken out: each run's time
//! divided by `max(1, L / physical cores)`, `L` the parallelism of the runs
//! overlapping it, weighted by overlap (`bench/sim/fit_contention.py`,
//! which chose this over counting runs or their charges). A job never
//! recorded on a host gets a per-host-pair log-linear fit over the jobs
//! both hosts built: one ratio does not hold (`three1`: small builds run
//! alike on luna and saturn, big ones at half the speed).

use std::collections::BTreeMap;

use super::set::{Ended, Job, RecordedRun, Round, Set};

/// Where a solo time came from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Basis {
    /// The median of this many recorded runs on the host.
    Recorded(usize),
    /// Not timed on this host in this set: the median of this many other
    /// sets' records of it there (`Truth::borrow`).
    Borrowed(usize),
    /// Carried from another host's record through the pair fit.
    Fitted,
    /// Never timed (under 2 s every time): the median of its recorded
    /// times on any host, contention and all.
    Untimed,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Solo {
    pub secs: f64,
    pub basis: Basis,
}

/// `log D_b = a + b log D_a`, over the jobs both hosts timed, whose
/// `log D_a` spans `lo..=hi`.
#[derive(Debug, Clone, Copy)]
struct Pair {
    a: f64,
    b: f64,
    points: usize,
    lo: f64,
    hi: f64,
}

impl Pair {
    /// Not extrapolated: past the jobs it was fitted on, the ratio at the
    /// nearer end carries. In full1 Callisto timed only jobs of 4-34 s,
    /// and the slope through them put findutils, 45 s on luna, at 212 s.
    fn carry(&self, d: f64) -> f64 {
        let x = d.ln();
        let edge = x.clamp(self.lo, self.hi);
        (x + self.a + (self.b - 1.0) * edge).exp()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Truth {
    solo: BTreeMap<(String, String), Vec<f64>>,
    pairs: BTreeMap<(String, String), Pair>,
    par: BTreeMap<String, f64>,
    stage: BTreeMap<(String, String), Vec<f64>>,
    stage_host: BTreeMap<String, Vec<f64>>,
    untimed: BTreeMap<String, Vec<f64>>,
    borrowed: BTreeMap<(String, String), Vec<f64>>,
    /// Physical cores, by host.
    pub cores: BTreeMap<String, f64>,
    /// σ of the per-run lognormal noise.
    pub sigma: f64,
}

pub fn median(xs: &[f64]) -> f64 {
    let mut v = xs.to_vec();
    v.sort_by(f64::total_cmp);
    match v.len() {
        0 => f64::NAN,
        n if n % 2 == 1 => v[n / 2],
        n => (v[n / 2 - 1] + v[n / 2]) / 2.0,
    }
}

fn overlap(a0: f64, a1: f64, b0: f64, b1: f64) -> f64 {
    (a1.min(b1) - a0.max(b0)).max(0.0)
}

/// Cores a job keeps busy, from what home's cgroups measured: the median of
/// `cpu / time` over the set (all its runs, as the fit script does).
fn parallelism(runs: &[&RecordedRun]) -> BTreeMap<String, f64> {
    let mut xs: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for r in runs {
        for j in &r.jobs {
            let w = j.built();
            if let Some(cpu) = j.cpu
                && cpu > 0.0
                && w > 1.0
                && j.ended != Ended::Cancelled
            {
                xs.entry(j.name.clone()).or_default().push(cpu / w);
            }
        }
    }
    xs.into_iter().map(|(k, v)| (k, median(&v))).collect()
}

/// Contention a recorded build saw: `max(1, L / P)` over its life.
pub fn crowding(run: &RecordedRun, j: &Job, par: &BTreeMap<String, f64>) -> f64 {
    let (s0, s1) = (j.start + j.stage, j.end);
    let w = s1 - s0;
    let p = &run.profiles[j.on];
    let load: f64 = run
        .jobs
        .iter()
        .filter(|k| run.profiles[k.on].host == p.host)
        .map(|k| {
            overlap(s0, s1, k.start + k.stage, k.end) / w * par.get(&k.name).copied().unwrap_or(1.0)
        })
        .sum();
    (load / f64::from(p.physical_cores.max(1))).max(1.0)
}

/// The builds a fit learns from and a check predicts: finished, not
/// cancelled, and long enough to time.
pub fn timed(j: &Job) -> bool {
    j.build && j.ended == Ended::Ok && j.built() >= 2.0
}

impl Truth {
    /// From every run of `set` but `leave_out`.
    pub fn fit(set: &Set, leave_out: Option<Round>) -> Truth {
        let all: Vec<&RecordedRun> = set.runs.iter().collect();
        let par = parallelism(&all);
        let train: Vec<&RecordedRun> = set
            .runs
            .iter()
            .filter(|r| Some(r.round) != leave_out)
            .collect();
        let mut t = Truth {
            par,
            ..Truth::default()
        };
        for r in &set.runs {
            for p in &r.profiles {
                t.cores
                    .insert(p.host.clone(), f64::from(p.physical_cores.max(1)));
            }
        }
        for r in &train {
            for j in &r.jobs {
                let host = r.profiles[j.on].host.clone();
                if j.ended != Ended::Cancelled {
                    t.stage
                        .entry((j.name.clone(), host.clone()))
                        .or_default()
                        .push(j.stage);
                    t.stage_host.entry(host.clone()).or_default().push(j.stage);
                }
                if j.build && j.ended == Ended::Ok {
                    t.untimed
                        .entry(j.name.clone())
                        .or_default()
                        .push(j.built().max(0.0));
                }
                if timed(j) {
                    let solo = j.built() / crowding(r, j, &t.par);
                    t.solo.entry((j.name.clone(), host)).or_default().push(solo);
                }
            }
        }
        let hosts: Vec<String> = t.cores.keys().cloned().collect();
        for a in &hosts {
            for b in &hosts {
                if a == b {
                    continue;
                }
                let pts: Vec<(f64, f64)> = t
                    .solo
                    .iter()
                    .filter(|((_, h), _)| h == a)
                    .filter_map(|((n, _), xa)| {
                        let xb = t.solo.get(&(n.clone(), b.clone()))?;
                        Some((median(xa).ln(), median(xb).ln()))
                    })
                    .collect();
                if let Some(p) = fit_pair(&pts) {
                    t.pairs.insert((a.clone(), b.clone()), p);
                }
            }
        }
        t
    }

    /// What sibling sets (the same machines and builds, the same days)
    /// timed that this one did not. A time recorded on the machine beats
    /// one carried from another: full1's Callisto timed only builds of
    /// 4-34 s, and its pair fit put diffutils there at 118 s, which two1
    /// and roots1 recorded at 55 and 87.
    pub fn borrow(&mut self, others: &[Truth]) {
        for o in others {
            for (k, xs) in &o.solo {
                if !self.solo.contains_key(k) {
                    self.borrowed.entry(k.clone()).or_default().push(median(xs));
                }
            }
        }
    }

    /// The job's solo time on `host`: recorded there, in this set or its
    /// siblings, or carried from the host with the most jobs in common
    /// that recorded it.
    pub fn solo(&self, name: &str, host: &str) -> Option<Solo> {
        let key = (name.to_string(), host.to_string());
        if let Some(xs) = self.solo.get(&key) {
            return Some(Solo {
                secs: median(xs),
                basis: Basis::Recorded(xs.len()),
            });
        }
        if let Some(xs) = self.borrowed.get(&key) {
            return Some(Solo {
                secs: median(xs),
                basis: Basis::Borrowed(xs.len()),
            });
        }
        self.solo
            .iter()
            .filter(|((n, _), _)| n == name)
            .filter_map(|((_, a), xs)| {
                let p = self.pairs.get(&(a.clone(), host.to_string()))?;
                Some((p.points, p.carry(median(xs))))
            })
            .max_by(|x, y| x.0.cmp(&y.0))
            .map(|(_, secs)| Solo {
                secs,
                basis: Basis::Fitted,
            })
    }

    /// What a run of the job takes on `host`: its solo time, or for a job
    /// too short to time, what it took.
    pub fn work(&self, name: &str, host: &str) -> Option<Solo> {
        self.solo(name, host).or_else(|| {
            self.untimed.get(name).map(|xs| Solo {
                secs: median(xs),
                basis: Basis::Untimed,
            })
        })
    }

    pub fn par(&self, name: &str) -> f64 {
        self.par.get(name).copied().unwrap_or(1.0)
    }

    /// Staging before the build: the recorded median for the job there,
    /// else the host's. Version 1 records have no input sizes, and the pool
    /// sets staged in 0.0-1.9 s, so the placer's byte formula would add
    /// nothing a median does not.
    pub fn stage(&self, name: &str, host: &str) -> f64 {
        self.stage
            .get(&(name.to_string(), host.to_string()))
            .or_else(|| self.stage_host.get(host))
            .map_or(0.0, |v| median(v))
    }

    /// Recorded solo times, for reports: (job, host, seconds, runs).
    pub fn recorded(&self) -> impl Iterator<Item = (&str, &str, f64, usize)> {
        self.solo
            .iter()
            .map(|((n, h), xs)| (n.as_str(), h.as_str(), median(xs), xs.len()))
    }
}

/// Least squares on logs; with fewer than three jobs in common, or no
/// spread among them, a plain ratio.
fn fit_pair(pts: &[(f64, f64)]) -> Option<Pair> {
    if pts.is_empty() {
        return None;
    }
    let n = pts.len() as f64;
    let (mx, my) = (
        pts.iter().map(|p| p.0).sum::<f64>() / n,
        pts.iter().map(|p| p.1).sum::<f64>() / n,
    );
    let var: f64 = pts.iter().map(|p| (p.0 - mx).powi(2)).sum();
    let cov: f64 = pts.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    let b = if pts.len() >= 3 && var > 1e-6 {
        cov / var
    } else {
        1.0
    };
    Some(Pair {
        a: my - b * mx,
        b,
        points: pts.len(),
        lo: pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min),
        hi: pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max),
    })
}

/// How much a run's time varies about its solo time: σ of a lognormal.
#[derive(Debug, Clone, Default)]
pub struct Noise {
    /// Over every build of the set.
    pub set: f64,
    /// A job's own, where it has `OWN_FROM` residuals or more: mixed-1's
    /// builds of 300 s or more varied by σ 0.025 and its Go and npm builds
    /// under 100 s by 0.8, so one σ would blur the long builds the set is
    /// about. The wide sets' σ is about 0.08 at every length.
    job: BTreeMap<String, f64>,
}

const OWN_FROM: usize = 4;

/// The median absolute deviation of a normal is 0.6745 σ.
fn sigma_of(abs_residuals: &[f64]) -> f64 {
    if abs_residuals.is_empty() {
        0.0
    } else {
        median(abs_residuals) / 0.6745
    }
}

impl Noise {
    pub fn sigma(&self, name: &str) -> f64 {
        self.job.get(name).copied().unwrap_or(self.set)
    }

    /// No noise: every run takes its solo time.
    pub fn none() -> Noise {
        Noise::default()
    }
}

/// The held-out residuals of the static fit over the set (each round's
/// builds predicted from the others' solo times and the round's own
/// recorded contention), as robust standard deviations.
pub fn noise(set: &Set) -> Noise {
    let mut by_job: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for held in &set.runs {
        let t = Truth::fit(set, Some(held.round));
        for j in held.jobs.iter().filter(|j| timed(j)) {
            let host = &held.profiles[j.on].host;
            if let Some(Solo {
                secs,
                basis: Basis::Recorded(_),
            }) = t.solo(&j.name, host)
            {
                by_job
                    .entry(j.name.clone())
                    .or_default()
                    .push((secs * crowding(held, j, &t.par) / j.built()).ln().abs());
            }
        }
    }
    let all: Vec<f64> = by_job.values().flatten().copied().collect();
    Noise {
        set: sigma_of(&all),
        job: by_job
            .into_iter()
            .filter(|(_, e)| e.len() >= OWN_FROM)
            .map(|(k, e)| (k, sigma_of(&e)))
            .collect(),
    }
}
