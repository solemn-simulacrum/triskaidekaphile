//! Derivations handed over while the evaluator is still running.
//!
//! `triskaidekaphile build` starts from finished `.drv` files, so nothing
//! builds before the evaluation is over. An evaluator that hands each
//! derivation over as it makes it (iets with `IETS_DRV_FEED`, or stock Nix
//! through `bench/nix-feed.sh`; the protocol is in
//! docs/research/evaluator-protocol.md) lets work that is sure to be needed
//! start while it is still evaluating, and the planning happen meanwhile.
//!
//! What is sure is the hard part. The batch planner (`crate::plan`) decides
//! consumers first, so a dependency that only a substituted path needs is
//! never built or asked about. Here consumers come last. Each derivation is
//! read and checked against the home store as it comes, which is cheap, and
//! only one kind starts at once: one Nix would never substitute
//! (`allowSubstitutes = false`, a `writeText` or a unit file), which needs
//! no cache asked. Everything else waits until something built wants it or
//! a root is named, and is then resolved from there down, a cache query a
//! level, as the batch planner does. At `eof` every planned job no root
//! needs is dropped if it has not started.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::executor::{Executor, FastQuery, Query};
use crate::plan::{Class, Node, NodeId, Plan, PlanError, StoreQuery};
use crate::store::drv::Derivation;
use crate::store::path::{DrvPath, OutputName, StorePath};
use crate::worker::{Connection, Substitutable};

/// One line from the evaluator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// `{"drv": PATH}`: the derivation, its closure and its sources are in
    /// the home store. Something may need it.
    Drv(DrvPath),
    /// `{"want": PATH, "outputs": [NAME, ...]}`: a root, its outputs to end
    /// up home. nix-eval-jobs' `{"attr": ..., "drvPath": PATH, ...}` is one
    /// too, for every output.
    Want(DrvPath, Wanted),
    /// nix-eval-jobs' `{"attr": ..., "error": ...}`: an attribute that did not
    /// evaluate. The others go on; the run fails at the end.
    Failed(String),
    /// `{"eof": true}`: the evaluation is over and every root was named.
    Eof,
}

/// Which outputs of a root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wanted {
    All,
    /// Never empty: a root that wants nothing is not a root.
    These(BTreeSet<OutputName>),
}

impl Msg {
    /// `None` for a blank line. Anything not understood is an error, not
    /// skipped: a root lost to a typo would be a build that silently did
    /// not happen.
    pub fn parse(line: &str) -> Result<Option<Msg>, String> {
        let line = line.trim();
        if line.is_empty() {
            return Ok(None);
        }
        let v: Value = serde_json::from_str(line).map_err(|e| format!("not JSON ({e}): {line}"))?;
        let obj = v.as_object().ok_or_else(|| format!("not an object: {line}"))?;
        let drv = |key: &str| -> Result<DrvPath, String> {
            let s = obj[key]
                .as_str()
                .ok_or_else(|| format!("\"{key}\" is not a string: {line}"))?;
            DrvPath::parse(s).map_err(|e| format!("{e}: {line}"))
        };
        if obj.contains_key("drv") {
            return Ok(Some(Msg::Drv(drv("drv")?)));
        }
        if obj.contains_key("want") {
            let wanted = match obj.get("outputs") {
                None | Some(Value::Null) => Wanted::All,
                Some(Value::Array(names)) => {
                    let names = names
                        .iter()
                        .map(|o| {
                            let s = o.as_str().ok_or_else(|| format!("an output is not a string: {line}"))?;
                            OutputName::new(s).map_err(|e| format!("{e}: {line}"))
                        })
                        .collect::<Result<BTreeSet<_>, _>>()?;
                    if names.is_empty() {
                        return Err(format!("a root that wants no output: {line}"));
                    }
                    Wanted::These(names)
                }
                Some(_) => return Err(format!("\"outputs\" is not a list: {line}")),
            };
            return Ok(Some(Msg::Want(drv("want")?, wanted)));
        }
        if obj.contains_key("eof") {
            return match obj["eof"] {
                Value::Bool(true) => Ok(Some(Msg::Eof)),
                _ => Err(format!("\"eof\" is only ever true: {line}")),
            };
        }
        if let Some(e) = obj.get("error") {
            let attr = obj.get("attr").and_then(Value::as_str).unwrap_or("?");
            let why = e.as_str().map_or_else(|| e.to_string(), str::to_string);
            return Ok(Some(Msg::Failed(format!("{attr}: {why}"))));
        }
        if obj.contains_key("drvPath") {
            return Ok(Some(Msg::Want(drv("drvPath")?, Wanted::All)));
        }
        Err(format!("not a message this reads: {line}"))
    }
}

/// What became of a derivation that was handed over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    /// Every output is valid at home.
    Valid,
    /// Not valid, and no cache asked yet: nothing wants it so far.
    Unknown,
    /// Every missing output is in a cache; substituted once wanted.
    Cached,
    /// No cache has it, or Nix would not substitute it: run once wanted.
    Held,
    Run(NodeId),
}

/// What the plan gained since the last `Planner::take`, for the driver's
/// copy of it (`crate::run`). The driver appends `nodes` in order, so its
/// ids are the planner's.
#[derive(Debug, Clone)]
pub struct Growth {
    /// The id of the first of `nodes`, which is the plan's length before.
    pub first: u32,
    pub nodes: Vec<Node>,
    pub drvs: Vec<(DrvPath, Derivation)>,
    pub root_outputs: Vec<StorePath>,
    /// `Some` on the last growth: the jobs no root needs, to drop if they
    /// have not started. All of them when the evaluation broke off.
    pub last: Option<Vec<NodeId>>,
}

/// How many handed-over derivations went which way, for the log line at
/// the end of the evaluation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub valid: usize,
    /// Never needed, so no cache was asked.
    pub unknown: usize,
    pub cached: usize,
    pub held: usize,
    pub run: usize,
}

/// The plan, made one handed-over derivation at a time.
///
/// The first version asked the caches about every derivation as it came,
/// to start each one no cache has at once. On a NixOS config that was
/// slower than planning after the evaluation: 3,419 of 3,838 derivations
/// are the cached build-time tail the batch planner never asks about, and
/// with a cold narinfo cache asking took 11 s against the evaluation's
/// 1.2 s (docs/research/evaluator-protocol.md). So caches are asked only
/// about what something wants, a wave at a time, as `plan::plan` does, and
/// during the evaluation only what needs no asking starts: a derivation
/// Nix would never substitute (`allowSubstitutes = false`).
#[derive(Default)]
pub struct Planner {
    drvs: BTreeMap<DrvPath, Derivation>,
    status: BTreeMap<DrvPath, Status>,
    /// The plan as it grows. Its nodes only ever depend on older nodes
    /// (`Plan::append`), so no job the driver started waits on a new one.
    plan: Plan,
    /// Paths known valid at home.
    valid: BTreeSet<StorePath>,
    /// What the caches said about the paths they have.
    cached: BTreeMap<StorePath, Substitutable>,
    sub_node: BTreeMap<StorePath, NodeId>,
    /// The nodes the roots need directly.
    roots: Vec<NodeId>,
    /// Derivations no cache can have: one asked about and missed, or one
    /// over such an input (`resolve`).
    new: BTreeSet<DrvPath>,
    /// Each derivation's place in the order it came, inputs first.
    order: BTreeMap<DrvPath, usize>,
    /// How much of `plan` `take` handed out.
    sent_nodes: usize,
    sent_roots: usize,
    new_drvs: Vec<(DrvPath, Derivation)>,
}

type Planned<T, E> = std::result::Result<T, PlanError<E>>;

/// The most bottom-up questions in one round of `Planner::resolve`: one per
/// thread `prefetch::ask_all` asks with.
const BOTTOM_PER_ROUND: usize = 64;

/// The share of a batch's missing outputs the caches must have been heard
/// about before for `Planner::fresh` to take the rest for new.
const WARM_SHARE: f64 = 0.9;

/// A store query that also knows what the caches said before, without
/// asking them again.
pub trait Lookup: StoreQuery {
    /// For each of `paths` heard about before: `Some(info)` a cache has it,
    /// `None` none has. A path not heard about is left out.
    fn remembered(&mut self, paths: &[StorePath]) -> BTreeMap<StorePath, Option<Substitutable>>;
}

impl Lookup for FastQuery<'_, '_> {
    fn remembered(&mut self, paths: &[StorePath]) -> BTreeMap<StorePath, Option<Substitutable>> {
        self.caches.remembered(paths)
    }
}

impl Planner {
    pub fn known(&self) -> &BTreeMap<DrvPath, Derivation> {
        &self.drvs
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    pub fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for s in self.status.values() {
            match s {
                Status::Valid => c.valid += 1,
                Status::Unknown => c.unknown += 1,
                Status::Cached => c.cached += 1,
                Status::Held => c.held += 1,
                Status::Run(_) => c.run += 1,
            }
        }
        c
    }

    fn missing<'a>(&'a self, d: &'a Derivation) -> impl Iterator<Item = &'a StorePath> + 'a {
        d.outputs
            .names()
            .into_iter()
            .filter_map(move |o| d.outputs.path(&o))
            .filter(move |p| !self.valid.contains(*p))
    }

    /// Takes `new`, each input before the derivations that use it
    /// (`store::load_more`); every input is in `new` or added before. Only
    /// the home store is asked, which is cheap; what Nix would never
    /// substitute is run now.
    pub fn add<Q: Lookup>(&mut self, new: Vec<(DrvPath, Derivation)>, q: &mut Q) -> Planned<(), Q::Error> {
        if new.is_empty() {
            return Ok(());
        }
        let outs: Vec<StorePath> = new
            .iter()
            .flat_map(|(_, d)| {
                d.outputs
                    .names()
                    .iter()
                    .filter_map(|o| d.outputs.path(o).cloned())
                    .collect::<Vec<_>>()
            })
            .collect();
        let valid = q.valid(&outs).map_err(PlanError::Query)?;
        self.valid.extend(valid);
        let mut now = Vec::new();
        let mut batch = Vec::with_capacity(new.len());
        for (p, d) in new {
            batch.push(p.clone());
            self.new_drvs.push((p.clone(), d.clone()));
            let status = if self.missing(&d).next().is_none() {
                Status::Valid
            } else if !d.allow_substitutes {
                now.push(p.clone());
                Status::Held
            } else {
                Status::Unknown
            };
            self.drvs.insert(p.clone(), d);
            self.order.insert(p.clone(), self.order.len());
            self.status.insert(p, status);
        }
        now.extend(self.fresh(&batch, q)?);
        self.resolve(now.clone(), q)?;
        for p in &now {
            if self.status[p] == Status::Held {
                self.run(p, q)?;
            }
        }
        Ok(())
    }

    /// The derivations of `batch` that no cache can have, found without
    /// waiting for a root, so they build while the evaluation goes on: one
    /// over an input already known new, one the caches were heard to miss,
    /// and, when the caches are warm, one never heard of whose inputs are
    /// all known. That last kind is what a change makes: on a NixOS system
    /// over a salted libcap, everything but libcap and what is built from
    /// it had been heard of before. It is asked about at once, a bounded
    /// number per batch; with the caches cold, every derivation looks like
    /// that, and asking would only slow the feed down.
    fn fresh<Q: Lookup>(&mut self, batch: &[DrvPath], q: &mut Q) -> Planned<Vec<DrvPath>, Q::Error> {
        let unknown: Vec<DrvPath> = batch
            .iter()
            .filter(|d| self.status[*d] == Status::Unknown)
            .cloned()
            .collect();
        let paths: Vec<StorePath> = unknown
            .iter()
            .flat_map(|d| self.missing(&self.drvs[d]).cloned().collect::<Vec<_>>())
            .collect();
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let heard = q.remembered(&paths);
        let warm = heard.len() as f64 >= WARM_SHARE * paths.len() as f64;
        let mut ask = Vec::new();
        for d in &unknown {
            let drv = &self.drvs[d];
            let missing: Vec<StorePath> = self.missing(drv).cloned().collect();
            if missing.iter().all(|p| matches!(heard.get(p), Some(Some(_)))) {
                for p in &missing {
                    if let Some(Some(info)) = heard.get(p) {
                        self.cached.insert(p.clone(), info.clone());
                    }
                }
                self.status.insert(d.clone(), Status::Cached);
            } else if missing.iter().any(|p| matches!(heard.get(p), Some(None))) {
                self.decide_missed(d);
            } else if warm
                && ask.len() < BOTTOM_PER_ROUND
                && !drv.input_drvs.is_empty()
                && drv.input_drvs.keys().all(|i| self.status[i] != Status::Unknown)
            {
                ask.push(d.clone());
            }
        }
        if !ask.is_empty() {
            let paths: Vec<StorePath> = ask
                .iter()
                .flat_map(|d| self.missing(&self.drvs[d]).cloned().collect::<Vec<_>>())
                .collect();
            let found = q.substitutable(&paths).map_err(PlanError::Query)?;
            self.cached.extend(found);
            for d in &ask {
                if self.missing(&self.drvs[d]).all(|p| self.cached.contains_key(p)) {
                    self.status.insert(d.clone(), Status::Cached);
                } else {
                    self.decide_missed(d);
                }
            }
        }
        Ok(unknown.into_iter().filter(|d| self.new.contains(d)).collect())
    }

    /// A root: its outputs are to end up home. `d` was added.
    pub fn want<Q: Lookup>(&mut self, d: &DrvPath, wanted: &Wanted, q: &mut Q) -> Planned<(), Q::Error> {
        let outs = match wanted {
            Wanted::All => self.drvs[d].outputs.names(),
            Wanted::These(o) => o.clone(),
        };
        self.resolve(vec![d.clone()], q)?;
        let ids = self.want_outputs(d, &outs, q)?;
        self.roots.extend(ids);
        for o in &outs {
            let p = self.drvs[d]
                .outputs
                .path(o)
                .ok_or_else(|| PlanError::NoSuchOutput(d.clone(), o.clone()))?;
            self.plan.root_outputs.push(p.clone());
        }
        Ok(())
    }

    /// Decides every `Unknown` derivation that `targets` may need: the
    /// targets, and the inputs of each that is to run or not decided yet.
    ///
    /// Each round first decides what it can without asking: what the caches
    /// were heard to say before (`Lookup::remembered`). It does not infer
    /// that a derivation is new because an input missed in the caches: a
    /// miss is not "nobody built it". Derivations that never substitute
    /// (`allowSubstitutes = false`: setup hooks, `writeText`, config files)
    /// miss everywhere, and CI pushes runtime closures, not build-time
    /// inputs, so a package can be cached over an input that is not. On the
    /// update of five NixOS hosts (`bench/update.sh`) that inference planned
    /// 1,389 builds where Nix's dry run had 189, harfbuzz and gettext among
    /// them. Then it asks, in one query, about
    /// what is still unknown at either end: at the top, what nothing
    /// unknown consumes (as a top-down walk would), and at the bottom, what
    /// has every input decided. Asking only from the top cost a round per
    /// level of new derivations: a NixOS system over a changed libcap took
    /// 12 rounds of about 0.27 s, each new path a miss on all nine caches.
    /// From the bottom, libcap is asked about once and everything above it
    /// follows.
    fn resolve<Q: Lookup>(&mut self, targets: Vec<DrvPath>, q: &mut Q) -> Planned<(), Q::Error> {
        loop {
            let region = self.region(&targets);
            let paths: Vec<StorePath> = region
                .iter()
                .filter(|d| self.status[*d] == Status::Unknown)
                .flat_map(|d| self.missing(&self.drvs[d]).cloned().collect::<Vec<_>>())
                .collect();
            if paths.is_empty() {
                break;
            }
            let heard = q.remembered(&paths);
            let warm = heard.len() as f64 >= WARM_SHARE * paths.len() as f64;
            for d in &region {
                if self.status[d] != Status::Unknown {
                    continue;
                }
                let drv = &self.drvs[d];
                let missing: Vec<StorePath> = self.missing(drv).cloned().collect();
                let hit = |p: &StorePath| self.cached.contains_key(p) || matches!(heard.get(p), Some(Some(_)));
                if missing.iter().all(hit) {
                    for p in &missing {
                        if let Some(Some(info)) = heard.get(p) {
                            self.cached.insert(p.clone(), info.clone());
                        }
                    }
                    self.status.insert(d.clone(), Status::Cached);
                } else if missing.iter().any(|p| matches!(heard.get(p), Some(None))) {
                    self.decide_missed(d);
                }
            }
            let region = self.region(&targets);
            let unknown: BTreeSet<&DrvPath> = region
                .iter()
                .filter(|d| self.status[*d] == Status::Unknown)
                .collect();
            if unknown.is_empty() {
                break;
            }
            let consumed: BTreeSet<&DrvPath> = unknown
                .iter()
                .flat_map(|d| self.drvs[*d].input_drvs.keys())
                .filter(|i| unknown.contains(i))
                .collect();
            let top = unknown.iter().filter(|d| !consumed.contains(*d));
            // Only with the caches warm: with nothing heard before, the
            // bottom is the build-time tail of the whole closure, and asking
            // 64 of it a round made a cold nixos-server plan 17 s of
            // lookups against 3.9 s from the top alone.
            let bottom = unknown
                .iter()
                .filter(|d| {
                    let ins = &self.drvs[**d].input_drvs;
                    warm && !ins.is_empty() && ins.keys().all(|i| self.status[i] != Status::Unknown)
                })
                .take(BOTTOM_PER_ROUND);
            let ask_drvs: BTreeSet<DrvPath> = top.chain(bottom).map(|d| (*d).clone()).collect();
            let ask: Vec<StorePath> = ask_drvs
                .iter()
                .flat_map(|d| self.missing(&self.drvs[d]).cloned().collect::<Vec<_>>())
                .collect();
            let found = q.substitutable(&ask).map_err(PlanError::Query)?;
            self.cached.extend(found);
            for d in &ask_drvs {
                if self.missing(&self.drvs[d]).all(|p| self.cached.contains_key(p)) {
                    self.status.insert(d.clone(), Status::Cached);
                } else {
                    self.decide_missed(d);
                }
            }
        }
        self.close_references(q)
    }

    /// `d` has an output no cache has: it runs once wanted, and if it is
    /// input-addressed, everything built from it is new too.
    fn decide_missed(&mut self, d: &DrvPath) {
        self.status.insert(d.clone(), Status::Held);
        if !self.drvs[d].is_fixed_output() {
            self.new.insert(d.clone());
        }
    }

    /// What `targets` may need as far as is known: each target, and the
    /// inputs of each that is to run or not decided yet; inputs first.
    fn region(&self, targets: &[DrvPath]) -> Vec<DrvPath> {
        let mut seen: BTreeSet<DrvPath> = BTreeSet::new();
        let mut todo = targets.to_vec();
        while let Some(d) = todo.pop() {
            if !seen.insert(d.clone()) {
                continue;
            }
            if matches!(self.status[&d], Status::Unknown | Status::Held) {
                todo.extend(self.drvs[&d].input_drvs.keys().cloned());
            }
        }
        let mut region: Vec<DrvPath> = seen.into_iter().collect();
        region.sort_by_key(|d| self.order[d]);
        region
    }

    /// Asks about the references of cached paths that are neither valid nor
    /// known to a cache, until there are none, so `substitute` has every
    /// path's closure at hand. A reference a cache lacks is left for
    /// `substitute` to report.
    fn close_references<Q: Lookup>(&mut self, q: &mut Q) -> Planned<(), Q::Error> {
        let mut asked: BTreeSet<StorePath> = BTreeSet::new();
        loop {
            let ask: Vec<StorePath> = self
                .cached
                .values()
                .flat_map(|s| s.references.iter())
                .filter(|r| !self.valid.contains(*r) && !self.cached.contains_key(*r) && !asked.contains(*r))
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if ask.is_empty() {
                return Ok(());
            }
            asked.extend(ask.iter().cloned());
            let valid = q.valid(&ask).map_err(PlanError::Query)?;
            let missing: Vec<StorePath> = ask.into_iter().filter(|r| !valid.contains(r)).collect();
            self.valid.extend(valid);
            let found = q.substitutable(&missing).map_err(PlanError::Query)?;
            self.cached.extend(found);
        }
    }

    /// The jobs `outs` of `d` need, made now if they were not. `d` was
    /// resolved.
    fn want_outputs<Q: Lookup>(
        &mut self,
        d: &DrvPath,
        outs: &BTreeSet<OutputName>,
        q: &mut Q,
    ) -> Planned<Vec<NodeId>, Q::Error> {
        // A derivation was decided on all its outputs, a consumer wants
        // some: if those are valid, a build started on a bet is not needed
        // for them, and is dropped at the end unless something else is.
        let valid = outs
            .iter()
            .all(|o| self.drvs[d].outputs.path(o).is_some_and(|p| self.valid.contains(p)));
        if valid {
            return Ok(Vec::new());
        }
        match self.status[d] {
            Status::Valid => Ok(Vec::new()),
            Status::Unknown => unreachable!("{d} is wanted before it was resolved"),
            Status::Run(id) => Ok(vec![id]),
            Status::Held => Ok(vec![self.run(d, q)?]),
            Status::Cached => {
                let mut ids = Vec::new();
                for o in outs {
                    let p = self.drvs[d]
                        .outputs
                        .path(o)
                        .ok_or_else(|| PlanError::NoSuchOutput(d.clone(), o.clone()))?
                        .clone();
                    if !self.valid.contains(&p) {
                        ids.push(self.substitute(&p, q)?);
                    }
                }
                Ok(ids)
            }
        }
    }

    /// A fetch or build of `d`, after whatever its inputs need. `d` and its
    /// inputs were resolved.
    fn run<Q: Lookup>(&mut self, d: &DrvPath, q: &mut Q) -> Planned<NodeId, Q::Error> {
        let inputs: Vec<(DrvPath, BTreeSet<OutputName>)> = self.drvs[d]
            .input_drvs
            .iter()
            .map(|(i, o)| (i.clone(), o.clone()))
            .collect();
        let mut deps = Vec::new();
        for (i, outs) in &inputs {
            deps.extend(self.want_outputs(i, outs, q)?);
        }
        deps.sort_unstable();
        deps.dedup();
        let drv = &self.drvs[d];
        let wanted = drv.outputs.names();
        let class = if drv.is_fixed_output() {
            Class::Fetch {
                drv: d.clone(),
                wanted,
            }
        } else {
            Class::Build {
                drv: d.clone(),
                wanted,
            }
        };
        let id = self.plan.append(Node::run(class, drv, deps));
        self.status.insert(d.clone(), Status::Run(id));
        Ok(id)
    }

    /// The substitute of `p`, after those of its references the store
    /// lacks, as `plan::plan` closes them. `resolve` asked about them.
    fn substitute<Q: Lookup>(&mut self, p: &StorePath, _q: &mut Q) -> Planned<NodeId, Q::Error> {
        if let Some(&id) = self.sub_node.get(p) {
            return Ok(id);
        }
        let mut need: BTreeSet<StorePath> = BTreeSet::from([p.clone()]);
        let mut frontier = vec![p.clone()];
        while let Some(x) = frontier.pop() {
            for r in &self.cached[&x].references {
                if *r == x || self.valid.contains(r) || self.sub_node.contains_key(r) || need.contains(r) {
                    continue;
                }
                if !self.cached.contains_key(r) {
                    return Err(PlanError::BrokenClosure {
                        path: x.clone(),
                        missing: r.clone(),
                    });
                }
                need.insert(r.clone());
                frontier.push(r.clone());
            }
        }
        // references first, so each node's deps are already in the plan
        let mut order: Vec<StorePath> = Vec::with_capacity(need.len());
        let mut placed: BTreeSet<&StorePath> = BTreeSet::new();
        for start in &need {
            let mut stack = vec![(start, false)];
            while let Some((x, refs_placed)) = stack.pop() {
                if placed.contains(x) {
                    continue;
                }
                if refs_placed {
                    placed.insert(x);
                    order.push(x.clone());
                    continue;
                }
                stack.push((x, true));
                for r in &self.cached[x].references {
                    if let Some(r) = need.get(r)
                        && r != x
                        && !placed.contains(r)
                    {
                        stack.push((r, false));
                    }
                }
            }
        }
        for x in order {
            let s = &self.cached[&x];
            let deps: Vec<NodeId> = s
                .references
                .iter()
                .filter(|r| **r != x)
                .filter_map(|r| self.sub_node.get(r).copied())
                .collect();
            let id = self.plan.append(Node::substitute(&x, s, deps));
            self.sub_node.insert(x, id);
        }
        Ok(self.sub_node[p])
    }

    /// Every job no root needs. Only meaningful once every root is named.
    pub fn unwanted(&self) -> Vec<NodeId> {
        let mut needed = vec![false; self.plan.nodes.len()];
        let mut todo = self.roots.clone();
        while let Some(n) = todo.pop() {
            if !needed[n.ix()] {
                needed[n.ix()] = true;
                todo.extend(self.plan.node(n).deps.iter().copied());
            }
        }
        (0..self.plan.nodes.len())
            .filter(|&i| !needed[i])
            .map(|i| NodeId(i as u32))
            .collect()
    }

    /// What was planned since the last call.
    pub fn take(&mut self) -> Growth {
        let first = self.sent_nodes as u32;
        let nodes = self.plan.nodes[self.sent_nodes..].to_vec();
        self.sent_nodes = self.plan.nodes.len();
        let root_outputs = self.plan.root_outputs[self.sent_roots..].to_vec();
        self.sent_roots = self.plan.root_outputs.len();
        Growth {
            first,
            nodes,
            drvs: std::mem::take(&mut self.new_drvs),
            root_outputs,
            last: None,
        }
    }
}

/// What the feed leaves for the caller once the evaluation is over.
pub struct Fed {
    /// Attributes that failed to evaluate, and why the stream broke off if
    /// it did. Any of them fails the run.
    pub failures: Vec<String>,
    /// Holds a temp root at home on every path handed over, until dropped:
    /// the evaluator's own connection, which kept them, is gone.
    pub roots: Option<Connection>,
}

/// The most lines planned together: what had queued while the last batch
/// was planned.
const BATCH: usize = 4096;

/// Reads the evaluator's lines from `input` until `eof`, plans each batch
/// against `home` and sends what it added to the driver.
pub fn feed(
    lines: Lines,
    home: &Executor,
    caches: &crate::prefetch::Caches<'_>,
    t0: Instant,
    tx: Sender<Growth>,
) -> Fed {
    let mut q = FastQuery {
        daemon: Query(home),
        caches,
    };
    let mut planner = Planner::default();
    let mut fed = Fed {
        failures: Vec::new(),
        roots: None,
    };
    match home.checkout() {
        Ok(c) => fed.roots = Some(c),
        Err(e) => {
            fed.failures.push(format!("connecting home for temp roots: {e}"));
            let _ = tx.send(Growth {
                last: Some(Vec::new()),
                ..planner.take()
            });
            return fed;
        }
    }
    let mut busy = Duration::ZERO;
    let mut first_drv: Option<Duration> = None;
    loop {
        let (batch, closed) = next_batch(&lines.0);
        let t = Instant::now();
        let mut ended = false;
        let mut broken = closed;
        if let Err(e) = plan_batch(&batch, &mut planner, &mut q, &mut fed.failures, &mut ended) {
            broken = Some(e);
        }
        if first_drv.is_none() && !planner.known().is_empty() {
            first_drv = Some(t0.elapsed());
        }
        let mut g = planner.take();
        if let Some(why) = &broken {
            fed.failures.push(why.clone());
            g.last = Some((0..planner.plan().nodes.len() as u32).map(NodeId).collect());
        } else if ended {
            g.last = Some(planner.unwanted());
        }
        if let Some(c) = &mut fed.roots
            && let Err(e) = c.add_temp_roots(&keep(&g))
        {
            fed.failures.push(format!("temp roots at home: {e}"));
            g.last = Some((0..planner.plan().nodes.len() as u32).map(NodeId).collect());
        }
        busy += t.elapsed();
        let last = g.last.clone();
        if tx.send(g).is_err() {
            // the driver is gone; nothing to plan for
            return fed;
        }
        if let Some(unwanted) = last {
            let c = planner.counts();
            eprintln!(
                "[{:7.1}s] evaluation {}: {} derivations handed over, the first at {:.1}s \
                 ({} valid, {} never asked about, {} cached, {} held, {} run); {} roots; \
                 {} of {} planned jobs not needed; planning took {:.1}s, {:.2}s of it after the last line",
                t0.elapsed().as_secs_f64(),
                if broken.is_some() { "broke off" } else { "over" },
                planner.known().len(),
                first_drv.unwrap_or_default().as_secs_f64(),
                c.valid,
                c.unknown,
                c.cached,
                c.held,
                c.run,
                planner.roots.len(),
                unwanted.len(),
                planner.plan().nodes.len(),
                busy.as_secs_f64(),
                t.elapsed().as_secs_f64(),
            );
            return fed;
        }
    }
}

/// The evaluator's lines, read on a thread of their own from the moment
/// the process starts (`Lines::read`).
pub struct Lines(Receiver<Line>);

impl Lines {
    /// Starts reading `input` now. The caller does this before anything
    /// else: describing the executors takes most of a second, and an
    /// evaluator whose pipe nobody reads stops at 64 KiB.
    pub fn read(input: impl Read + Send + 'static) -> Lines {
        let (tx, rx) = channel::<Line>();
        std::thread::spawn(move || read_lines(input, &tx));
        Lines(rx)
    }
}

/// What the reader passes on: a line understood, or why the input ended
/// without `eof`.
enum Line {
    Msg(Msg),
    Broken(String),
}

/// Reads the evaluator's lines as fast as they come and passes them on,
/// until `eof` or the end. On a thread of its own: when the planner read
/// the pipe itself, it stopped reading while it asked the caches, the pipe
/// filled, and the evaluator's feed waited on it (iets' `eof` came at 5.3 s
/// after an evaluation of 1.2 s).
fn read_lines(input: impl Read, tx: &Sender<Line>) {
    let mut input = BufReader::new(input);
    let mut line = String::new();
    // nix-eval-jobs has no `eof`: its output ending is its evaluation ending
    let mut eval_jobs = false;
    loop {
        line.clear();
        let broken = match input.read_line(&mut line) {
            Ok(0) if eval_jobs => {
                let _ = tx.send(Line::Msg(Msg::Eof));
                return;
            }
            Ok(0) => "the evaluator stopped without {\"eof\": true}".to_string(),
            Err(e) => format!("reading from the evaluator: {e}"),
            Ok(_) => match Msg::parse(&line) {
                Ok(Some(m @ (Msg::Want(..) | Msg::Failed(_)))) if is_eval_jobs_line(&line) => {
                    eval_jobs = true;
                    if tx.send(Line::Msg(m)).is_err() {
                        return;
                    }
                    continue;
                }
                Ok(Some(Msg::Eof)) => {
                    let _ = tx.send(Line::Msg(Msg::Eof));
                    return;
                }
                Ok(Some(m)) => {
                    if tx.send(Line::Msg(m)).is_err() {
                        return;
                    }
                    continue;
                }
                Ok(None) => continue,
                Err(e) => format!("from the evaluator: {e}"),
            },
        };
        let _ = tx.send(Line::Broken(broken));
        return;
    }
}

/// A nix-eval-jobs line: it names the attribute it evaluated.
fn is_eval_jobs_line(line: &str) -> bool {
    serde_json::from_str::<Value>(line.trim()).is_ok_and(|v| v.get("attr").is_some())
}

/// One line, waited for, then whatever came since, up to `BATCH`. The
/// second is `Some` when the input ended without `eof`.
fn next_batch(rx: &Receiver<Line>) -> (Vec<Msg>, Option<String>) {
    let mut batch = Vec::new();
    let mut next = rx.recv().map_err(|_| ());
    loop {
        match next {
            Ok(Line::Msg(Msg::Eof)) => {
                batch.push(Msg::Eof);
                return (batch, None);
            }
            Ok(Line::Msg(m)) => batch.push(m),
            Ok(Line::Broken(why)) => return (batch, Some(why)),
            Err(()) => return (batch, Some("the evaluator's reader stopped".into())),
        }
        if batch.len() >= BATCH {
            return (batch, None);
        }
        next = match rx.try_recv() {
            Ok(l) => Ok(l),
            Err(_) => return (batch, None),
        };
    }
}

fn plan_batch<Q: Lookup>(
    batch: &[Msg],
    planner: &mut Planner,
    q: &mut Q,
    failures: &mut Vec<String>,
    ended: &mut bool,
) -> std::result::Result<(), String> {
    let named: Vec<DrvPath> = batch
        .iter()
        .filter_map(|m| match m {
            Msg::Drv(d) | Msg::Want(d, _) => Some(d.clone()),
            Msg::Failed(_) | Msg::Eof => None,
        })
        .collect();
    let new = crate::store::load_more(&named, planner.known()).map_err(|e| e.to_string())?;
    planner.add(new, q).map_err(|e| e.to_string())?;
    for m in batch {
        match m {
            Msg::Drv(_) => {}
            Msg::Want(d, w) => planner.want(d, w, q).map_err(|e| e.to_string())?,
            Msg::Failed(why) => {
                eprintln!("triskaidekaphile: evaluating {why}");
                failures.push(format!("evaluating {why}"));
            }
            Msg::Eof => *ended = true,
        }
    }
    Ok(())
}

/// The paths a growth adds that a garbage collection must not take: the
/// `.drv` files, their outputs, and what is substituted.
fn keep(g: &Growth) -> Vec<StorePath> {
    let mut keep: Vec<StorePath> = Vec::new();
    for (p, d) in &g.drvs {
        keep.push(p.path().clone());
        keep.extend(d.outputs.names().iter().filter_map(|o| d.outputs.path(o).cloned()));
    }
    for n in &g.nodes {
        if let Class::Substitute { path, .. } = &n.class {
            keep.push(path.clone());
        }
    }
    keep
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::tests::{FakeStore, Graph};

    /// `g`'s derivations in the order they were made, which is inputs first.
    fn in_order(g: &Graph, ds: &[&DrvPath]) -> Vec<(DrvPath, Derivation)> {
        ds.iter().map(|d| ((*d).clone(), g.drvs[*d].clone())).collect()
    }

    fn label(p: &Plan, name: &str) -> Option<&'static str> {
        p.nodes
            .iter()
            .find(|n| n.class.name() == name)
            .map(|n| n.class.label())
    }

    #[test]
    fn reads_the_protocol_and_nix_eval_jobs_lines() {
        let d = "/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-hello-2.12.drv";
        let drv = DrvPath::parse(d).unwrap();
        assert_eq!(Msg::parse(&format!("{{\"drv\":\"{d}\"}}")), Ok(Some(Msg::Drv(drv.clone()))));
        assert_eq!(
            Msg::parse(&format!("{{\"want\":\"{d}\",\"outputs\":[\"out\",\"man\"]}}")),
            Ok(Some(Msg::Want(
                drv.clone(),
                Wanted::These(BTreeSet::from([OutputName::out(), OutputName::new("man").unwrap()]))
            )))
        );
        assert_eq!(
            Msg::parse(&format!("{{\"want\":\"{d}\"}}")),
            Ok(Some(Msg::Want(drv.clone(), Wanted::All)))
        );
        assert_eq!(
            Msg::parse(&format!("{{\"attr\":\"hello\",\"drvPath\":\"{d}\",\"outputs\":{{}}}}")),
            Ok(Some(Msg::Want(drv, Wanted::All)))
        );
        assert_eq!(Msg::parse("{\"eof\":true}"), Ok(Some(Msg::Eof)));
        assert_eq!(Msg::parse("  "), Ok(None));
        assert!(matches!(
            Msg::parse("{\"attr\":\"x\",\"error\":\"boom\"}"),
            Ok(Some(Msg::Failed(why))) if why == "x: boom"
        ));
        assert!(Msg::parse(&format!("{{\"want\":\"{d}\",\"outputs\":[]}}")).is_err());
        assert!(Msg::parse("{\"eof\":false}").is_err());
        assert!(Msg::parse("{\"drv\":\"/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-x\"}").is_err());
        assert!(Msg::parse("{\"whatever\":1}").is_err());
        assert!(Msg::parse("/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-x.drv").is_err());
    }

    /// A derivation Nix never substitutes (`writeText` and friends).
    fn local_only(g: &mut Graph, d: &DrvPath) {
        g.drvs.get_mut(d).unwrap().allow_substitutes = false;
    }

    /// The fake's memory: what it would answer for `remembered` paths.
    impl Lookup for FakeStore {
        fn remembered(&mut self, paths: &[StorePath]) -> BTreeMap<StorePath, Option<Substitutable>> {
            let heard: Vec<StorePath> = paths.iter().filter(|p| self.remembered.contains(*p)).cloned().collect();
            let mut out: BTreeMap<StorePath, Option<Substitutable>> =
                heard.iter().map(|p| (p.clone(), None)).collect();
            let asked = self.asked_substitutable.len();
            for (p, info) in self.substitutable(&heard).unwrap() {
                out.insert(p, Some(info));
            }
            // remembering is not asking
            self.asked_substitutable.truncate(asked);
            out
        }
    }

    #[test]
    fn what_is_built_from_a_new_library_is_asked_about_too() {
        // lib (salted) over forty cached dependencies, under two apps and a
        // system. Handed over before the caches were heard about, so nothing
        // was decided on arrival; by the time the root is wanted, the
        // dependencies are remembered.
        let mut g = Graph::default();
        let deps: Vec<DrvPath> = (0..40).map(|i| g.add(&format!("dep{i}"), false, &[])).collect();
        let lib = g.add("lib", false, &deps.iter().collect::<Vec<_>>());
        let app1 = g.add("app1", false, &[&lib, &deps[0]]);
        let app2 = g.add("app2", false, &[&lib]);
        let sys = g.add("system", false, &[&app1, &app2]);
        let mut s = FakeStore::default();
        let mut p = Planner::default();
        let mut all: Vec<&DrvPath> = deps.iter().collect();
        all.extend([&lib, &app1, &app2, &sys]);
        p.add(in_order(&g, &all), &mut s).unwrap();
        assert!(s.asked_substitutable.is_empty(), "cold: nothing asked on arrival");
        for d in &deps {
            s.substitutable.insert(g.out(d));
            s.remembered.insert(g.out(d));
        }
        p.want(&sys, &Wanted::All, &mut s).unwrap();
        let asked: BTreeSet<&str> = s.asked_substitutable.iter().map(|p| p.name()).collect();
        // the top and the bottom of the unknown first, then the apps: a miss
        // below says nothing about what a cache has above it
        assert_eq!(asked, BTreeSet::from(["app1", "app2", "lib", "system"]));
        assert_eq!(p.counts().run, 4);
        assert_eq!(label(p.plan(), "dep0"), Some("substitute"));
    }

    #[test]
    fn a_new_library_builds_while_the_evaluation_goes_on() {
        // ten dependencies the caches were heard to have, a library over
        // them nobody has heard of, and later an app over the library
        let mut g = Graph::default();
        let deps: Vec<DrvPath> = (0..10).map(|i| g.add(&format!("dep{i}"), false, &[])).collect();
        let lib = g.add("lib", false, &deps.iter().collect::<Vec<_>>());
        let app = g.add("app", false, &[&lib]);
        let mut s = FakeStore::default();
        for d in &deps {
            s.substitutable.insert(g.out(d));
            s.remembered.insert(g.out(d));
        }
        let mut p = Planner::default();
        let mut first: Vec<&DrvPath> = deps.iter().collect();
        first.push(&lib);
        p.add(in_order(&g, &first), &mut s).unwrap();
        assert_eq!(label(p.plan(), "lib"), Some("build"), "asked about at once, and built");
        assert_eq!(label(p.plan(), "dep0"), Some("substitute"));
        p.add(in_order(&g, &[&app]), &mut s).unwrap();
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert_eq!(label(p.plan(), "app"), Some("build"), "no cache has it either");
    }

    #[test]
    fn a_cached_package_over_an_input_no_cache_has_is_substituted() {
        // a setup hook (allowSubstitutes = false) or a build-time input CI
        // never pushed: missing from every cache, and the package built
        // over it is there all the same
        let mut g = Graph::default();
        let hook = g.add("hook", false, &[]);
        let app = g.add("app", false, &[&hook]);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&app));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&hook, &app]), &mut s).unwrap();
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert_eq!(label(p.plan(), "app"), Some("substitute"));
    }

    #[test]
    fn with_the_caches_cold_nothing_is_taken_for_new() {
        let mut g = Graph::default();
        let dep = g.add("dep", false, &[]);
        let lib = g.add("lib", false, &[&dep]);
        let mut s = FakeStore::default();
        s.valid.insert(g.out(&dep));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&dep, &lib]), &mut s).unwrap();
        assert!(p.plan().nodes.is_empty());
        assert!(s.asked_substitutable.is_empty());
    }

    #[test]
    fn a_cached_answer_heard_before_is_not_asked_again() {
        let mut g = Graph::default();
        let cc = g.add("cc", false, &[]);
        let app = g.add("app", false, &[&cc]);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&app));
        s.remembered.insert(g.out(&app));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&cc, &app]), &mut s).unwrap();
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert!(s.asked_substitutable.is_empty());
        assert_eq!(label(p.plan(), "app"), Some("substitute"));
    }

    #[test]
    fn a_new_fetch_does_not_make_its_consumer_new() {
        // a source tarball at a new URL: its output path is its hash, so
        // the build over it may still be cached
        let mut g = Graph::default();
        let src = g.add("src.tar.gz", true, &[]);
        let app = g.add("app", false, &[&src]);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&app));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&src, &app]), &mut s).unwrap();
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert_eq!(label(p.plan(), "app"), Some("substitute"));
        assert_eq!(label(p.plan(), "src.tar.gz"), None);
    }

    #[test]
    fn what_nix_never_substitutes_builds_before_the_roots_are_known() {
        // a config file built from a cached package, and a new package
        // nothing has asked for yet
        let mut g = Graph::default();
        let cc = g.add("cc", false, &[]);
        let conf = g.add("etc-conf", false, &[&cc]);
        let lib = g.add("lib", false, &[&cc]);
        local_only(&mut g, &conf);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&cc));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&cc, &conf, &lib]), &mut s).unwrap();
        assert_eq!(label(p.plan(), "etc-conf"), Some("build"));
        assert_eq!(label(p.plan(), "cc"), Some("substitute"));
        assert_eq!(label(p.plan(), "lib"), None, "not asked about until wanted");
        assert_eq!(p.counts(), Counts { valid: 0, unknown: 1, cached: 1, held: 0, run: 1 });
        assert!(
            !s.asked_substitutable.contains(&g.out(&lib)),
            "the caches are asked only about what is wanted"
        );
    }

    #[test]
    fn what_only_a_cached_path_needs_is_never_asked_about() {
        // the bootstrap chain under a cached gcc, and an app built with it
        let mut g = Graph::default();
        let boot = g.add("bootstrap", false, &[]);
        let gcc = g.add("gcc", false, &[&boot]);
        let app = g.add("app", false, &[&gcc]);
        let mut s = FakeStore::default();
        s.substitutable.extend([g.out(&gcc), g.out(&boot)]);
        let mut p = Planner::default();
        p.add(in_order(&g, &[&boot, &gcc, &app]), &mut s).unwrap();
        assert!(p.plan().nodes.is_empty(), "nothing is wanted yet");
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert_eq!(label(p.plan(), "app"), Some("build"));
        assert_eq!(label(p.plan(), "gcc"), Some("substitute"));
        assert_eq!(label(p.plan(), "bootstrap"), None);
        assert!(!s.asked_substitutable.contains(&g.out(&boot)));
    }

    #[test]
    fn a_wanted_fetch_runs_and_a_root_in_a_cache_is_substituted() {
        let mut g = Graph::default();
        let src = g.add("src.tar.gz", true, &[]);
        let app = g.add("app", false, &[&src]);
        let doc = g.add("doc", false, &[]);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&doc));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&src, &app, &doc]), &mut s).unwrap();
        assert!(p.plan().nodes.is_empty());
        p.want(&doc, &Wanted::All, &mut s).unwrap();
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert_eq!(label(p.plan(), "src.tar.gz"), Some("fetch"));
        assert_eq!(label(p.plan(), "app"), Some("build"));
        assert_eq!(label(p.plan(), "doc"), Some("substitute"));
        assert!(p.unwanted().is_empty());
        assert_eq!(p.plan().root_outputs, [g.out(&doc), g.out(&app)]);
    }

    #[test]
    fn a_bet_no_root_needs_is_unwanted_at_the_end() {
        // two local-only builds start at once; only one becomes a root
        let mut g = Graph::default();
        let a = g.add("a", false, &[]);
        let b = g.add("b", false, &[]);
        local_only(&mut g, &a);
        local_only(&mut g, &b);
        let mut s = FakeStore::default();
        let mut p = Planner::default();
        p.add(in_order(&g, &[&a, &b]), &mut s).unwrap();
        assert_eq!(p.plan().nodes.len(), 2);
        p.want(&a, &Wanted::All, &mut s).unwrap();
        let unwanted: Vec<&str> = p
            .unwanted()
            .iter()
            .map(|n| p.plan().node(*n).class.name())
            .collect();
        assert_eq!(unwanted, ["b"]);
    }

    #[test]
    fn a_bet_on_an_output_nobody_wants_is_dropped() {
        // lib's out is valid, its dev is not; app wants only out
        let mut g = Graph::default();
        let lib = g.add("lib", false, &[]);
        let app = g.add("app", false, &[&lib]);
        local_only(&mut g, &lib);
        let dev = StorePath::parse(&format!("{}-dev", g.out(&lib))).unwrap();
        if let crate::store::drv::Outputs::InputAddressed(m) = &mut g.drvs.get_mut(&lib).unwrap().outputs {
            m.insert(OutputName::new("dev").unwrap(), dev);
        }
        let mut s = FakeStore::default();
        s.valid.insert(g.out(&lib));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&lib, &app]), &mut s).unwrap();
        assert_eq!(label(p.plan(), "lib"), Some("build"), "dev is missing: a bet");
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert_eq!(label(p.plan(), "app"), Some("build"));
        let unwanted: Vec<&str> = p
            .unwanted()
            .iter()
            .map(|n| p.plan().node(*n).class.name())
            .collect();
        assert_eq!(unwanted, ["lib"]);
    }

    #[test]
    fn a_new_chain_is_found_from_the_root_down_in_one_query_a_level() {
        // root <- mid <- leaf, none cached: three levels, three queries
        let mut g = Graph::default();
        let leaf = g.add("leaf", false, &[]);
        let mid = g.add("mid", false, &[&leaf]);
        let root = g.add("root", false, &[&mid]);
        let mut s = FakeStore::default();
        let mut p = Planner::default();
        p.add(in_order(&g, &[&leaf, &mid, &root]), &mut s).unwrap();
        p.want(&root, &Wanted::All, &mut s).unwrap();
        let names: Vec<&str> = p.plan().nodes.iter().map(|n| n.class.name()).collect();
        assert_eq!(names, ["leaf", "mid", "root"], "inputs first");
        assert_eq!(p.counts().run, 3);
    }

    #[test]
    fn substitutes_bring_their_missing_references_once() {
        // two builds use gcc, which refers to glibc; both cached
        let mut g = Graph::default();
        let glibc = g.add("glibc", false, &[]);
        let gcc = g.add("gcc", false, &[&glibc]);
        let a = g.add("a", false, &[&gcc]);
        let b = g.add("b", false, &[&gcc]);
        let mut s = FakeStore::default();
        s.substitutable.extend([g.out(&gcc), g.out(&glibc)]);
        s.references.insert(g.out(&gcc), vec![g.out(&gcc), g.out(&glibc)]);
        let mut p = Planner::default();
        p.add(in_order(&g, &[&glibc, &gcc, &a, &b]), &mut s).unwrap();
        p.want(&a, &Wanted::All, &mut s).unwrap();
        let first = p.take();
        p.want(&b, &Wanted::All, &mut s).unwrap();
        let second = p.take();
        let names = |g: &Growth| g.nodes.iter().map(|n| n.class.name().to_string()).collect::<Vec<_>>();
        assert_eq!(names(&first), ["glibc", "gcc", "a"], "references first");
        assert_eq!(names(&second), ["b"]);
        assert_eq!(second.first, 3);
        assert_eq!(first.nodes[1].deps, [NodeId(0)]);
        assert_eq!(second.nodes[0].deps, [NodeId(1)]);
    }

    #[test]
    fn a_growth_applied_in_order_rebuilds_the_planners_plan() {
        let mut g = Graph::default();
        let cc = g.add("cc", false, &[]);
        let conf = g.add("conf", false, &[&cc]);
        let app = g.add("app", false, &[&conf, &cc]);
        local_only(&mut g, &conf);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&cc));
        let mut p = Planner::default();
        let mut mirror = Plan::default();
        let mut apply = |p: &mut Planner| {
            let gr = p.take();
            assert_eq!(gr.first as usize, mirror.nodes.len());
            for n in gr.nodes {
                mirror.append(n);
            }
        };
        p.add(in_order(&g, &[&cc, &conf]), &mut s).unwrap();
        apply(&mut p);
        p.add(in_order(&g, &[&app]), &mut s).unwrap();
        p.want(&app, &Wanted::All, &mut s).unwrap();
        apply(&mut p);
        let shape = |p: &Plan| {
            p.nodes
                .iter()
                .map(|n| (n.class.name().to_string(), n.deps.clone(), n.dependents.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(shape(&mirror), shape(p.plan()));
        assert_eq!(mirror.nodes.len(), 3);
    }

    #[test]
    fn a_hole_in_a_cache_is_an_error() {
        let mut g = Graph::default();
        let glibc = g.add("glibc", false, &[]);
        let gcc = g.add("gcc", false, &[&glibc]);
        let app = g.add("app", false, &[&gcc]);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&gcc));
        s.references.insert(g.out(&gcc), vec![g.out(&glibc)]);
        let mut p = Planner::default();
        // a cache with gcc but not glibc, which gcc refers to
        p.add(in_order(&g, &[&glibc, &gcc, &app]), &mut s).unwrap();
        let e = p.want(&app, &Wanted::All, &mut s);
        assert!(matches!(e, Err(PlanError::BrokenClosure { .. })), "{:?}", e.err().map(|e| e.to_string()));
    }

    #[test]
    fn a_batch_ends_at_eof_or_when_nothing_more_has_come() {
        let d = "/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-hello-2.12.drv";
        let text = format!("{{\"drv\":\"{d}\"}}\n\n{{\"want\":\"{d}\"}}\n{{\"eof\":true}}\n{{\"drv\":\"{d}\"}}\n");
        let (tx, rx) = channel();
        read_lines(text.as_bytes(), &tx);
        let (batch, broken) = next_batch(&rx);
        assert_eq!(batch.len(), 3, "the line after eof is not read");
        assert_eq!(batch[2], Msg::Eof);
        assert_eq!(broken, None);

        let one = format!("{{\"drv\":\"{d}\"}}\n");
        let (tx, rx) = channel();
        read_lines(one.as_bytes(), &tx);
        let (batch, broken) = next_batch(&rx);
        assert_eq!(batch.len(), 1);
        assert!(broken.is_some(), "closed without eof");

        let (tx, rx) = channel();
        read_lines("{\"whatever\":1}\n".as_bytes(), &tx);
        let (batch, broken) = next_batch(&rx);
        assert!(batch.is_empty());
        assert!(broken.unwrap().contains("not a message"));
    }

    #[test]
    fn nix_eval_jobs_output_ends_where_its_evaluation_does() {
        let d = "/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-hello-2.12.drv";
        let text = format!("{{\"attr\":\"hello\",\"drvPath\":\"{d}\"}}\n{{\"attr\":\"bad\",\"error\":\"no\"}}\n");
        let (tx, rx) = channel();
        read_lines(text.as_bytes(), &tx);
        let (batch, broken) = next_batch(&rx);
        assert_eq!(batch.last(), Some(&Msg::Eof));
        assert_eq!(broken, None, "nix-eval-jobs sends no eof");
    }
}
