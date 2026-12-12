//! The scheduler core: job states, admission and ordering. No IO and no
//! clock, so it is tested by simulation (see the tests) and driven for real
//! by `crate::run`.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::time::Duration;

use crate::cost::{Estimate, Lane, Resources};
use crate::plan::{NodeId, Plan};

/// An index into the executor table. Only `Scheduler::new` hands them out,
/// one per executor it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExecutorId(u8);

impl ExecutorId {
    pub fn ix(self) -> usize {
        self.0 as usize
    }

    /// For code that walks the executor table in order.
    pub(crate) fn from_ix(i: usize) -> ExecutorId {
        ExecutorId(u8::try_from(i).expect("at most 255 executors"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed,
    /// Never ran, because a dependency failed.
    Skipped,
    /// Never ran, because no root turned out to need it: it was planned
    /// while the evaluation was still going (`crate::stream`).
    Unwanted,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum State {
    /// Waiting for this many dependencies.
    Blocked {
        waiting: u32,
    },
    Ready,
    /// On one executor or several (`Scheduler::runs`): a job can be raced,
    /// and whichever run finishes first completes it (`crate::run`).
    Running,
    Done(Outcome),
}

/// One executor's attempt at a running job, and what it was charged there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Run {
    pub on: ExecutorId,
    /// Its charge counts its build dir when that is in RAM.
    pub est: Estimate,
    /// What it holds of the machine's RAM dir, if its build dir is there.
    pub ram: Option<crate::scratch::InRam>,
}

/// Whether an executor still takes work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Up,
    /// Not answering: off when the run started, or stopped answering
    /// during it. A laptop shut is how a pool is, not a fault. Its stores'
    /// contents are out of reach and it gets no work until it `join`s.
    Away,
}

/// What an executor has and what is in use, as the placer sees it.
#[derive(Debug, Clone, Copy)]
pub struct ExecutorView {
    pub id: ExecutorId,
    pub cap: Resources,
    pub used: Resources,
    pub running: u32,
    pub health: Health,
}

impl ExecutorView {
    pub fn free(&self) -> Resources {
        self.cap.saturating_sub(self.used)
    }
}

/// A placer's answer for one ready job.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Placement {
    Run {
        on: ExecutorId,
        est: Estimate,
    },
    /// The best executor, `on`, has no room now.
    Wait {
        on: ExecutorId,
        short: Short,
    },
    /// No executor that is up can build it: wrong system, a missing
    /// feature, or the ones that could are lost.
    Nowhere,
}

/// What a waiting job is short of. Only a cpu job short of cpu holds back
/// smaller cpu jobs: one short of disk or memory reserving the cpu lane once
/// left the cpu idle for half a minute behind a single download
/// (docs/explanation/history.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Short {
    Cpu,
    Other,
}

impl Placement {
    /// A wait for `view`, short of cpu only if that is what `est` lacks.
    pub fn wait(est: &Estimate, view: &ExecutorView) -> Placement {
        let cpu_full = view.used.cpu_milli + est.charge.cpu_milli > view.cap.cpu_milli;
        let short = if est.lane == Lane::Cpu && cpu_full {
            Short::Cpu
        } else {
            Short::Other
        };
        Placement::Wait { on: view.id, short }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Admission {
    pub node: NodeId,
    pub on: ExecutorId,
    pub est: Estimate,
}

pub struct Scheduler {
    state: Vec<State>,
    rank: Vec<Duration>,
    deps_of: Vec<Vec<NodeId>>,
    dependents_of: Vec<Vec<NodeId>>,
    /// Builds: the jobs whose readiness turns into cpu work.
    is_build: Vec<bool>,
    /// Highest rank first, then lowest id for a stable order.
    ready: BTreeSet<(Reverse<Duration>, NodeId)>,
    executors: Vec<ExecutorView>,
    left: usize,
    /// Failed by `admit` for want of an executor, not yet taken by the driver.
    nowhere: Vec<NodeId>,
    /// Per node, its runs: one or more, on distinct executors, while it is
    /// `Running`, and none otherwise.
    runs: Vec<Vec<Run>>,
    /// Per executor, MiB of its RAM dir its runs hold (`scratch_in_ram`).
    ram_used: Vec<u32>,
}

impl Scheduler {
    pub fn new(plan: &Plan, rank: Vec<Duration>, caps: &[Resources]) -> Scheduler {
        assert!(caps.len() <= u8::MAX as usize, "at most 255 executors");
        let mut s = Scheduler {
            state: Vec::with_capacity(plan.nodes.len()),
            rank,
            deps_of: plan.nodes.iter().map(|n| n.deps.clone()).collect(),
            dependents_of: plan.nodes.iter().map(|n| n.dependents.clone()).collect(),
            is_build: plan
                .nodes
                .iter()
                .map(|n| matches!(n.class, crate::plan::Class::Build { .. }))
                .collect(),
            ready: BTreeSet::new(),
            executors: caps
                .iter()
                .enumerate()
                .map(|(i, &cap)| ExecutorView {
                    id: ExecutorId(i as u8),
                    cap,
                    used: Resources::default(),
                    running: 0,
                    health: Health::Up,
                })
                .collect(),
            left: plan.nodes.len(),
            nowhere: Vec::new(),
            runs: vec![Vec::new(); plan.nodes.len()],
            ram_used: vec![0; caps.len()],
        };
        for (i, n) in plan.nodes.iter().enumerate() {
            if n.deps.is_empty() {
                s.state.push(State::Ready);
                s.ready.insert((Reverse(s.rank[i]), NodeId(i as u32)));
            } else {
                s.state.push(State::Blocked {
                    waiting: n.deps.len() as u32,
                });
            }
        }
        s
    }

    pub fn state(&self, n: NodeId) -> State {
        self.state[n.ix()]
    }

    pub fn deps(&self, n: NodeId) -> &[NodeId] {
        &self.deps_of[n.ix()]
    }

    pub fn executors(&self) -> &[ExecutorView] {
        &self.executors
    }

    pub fn finished(&self) -> bool {
        self.left == 0
    }

    /// Jobs ready and not yet admitted.
    pub fn ready_count(&self) -> usize {
        self.ready.len()
    }

    /// A job's place in the critical-path order: the longest chain of
    /// expected time from it to a root.
    pub fn rank(&self, n: NodeId) -> Duration {
        self.rank[n.ix()]
    }

    /// The highest rank among jobs ready or running: the least the run
    /// still has to go, as estimated.
    pub fn top_rank(&self) -> Duration {
        self.state
            .iter()
            .zip(&self.rank)
            .filter(|(s, _)| matches!(s, State::Ready | State::Running))
            .map(|(_, &r)| r)
            .max()
            .unwrap_or_default()
    }

    pub fn running(&self) -> usize {
        self.executors.iter().map(|e| e.running as usize).sum()
    }

    /// Admits ready jobs, highest rank first, while some executor has room.
    ///
    /// A cpu job that does not fit reserves the cpu lane of the executor it
    /// waits for: no lower-ranked cpu job starts there until it has run, or a
    /// stream of small builds could keep a big one on the critical path
    /// waiting forever. Network jobs are never held back by it; that is the
    /// point of separate lanes.
    ///
    /// Rank assumes every job could run the moment its inputs are ready.
    /// Lanes break that: network work with slack, held back behind the
    /// critical downloads, arrives late, and its builds then compete with
    /// the critical compile for cpu that sat idle earlier. So while less than
    /// half the cpu is in use, a job that is the last missing input of a
    /// build goes ahead of rank: it turns idle cpu into progress now. It
    /// never goes ahead of the critical path itself (within 10% of the top
    /// ready rank): the first version did, and the bench's critical
    /// downloads started 30 s later for it (docs/explanation/history.md).
    pub fn admit(
        &mut self,
        mut place: impl FnMut(NodeId, &[ExecutorView]) -> Placement,
    ) -> Vec<Admission> {
        let mut admitted = Vec::new();
        let mut cpu_reserved = vec![false; self.executors.len()];
        let (used, cap) = self.executors.iter().fold((0, 0), |(u, c), e| {
            (u + e.used.cpu_milli, c + e.cap.cpu_milli)
        });
        let mut candidates: Vec<(Reverse<Duration>, NodeId)> = self.ready.iter().copied().collect();
        if used * 2 < cap
            && let Some(&(Reverse(top), _)) = candidates.first()
        {
            let critical = top.mul_f64(0.9);
            // stable: critical, then unlockers, then the rest, each in rank order
            candidates.sort_by_key(|&(Reverse(r), n)| (r < critical, !self.unlocks_a_build(n)));
        }
        for key @ (_, node) in candidates {
            match place(node, &self.executors) {
                Placement::Run { on, est } if cpu_reserved[on.ix()] && est.lane == Lane::Cpu => {}
                Placement::Run { on, est } => {
                    let e = &mut self.executors[on.ix()];
                    debug_assert!(
                        est.charge.fits(e.used, e.cap),
                        "placer overcommitted {on:?}"
                    );
                    e.used = e.used + est.charge;
                    e.running += 1;
                    self.ready.remove(&key);
                    self.state[node.ix()] = State::Running;
                    self.runs[node.ix()] = vec![Run { on, est, ram: None }];
                    admitted.push(Admission { node, on, est });
                }
                Placement::Wait {
                    on,
                    short: Short::Cpu,
                } => cpu_reserved[on.ix()] = true,
                Placement::Wait {
                    short: Short::Other,
                    ..
                } => {}
                Placement::Nowhere => {
                    self.ready.remove(&key);
                    self.state[node.ix()] = State::Done(Outcome::Failed);
                    self.left -= 1;
                    self.skip_dependents(node);
                    self.nowhere.push(node);
                }
            }
        }
        admitted
    }

    /// New ranks, after estimates changed mid-run. Only the ready set's
    /// order depends on them.
    pub fn set_ranks(&mut self, rank: Vec<Duration>) {
        assert_eq!(rank.len(), self.rank.len());
        self.rekey(rank);
    }

    fn rekey(&mut self, rank: Vec<Duration>) {
        self.rank = rank;
        let ready: Vec<NodeId> = self.ready.iter().map(|&(_, n)| n).collect();
        self.ready = ready
            .into_iter()
            .map(|n| (Reverse(self.rank[n.ix()]), n))
            .collect();
    }

    /// Takes the nodes `plan` gained since this scheduler last saw it, with
    /// the ranks of the whole plan (`crate::stream`). `Plan::append` keeps
    /// every edge pointing at an older node, so no job already here waits
    /// for a new one. A new job waits for what of its inputs is not done,
    /// and is skipped at once if one of them failed.
    pub fn grow(&mut self, plan: &Plan, rank: Vec<Duration>) {
        assert_eq!(rank.len(), plan.nodes.len());
        let from = self.state.len();
        self.rekey(rank);
        for (i, n) in plan.nodes.iter().enumerate().skip(from) {
            let id = NodeId(i as u32);
            self.deps_of.push(n.deps.clone());
            self.dependents_of.push(Vec::new());
            for d in &n.deps {
                self.dependents_of[d.ix()].push(id);
            }
            self.is_build
                .push(matches!(n.class, crate::plan::Class::Build { .. }));
            self.runs.push(Vec::new());
            let broken = n.deps.iter().any(|d| {
                matches!(
                    self.state[d.ix()],
                    State::Done(Outcome::Failed | Outcome::Skipped | Outcome::Unwanted)
                )
            });
            if broken {
                self.state.push(State::Done(Outcome::Skipped));
            } else {
                self.left += 1;
                // anything below `Done` reads as not done to `set_waiting`
                self.state.push(State::Blocked { waiting: 0 });
                self.set_waiting(id);
            }
        }
    }

    /// Drops jobs that turned out not to be needed. What has not started
    /// never will; a running job finishes, since its output is as good
    /// next time.
    pub fn unwant(&mut self, nodes: &[NodeId]) {
        for &n in nodes {
            match self.state[n.ix()] {
                State::Ready => {
                    self.ready.remove(&(Reverse(self.rank[n.ix()]), n));
                }
                State::Blocked { .. } => {}
                State::Running | State::Done(_) => continue,
            }
            self.state[n.ix()] = State::Done(Outcome::Unwanted);
            self.left -= 1;
        }
    }

    /// The jobs `admit` failed because no executor could take them.
    pub fn take_nowhere(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.nowhere)
    }

    /// What `e` may fill from now on. On a spare machine this follows its
    /// owner's use, and may drop below what is running there: nothing more
    /// starts until it is back above.
    pub fn set_capacity(&mut self, e: ExecutorId, cap: Resources) {
        self.executors[e.ix()].cap = cap;
    }

    /// `e` stopped answering. Its running jobs come back through `requeue`
    /// as they report.
    pub fn lose(&mut self, e: ExecutorId) {
        self.executors[e.ix()].health = Health::Away;
    }

    /// `e` answers again, holding nothing the run knows of yet.
    pub fn join(&mut self, e: ExecutorId) {
        self.executors[e.ix()].health = Health::Up;
    }

    /// A running job that did not fail on its own account (its executor, or
    /// a store it copied from, went away) goes back to be placed again.
    pub fn requeue(&mut self, node: NodeId) {
        assert!(
            self.state[node.ix()] == State::Running && self.runs[node.ix()].len() == 1,
            "{node:?} requeued while {:?} on {:?}",
            self.state[node.ix()],
            self.runs[node.ix()]
        );
        for r in std::mem::take(&mut self.runs[node.ix()]) {
            self.release(r);
        }
        self.set_waiting(node);
    }

    /// Where `node` is running, one run per executor.
    pub fn runs(&self, node: NodeId) -> &[Run] {
        &self.runs[node.ix()]
    }

    /// Starts another run of a running `node` on `on`, where it is not
    /// running yet. The others keep going; whichever finishes first
    /// completes the job.
    pub fn race(&mut self, node: NodeId, on: ExecutorId, est: Estimate) {
        assert_eq!(
            self.state[node.ix()],
            State::Running,
            "{node:?} raced while not running"
        );
        assert!(
            self.runs[node.ix()].iter().all(|r| r.on != on),
            "{node:?} already runs on {on:?}"
        );
        let e = &mut self.executors[on.ix()];
        e.used = e.used + est.charge;
        e.running += 1;
        self.runs[node.ix()].push(Run { on, est, ram: None });
    }

    /// The run of `node` on `on` ended without finishing it (failed, its
    /// connection broke, or its machine's owner wanted it gone) while
    /// other runs go on. False, and nothing changed, when `on` was running
    /// it alone: then the job is requeued or completed as usual.
    pub fn drop_run(&mut self, node: NodeId, on: ExecutorId) -> bool {
        let runs = &mut self.runs[node.ix()];
        if runs.len() < 2 {
            return false;
        }
        let i = runs
            .iter()
            .position(|r| r.on == on)
            .unwrap_or_else(|| panic!("{node:?} does not run on {on:?}"));
        let gone = runs.remove(i);
        self.release(gone);
        true
    }

    fn release(&mut self, run: Run) {
        let e = &mut self.executors[run.on.ix()];
        e.used = e.used - run.est.charge;
        e.running -= 1;
        if let Some(r) = run.ram {
            self.ram_used[run.on.ix()] -= r.dir_mb;
        }
    }

    /// Puts the build dir of `node`'s run on `on` in RAM, if `need` fits
    /// both the `dir_mb` the machine's RAM dir has and its memory: the run
    /// is charged `need.mem_mb` from then on. False, and nothing changed,
    /// if not; the run then builds on disk, as admitted. Never a wait: a
    /// build that can start on disk now is not held back for RAM.
    pub fn scratch_in_ram(
        &mut self,
        node: NodeId,
        on: ExecutorId,
        need: crate::scratch::InRam,
        dir_mb: u32,
    ) -> bool {
        let run = self.runs[node.ix()]
            .iter_mut()
            .find(|r| r.on == on)
            .unwrap_or_else(|| panic!("{node:?} does not run on {on:?}"));
        assert!(run.ram.is_none(), "{node:?} is in RAM on {on:?} already");
        let e = &mut self.executors[on.ix()];
        let more = need.mem_mb.saturating_sub(run.est.charge.mem_mb);
        let used = &mut self.ram_used[on.ix()];
        if e.used.mem_mb + more > e.cap.mem_mb || *used + need.dir_mb > dir_mb {
            return false;
        }
        e.used.mem_mb += more;
        run.est.charge.mem_mb += more;
        *used += need.dir_mb;
        run.ram = Some(need);
        true
    }

    /// MiB of `e`'s RAM dir its runs hold.
    pub fn ram_used(&self, e: ExecutorId) -> u32 {
        self.ram_used[e.ix()]
    }

    /// Finished jobs whose outputs are gone with a lost executor, and that
    /// something still needs, are to be run again. Whatever waited for them
    /// waits again; a job already running keeps running, and fails staging
    /// if it had not got its inputs yet.
    pub fn reopen(&mut self, nodes: &BTreeSet<NodeId>) {
        for &n in nodes {
            assert_eq!(
                self.state[n.ix()],
                State::Done(Outcome::Succeeded),
                "only a finished job is reopened"
            );
            self.left += 1;
            // anything below `Done` reads as not done to `set_waiting`
            self.state[n.ix()] = State::Blocked { waiting: 0 };
        }
        for &n in nodes {
            self.set_waiting(n);
            for i in 0..self.dependents_of[n.ix()].len() {
                let d = self.dependents_of[n.ix()][i];
                match self.state[d.ix()] {
                    State::Ready | State::Blocked { .. } if !nodes.contains(&d) => {
                        self.set_waiting(d)
                    }
                    _ => {}
                }
            }
        }
    }

    /// Ready or blocked, from how many of its dependencies are not done.
    fn set_waiting(&mut self, n: NodeId) {
        self.ready.remove(&(Reverse(self.rank[n.ix()]), n));
        let waiting = self.deps_of[n.ix()]
            .iter()
            .filter(|d| self.state[d.ix()] != State::Done(Outcome::Succeeded))
            .count() as u32;
        if waiting == 0 {
            self.state[n.ix()] = State::Ready;
            self.ready.insert((Reverse(self.rank[n.ix()]), n));
        } else {
            self.state[n.ix()] = State::Blocked { waiting };
        }
    }

    /// True when `n` is not a build and is the last input some build waits for.
    fn unlocks_a_build(&self, n: NodeId) -> bool {
        !self.is_build[n.ix()]
            && self.dependents_of[n.ix()].iter().any(|d| {
                self.is_build[d.ix()] && self.state[d.ix()] == State::Blocked { waiting: 1 }
            })
    }

    /// Records the end of a running job and unblocks what it was holding.
    /// Its other runs are released too: the driver cancels them.
    pub fn complete(&mut self, node: NodeId, ok: bool) {
        assert_eq!(
            self.state[node.ix()],
            State::Running,
            "{node:?} completed while not running"
        );
        for r in std::mem::take(&mut self.runs[node.ix()]) {
            self.release(r);
        }
        self.left -= 1;
        if ok {
            self.state[node.ix()] = State::Done(Outcome::Succeeded);
            for i in 0..self.dependents_of[node.ix()].len() {
                let d = self.dependents_of[node.ix()][i];
                if let State::Blocked { waiting } = &mut self.state[d.ix()] {
                    *waiting -= 1;
                    if *waiting == 0 {
                        self.state[d.ix()] = State::Ready;
                        self.ready.insert((Reverse(self.rank[d.ix()]), d));
                    }
                }
            }
        } else {
            self.state[node.ix()] = State::Done(Outcome::Failed);
            self.skip_dependents(node);
        }
    }

    fn skip_dependents(&mut self, node: NodeId) {
        let mut todo = self.dependents_of[node.ix()].clone();
        while let Some(d) = todo.pop() {
            if let State::Blocked { .. } = self.state[d.ix()] {
                self.state[d.ix()] = State::Done(Outcome::Skipped);
                self.left -= 1;
                todo.extend(self.dependents_of[d.ix()].iter().copied());
            }
        }
    }
}

/// The placer for one executor: run when the charge fits.
pub fn first_fit(
    est: impl Fn(NodeId, ExecutorId) -> Estimate,
) -> impl FnMut(NodeId, &[ExecutorView]) -> Placement {
    move |node, execs| {
        for e in execs.iter().filter(|e| e.health == Health::Up) {
            let est = est(node, e.id);
            if est.charge.fits(e.used, e.cap) {
                return Placement::Run { on: e.id, est };
            }
        }
        Placement::wait(&est(node, execs[0].id), &execs[0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Source;
    use crate::plan::{Class, Node};
    use crate::store::path::DrvPath;
    use std::collections::BTreeMap;

    #[derive(Clone, Copy)]
    enum K {
        Build,
        Fetch,
    }

    /// A plan built straight from (name, kind, deps), bypassing the store.
    fn plan_of(spec: &[(&str, K, &[usize])]) -> Plan {
        let mut nodes: Vec<Node> = spec
            .iter()
            .enumerate()
            .map(|(i, (name, kind, deps))| {
                let drv = DrvPath::parse(&format!("/nix/store/{i:0>32}-{name}.drv")).unwrap();
                let wanted = Default::default();
                Node {
                    class: match kind {
                        K::Build => Class::Build { drv, wanted },
                        K::Fetch => Class::Fetch { drv, wanted },
                    },
                    pname: name.to_string(),
                    role: None,
                    shape: None,
                    system: "x86_64-linux".into(),
                    features: Default::default(),
                    parallel: false,
                    prefer_local: false,
                    deps: deps.iter().map(|&d| NodeId(d as u32)).collect(),
                    dependents: vec![],
                }
            })
            .collect();
        for i in 0..nodes.len() {
            for d in nodes[i].deps.clone() {
                nodes[d.ix()].dependents.push(NodeId(i as u32));
            }
        }
        Plan {
            nodes,
            ..Plan::default()
        }
    }

    fn est(lane: Lane, cpu: u32, secs: u64) -> Estimate {
        Estimate {
            lane,
            charge: Resources {
                cpu_milli: cpu,
                mem_mb: 100,
                net_slots: u32::from(lane == Lane::Net),
                disk_iops: 0,
            },
            duration: Duration::from_secs(secs),
            source: Source::Prior,
        }
    }

    const CAP: Resources = Resources {
        cpu_milli: 8000,
        mem_mb: 64000,
        net_slots: 4,
        disk_iops: 100_000,
    };

    /// Runs the plan to the end on a simulated clock. Returns the makespan
    /// and each node's start time.
    fn simulate(plan: &Plan, ests: &[Estimate], caps: &[Resources]) -> (Duration, Vec<Duration>) {
        let rank = crate::cost::ranks(plan, |n| ests[n.ix()].duration);
        let mut s = Scheduler::new(plan, rank, caps);
        let mut now = Duration::ZERO;
        let mut running: BTreeMap<(Duration, NodeId), ()> = BTreeMap::new();
        let mut start = vec![Duration::MAX; plan.nodes.len()];
        while !s.finished() {
            for a in s.admit(first_fit(|n, _| ests[n.ix()])) {
                start[a.node.ix()] = now;
                running.insert((now + a.est.duration, a.node), ());
            }
            let (&(t, n), _) = running.iter().next().expect("scheduler stuck");
            running.remove(&(t, n));
            now = t;
            s.complete(n, true);
        }
        (now, start)
    }

    #[test]
    fn downloads_run_underneath_a_big_compile() {
        // one compile that takes the whole machine, and ten downloads that
        // do not depend on it
        let mut spec: Vec<(&str, K, &[usize])> = vec![("compile", K::Build, &[])];
        let mut ests = vec![est(Lane::Cpu, 8000, 100)];
        for _ in 0..10 {
            spec.push(("dl", K::Fetch, &[]));
            ests.push(est(Lane::Net, 0, 10));
        }
        let p = plan_of(&spec);
        let (makespan, start) = simulate(&p, &ests, &[CAP]);
        assert_eq!(start[0], Duration::ZERO);
        // four net slots: ten downloads finish in three rounds, all while
        // the compile runs
        assert_eq!(makespan, Duration::from_secs(100));
        assert!(start[1..].iter().all(|&t| t < Duration::from_secs(100)));
    }

    #[test]
    fn the_critical_path_starts_first() {
        // a long chain (a -> b) and a short independent job c; one core's
        // worth of capacity, so the order is all there is
        let p = plan_of(&[
            ("a", K::Build, &[]),
            ("b", K::Build, &[0]),
            ("c", K::Build, &[]),
        ]);
        let ests = [
            est(Lane::Cpu, 8000, 10),
            est(Lane::Cpu, 8000, 10),
            est(Lane::Cpu, 8000, 15),
        ];
        let (_, start) = simulate(&p, &ests, &[CAP]);
        assert!(start[0] < start[2], "a (rank 20) before c (rank 15)");
    }

    #[test]
    fn a_waiting_big_build_holds_back_smaller_cpu_work_but_not_downloads() {
        // three ready jobs by rank: a small build already fits, the big one
        // does not fit beside it, and a lower-ranked small build must not
        // sneak in front of the big one; a download still goes
        let p = plan_of(&[
            ("big", K::Build, &[]),
            ("small1", K::Build, &[]),
            ("small2", K::Build, &[]),
            ("dl", K::Fetch, &[]),
        ]);
        let ests = [
            est(Lane::Cpu, 8000, 50),
            est(Lane::Cpu, 1000, 5),
            est(Lane::Cpu, 1000, 1),
            est(Lane::Net, 0, 1),
        ];
        let rank = vec![
            Duration::from_secs(50),
            Duration::from_secs(60),
            Duration::from_secs(1),
            Duration::from_secs(1),
        ];
        let mut s = Scheduler::new(&p, rank, &[CAP]);
        let first: Vec<&str> = s
            .admit(first_fit(|n, _| ests[n.ix()]))
            .iter()
            .map(|a| p.node(a.node).pname.as_str())
            .collect();
        assert_eq!(first, ["small1", "dl"]);
    }

    #[test]
    fn idle_cpu_pulls_the_download_that_unlocks_a_build_ahead_of_rank() {
        // two net slots: "critical" leads the longest chain and goes first;
        // "toolchain" outranks "crate" but unlocks nothing yet (compile
        // also waits on critical), while "crate" is the last input of a build
        let p = plan_of(&[
            ("critical", K::Fetch, &[]),
            ("toolchain", K::Fetch, &[]),
            ("compile", K::Build, &[0, 1]),
            ("crate", K::Fetch, &[]),
            ("unpack", K::Build, &[3]),
            ("more", K::Build, &[0]),
        ]);
        let two_slots = Resources {
            net_slots: 2,
            ..CAP
        };
        let ests = [
            est(Lane::Net, 0, 30),
            est(Lane::Net, 0, 10),
            est(Lane::Cpu, 4000, 60),
            est(Lane::Net, 0, 1),
            est(Lane::Cpu, 1000, 1),
            est(Lane::Cpu, 1000, 100),
        ];
        let rank = crate::cost::ranks(&p, |n| ests[n.ix()].duration);
        let mut s = Scheduler::new(&p, rank, &[two_slots]);
        let first: Vec<&str> = s
            .admit(first_fit(|n, _| ests[n.ix()]))
            .iter()
            .map(|a| p.node(a.node).pname.as_str())
            .collect();
        assert_eq!(first, ["critical", "crate"]);
    }

    #[test]
    fn an_unlocker_never_displaces_the_critical_path() {
        // toolchain -> rustc -> compile is the critical chain; toolchain
        // unlocks no build itself, while crate and tail each unlock one
        let p = plan_of(&[
            ("toolchain", K::Fetch, &[]),
            ("rustc", K::Fetch, &[0]),
            ("compile", K::Build, &[1]),
            ("crate", K::Fetch, &[]),
            ("unpack", K::Build, &[3]),
            ("tail", K::Fetch, &[]),
            ("tail-build", K::Build, &[5]),
        ]);
        let two_slots = Resources {
            net_slots: 2,
            ..CAP
        };
        let ests = [
            est(Lane::Net, 0, 30),
            est(Lane::Net, 0, 30),
            est(Lane::Cpu, 4000, 60),
            est(Lane::Net, 0, 1),
            est(Lane::Cpu, 1000, 1),
            est(Lane::Net, 0, 5),
            est(Lane::Cpu, 1000, 5),
        ];
        let rank = crate::cost::ranks(&p, |n| ests[n.ix()].duration);
        let mut s = Scheduler::new(&p, rank, &[two_slots]);
        let first: Vec<&str> = s
            .admit(first_fit(|n, _| ests[n.ix()]))
            .iter()
            .map(|a| p.node(a.node).pname.as_str())
            .collect();
        // the critical download first, then the better-ranked unlocker
        assert_eq!(first, ["toolchain", "tail"]);
    }

    #[test]
    fn a_full_disk_holds_back_builds_the_cpu_has_room_for() {
        // 30 unpack-like builds: a quarter core and 30 disk ops/s each, on
        // a disk that sustains 250 ops/s
        let spec: Vec<(&str, K, &[usize])> =
            (0..30).map(|_| ("unpack", K::Build, &[][..])).collect();
        let p = plan_of(&spec);
        let unpack = Estimate {
            lane: Lane::Cpu,
            charge: Resources {
                cpu_milli: 250,
                mem_mb: 64,
                net_slots: 0,
                disk_iops: 30,
            },
            duration: Duration::from_secs(2),
            source: Source::Prior,
        };
        let hdd = Resources {
            disk_iops: 250,
            ..CAP
        };
        let rank = crate::cost::ranks(&p, |_| unpack.duration);
        let mut s = Scheduler::new(&p, rank, &[hdd]);
        let first = s.admit(first_fit(|_, _| unpack));
        // cpu alone would have admitted 32
        assert_eq!(first.len(), 8);
    }

    #[test]
    fn a_job_short_of_disk_does_not_hold_back_the_cpu() {
        // a disk-heavy build that cannot fit beside a download, and a small
        // build behind it in rank that the machine has room for
        let p = plan_of(&[
            ("heavy", K::Build, &[]),
            ("dl", K::Fetch, &[]),
            ("small", K::Build, &[]),
        ]);
        let with_disk = |lane, cpu, disk, secs| Estimate {
            lane,
            charge: Resources {
                cpu_milli: cpu,
                mem_mb: 64,
                net_slots: u32::from(lane == Lane::Net),
                disk_iops: disk,
            },
            duration: Duration::from_secs(secs),
            source: Source::Prior,
        };
        let ests = [
            with_disk(Lane::Cpu, 1000, 240, 50),
            with_disk(Lane::Net, 0, 20, 40),
            with_disk(Lane::Cpu, 1000, 5, 1),
        ];
        let hdd = Resources {
            disk_iops: 250,
            ..CAP
        };
        let rank = vec![
            Duration::from_secs(50),
            Duration::from_secs(60),
            Duration::from_secs(1),
        ];
        let mut s = Scheduler::new(&p, rank, &[hdd]);
        let first: Vec<&str> = s
            .admit(first_fit(|n, _| ests[n.ix()]))
            .iter()
            .map(|a| p.node(a.node).pname.as_str())
            .collect();
        assert_eq!(first, ["dl", "small"]);
    }

    #[test]
    fn a_failure_skips_everything_above_it() {
        let p = plan_of(&[
            ("a", K::Build, &[]),
            ("b", K::Build, &[0]),
            ("c", K::Build, &[1]),
            ("d", K::Build, &[]),
        ]);
        let ests = [est(Lane::Cpu, 1000, 1); 4];
        let rank = crate::cost::ranks(&p, |_| Duration::from_secs(1));
        let mut s = Scheduler::new(&p, rank, &[CAP]);
        let adm = s.admit(first_fit(|n, _| ests[n.ix()]));
        assert_eq!(adm.len(), 2);
        s.complete(NodeId(0), false);
        assert_eq!(s.state(NodeId(2)), State::Done(Outcome::Skipped));
        s.complete(NodeId(3), true);
        assert!(s.finished());
    }

    #[test]
    fn nothing_runs_over_capacity() {
        let p = plan_of(&[
            ("a", K::Build, &[]),
            ("b", K::Build, &[]),
            ("c", K::Build, &[]),
        ]);
        let ests = [est(Lane::Cpu, 5000, 1); 3];
        let rank = crate::cost::ranks(&p, |_| Duration::from_secs(1));
        let mut s = Scheduler::new(&p, rank, &[CAP]);
        assert_eq!(s.admit(first_fit(|n, _| ests[n.ix()])).len(), 1);
        assert_eq!(s.executors()[0].used.cpu_milli, 5000);
    }

    /// Admits everything that fits on two executors, first fit.
    fn two(p: &Plan, ests: &[Estimate]) -> Scheduler {
        let rank = crate::cost::ranks(p, |n| ests[n.ix()].duration);
        Scheduler::new(p, rank, &[CAP, CAP])
    }

    #[test]
    fn a_job_lost_with_its_machine_runs_again_elsewhere() {
        // a -> b; a runs on executor 1, which is lost before it reports
        let p = plan_of(&[("a", K::Build, &[]), ("b", K::Build, &[0])]);
        let ests = [est(Lane::Cpu, 8000, 10), est(Lane::Cpu, 1000, 10)];
        let mut s = two(&p, &ests);
        let on_1 = |n: NodeId, v: &[ExecutorView]| -> Placement {
            match v.iter().rev().find(|e| e.health == Health::Up) {
                Some(e) => Placement::Run {
                    on: e.id,
                    est: ests[n.ix()],
                },
                None => Placement::Nowhere,
            }
        };
        let a = s.admit(on_1);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].on, ExecutorId(1));
        s.lose(ExecutorId(1));
        s.requeue(NodeId(0));
        assert_eq!(s.state(NodeId(0)), State::Ready);
        assert_eq!(s.executors()[1].running, 0);
        let a = s.admit(on_1);
        assert_eq!(a[0].on, ExecutorId(0), "the lost executor gets nothing");
        s.complete(NodeId(0), true);
        assert_eq!(s.state(NodeId(1)), State::Ready);
    }

    #[test]
    fn a_raced_job_holds_every_machine_it_runs_on_until_one_run_ends_it() {
        let p = plan_of(&[("a", K::Build, &[]), ("b", K::Build, &[0])]);
        let ests = [est(Lane::Cpu, 2000, 10), est(Lane::Cpu, 1000, 10)];
        let rank = crate::cost::ranks(&p, |n| ests[n.ix()].duration);
        let mut s = Scheduler::new(&p, rank, &[CAP, CAP, CAP]);
        let a = s.admit(first_fit(|n, _| ests[n.ix()]));
        assert_eq!(a[0].on, ExecutorId(0));
        s.race(NodeId(0), ExecutorId(1), ests[0]);
        s.race(NodeId(0), ExecutorId(2), ests[0]);
        assert_eq!(s.runs(NodeId(0)).len(), 3);
        assert_eq!(s.running(), 3);
        // one racer's machine fails it: the other two go on
        assert!(s.drop_run(NodeId(0), ExecutorId(1)));
        assert_eq!(s.executors()[1].used.cpu_milli, 0);
        assert!(s.drop_run(NodeId(0), ExecutorId(0)));
        assert!(
            !s.drop_run(NodeId(0), ExecutorId(2)),
            "a lone run is not dropped"
        );
        // raced again, and one run wins: every machine is free
        s.race(NodeId(0), ExecutorId(0), ests[0]);
        s.complete(NodeId(0), true);
        assert_eq!(s.running(), 0);
        assert!(s.executors().iter().all(|e| e.used.cpu_milli == 0));
        assert!(s.runs(NodeId(0)).is_empty());
        assert_eq!(s.state(NodeId(1)), State::Ready);
    }

    #[test]
    fn outputs_lost_with_a_machine_are_built_again_before_their_users() {
        // a -> c <- b, and c -> d. a and b are done, c is waiting on nothing
        // and ready; then a's outputs go with its executor
        let p = plan_of(&[
            ("a", K::Build, &[]),
            ("b", K::Build, &[]),
            ("c", K::Build, &[0, 1]),
            ("d", K::Build, &[2]),
        ]);
        let ests = [est(Lane::Cpu, 1000, 10); 4];
        let mut s = two(&p, &ests);
        s.admit(first_fit(|n, _| ests[n.ix()]));
        s.complete(NodeId(0), true);
        s.complete(NodeId(1), true);
        assert_eq!(s.state(NodeId(2)), State::Ready);
        assert!(!s.finished());
        s.reopen(&BTreeSet::from([NodeId(0)]));
        assert_eq!(s.state(NodeId(0)), State::Ready);
        assert_eq!(s.state(NodeId(2)), State::Blocked { waiting: 1 });
        assert_eq!(s.state(NodeId(3)), State::Blocked { waiting: 1 });
        // and the run still ends, with everything done once each
        let mut done = 0;
        while !s.finished() {
            let admitted = s.admit(first_fit(|n, _| ests[n.ix()]));
            assert!(!admitted.is_empty(), "stuck");
            for a in admitted {
                s.complete(a.node, true);
                done += 1;
            }
        }
        assert_eq!(done, 3, "a again, then c and d");
    }

    #[test]
    fn a_job_no_machine_can_take_fails_with_what_needed_it() {
        let p = plan_of(&[
            ("a", K::Build, &[]),
            ("b", K::Build, &[0]),
            ("c", K::Build, &[]),
        ]);
        let ests = [est(Lane::Cpu, 1000, 10); 3];
        let mut s = two(&p, &ests);
        let admitted = s.admit(|n, v| {
            if n == NodeId(0) {
                Placement::Nowhere
            } else {
                Placement::Run {
                    on: v[0].id,
                    est: ests[n.ix()],
                }
            }
        });
        assert_eq!(admitted.len(), 1);
        assert_eq!(s.take_nowhere(), [NodeId(0)]);
        assert_eq!(s.state(NodeId(0)), State::Done(Outcome::Failed));
        assert_eq!(s.state(NodeId(1)), State::Done(Outcome::Skipped));
        s.complete(NodeId(2), true);
        assert!(s.finished());
    }

    #[test]
    fn new_ranks_reorder_what_is_ready() {
        let p = plan_of(&[("a", K::Build, &[]), ("b", K::Build, &[])]);
        let ests = [est(Lane::Cpu, 8000, 10), est(Lane::Cpu, 8000, 20)];
        let mut s = Scheduler::new(
            &p,
            vec![Duration::from_secs(10), Duration::from_secs(20)],
            &[CAP],
        );
        // b first by rank; after learning a is the long one, a first
        s.set_ranks(vec![Duration::from_secs(50), Duration::from_secs(20)]);
        let a = s.admit(first_fit(|n, _| ests[n.ix()]));
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].node, NodeId(0));
    }

    /// `plan_of`'s nodes appended one at a time, as a stream adds them.
    fn appended(p: &mut Plan, spec: &[(&str, K, &[usize])]) {
        for n in plan_of(spec).nodes.into_iter().skip(p.nodes.len()) {
            p.append(n);
        }
    }

    #[test]
    fn a_grown_job_waits_only_for_what_is_not_done() {
        // a done, b running, then c arrives needing both, and d needing
        // nothing
        let spec: &[(&str, K, &[usize])] = &[("a", K::Build, &[]), ("b", K::Build, &[])];
        let mut p = plan_of(spec);
        let ests = [est(Lane::Cpu, 1000, 10); 4];
        let mut s = Scheduler::new(&p, vec![Duration::ZERO; 2], &[CAP]);
        assert_eq!(s.admit(first_fit(|n, _| ests[n.ix()])).len(), 2);
        s.complete(NodeId(0), true);
        appended(
            &mut p,
            &[
                ("a", K::Build, &[]),
                ("b", K::Build, &[]),
                ("c", K::Build, &[0, 1]),
                ("d", K::Build, &[]),
            ],
        );
        s.grow(&p, vec![Duration::ZERO; 4]);
        assert_eq!(s.state(NodeId(2)), State::Blocked { waiting: 1 });
        assert_eq!(s.state(NodeId(3)), State::Ready);
        assert!(!s.finished());
        assert_eq!(s.admit(first_fit(|n, _| ests[n.ix()]))[0].node, NodeId(3));
        s.complete(NodeId(1), true);
        assert_eq!(s.state(NodeId(2)), State::Ready);
    }

    #[test]
    fn a_job_grown_on_a_failure_is_skipped_at_once() {
        let mut p = plan_of(&[("a", K::Build, &[])]);
        let ests = [est(Lane::Cpu, 1000, 10); 2];
        let mut s = Scheduler::new(&p, vec![Duration::ZERO], &[CAP]);
        s.admit(first_fit(|n, _| ests[n.ix()]));
        s.complete(NodeId(0), false);
        assert!(s.finished());
        appended(&mut p, &[("a", K::Build, &[]), ("b", K::Build, &[0])]);
        s.grow(&p, vec![Duration::ZERO; 2]);
        assert_eq!(s.state(NodeId(1)), State::Done(Outcome::Skipped));
        assert!(s.finished());
    }

    #[test]
    fn unwanted_jobs_that_have_not_started_never_will() {
        // a runs, b is ready, c waits on a: none is wanted after all
        let p = plan_of(&[
            ("a", K::Build, &[]),
            ("b", K::Build, &[]),
            ("c", K::Build, &[0]),
        ]);
        let ests = [est(Lane::Cpu, 8000, 10); 3];
        let mut s = Scheduler::new(
            &p,
            vec![Duration::from_secs(9), Duration::ZERO, Duration::ZERO],
            &[CAP],
        );
        assert_eq!(s.admit(first_fit(|n, _| ests[n.ix()])).len(), 1);
        s.unwant(&[NodeId(0), NodeId(1), NodeId(2)]);
        assert_eq!(s.state(NodeId(0)), State::Running);
        assert_eq!(s.state(NodeId(1)), State::Done(Outcome::Unwanted));
        assert_eq!(s.state(NodeId(2)), State::Done(Outcome::Unwanted));
        assert_eq!(s.ready_count(), 0);
        s.complete(NodeId(0), true);
        assert!(s.finished());
        assert_eq!(s.state(NodeId(2)), State::Done(Outcome::Unwanted));
    }
}
