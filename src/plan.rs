//! From a derivation closure to the set of jobs a store needs.
//!
//! Validity is per store. The same closure gives a different plan on each
//! executor, so the plan is always made against one store's answers.
//!
//! Two passes:
//!
//! 1. Derivations, consumers first. A derivation is decided only after every
//!    derivation that uses it is decided, so its wanted outputs are exactly
//!    the union of what its *built* consumers need. A dependency that only a
//!    substituted path needs is never asked about. This is the result of
//!    Nix's `queryMissing`, computed here so triskaidekaphile owns it.
//! 2. Substitutes, one node per store path. Substituting a path needs its
//!    references valid first, so the missing reference closure becomes nodes
//!    too, with edges. The daemon would otherwise fetch those references
//!    inside one job, hidden from the budget and from the critical path.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::store::drv::Derivation;
use crate::store::path::{DrvPath, OutputName, StorePath, pname_of};
use crate::store::shape::{Role, Shape};
use crate::worker::Substitutable;

/// What the store must do for one node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Class {
    /// Make one path valid from a substituter. Its references are other
    /// nodes.
    Substitute {
        path: StorePath,
        download_bytes: u64,
        nar_bytes: u64,
        via: Via,
    },
    /// Download one path's compressed NAR into triskaidekaphile' local cache, in
    /// any order (`crate::prefetch`). Its substitute then reads it from there.
    Prefetch { path: StorePath, file_bytes: u64 },
    /// Run a fixed-output derivation nobody caches: mostly network wait.
    Fetch {
        drv: DrvPath,
        wanted: BTreeSet<OutputName>,
    },
    /// Run a builder.
    Build {
        drv: DrvPath,
        wanted: BTreeSet<OutputName>,
    },
}

impl Class {
    pub fn label(&self) -> &'static str {
        match self {
            Class::Substitute {
                via: Via::Upstream, ..
            } => "substitute",
            Class::Substitute {
                via: Via::Cache, ..
            } => "import",
            Class::Prefetch { .. } => "prefetch",
            Class::Fetch { .. } => "fetch",
            Class::Build { .. } => "build",
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Class::Substitute { path, .. } | Class::Prefetch { path, .. } => path.name(),
            Class::Fetch { drv, .. } | Class::Build { drv, .. } => drv.name(),
        }
    }

    pub fn drv(&self) -> Option<&DrvPath> {
        match self {
            Class::Substitute { .. } | Class::Prefetch { .. } => None,
            Class::Fetch { drv, .. } | Class::Build { drv, .. } => Some(drv),
        }
    }
}

/// Where a substitute's bytes come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// The daemon downloads from its substituters, references first.
    Upstream,
    /// The daemon reads triskaidekaphile' local cache, which a prefetch filled.
    Cache,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u32);

impl NodeId {
    pub fn ix(self) -> usize {
        self.0 as usize
    }
}

#[derive(Debug, Clone)]
pub struct Node {
    pub class: Class,
    pub pname: String,
    /// What it is to its package (`Role`), which history keys on with the
    /// pname. `None` for the package itself and for a substitute.
    pub role: Option<Role>,
    /// The derivation's shape; `None` for a substitute, which has no
    /// derivation to read.
    pub shape: Option<Shape>,
    pub system: String,
    /// `requiredSystemFeatures`: an executor must have every one.
    pub features: BTreeSet<String>,
    pub parallel: bool,
    pub prefer_local: bool,
    /// Nodes whose outputs must be valid before this one runs.
    pub deps: Vec<NodeId>,
    pub dependents: Vec<NodeId>,
}

impl Node {
    /// A fetch or build of `drv`.
    pub fn run(class: Class, drv: &Derivation, deps: Vec<NodeId>) -> Node {
        Node {
            class,
            pname: drv.pname.clone(),
            role: drv.role.clone(),
            shape: Some(drv.shape),
            system: drv.system.clone(),
            features: drv.required_features.clone(),
            parallel: drv.parallel,
            prefer_local: drv.prefer_local,
            deps,
            dependents: Vec::new(),
        }
    }

    /// The daemon substituting `path`.
    pub fn substitute(path: &StorePath, s: &Substitutable, deps: Vec<NodeId>) -> Node {
        Node {
            class: Class::Substitute {
                path: path.clone(),
                download_bytes: s.download_size,
                nar_bytes: s.nar_size,
                via: Via::Upstream,
            },
            pname: pname_of(path.name()).to_string(),
            role: None,
            shape: None,
            system: String::new(),
            features: Default::default(),
            parallel: false,
            prefer_local: false,
            deps,
            dependents: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub nodes: Vec<Node>,
    /// Derivations whose wanted outputs the store already holds.
    pub already_valid: usize,
    /// Output paths of the roots, for the caller to print or root.
    pub root_outputs: Vec<StorePath>,
}

impl Plan {
    pub fn count(&self, label: &str) -> usize {
        self.nodes
            .iter()
            .filter(|n| n.class.label() == label)
            .count()
    }

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id.ix()]
    }

    fn push(&mut self, n: Node) -> NodeId {
        self.nodes.push(n);
        NodeId(self.nodes.len() as u32 - 1)
    }

    /// Adds a node whose `deps` are final and name only nodes already in
    /// the plan, and fills in their `dependents`. This is how a plan grows
    /// while it runs (`crate::stream`): no node there ever gains a
    /// dependency, so nothing already admitted can find itself waiting.
    pub fn append(&mut self, mut n: Node) -> NodeId {
        let id = NodeId(self.nodes.len() as u32);
        assert!(
            n.deps.iter().all(|d| *d < id),
            "{} depends on a node not in the plan",
            n.class.name()
        );
        n.dependents.clear();
        for &d in &n.deps {
            self.nodes[d.ix()].dependents.push(id);
        }
        self.nodes.push(n);
        id
    }

    fn edge(&mut self, from: NodeId, to: NodeId) {
        self.nodes[from.ix()].deps.push(to);
        self.nodes[to.ix()].dependents.push(from);
    }
}

/// The two questions a plan asks a store.
pub trait StoreQuery {
    type Error: fmt::Display;
    fn valid(&mut self, paths: &[StorePath]) -> Result<BTreeSet<StorePath>, Self::Error>;
    fn substitutable(
        &mut self,
        paths: &[StorePath],
    ) -> Result<BTreeMap<StorePath, Substitutable>, Self::Error>;
}

#[derive(Debug)]
pub enum PlanError<E> {
    Query(E),
    /// An input names an output its derivation does not have.
    NoSuchOutput(DrvPath, OutputName),
    /// A substituter has a path but not one of its references. A broken
    /// cache; Nix would fail the same substitution later.
    BrokenClosure {
        path: StorePath,
        missing: StorePath,
    },
}

impl<E: fmt::Display> fmt::Display for PlanError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanError::Query(e) => write!(f, "asking the store: {e}"),
            PlanError::NoSuchOutput(d, o) => write!(f, "{d} has no output '{o}'"),
            PlanError::BrokenClosure { path, missing } => write!(
                f,
                "{path} is substitutable but its reference {missing} is not"
            ),
        }
    }
}

enum Decision {
    Valid,
    Unneeded,
    /// The missing outputs come from a substituter; see `info`.
    Substitute,
    Run(NodeId),
}

pub fn plan<Q: StoreQuery>(
    drvs: &BTreeMap<DrvPath, Derivation>,
    roots: &[DrvPath],
    q: &mut Q,
) -> Result<Plan, PlanError<Q::Error>> {
    let mut consumers_left: BTreeMap<&DrvPath, usize> = drvs.keys().map(|d| (d, 0)).collect();
    for d in drvs.values() {
        for input in d.input_drvs.keys() {
            *consumers_left.get_mut(input).expect("closure is complete") += 1;
        }
    }
    let mut wanted: BTreeMap<&DrvPath, BTreeSet<OutputName>> = BTreeMap::new();
    for r in roots {
        wanted.insert(r, drvs[r].outputs.names());
    }
    let mut decided: BTreeMap<&DrvPath, Decision> = BTreeMap::new();
    let mut info: BTreeMap<StorePath, Substitutable> = BTreeMap::new();
    let mut out = Plan::default();
    // only the roots have no consumer in a closure read from the roots
    let mut wave: Vec<&DrvPath> = drvs.keys().filter(|d| consumers_left[d] == 0).collect();

    while !wave.is_empty() {
        let mut needs: BTreeMap<&DrvPath, Vec<StorePath>> = BTreeMap::new();
        for &d in &wave {
            let mut paths = Vec::new();
            for o in wanted.get(d).into_iter().flatten() {
                let p = drvs[d]
                    .outputs
                    .path(o)
                    .ok_or_else(|| PlanError::NoSuchOutput(d.clone(), o.clone()))?;
                paths.push(p.clone());
            }
            needs.insert(d, paths);
        }
        let all: Vec<StorePath> = needs.values().flatten().cloned().collect();
        let valid = q.valid(&all).map_err(PlanError::Query)?;
        let missing: Vec<StorePath> = all
            .iter()
            .filter(|p| !valid.contains(*p))
            .cloned()
            .collect();
        let subst = q.substitutable(&missing).map_err(PlanError::Query)?;

        let mut next = Vec::new();
        for &d in &wave {
            let drv = &drvs[d];
            let need = &needs[d];
            let missing: Vec<&StorePath> = need.iter().filter(|p| !valid.contains(*p)).collect();
            let decision = if need.is_empty() {
                Decision::Unneeded
            } else if missing.is_empty() {
                out.already_valid += 1;
                Decision::Valid
            } else if missing.iter().all(|p| subst.contains_key(*p)) {
                for p in &missing {
                    info.insert((*p).clone(), subst[*p].clone());
                }
                Decision::Substitute
            } else {
                for (input, outs) in &drv.input_drvs {
                    wanted
                        .entry(input)
                        .or_default()
                        .extend(outs.iter().cloned());
                }
                let wanted = wanted[d].clone();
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
                Decision::Run(out.push(Node::run(class, drv, Vec::new())))
            };
            decided.insert(d, decision);
            for input in drv.input_drvs.keys() {
                let left = consumers_left.get_mut(input).expect("closure is complete");
                *left -= 1;
                if *left == 0 {
                    next.push(input);
                }
            }
        }
        wave = next;
    }

    close_substitutes(&mut info, q)?;
    let mut sub_node: BTreeMap<StorePath, NodeId> = BTreeMap::new();
    for (path, s) in &info {
        let id = out.push(Node::substitute(path, s, Vec::new()));
        sub_node.insert(path.clone(), id);
    }
    for (path, s) in &info {
        for r in s.references.iter().filter(|r| *r != path) {
            if let Some(&dep) = sub_node.get(r) {
                out.edge(sub_node[path], dep);
            }
        }
    }

    for (d, decision) in &decided {
        let Decision::Run(id) = decision else {
            continue;
        };
        for (input, outs) in &drvs[*d].input_drvs {
            match decided.get(input) {
                Some(Decision::Run(dep)) => out.edge(*id, *dep),
                Some(Decision::Substitute) => {
                    for o in outs {
                        let p = drvs[input].outputs.path(o).expect("checked in the walk");
                        if let Some(&dep) = sub_node.get(p) {
                            out.edge(*id, dep);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for r in roots {
        for o in drvs[r].outputs.names() {
            out.root_outputs
                .push(drvs[r].outputs.path(&o).expect("own output").clone());
        }
    }
    Ok(out)
}

/// Adds to `info` every reference of a path in it that the store lacks,
/// until the set is closed.
fn close_substitutes<Q: StoreQuery>(
    info: &mut BTreeMap<StorePath, Substitutable>,
    q: &mut Q,
) -> Result<(), PlanError<Q::Error>> {
    let mut known_valid: BTreeSet<StorePath> = BTreeSet::new();
    let mut frontier: Vec<StorePath> = info.keys().cloned().collect();
    while !frontier.is_empty() {
        let mut referrer: BTreeMap<StorePath, StorePath> = BTreeMap::new();
        for p in &frontier {
            for r in &info[p].references {
                if !info.contains_key(r) && !known_valid.contains(r) {
                    referrer.entry(r.clone()).or_insert_with(|| p.clone());
                }
            }
        }
        let ask: Vec<StorePath> = referrer.keys().cloned().collect();
        let valid = q.valid(&ask).map_err(PlanError::Query)?;
        let missing: Vec<StorePath> = ask.into_iter().filter(|p| !valid.contains(p)).collect();
        known_valid.extend(valid);
        let subst = q.substitutable(&missing).map_err(PlanError::Query)?;
        for p in &missing {
            if !subst.contains_key(p) {
                return Err(PlanError::BrokenClosure {
                    path: referrer[p].clone(),
                    missing: p.clone(),
                });
            }
        }
        frontier = missing;
        info.extend(subst);
    }
    Ok(())
}

/// The substitutes worth prefetching, of those that can be (`file_bytes`).
///
/// The daemon streams a substitute: download, decompression and unpacking
/// overlap, once its references are valid. A prefetched one downloads at
/// once but unpacks only after, which takes as long as the daemon's
/// decompression, hashing and disk allow. With `r` when the references are
/// valid, `d` the download and `u` the unpack:
///
/// ```text
/// stream:   r + max(d, u)
/// prefetch: max(d, r) + u
/// ```
///
/// Prefetching wins only when a path would otherwise wait long for its
/// references, and its unpack is short against that. `r` follows from the
/// choices made for the references, so the walk goes references first.
pub fn worth_prefetching(
    plan: &Plan,
    file_bytes: &BTreeMap<StorePath, u64>,
    download_bps: f64,
    unpack_bps: f64,
) -> BTreeMap<StorePath, u64> {
    let n = plan.nodes.len();
    let mut finish = vec![0.0f64; n];
    let mut left: Vec<usize> = plan.nodes.iter().map(|x| x.deps.len()).collect();
    let mut todo: Vec<usize> = (0..n).filter(|&i| left[i] == 0).collect();
    let mut chosen = BTreeMap::new();
    while let Some(i) = todo.pop() {
        let node = &plan.nodes[i];
        let r = node.deps.iter().map(|d| finish[d.ix()]).fold(0.0, f64::max);
        if let Class::Substitute {
            path,
            download_bytes,
            nar_bytes,
            ..
        } = &node.class
        {
            let d = *download_bytes as f64 / download_bps;
            let u = *nar_bytes as f64 / unpack_bps;
            let stream = r + d.max(u);
            let prefetch = d.max(r) + u;
            finish[i] = match file_bytes.get(path) {
                Some(&bytes) if prefetch < stream => {
                    chosen.insert(path.clone(), bytes);
                    prefetch
                }
                _ => stream,
            };
        } else {
            // a build's own time does not matter here: only substitutes are
            // chosen, and none waits on a build
            finish[i] = r;
        }
        for &dep_of in &node.dependents {
            left[dep_of.ix()] -= 1;
            if left[dep_of.ix()] == 0 {
                todo.push(dep_of.ix());
            }
        }
    }
    chosen
}

/// For every substitute whose NAR can be prefetched (`file_bytes`, from a
/// signed narinfo), adds a prefetch node it depends on and reads the cache
/// from then on. A prefetch depends on nothing, so every download can start
/// at once; the substitute still waits for its references, as the store
/// requires.
pub fn add_prefetches(plan: &mut Plan, file_bytes: &BTreeMap<StorePath, u64>) -> usize {
    let mut added = 0;
    for i in 0..plan.nodes.len() {
        let Class::Substitute { path, via, .. } = &mut plan.nodes[i].class else {
            continue;
        };
        let Some(&bytes) = file_bytes.get(path) else {
            continue;
        };
        *via = Via::Cache;
        let path = path.clone();
        let pname = plan.nodes[i].pname.clone();
        let fetch = plan.push(Node {
            class: Class::Prefetch {
                path,
                file_bytes: bytes,
            },
            pname,
            role: None,
            shape: None,
            system: String::new(),
            features: Default::default(),
            parallel: false,
            prefer_local: false,
            deps: Vec::new(),
            dependents: Vec::new(),
        });
        plan.edge(NodeId(i as u32), fetch);
        added += 1;
    }
    added
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::drv::Outputs;

    /// A store that answers from sets.
    #[derive(Default)]
    pub struct FakeStore {
        pub valid: BTreeSet<StorePath>,
        pub substitutable: BTreeSet<StorePath>,
        pub references: BTreeMap<StorePath, Vec<StorePath>>,
        pub asked_substitutable: Vec<StorePath>,
        /// Paths whose answer was heard before a run, as a narinfo cache
        /// remembers them (`crate::stream::Lookup`).
        pub remembered: BTreeSet<StorePath>,
    }

    impl StoreQuery for FakeStore {
        type Error = String;
        fn valid(&mut self, paths: &[StorePath]) -> Result<BTreeSet<StorePath>, String> {
            Ok(paths
                .iter()
                .filter(|p| self.valid.contains(*p))
                .cloned()
                .collect())
        }
        fn substitutable(
            &mut self,
            paths: &[StorePath],
        ) -> Result<BTreeMap<StorePath, Substitutable>, String> {
            self.asked_substitutable.extend(paths.iter().cloned());
            Ok(paths
                .iter()
                .filter(|p| self.substitutable.contains(*p))
                .map(|p| {
                    let s = Substitutable {
                        references: self.references.get(p).cloned().unwrap_or_default(),
                        download_size: 1000,
                        nar_size: 4000,
                    };
                    (p.clone(), s)
                })
                .collect())
        }
    }

    fn hash(n: usize) -> String {
        // 32 nix32 characters that differ per n
        let alphabet = b"0123456789abcdfghijklmnpqrsvwxyz";
        let mut s = String::new();
        let mut k = n + 1;
        for _ in 0..32 {
            s.push(alphabet[k % 32] as char);
            k = k / 32 + 7;
        }
        s
    }

    /// A tiny closure builder for tests.
    #[derive(Default)]
    pub struct Graph {
        pub drvs: BTreeMap<DrvPath, Derivation>,
        n: usize,
    }

    impl Graph {
        pub fn add(&mut self, name: &str, fixed: bool, inputs: &[&DrvPath]) -> DrvPath {
            self.n += 1;
            let drv = DrvPath::parse(&format!("/nix/store/{}-{name}.drv", hash(self.n))).unwrap();
            let out =
                StorePath::parse(&format!("/nix/store/{}-{name}", hash(self.n + 1000))).unwrap();
            let outputs = if fixed {
                Outputs::Fixed { out }
            } else {
                Outputs::InputAddressed([(OutputName::out(), out)].into())
            };
            self.drvs.insert(
                drv.clone(),
                Derivation {
                    name: name.into(),
                    outputs,
                    input_drvs: inputs
                        .iter()
                        .map(|d| ((*d).clone(), BTreeSet::from([OutputName::out()])))
                        .collect(),
                    input_srcs: BTreeSet::new(),
                    system: "x86_64-linux".into(),
                    pname: name.into(),
                    role: None,
                    parallel: false,
                    prefer_local: false,
                    allow_substitutes: true,
                    required_features: BTreeSet::new(),
                    shape: crate::store::shape::Shape(self.n as u64),
                    own_shape: self.n as u64,
                },
            );
            drv
        }

        pub fn out(&self, d: &DrvPath) -> StorePath {
            self.drvs[d]
                .outputs
                .path(&OutputName::out())
                .unwrap()
                .clone()
        }
    }

    fn find<'a>(p: &'a Plan, name: &str) -> Option<&'a Node> {
        p.nodes.iter().find(|n| n.class.name() == name)
    }

    fn label(p: &Plan, name: &str) -> Option<&'static str> {
        find(p, name).map(|n| n.class.label())
    }

    #[test]
    fn classifies_substitute_fetch_build_and_valid() {
        let mut g = Graph::default();
        let cc = g.add("cc", false, &[]);
        let src = g.add("src.tar.gz", true, &[&cc]);
        let libfoo = g.add("libfoo", false, &[&cc]);
        let app = g.add("app", false, &[&src, &libfoo, &cc]);
        let mut s = FakeStore::default();
        s.valid.insert(g.out(&libfoo));
        s.substitutable.insert(g.out(&cc));
        let p = plan(&g.drvs, std::slice::from_ref(&app), &mut s).unwrap();
        assert_eq!(label(&p, "app"), Some("build"));
        assert_eq!(label(&p, "src.tar.gz"), Some("fetch"));
        assert_eq!(label(&p, "cc"), Some("substitute"));
        assert_eq!(label(&p, "libfoo"), None);
        assert_eq!(p.already_valid, 1);
        assert_eq!(
            find(&p, "app").unwrap().deps.len(),
            2,
            "src and cc, not the valid libfoo"
        );
    }

    #[test]
    fn what_only_a_substitute_needs_is_never_asked_about() {
        let mut g = Graph::default();
        let bootstrap = g.add("bootstrap", false, &[]);
        let gcc = g.add("gcc", false, &[&bootstrap]);
        let app = g.add("app", false, &[&gcc]);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&gcc));
        let p = plan(&g.drvs, std::slice::from_ref(&app), &mut s).unwrap();
        assert_eq!(p.nodes.len(), 2);
        assert_eq!(label(&p, "bootstrap"), None);
        assert!(!s.asked_substitutable.contains(&g.out(&bootstrap)));
    }

    #[test]
    fn a_substitute_brings_its_missing_references_as_nodes() {
        // gcc's output refers to glibc's, which the store lacks; libc-valid
        // is referenced too but already there
        let mut g = Graph::default();
        let glibc = g.add("glibc", false, &[]);
        let have = g.add("libc-valid", false, &[]);
        let gcc = g.add("gcc", false, &[&glibc]);
        let app = g.add("app", false, &[&gcc]);
        let mut s = FakeStore::default();
        s.substitutable.extend([g.out(&gcc), g.out(&glibc)]);
        s.valid.insert(g.out(&have));
        s.references
            .insert(g.out(&gcc), vec![g.out(&gcc), g.out(&glibc), g.out(&have)]);
        let p = plan(&g.drvs, &[app], &mut s).unwrap();
        assert_eq!(label(&p, "glibc"), Some("substitute"));
        assert_eq!(label(&p, "libc-valid"), None);
        let gcc_node = find(&p, "gcc").unwrap();
        assert_eq!(gcc_node.deps.len(), 1, "glibc, not itself");
        assert_eq!(p.node(gcc_node.deps[0]).class.name(), "glibc");
    }

    #[test]
    fn a_prefetch_has_no_dependencies_but_its_import_keeps_them() {
        // gcc refers to glibc; both are substitutable, only gcc prefetchable
        let mut g = Graph::default();
        let glibc = g.add("glibc", false, &[]);
        let gcc = g.add("gcc", false, &[&glibc]);
        let app = g.add("app", false, &[&gcc]);
        let mut s = FakeStore::default();
        s.substitutable.extend([g.out(&gcc), g.out(&glibc)]);
        s.references.insert(g.out(&gcc), vec![g.out(&glibc)]);
        let mut p = plan(&g.drvs, &[app], &mut s).unwrap();
        let added = add_prefetches(&mut p, &BTreeMap::from([(g.out(&gcc), 99)]));
        assert_eq!(added, 1);
        let pre = p
            .nodes
            .iter()
            .find(|n| n.class.label() == "prefetch")
            .unwrap();
        assert!(pre.deps.is_empty());
        let import = p
            .nodes
            .iter()
            .find(|n| n.class.label() == "import")
            .unwrap();
        let deps: Vec<&str> = import
            .deps
            .iter()
            .map(|d| p.node(*d).class.label())
            .collect();
        assert_eq!(import.class.name(), "gcc");
        assert!(
            deps.contains(&"prefetch") && deps.contains(&"substitute"),
            "{deps:?}"
        );
    }

    #[test]
    fn prefetch_only_what_would_wait_long_for_its_references() {
        // the bench's chain: rustc refers to llvm; a small libc under both
        let mut g = Graph::default();
        let libc = g.add("libc", false, &[]);
        let llvm = g.add("llvm", false, &[&libc]);
        let rustc = g.add("rustc", false, &[&llvm]);
        let app = g.add("app", false, &[&rustc]);
        let mut s = FakeStore::default();
        s.substitutable
            .extend([g.out(&libc), g.out(&llvm), g.out(&rustc)]);
        s.references.insert(g.out(&llvm), vec![g.out(&libc)]);
        s.references.insert(g.out(&rustc), vec![g.out(&llvm)]);
        let mut p = plan(&g.drvs, &[app], &mut s).unwrap();
        let sizes = |p: &mut Plan, name: &str, dl: u64, nar: u64| {
            for n in &mut p.nodes {
                if let Class::Substitute {
                    path,
                    download_bytes,
                    nar_bytes,
                    ..
                } = &mut n.class
                    && path.name() == name
                {
                    (*download_bytes, *nar_bytes) = (dl, nar);
                }
            }
        };
        sizes(&mut p, "libc", 1, 1);
        sizes(&mut p, "llvm", 300, 100);
        sizes(&mut p, "rustc", 600, 100);
        let all: BTreeMap<StorePath, u64> = [g.out(&libc), g.out(&llvm), g.out(&rustc)]
            .into_iter()
            .map(|p| (p, 1))
            .collect();
        // 1 byte/s down, 1 byte/s unpack: llvm streams (its reference is
        // ready at once), rustc prefetches (it would wait 300 s for llvm)
        let chosen = worth_prefetching(&p, &all, 1.0, 1.0);
        let names: Vec<&str> = chosen.keys().map(|p| p.name()).collect();
        assert_eq!(names, ["rustc"]);
        // a slow unpack makes even rustc better streamed
        assert!(worth_prefetching(&p, &all, 1.0, 0.1).is_empty());
    }

    #[test]
    fn a_hole_in_the_cache_is_an_error() {
        let mut g = Graph::default();
        let glibc = g.add("glibc", false, &[]);
        let gcc = g.add("gcc", false, &[&glibc]);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&gcc));
        s.references.insert(g.out(&gcc), vec![g.out(&glibc)]);
        let e = plan(&g.drvs, &[gcc], &mut s).unwrap_err();
        assert!(matches!(e, PlanError::BrokenClosure { .. }), "{e}");
    }

    #[test]
    fn a_shared_dependency_waits_for_all_its_consumers() {
        // b is reached through a (built) and through c (substituted); it is
        // still needed, because a's builder reads it
        let mut g = Graph::default();
        let b = g.add("b", false, &[]);
        let a = g.add("a", false, &[&b]);
        let c = g.add("c", false, &[&b]);
        let root = g.add("root", false, &[&a, &c]);
        let mut s = FakeStore::default();
        s.substitutable.insert(g.out(&c));
        let p = plan(&g.drvs, &[root], &mut s).unwrap();
        assert_eq!(label(&p, "b"), Some("build"));
        assert_eq!(find(&p, "b").unwrap().dependents.len(), 1, "only a reads b");
    }
}
