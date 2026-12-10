//! Derivations handed over while the evaluator is still running.
//!
//! `triskaidekaphile build` starts from finished `.drv` files, so nothing
//! builds before the evaluation is over. An evaluator that hands each
//! derivation over as it makes it (iets with `IETS_HANDOFF_TO`; the protocol
//! is in docs/research/evaluator-protocol.md) lets the work that is sure to
//! be needed start while it is still evaluating.
//!
//! What is sure is the hard part. The batch planner (`crate::plan`) decides
//! consumers first, so a dependency that only a substituted path needs is
//! never built. Here consumers come last, so each derivation is decided as
//! it comes:
//!
//! - every output valid: nothing to do.
//! - every missing output in a cache: nothing yet. A substitute pays only
//!   when something is built from it or a root wants it, and most of a
//!   cached nixpkgs closure is the build-time tail of paths that will be
//!   substituted themselves.
//! - otherwise, if it is fixed-output: held. Its consumer may be in a cache
//!   with another URL behind it, and a fetch nobody needs costs the network.
//! - otherwise, built now. An input-addressed derivation no cache has is
//!   almost always new, and then so is everything built from it, up to the
//!   roots. Building it at once bets the build against the rest of the
//!   evaluation's time, and loses only when a cache has a consumer anyway.
//!
//! A derivation that is built wants its inputs: held ones are run, cached
//! ones are substituted. At `eof` the roots are known, and every planned job
//! no root needs is dropped if it has not started.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc::Sender;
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
    /// Every missing output is in a cache; substituted once wanted.
    Cached,
    /// Fixed-output and in no cache; fetched once wanted.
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
    pub cached: usize,
    pub held: usize,
    pub run: usize,
}

/// The plan, made one handed-over derivation at a time.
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
    /// How much of `plan` `take` handed out.
    sent_nodes: usize,
    sent_roots: usize,
    new_drvs: Vec<(DrvPath, Derivation)>,
}

type Planned<T, E> = std::result::Result<T, PlanError<E>>;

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
                Status::Cached => c.cached += 1,
                Status::Held => c.held += 1,
                Status::Run(_) => c.run += 1,
            }
        }
        c
    }

    /// Decides `new`, each input before the derivations that use it
    /// (`store::load_more`); every input is in `new` or added before.
    pub fn add<Q: StoreQuery>(&mut self, new: Vec<(DrvPath, Derivation)>, q: &mut Q) -> Planned<(), Q::Error> {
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
        let missing: Vec<StorePath> = outs.into_iter().filter(|p| !valid.contains(p)).collect();
        let cached = q.substitutable(&missing).map_err(PlanError::Query)?;
        self.valid.extend(valid);
        self.cached.extend(cached);
        for (p, d) in new {
            self.new_drvs.push((p.clone(), d.clone()));
            self.drvs.insert(p.clone(), d);
            let d = &self.drvs[&p];
            let missing: Vec<&StorePath> = d
                .outputs
                .names()
                .iter()
                .filter_map(|o| d.outputs.path(o))
                .filter(|p| !self.valid.contains(*p))
                .collect::<Vec<_>>();
            // `None`: build it now, which names its node
            let status = if missing.is_empty() {
                Some(Status::Valid)
            } else if missing.iter().all(|p| self.cached.contains_key(*p)) {
                Some(Status::Cached)
            } else if d.is_fixed_output() {
                Some(Status::Held)
            } else {
                None
            };
            match status {
                Some(s) => {
                    self.status.insert(p, s);
                }
                None => {
                    self.run(&p, q)?;
                }
            }
        }
        Ok(())
    }

    /// A root: its outputs are to end up home. `d` was added.
    pub fn want<Q: StoreQuery>(&mut self, d: &DrvPath, wanted: &Wanted, q: &mut Q) -> Planned<(), Q::Error> {
        let outs = match wanted {
            Wanted::All => self.drvs[d].outputs.names(),
            Wanted::These(o) => o.clone(),
        };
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

    /// The jobs `outs` of `d` need, made now if they were not.
    fn want_outputs<Q: StoreQuery>(
        &mut self,
        d: &DrvPath,
        outs: &BTreeSet<OutputName>,
        q: &mut Q,
    ) -> Planned<Vec<NodeId>, Q::Error> {
        match self.status[d] {
            Status::Valid => Ok(Vec::new()),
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

    /// A fetch or build of `d`, after whatever its inputs need.
    fn run<Q: StoreQuery>(&mut self, d: &DrvPath, q: &mut Q) -> Planned<NodeId, Q::Error> {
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
    /// lacks, as `plan::plan` closes them.
    fn substitute<Q: StoreQuery>(&mut self, p: &StorePath, q: &mut Q) -> Planned<NodeId, Q::Error> {
        if let Some(&id) = self.sub_node.get(p) {
            return Ok(id);
        }
        let mut need: BTreeSet<StorePath> = BTreeSet::from([p.clone()]);
        let mut frontier = vec![p.clone()];
        while !frontier.is_empty() {
            let mut next = Vec::new();
            // asked about, with the path that refers to it
            let mut unknown: BTreeMap<StorePath, StorePath> = BTreeMap::new();
            for x in &frontier {
                for r in &self.cached[x].references {
                    if r == x || self.valid.contains(r) || self.sub_node.contains_key(r) || need.contains(r) {
                        continue;
                    }
                    if self.cached.contains_key(r) {
                        need.insert(r.clone());
                        next.push(r.clone());
                    } else {
                        unknown.entry(r.clone()).or_insert_with(|| x.clone());
                    }
                }
            }
            if !unknown.is_empty() {
                let ask: Vec<StorePath> = unknown.keys().cloned().collect();
                let valid = q.valid(&ask).map_err(PlanError::Query)?;
                let missing: Vec<StorePath> = ask.into_iter().filter(|r| !valid.contains(r)).collect();
                self.valid.extend(valid);
                let found = q.substitutable(&missing).map_err(PlanError::Query)?;
                for r in missing {
                    if !found.contains_key(&r) {
                        return Err(PlanError::BrokenClosure {
                            path: unknown[&r].clone(),
                            missing: r,
                        });
                    }
                    need.insert(r.clone());
                    next.push(r);
                }
                self.cached.extend(found);
            }
            frontier = next;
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
    input: impl Read,
    home: &Executor,
    caches: &crate::prefetch::Caches<'_>,
    t0: Instant,
    tx: Sender<Growth>,
) -> Fed {
    let mut input = BufReader::new(input);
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
        let (batch, closed) = match read_batch(&mut input) {
            Ok(b) => b,
            Err(e) => (Vec::new(), Some(format!("reading from the evaluator: {e}"))),
        };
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
                 ({} valid, {} cached, {} fixed-output held, {} run); {} roots; \
                 {} of {} planned jobs not needed; planning took {:.1}s, {:.2}s of it after the last line",
                t0.elapsed().as_secs_f64(),
                if broken.is_some() { "broke off" } else { "over" },
                planner.known().len(),
                first_drv.unwrap_or_default().as_secs_f64(),
                c.valid,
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

/// One line, waited for, then whatever lines are already buffered. The
/// second is `Some` when the input ended without `eof`.
fn read_batch(input: &mut BufReader<impl Read>) -> std::io::Result<(Vec<Msg>, Option<String>)> {
    let mut batch = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            return Ok((batch, Some("the evaluator stopped without {\"eof\": true}".into())));
        }
        match Msg::parse(&line) {
            Ok(Some(Msg::Eof)) => {
                batch.push(Msg::Eof);
                return Ok((batch, None));
            }
            Ok(Some(m)) => batch.push(m),
            Ok(None) => {}
            Err(e) => return Ok((batch, Some(format!("from the evaluator: {e}")))),
        }
        if batch.len() >= BATCH || (!batch.is_empty() && input.buffer().is_empty()) {
            return Ok((batch, None));
        }
    }
}

fn plan_batch<Q: StoreQuery>(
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

    #[test]
    fn a_derivation_no_cache_has_builds_before_the_roots_are_known() {
        // cc is cached, the patched lib is new: lib builds at once and
        // pulls cc's substitute in; the fetch nothing has asked for waits
        let mut g = Graph::default();
        let cc = g.add("cc", false, &[]);
        let src = g.add("src.tar.gz", true, &[]);
        let lib = g.add("lib", false, &[&cc]);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&cc));
        let mut p = Planner::default();
        p.add(in_order(&g, &[&cc, &src, &lib]), &mut s).unwrap();
        assert_eq!(label(p.plan(), "lib"), Some("build"));
        assert_eq!(label(p.plan(), "cc"), Some("substitute"));
        assert_eq!(label(p.plan(), "src.tar.gz"), None, "held until wanted");
        assert_eq!(p.counts(), Counts { valid: 0, cached: 1, held: 1, run: 1 });
    }

    #[test]
    fn what_only_a_cached_path_needs_is_never_planned() {
        // the bootstrap chain under a cached gcc, and an app built with it
        let mut g = Graph::default();
        let boot = g.add("bootstrap", false, &[]);
        let gcc = g.add("gcc", false, &[&boot]);
        let app = g.add("app", false, &[&gcc]);
        let mut s = FakeStore::default();
        s.substitutable.extend([g.out(&gcc), g.out(&boot)]);
        let mut p = Planner::default();
        p.add(in_order(&g, &[&boot, &gcc]), &mut s).unwrap();
        assert!(p.plan().nodes.is_empty(), "nothing is built from them yet");
        p.add(in_order(&g, &[&app]), &mut s).unwrap();
        assert_eq!(label(p.plan(), "gcc"), Some("substitute"));
        assert_eq!(label(p.plan(), "bootstrap"), None);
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
        p.add(in_order(&g, &[&src]), &mut s).unwrap();
        assert!(p.plan().nodes.is_empty());
        p.add(in_order(&g, &[&app, &doc]), &mut s).unwrap();
        assert_eq!(label(p.plan(), "src.tar.gz"), Some("fetch"));
        p.want(&doc, &Wanted::All, &mut s).unwrap();
        p.want(&app, &Wanted::All, &mut s).unwrap();
        assert_eq!(label(p.plan(), "doc"), Some("substitute"));
        assert!(p.unwanted().is_empty());
        assert_eq!(p.plan().root_outputs, [g.out(&doc), g.out(&app)]);
    }

    #[test]
    fn what_no_root_needs_is_unwanted_at_the_end() {
        // two new builds; only one becomes a root
        let mut g = Graph::default();
        let a = g.add("a", false, &[]);
        let b = g.add("b", false, &[]);
        let mut s = FakeStore::default();
        let mut p = Planner::default();
        p.add(in_order(&g, &[&a, &b]), &mut s).unwrap();
        p.want(&a, &Wanted::All, &mut s).unwrap();
        let unwanted: Vec<&str> = p
            .unwanted()
            .iter()
            .map(|n| p.plan().node(*n).class.name())
            .collect();
        assert_eq!(unwanted, ["b"]);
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
        p.add(in_order(&g, &[&glibc, &gcc, &a]), &mut s).unwrap();
        let first = p.take();
        p.add(in_order(&g, &[&b]), &mut s).unwrap();
        let second = p.take();
        let names = |g: &Growth| g.nodes.iter().map(|n| n.class.name().to_string()).collect::<Vec<_>>();
        assert_eq!(names(&first), ["glibc", "gcc", "a"], "references first");
        assert_eq!(names(&second), ["b"]);
        assert_eq!(second.first, 3);
        let gcc_node = &first.nodes[1];
        assert_eq!(gcc_node.deps, [NodeId(0)]);
        assert_eq!(second.nodes[0].deps, [NodeId(1)]);
    }

    #[test]
    fn a_growth_applied_in_order_rebuilds_the_planners_plan() {
        let mut g = Graph::default();
        let cc = g.add("cc", false, &[]);
        let lib = g.add("lib", false, &[&cc]);
        let app = g.add("app", false, &[&lib, &cc]);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&cc));
        let mut p = Planner::default();
        let mut mirror = Plan::default();
        for step in [&[&cc, &lib][..], &[&app][..]] {
            p.add(in_order(&g, step), &mut s).unwrap();
            let gr = p.take();
            assert_eq!(gr.first as usize, mirror.nodes.len());
            for n in gr.nodes {
                mirror.append(n);
            }
        }
        let shape = |p: &Plan| {
            p.nodes
                .iter()
                .map(|n| (n.class.name().to_string(), n.deps.clone(), n.dependents.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(shape(&mirror), shape(p.plan()));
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
        let e = p.add(in_order(&g, &[&gcc, &app]), &mut s);
        assert!(matches!(e, Err(PlanError::BrokenClosure { .. })), "{:?}", e.err().map(|e| e.to_string()));
    }

    #[test]
    fn a_batch_ends_at_eof_or_when_nothing_more_is_buffered() {
        let d = "/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-hello-2.12.drv";
        let text = format!("{{\"drv\":\"{d}\"}}\n\n{{\"want\":\"{d}\"}}\n{{\"eof\":true}}\n{{\"drv\":\"{d}\"}}\n");
        let mut r = BufReader::new(text.as_bytes());
        let (batch, broken) = read_batch(&mut r).unwrap();
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[2], Msg::Eof);
        assert_eq!(broken, None);

        let one = format!("{{\"drv\":\"{d}\"}}\n");
        let mut r = BufReader::new(one.as_bytes());
        let (batch, broken) = read_batch(&mut r).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(broken, None);
        let (batch, broken) = read_batch(&mut r).unwrap();
        assert!(batch.is_empty());
        assert!(broken.is_some(), "closed without eof");
    }
}
