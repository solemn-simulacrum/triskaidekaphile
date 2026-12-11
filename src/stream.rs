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
    ///
    /// `{"drv": PATH, "aterm": TEXT}` carries the derivation itself, so it
    /// is parsed from the line and not read back from the store: an
    /// evaluator has it in memory, and reading 34,098 files took 11 to 29 s
    /// of a five-host deploy's plan.
    Drv {
        path: DrvPath,
        aterm: Option<String>,
    },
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
        let obj = v
            .as_object()
            .ok_or_else(|| format!("not an object: {line}"))?;
        let drv = |key: &str| -> Result<DrvPath, String> {
            let s = obj[key]
                .as_str()
                .ok_or_else(|| format!("\"{key}\" is not a string: {line}"))?;
            DrvPath::parse(s).map_err(|e| format!("{e}: {line}"))
        };
        if obj.contains_key("drv") {
            let aterm = match obj.get("aterm") {
                None | Some(Value::Null) => None,
                Some(Value::String(t)) => Some(t.clone()),
                Some(_) => return Err(format!("\"aterm\" is not a string: {line}")),
            };
            return Ok(Some(Msg::Drv {
                path: drv("drv")?,
                aterm,
            }));
        }
        if obj.contains_key("want") {
            let wanted = match obj.get("outputs") {
                None | Some(Value::Null) => Wanted::All,
                Some(Value::Array(names)) => {
                    let names = names
                        .iter()
                        .map(|o| {
                            let s = o
                                .as_str()
                                .ok_or_else(|| format!("an output is not a string: {line}"))?;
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
/// Nothing is planned until a root wants it. Two earlier versions bet:
/// the first asked the caches about every derivation as it came and built
/// what none had (3,419 of nixos-server's 3,838 derivations are cached
/// build-time tail; asking took 11 s against a 1.2 s evaluation), the
/// second built every `allowSubstitutes = false` derivation at once. On a
/// deploy CI had already built (`bench/update.sh`, five hosts), that was
/// 1,372 builds and 3,300 planned jobs no root needed: the toplevels are
/// cached whole. What arrives is read, checked against the home store and
/// matched with what the caches were heard to have; a root, when it comes,
/// is resolved from there down, a cache query a level, as `plan::plan`
/// does.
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
    /// Each derivation's place in the order it came, inputs first.
    order: BTreeMap<DrvPath, usize>,
    /// How much of `plan` `take` handed out.
    sent_nodes: usize,
    sent_roots: usize,
    new_drvs: Vec<(DrvPath, Derivation)>,
}

type Planned<T, E> = std::result::Result<T, PlanError<E>>;

/// A store query that also knows what the caches said before, without
/// asking them again.
pub trait Lookup: StoreQuery {
    /// The paths of `paths` a cache was heard to have before. Only hits: a
    /// miss heard an hour ago is not trusted, since CI pushes a deploy's
    /// systems while they are being evaluated.
    fn remembered(&mut self, paths: &[StorePath]) -> BTreeMap<StorePath, Substitutable>;
}

impl Lookup for FastQuery<'_, '_> {
    fn remembered(&mut self, paths: &[StorePath]) -> BTreeMap<StorePath, Substitutable> {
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
    /// the home store is asked, and what the caches were heard to have is
    /// taken as decided; nothing is planned.
    pub fn add<Q: Lookup>(
        &mut self,
        new: Vec<(DrvPath, Derivation)>,
        q: &mut Q,
    ) -> Planned<(), Q::Error> {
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
        let mut batch = Vec::with_capacity(new.len());
        for (p, d) in new {
            batch.push(p.clone());
            self.new_drvs.push((p.clone(), d.clone()));
            let status = if self.missing(&d).next().is_none() {
                Status::Valid
            } else if !d.allow_substitutes {
                // Nix never substitutes it: no cache need be asked
                Status::Held
            } else {
                Status::Unknown
            };
            self.drvs.insert(p.clone(), d);
            self.order.insert(p.clone(), self.order.len());
            self.status.insert(p, status);
        }
        self.recall(&batch, q);
        Ok(())
    }

    /// Decides what of `batch` the caches were heard to have, asking
    /// nobody, so a root resolves faster when it comes.
    fn recall<Q: Lookup>(&mut self, batch: &[DrvPath], q: &mut Q) {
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
            return;
        }
        let heard = q.remembered(&paths);
        for d in &unknown {
            let missing: Vec<StorePath> = self.missing(&self.drvs[d]).cloned().collect();
            if missing.iter().all(|p| heard.contains_key(p)) {
                for p in missing {
                    let info = heard[&p].clone();
                    self.cached.insert(p, info);
                }
                self.status.insert(d.clone(), Status::Cached);
            }
        }
    }

    /// A root: its outputs are to end up home. `d` was added.
    pub fn want<Q: Lookup>(
        &mut self,
        d: &DrvPath,
        wanted: &Wanted,
        q: &mut Q,
    ) -> Planned<(), Q::Error> {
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
            // iets' eval-jobs names each root twice, as a `want` and as
            // its nix-eval-jobs line
            if !self.plan.root_outputs.contains(p) {
                self.plan.root_outputs.push(p.clone());
            }
        }
        Ok(())
    }

    /// Decides every `Unknown` derivation that `targets` may need: the
    /// targets, and the inputs of each that is to run or not decided yet,
    /// a level at a time from the top, as `plan::plan` does. What the
    /// caches were heard to have is taken without asking.
    ///
    /// It infers nothing from a miss. An earlier version took a derivation
    /// over an input no cache has for new, and asked from the bottom up to
    /// find such inputs early; but a miss is not "nobody built it".
    /// Derivations that never substitute (`allowSubstitutes = false`: setup
    /// hooks, `writeText`, config files) miss everywhere, and CI pushes
    /// runtime closures, not build-time inputs, so a package can be cached
    /// over an input that is not. On the update of five NixOS hosts
    /// (`bench/update.sh`) that inference planned 1,389 builds where Nix's
    /// dry run had 189, harfbuzz and gettext among them.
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
            for d in &region {
                if self.status[d] != Status::Unknown {
                    continue;
                }
                let missing: Vec<StorePath> = self.missing(&self.drvs[d]).cloned().collect();
                if missing
                    .iter()
                    .all(|p| self.cached.contains_key(p) || heard.contains_key(p))
                {
                    for p in missing {
                        if let Some(info) = heard.get(&p) {
                            self.cached.insert(p, info.clone());
                        }
                    }
                    self.status.insert(d.clone(), Status::Cached);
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
            let top: Vec<DrvPath> = unknown
                .iter()
                .filter(|d| !consumed.contains(*d))
                .map(|d| (*d).clone())
                .collect();
            let ask: Vec<StorePath> = top
                .iter()
                .flat_map(|d| self.missing(&self.drvs[d]).cloned().collect::<Vec<_>>())
                .collect();
            let found = q.substitutable(&ask).map_err(PlanError::Query)?;
            self.cached.extend(found);
            for d in &top {
                let cached = self
                    .missing(&self.drvs[d])
                    .all(|p| self.cached.contains_key(p));
                // no cache has it: it runs once wanted
                self.status.insert(
                    d.clone(),
                    if cached { Status::Cached } else { Status::Held },
                );
            }
        }
        self.close_references(q)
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
                .filter(|r| {
                    !self.valid.contains(*r) && !self.cached.contains_key(*r) && !asked.contains(*r)
                })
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
        let valid = outs.iter().all(|o| {
            self.drvs[d]
                .outputs
                .path(o)
                .is_some_and(|p| self.valid.contains(p))
        });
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
                if *r == x
                    || self.valid.contains(r)
                    || self.sub_node.contains_key(r)
                    || need.contains(r)
                {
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
            fed.failures
                .push(format!("connecting home for temp roots: {e}"));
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
            // An evaluation over with nothing to build is never what was
            // asked for. iets' eval-jobs, feeding with every attribute
            // failed, sends no error line down the feed, only `eof`, and
            // the run ended "0 jobs, 0 failed" with success: a deploy that
            // did nothing and said it was fine (update-6 r3).
            // what the evaluator named, not what is left to run: a root
            // already built plans no node (the second deploy of a config)
            if planner.plan().root_outputs.is_empty() {
                fed.failures
                    .push("the evaluator named no roots: nothing was evaluated to build".into());
            }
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
                 ({} valid, {} never asked about, {} cached, {} held, {} run); {} root outputs; \
                 {} of {} planned jobs not needed; planning took {:.1}s, {:.2}s of it after the last line",
                t0.elapsed().as_secs_f64(),
                if broken.is_some() {
                    "broke off"
                } else {
                    "over"
                },
                planner.known().len(),
                first_drv.unwrap_or_default().as_secs_f64(),
                c.valid,
                c.unknown,
                c.cached,
                c.held,
                c.run,
                planner.plan().root_outputs.len(),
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
            Msg::Drv { path, .. } | Msg::Want(path, _) => Some(path.clone()),
            Msg::Failed(_) | Msg::Eof => None,
        })
        .collect();
    let given: BTreeMap<DrvPath, String> = batch
        .iter()
        .filter_map(|m| match m {
            Msg::Drv {
                path,
                aterm: Some(text),
            } => Some((path.clone(), text.clone())),
            _ => None,
        })
        .collect();
    let new =
        crate::store::load_with(&named, planner.known(), &given).map_err(|e| e.to_string())?;
    planner.add(new, q).map_err(|e| e.to_string())?;
    for m in batch {
        match m {
            Msg::Drv { .. } => {}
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
        keep.extend(
            d.outputs
                .names()
                .iter()
                .filter_map(|o| d.outputs.path(o).cloned()),
        );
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
        ds.iter()
            .map(|d| ((*d).clone(), g.drvs[*d].clone()))
            .collect()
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
        assert_eq!(
            Msg::parse(&format!("{{\"drv\":\"{d}\"}}")),
            Ok(Some(Msg::Drv {
                path: drv.clone(),
                aterm: None
            }))
        );
        assert_eq!(
            Msg::parse(&format!("{{\"drv\":\"{d}\",\"aterm\":\"Derive([])\"}}")),
            Ok(Some(Msg::Drv {
                path: drv.clone(),
                aterm: Some("Derive([])".into())
            }))
        );
        assert!(Msg::parse(&format!("{{\"drv\":\"{d}\",\"aterm\":1}}")).is_err());
        assert_eq!(
            Msg::parse(&format!(
                "{{\"want\":\"{d}\",\"outputs\":[\"out\",\"man\"]}}"
            )),
            Ok(Some(Msg::Want(
                drv.clone(),
                Wanted::These(BTreeSet::from([
                    OutputName::out(),
                    OutputName::new("man").unwrap()
                ]))
            )))
        );
        assert_eq!(
            Msg::parse(&format!("{{\"want\":\"{d}\"}}")),
            Ok(Some(Msg::Want(drv.clone(), Wanted::All)))
        );
        assert_eq!(
            Msg::parse(&format!(
                "{{\"attr\":\"hello\",\"drvPath\":\"{d}\",\"outputs\":{{}}}}"
            )),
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
        fn remembered(&mut self, paths: &[StorePath]) -> BTreeMap<StorePath, Substitutable> {
            let heard: Vec<StorePath> = paths
                .iter()
                .filter(|p| self.remembered.contains(*p))
                .cloned()
                .collect();
            let asked = self.asked_substitutable.len();
            let out = self.substitutable(&heard).unwrap();
            // remembering is not asking
            self.asked_substitutable.truncate(asked);
            out
        }
    }

    #[test]
    fn a_new_library_and_what_is_built_over_it_are_asked_about_from_the_top() {
        // lib (salted) over forty dependencies a cache was heard to have,
        // under two apps and a system: a miss below says nothing about what
        // a cache has above it, so each level is asked
        let mut g = Graph::default();
        let deps: Vec<DrvPath> = (0..40)
            .map(|i| g.add(&format!("dep{i}"), false, &[]))
            .collect();
        let lib = g.add("lib", false, &deps.iter().collect::<Vec<_>>());
        let app1 = g.add("app1", false, &[&lib, &deps[0]]);
        let app2 = g.add("app2", false, &[&lib]);
        let sys = g.add("system", false, &[&app1, &app2]);
        let mut s = FakeStore::default();
        for d in &deps {
            s.substitutable.insert(g.out(d));
            s.remembered.insert(g.out(d));
        }
        let mut p = Planner::default();
        let mut all: Vec<&DrvPath> = deps.iter().collect();
        all.extend([&lib, &app1, &app2, &sys]);
        p.add(in_order(&g, &all), &mut s).unwrap();
        assert!(
            s.asked_substitutable.is_empty(),
            "nothing is asked before a root"
        );
        assert!(p.plan().nodes.is_empty(), "and nothing planned");
        p.want(&sys, &Wanted::All, &mut s).unwrap();
        let asked: BTreeSet<&str> = s.asked_substitutable.iter().map(|p| p.name()).collect();
        assert_eq!(asked, BTreeSet::from(["app1", "app2", "lib", "system"]));
        assert_eq!(p.counts().run, 4);
        assert_eq!(label(p.plan(), "dep0"), Some("substitute"));
    }

    #[test]
    fn a_miss_heard_before_is_asked_again() {
        // the fake remembers app, but has it only now: as a deploy's
        // system is pushed by CI after an earlier run missed it
        let mut g = Graph::default();
        let app = g.add("app", false, &[]);
        let mut s = FakeStore::default();
        s.remembered.insert(g.out(&app));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&app]), &mut s).unwrap();
        s.substitutable.insert(g.out(&app));
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert_eq!(label(p.plan(), "app"), Some("substitute"));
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
    fn nothing_nix_never_substitutes_is_built_before_a_root_wants_it() {
        // five hosts' config files and setup hooks: a deploy CI built has
        // them all under cached toplevels
        let mut g = Graph::default();
        let conf = g.add("etc-conf", false, &[]);
        let sys = g.add("system", false, &[&conf]);
        local_only(&mut g, &conf);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&sys));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&conf, &sys]), &mut s).unwrap();
        assert!(p.plan().nodes.is_empty());
        p.want(&sys, &Wanted::All, &mut s).unwrap();
        assert_eq!(label(p.plan(), "system"), Some("substitute"));
        assert_eq!(label(p.plan(), "etc-conf"), None);
        assert!(p.unwanted().is_empty(), "the counts add up");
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
    fn what_nix_never_substitutes_is_built_once_wanted_and_never_asked_about() {
        // a config file built from a cached package, and a new package
        // nothing has asked for
        let mut g = Graph::default();
        let cc = g.add("cc", false, &[]);
        let conf = g.add("etc-conf", false, &[&cc]);
        let lib = g.add("lib", false, &[&cc]);
        local_only(&mut g, &conf);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&cc));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&cc, &conf, &lib]), &mut s).unwrap();
        assert_eq!(
            p.counts(),
            Counts {
                valid: 0,
                unknown: 2,
                cached: 0,
                held: 1,
                run: 0
            }
        );
        p.want(&conf, &Wanted::All, &mut s).unwrap();
        assert_eq!(label(p.plan(), "etc-conf"), Some("build"));
        assert_eq!(label(p.plan(), "cc"), Some("substitute"));
        assert_eq!(label(p.plan(), "lib"), None);
        let asked: BTreeSet<&str> = s.asked_substitutable.iter().map(|p| p.name()).collect();
        assert_eq!(asked, BTreeSet::from(["cc"]), "not etc-conf, nor lib");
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
    fn an_output_no_consumer_wants_does_not_make_a_derivation_run() {
        // lib's out is valid, its dev is not; app wants only out
        let mut g = Graph::default();
        let lib = g.add("lib", false, &[]);
        let app = g.add("app", false, &[&lib]);
        local_only(&mut g, &lib);
        let dev = StorePath::parse(&format!("{}-dev", g.out(&lib))).unwrap();
        if let crate::store::drv::Outputs::InputAddressed(m) =
            &mut g.drvs.get_mut(&lib).unwrap().outputs
        {
            m.insert(OutputName::new("dev").unwrap(), dev);
        }
        let mut s = FakeStore::default();
        s.valid.insert(g.out(&lib));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&lib, &app]), &mut s).unwrap();
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert_eq!(label(p.plan(), "app"), Some("build"));
        assert_eq!(label(p.plan(), "lib"), None);
        assert!(p.unwanted().is_empty());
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
        s.references
            .insert(g.out(&gcc), vec![g.out(&gcc), g.out(&glibc)]);
        let mut p = Planner::default();
        p.add(in_order(&g, &[&glibc, &gcc, &a, &b]), &mut s)
            .unwrap();
        p.want(&a, &Wanted::All, &mut s).unwrap();
        let first = p.take();
        p.want(&b, &Wanted::All, &mut s).unwrap();
        let second = p.take();
        let names = |g: &Growth| {
            g.nodes
                .iter()
                .map(|n| n.class.name().to_string())
                .collect::<Vec<_>>()
        };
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
                .map(|n| {
                    (
                        n.class.name().to_string(),
                        n.deps.clone(),
                        n.dependents.clone(),
                    )
                })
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
        assert!(
            matches!(e, Err(PlanError::BrokenClosure { .. })),
            "{:?}",
            e.err().map(|e| e.to_string())
        );
    }

    /// A config deployed twice: the second time its root is already built,
    /// and plans nothing, but it was still asked for.
    #[test]
    fn a_root_already_built_is_still_a_root() {
        let mut g = Graph::default();
        let app = g.add("app", false, &[]);
        let mut s = FakeStore::default();
        s.valid.insert(g.out(&app));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&app]), &mut s).unwrap();
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert!(p.roots.is_empty(), "nothing to run");
        assert_eq!(p.plan().root_outputs, vec![g.out(&app)]);
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert_eq!(
            p.plan().root_outputs,
            vec![g.out(&app)],
            "named twice, one root"
        );
    }

    #[test]
    fn a_batch_ends_at_eof_or_when_nothing_more_has_come() {
        let d = "/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-hello-2.12.drv";
        let text = format!(
            "{{\"drv\":\"{d}\"}}\n\n{{\"want\":\"{d}\"}}\n{{\"eof\":true}}\n{{\"drv\":\"{d}\"}}\n"
        );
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
        let text = format!(
            "{{\"attr\":\"hello\",\"drvPath\":\"{d}\"}}\n{{\"attr\":\"bad\",\"error\":\"no\"}}\n"
        );
        let (tx, rx) = channel();
        read_lines(text.as_bytes(), &tx);
        let (batch, broken) = next_batch(&rx);
        assert_eq!(batch.last(), Some(&Msg::Eof));
        assert_eq!(broken, None, "nix-eval-jobs sends no eof");
    }
}
