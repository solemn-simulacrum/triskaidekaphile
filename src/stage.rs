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

/// What vanalles knows each store holds, and what it learnt about paths.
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

    pub fn nar_size(&self, p: &StorePath) -> Option<u64> {
        self.infos.get(p).map(|i| i.nar_size)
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
    pub took: Duration,
}

/// Where staging finds what no executor holds: the local daemon, where the
/// `.drv` files were written. It is never given work.
pub struct Sources<'a> {
    pub executors: &'a [Executor],
    pub local: &'a Executor,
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

    // the closure of what is missing, minus what the destination will
    // substitute for itself (its daemon fetches those closures)
    let mut to_sub = Vec::new();
    let mut to_copy: BTreeMap<StorePath, (Holder, PathInfo)> = BTreeMap::new();
    let mut frontier = missing;
    while !frontier.is_empty() {
        let mut refs = BTreeSet::new();
        for p in frontier {
            if substitutable.contains(&p) {
                to_sub.push(p);
                continue;
            }
            if to_copy.contains_key(&p) {
                continue;
            }
            let (holder, info) = find(src, on, &p, hold)?;
            refs.extend(info.references.iter().filter(|r| **r != p).cloned());
            to_copy.insert(p, (holder, info));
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

    if !to_sub.is_empty() {
        let got = c.query_valid_paths(&to_sub, true).map_err(err)?;
        if let Some(p) = to_sub.iter().find(|p| !got.contains(*p)) {
            return Err(format!("{} could not substitute {p}", dest.name));
        }
        stats.substituted = to_sub.len();
        hold.lock().expect("holdings").mark(on, got);
    }

    for p in references_first(&to_copy) {
        let (holder, info) = &to_copy[&p];
        let mut from = src.conn_to(*holder).map_err(err)?;
        from.copy_to(&mut c, &p, info)
            .map_err(|e| format!("copying {p} to {}: {e}", dest.name))?;
        src.give_back(*holder, from);
        stats.copied += 1;
        stats.copied_bytes += info.nar_size;
        hold.lock().expect("holdings").mark(on, [p]);
    }
    dest.give_back(c);
    stats.took = t0.elapsed();
    Ok(stats)
}

/// A store that holds `p`, and what it says about `p`. Executors first, in
/// order, then the local daemon.
fn find(
    src: &Sources<'_>,
    not: ExecutorId,
    p: &StorePath,
    hold: &Mutex<Holdings>,
) -> Result<(Holder, PathInfo), String> {
    let known: Vec<Holder> = {
        let h = hold.lock().expect("holdings");
        (0..src.executors.len())
            .map(ExecutorId::from_ix)
            .filter(|&e| e != not && h.holds(e, p))
            .map(Holder::Executor)
            .collect()
    };
    let candidates = known.into_iter().chain([Holder::Local]);
    for holder in candidates {
        let mut c = src.conn_to(holder).map_err(|e| e.to_string())?;
        let info = c.query_path_info(p).map_err(|e| e.to_string())?;
        src.give_back(holder, c);
        if let Some(info) = info {
            hold.lock()
                .expect("holdings")
                .infos
                .insert(p.clone(), info.clone());
            return Ok((holder, info));
        }
    }
    Err(format!("no store holds {p}"))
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
