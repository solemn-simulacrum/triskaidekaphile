//! Getting a job's inputs onto the executor that will run it.
//!
//! Validity is per store. Before a build runs on an executor, its `.drv`
//! closure and its input paths must be valid there. A missing path that a
//! substituter has is fetched by the executor itself
//! (`QueryValidPaths` with substitute set, as Nix's `builders-use-substitutes`
//! does). Anything else is copied from a store that holds it, through this
//! process (`NarFromPath` into `AddToStoreNar`), references first. This is
//! option 2 of iets' executors proposal: one hop, no hub store, at the price of
//! the bytes crossing the client and the destination trusting it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::executor::Executor;
use crate::sched::ExecutorId;
use crate::store::drv::Derivation;
use crate::store::path::{DrvPath, StorePath};
use crate::worker::{self, PathInfo};

/// What triskaidekaphile knows each store holds, and what it learnt about paths.
pub struct Holdings {
    valid: Vec<BTreeSet<StorePath>>,
    infos: BTreeMap<StorePath, PathInfo>,
}

impl Holdings {
    pub fn new(executors: usize) -> Holdings {
        Holdings {
            valid: vec![BTreeSet::new(); executors],
            infos: BTreeMap::new(),
        }
    }

    pub fn holds(&self, on: ExecutorId, p: &StorePath) -> bool {
        self.valid[on.ix()].contains(p)
    }

    pub fn mark(&mut self, on: ExecutorId, paths: impl IntoIterator<Item = StorePath>) {
        self.valid[on.ix()].extend(paths);
    }

    /// `on` is lost: nothing it held can be read any more.
    pub fn forget(&mut self, on: ExecutorId) {
        self.valid[on.ix()].clear();
    }

    /// Whether any executor but those in `except` holds `p`.
    pub fn held_elsewhere(&self, p: &StorePath, except: &[ExecutorId]) -> bool {
        self.valid
            .iter()
            .enumerate()
            .any(|(i, v)| !except.contains(&ExecutorId::from_ix(i)) && v.contains(p))
    }

    pub fn nar_size(&self, p: &StorePath) -> Option<u64> {
        self.infos.get(p).map(|i| i.nar_size)
    }

    pub fn learn(&mut self, p: StorePath, info: PathInfo) {
        self.infos.insert(p, info);
    }
}

/// The `.drv` files and sources a derivation's build reads, itself included.
pub fn drv_closure(drvs: &BTreeMap<DrvPath, Derivation>, root: &DrvPath) -> BTreeSet<StorePath> {
    let mut out = BTreeSet::new();
    let mut todo = vec![root.clone()];
    while let Some(d) = todo.pop() {
        if !out.insert(d.path().clone()) {
            continue;
        }
        let drv = &drvs[&d];
        out.extend(drv.input_srcs.iter().cloned());
        todo.extend(drv.input_drvs.keys().cloned());
    }
    out
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Staged {
    pub copied: usize,
    pub copied_bytes: u64,
    pub substituted: usize,
    /// Of `took`, the executor substituting for itself.
    pub substitute_took: Duration,
    /// Of `took`, the copies through this process.
    pub copy_took: Duration,
    pub took: Duration,
}

/// Where staging finds what no executor holds: the local daemon, where the
/// `.drv` files were written. It is never given work.
pub struct Sources<'a> {
    pub executors: &'a [Executor],
    pub local: &'a Executor,
    /// Which paths a substituter has, so a remote executor fetches those
    /// itself instead of receiving them from here.
    pub caches: Option<&'a crate::prefetch::Caches<'a>>,
}

impl Sources<'_> {
    fn conn_to(&self, holder: Holder) -> worker::Result<worker::Connection> {
        match holder {
            Holder::Executor(e) => self.executors[e.ix()].checkout(),
            Holder::Local => self.local.checkout(),
        }
    }

    fn give_back(&self, holder: Holder, c: worker::Connection) {
        match holder {
            Holder::Executor(e) => self.executors[e.ix()].give_back(c),
            Holder::Local => self.local.give_back(c),
        }
    }
}

/// Where a path to copy is, and what that store says about it.
type Found = (Holder, PathInfo);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holder {
    Executor(ExecutorId),
    Local,
}

/// Makes every path in `need`, and its closure, valid on `on`.
/// `substitutable` names paths a substituter is known to have.
pub fn stage(
    src: &Sources<'_>,
    on: ExecutorId,
    need: &BTreeSet<StorePath>,
    substitutable: &BTreeSet<StorePath>,
    hold: &Mutex<Holdings>,
) -> Result<Staged, String> {
    let t0 = Instant::now();
    let err = |e: worker::Error| e.to_string();
    let dest = &src.executors[on.ix()];
    let mut stats = Staged::default();

    let unknown: Vec<StorePath> = {
        let h = hold.lock().expect("holdings");
        need.iter().filter(|p| !h.holds(on, p)).cloned().collect()
    };
    if unknown.is_empty() {
        return Ok(stats);
    }
    let mut c = dest.checkout().map_err(err)?;
    let valid = c.query_valid_paths(&unknown, false).map_err(err)?;
    hold.lock()
        .expect("holdings")
        .mark(on, valid.iter().cloned());
    let missing: Vec<StorePath> = unknown.into_iter().filter(|p| !valid.contains(p)).collect();

    // A remote executor fetches from the caches what they have, rather than
    // receive it from here: across the internet, home's upload is the
    // slowest link there is. A store on this machine is faster to copy into.
    let ask_caches = dest.profile.host != "local" && src.caches.is_some_and(|c| c.askable());
    let mut to_copy: BTreeMap<StorePath, (Holder, PathInfo)> = BTreeMap::new();
    // what the destination could not substitute after all: copied instead
    let mut no_sub: BTreeSet<StorePath> = BTreeSet::new();
    let mut todo = missing;
    while !todo.is_empty() {
        // the closure of what is missing, minus what the destination will
        // substitute for itself (its daemon fetches those closures)
        let mut to_sub = Vec::new();
        let mut frontier = todo;
        while !frontier.is_empty() {
            let fresh: Vec<StorePath> = frontier
                .into_iter()
                .filter(|p| !to_copy.contains_key(p) && !to_sub.contains(p))
                .collect();
            let cached = if ask_caches {
                // a .drv is never in a cache, and asking costs a round trip
                let ask: Vec<StorePath> = fresh
                    .iter()
                    .filter(|p| {
                        !substitutable.contains(*p)
                            && !no_sub.contains(*p)
                            && !p.name().ends_with(".drv")
                    })
                    .cloned()
                    .collect();
                let caches = src.caches.expect("askable");
                caches
                    .ask(&ask)
                    .into_iter()
                    .filter_map(|(p, a)| {
                        matches!(a, crate::prefetch::Answer::Cached(_)).then_some(p)
                    })
                    .collect()
            } else {
                BTreeSet::new()
            };
            let (subs, copies): (Vec<StorePath>, Vec<StorePath>) =
                fresh.into_iter().partition(|p| {
                    !no_sub.contains(p) && (substitutable.contains(p) || cached.contains(p))
                });
            to_sub.extend(subs);
            let mut refs = BTreeSet::new();
            for (p, found) in find_all(src, on, copies, hold)? {
                refs.extend(found.1.references.iter().filter(|r| **r != p).cloned());
                to_copy.insert(p, found);
            }
            let ask: Vec<StorePath> = {
                let h = hold.lock().expect("holdings");
                refs.into_iter()
                    .filter(|r| !to_copy.contains_key(r) && !h.holds(on, r))
                    .collect()
            };
            let valid = c.query_valid_paths(&ask, false).map_err(err)?;
            hold.lock()
                .expect("holdings")
                .mark(on, valid.iter().cloned());
            frontier = ask.into_iter().filter(|p| !valid.contains(p)).collect();
        }

        todo = Vec::new();
        if !to_sub.is_empty() {
            let t = Instant::now();
            let got = c.query_valid_paths(&to_sub, true).map_err(err)?;
            for p in to_sub {
                if !got.contains(&p) {
                    // the daemon could not fetch it (or the path's closure):
                    // round again, copying it this time
                    no_sub.insert(p.clone());
                    todo.push(p);
                }
            }
            stats.substituted += got.len();
            stats.substitute_took += t.elapsed();
            hold.lock().expect("holdings").mark(on, got);
        }
    }
    let t = Instant::now();

    // one stream per run of paths from the same holder, in reference order
    let order = references_first(&to_copy);
    for run in order.chunk_by(|a, b| to_copy[a].0 == to_copy[b].0) {
        let holder = to_copy[&run[0]].0;
        let items: Vec<(StorePath, PathInfo)> = run
            .iter()
            .map(|p| (p.clone(), to_copy[p].1.clone()))
            .collect();
        let mut from = src.conn_to(holder).map_err(err)?;
        from.copy_many_to(&mut c, &items).map_err(|e| {
            format!(
                "copying {} paths to {}: {e}",
                items.len(),
                dest.profile.name
            )
        })?;
        src.give_back(holder, from);
        stats.copied += items.len();
        stats.copied_bytes += items.iter().map(|(_, i)| i.nar_size).sum::<u64>();
        hold.lock().expect("holdings").mark(on, run.iter().cloned());
    }
    stats.copy_took = t.elapsed();
    dest.give_back(c);
    stats.took = t0.elapsed();
    Ok(stats)
}

/// A store that holds each of `paths`, and what it says about the path:
/// executors that are known to hold it first, in order, then the local
/// daemon. One pipelined query per store asked.
fn find_all(
    src: &Sources<'_>,
    not: ExecutorId,
    paths: Vec<StorePath>,
    hold: &Mutex<Holdings>,
) -> Result<Vec<(StorePath, Found)>, String> {
    let mut pending = paths;
    let mut found = Vec::new();
    let holders = (0..src.executors.len())
        .map(ExecutorId::from_ix)
        .filter(|&e| e != not)
        .map(Holder::Executor)
        .chain([Holder::Local]);
    for holder in holders {
        if pending.is_empty() {
            break;
        }
        let (ask, rest): (Vec<StorePath>, Vec<StorePath>) = {
            let h = hold.lock().expect("holdings");
            pending.into_iter().partition(|p| match holder {
                Holder::Executor(e) => h.holds(e, p),
                Holder::Local => true,
            })
        };
        pending = rest;
        if ask.is_empty() {
            continue;
        }
        let mut c = src.conn_to(holder).map_err(|e| e.to_string())?;
        let infos = c.query_path_infos(&ask).map_err(|e| e.to_string())?;
        src.give_back(holder, c);
        for (p, info) in ask.into_iter().zip(infos) {
            match info {
                Some(info) => {
                    hold.lock()
                        .expect("holdings")
                        .infos
                        .insert(p.clone(), info.clone());
                    found.push((p, (holder, info)));
                }
                // a store we thought held it did not; the local daemon is
                // still to come
                None => pending.push(p),
            }
        }
    }
    // What triskaidekaphile knows a store holds is what it put or found there, and
    // can be short of the truth. Before giving up, every other store is asked.
    for e in (0..src.executors.len())
        .map(ExecutorId::from_ix)
        .filter(|&e| e != not)
    {
        if pending.is_empty() {
            break;
        }
        let holder = Holder::Executor(e);
        let Ok(mut c) = src.conn_to(holder) else {
            continue;
        };
        let Ok(infos) = c.query_path_infos(&pending) else {
            continue;
        };
        src.give_back(holder, c);
        let mut rest = Vec::new();
        for (p, info) in std::mem::take(&mut pending).into_iter().zip(infos) {
            match info {
                Some(info) => {
                    let mut h = hold.lock().expect("holdings");
                    h.infos.insert(p.clone(), info.clone());
                    h.mark(e, [p.clone()]);
                    drop(h);
                    found.push((p, (holder, info)));
                }
                None => rest.push(p),
            }
        }
        pending = rest;
    }
    if let Some(p) = pending.first() {
        return Err(format!("no store holds {p}"));
    }
    Ok(found)
}

/// Post-order over references, so a path is copied after everything it
/// refers to: a store refuses a path whose references are not valid.
fn references_first(set: &BTreeMap<StorePath, (Holder, PathInfo)>) -> Vec<StorePath> {
    fn visit(
        p: &StorePath,
        set: &BTreeMap<StorePath, (Holder, PathInfo)>,
        seen: &mut BTreeSet<StorePath>,
        out: &mut Vec<StorePath>,
    ) {
        if !seen.insert(p.clone()) {
            return;
        }
        for r in &set[p].1.references {
            if r != p && set.contains_key(r) {
                visit(r, set, seen, out);
            }
        }
        out.push(p.clone());
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for p in set.keys() {
        visit(p, set, &mut seen, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp(n: char) -> StorePath {
        StorePath::parse(&format!("/nix/store/{}-{n}", n.to_string().repeat(32))).unwrap()
    }

    fn info(refs: &[StorePath]) -> (Holder, PathInfo) {
        (
            Holder::Local,
            PathInfo {
                deriver: String::new(),
                nar_hash: String::new(),
                references: refs.to_vec(),
                registration_time: 0,
                nar_size: 0,
                ultimate: false,
                sigs: vec![],
                ca: String::new(),
            },
        )
    }

    #[test]
    fn references_come_before_referrers() {
        // a -> b -> c, a -> c, and a self-reference on b
        let (a, b, c) = (sp('a'), sp('b'), sp('c'));
        let set = BTreeMap::from([
            (a.clone(), info(&[b.clone(), c.clone()])),
            (b.clone(), info(&[b.clone(), c.clone()])),
            (c.clone(), info(&[])),
        ]);
        assert_eq!(references_first(&set), [c, b, a]);
    }
}
