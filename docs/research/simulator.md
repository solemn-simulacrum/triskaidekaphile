# A replay simulator

*2026-12-12, design. Steps 1-6 are in `src/`: "Run record v2" and the "As built" sections say where they differ from it.*

This design runs the real scheduling code against a virtual clock and
modelled machines, from recorded runs, in seconds. The bench then only has
to confirm what the simulator predicts, not find it.

## Why the bench can't carry this

The bench measures one run at a time on luna, which is shared with other
work. To separate a 5% change from run-to-run spread at the usual 80% power,
each variant needs `2 (1.96 + 0.84)² CV² / 0.05²` runs:

| set | triskaidekaphile rounds | CV | runs per variant | wall time per variant |
|---|---|---|---|---|
| `full2` | 101.3–106.6 s | 2.8% | 5 | 9 min |
| `mixed-1` | 1,998–2,196 s | 4.9% | 15 | 9 h |
| `two1` | 158.6–219.3 s | 14.7% | 135 | 7 h |
| `three5` | 98.5–167.3 s | 29.1% | 530 | 24 h |
| `update-8` | 183.6–415.7 s | 55% | about 1,900 | not possible |

Sets are three to five rounds. `update-8` to `update-9` shows that the disk's
state alone moved a whole set by 5-6x (`docs/explanation/bench.md`). Only
`full2`-like sets can settle a 5% question. The sets that matter for the
project's purpose (a few big builds, a flaky pool) are the ones that can't.

## What the simulator is

The simulator is one binary, `triskaidekaphile sim`. It takes a run record,
the plan, the history as it was before the run, the executors' profiles and
the timeline of what happened to the machines. It drives the same decision
code `build` uses against a `SimWorld`. The output is a run record in the
same format as a real run, so `bench/summary.sh`, the plotting and the
comparison scripts read both. A run is deterministic for a seed. Noise is
sampled from a seeded RNG, so a policy is compared over 50 seeds × N
recorded runs, not over 3 rounds.

## What is recorded today

A job in `--trace` (`TraceEntry`, `src/run.rs:31`) and in
`~/.local/state/triskaidekaphile/runs/*.json` (`telemetry::keep`,
`src/telemetry.rs:100`) has its name, pname, class, executor, start, end,
staging time, cpu (home only), charge, expected time, `raced` and
`cancelled`. Against what a replay needs:

| needed | today | where |
|---|---|---|
| plan nodes and edges | names only, no node id, no deps, no `.drv` path | `TraceEntry` |
| history before the run | end of set only; `pool.sh:50` deletes it before the warm-up | `bench/results/*/history.json` |
| executor profile (cores, physical cores, speed, role, slots, disk) | log header only, not in JSON | `rN-*.log`, line 1-3 |
| machine load readings (`load::Reading`) | not recorded | `load::Watch` |
| decisions (place terms, race, hedge, withdraw, lose, join, requeue) | stderr, and `place` lines only without `--quiet` | `rN-*.log` |
| feed growth times (`stream`) | not recorded | `run.rs:651` |
| remote cpu | `null` on every ssh executor | `cpu_s` |
| Nix per-build start and end | order and machine only, no times | `rN-nix-*.log` |

The probed speed differs between runs of the same set, so it is an input
and not a constant. Across one set luna read 0.54, 0.60 and 0.64, and
Callisto 0.68 to 0.95 across the sets of 10-11 December. History can't be
recovered by replaying the `record_*` calls either: they need each job's
start and end crowding (`Live::crowd`, `run.rs:318`) and the speed, and the
trace has neither.

### The DAG of an existing bench set can be recovered

Every bench expression is pinned (`bench/wide.nix` pins nixpkgs by hash,
`bench/mixed.nix` pins my-nixpkgs by commit), and the salt changes hashes,
not shape. `bench/sim/dag_from_expr.py` instantiates the expression with two
salts. What differs between the two closures is the salted derivations, and
their input edges, followed through the unsalted (already valid) ones, are
the plan's edges. Each name is then matched to a name in the trace:

```
$ bench/sim/dag_from_expr.py bench/wide.nix bench/results/2026-12-10-wide-two1/r4-triskaidekaphile-pool.json
{ "nodes": 27, "in_trace_not_in_dag": [], "in_dag_not_in_trace": [],
  "edges": { "gnugrep-3.12": ["pcre2-10.49"], "libarchive-3.8.10": [...3],
             "libmpc-1.4.1": [...2], "libxslt-1.1.45": [...], "lua-5.4.9": ["readline-8.3p3"],
             "mpfr-4.2.2": ["gmp-with-cxx-6.3.0"], "readline-8.3p3": ["ncurses-6.6"],
             "triskaidekaphile-wide": [...26] } }
```

This gives 27 of 27 nodes with no unmatched names, on `full2` r1 and r3 and
`two1` r4. The pool sets ran builds only (the warm-up made everything else
valid), so for `wide-*` and `mixed-1` the matched builds are the whole
plan. `mixed-1` is 12 independent builds plus the root.

This does not work for:

- `precompile-*` and `update-*`: their plans are mostly substitutes, whose
  edges are narinfo references against a store state that no longer exists.
- live runs: nixconf evaluations are not salted, the derivations are gone,
  and the record has no `.drv` paths.

So existing pool sets are replayed from re-instantiation. Everything after
needs the plan in the record.

### Run record v2

*Implemented in `src/record.rs`.* The record goes in the existing
`runs/*.json` as new top-level keys, which old readers ignore. `--trace`
was a bare array of jobs, so it is now the same object, and its jobs are
under `jobs`: `bench/summary.sh`, `dag_from_expr.py` and
`fit_contention.py` read both forms.

```jsonc
{
  "version": 2,
  "plan": {
    "nodes": [ { "id": 0, "class": "build", "name": "ncurses-6.6", "pname": "ncurses", "role": null,
                 "drv": "/nix/store/…-ncurses-6.6.drv", "shape": "…", "system": "x86_64-linux",
                 "features": [], "parallel": true, "prefer_local": false,
                 "deps": [12, 40], "download_bytes": 0, "nar_bytes": 0, "file_bytes": 0,
                 "need": { "paths": 412, "bytes": 18350080, "unknown": 3 } } ],
    "roots": [26], "already_valid": 4802
  },
  "executors": [ { "name": "daemon", "host": "local", "cap": { "cpu_milli": 8000, … },
                   "physical_cores": 4, "speed": 0.55, "role": "dedicated",
                   "systems": […], "features": […], "reached": true, "watched": true } ],
  "history_sha256": "…",          // the history file as the run read it
  "events": [                      // every decision, in order, with its time
    { "t": 0.0,  "kind": "place", "node": 5, "on": 1, "terms": [ { "on": 0, "wait": 0.0, "ship": 0.0, "run": 1109.8, "harm": 0.0, "slack": 0.0, "risk": 2.0, "fits": true }, … ] },
    { "t": 0.0,  "kind": "start", "node": 5, "on": 1, "ticket": 0, "raced": false, "cores": 8,
      "est": { "duration": 1832.1, "cpu_milli": 3920, "mem_mb": 2048, "lane": "cpu", "source": "here:pname" } },
    { "t": 78.5, "kind": "race", "node": 9, "on": 1, "hedge": false, "best_left": 47.0, "here": 21.3 },
    { "t": 5.0,  "kind": "reading", "on": 1, "owner_cpu_milli": 310, "build_cpu_milli": 7400, "build_mem_mb": 11000, "nah": false },
    { "t": 0.2,  "kind": "join", "on": 2, "came_back": false }, { "t": 812.0, "kind": "lose", "on": 2, "reopened": [3, 7] },
    { "t": 31.0, "kind": "growth", "first": 120, "nodes": 14 }, { "t": 40.2, "kind": "unwanted", "nodes": 2 },
    { "t": 90.1, "kind": "ended", "node": 9, "on": 1, "ticket": 12, "ended": "ok" },
    { "t": 90.1, "kind": "stop", "node": 9, "on": 0, "ticket": 4, "winner": 1 },
    { "t": 90.1, "kind": "done", "node": 9, "ok": true }
    // also: nowhere, withdraw (its owner said no), requeue
  ],
  "jobs": [ { …TraceEntry…, "node": 5, "ticket": 17, "on": 1, "crowd_start": 1.0, "crowd_end": 1.25,
              "lane": "cpu", "source": "here:pname", "copied_bytes": 0 } ]
}
```

Where this differs from the first sketch:

- `place` is logged only for a placement that runs (the round's admissions
  and network work, which has no terms); a job that waits is placed again
  every round, and logging those would swamp the record.
- A run's end (`ended`: ok, failed, lost, cancelled, dropped) is separate
  from its job's (`done`), since a raced job has several runs and one end.
- `need` is `null` on a run with one executor, which never works it out.
- There is no `substituted_bytes`: staging counts the paths an executor
  substituted for itself, not their bytes.

A sampler reads every 5 s, and a reading is logged only when it differs
from the last one for that executor: at most 720 lines an hour per watched
machine.

The history file is not embedded in the record. It is 110 KiB on a 27-build
set, and `runs/` keeps 500 runs. The record carries its digest instead:

- The bench copies the file before each run
  (`$out/$tag-$variant.history.json`). This is a `bench/pool.sh` and
  `bench/update.sh` change, two lines each.
- Live runs keep the last 50 snapshots under `runs/history/<sha256>.json`.

## The seam

### What `Driver::run` mixes today

`Driver::run` (`src/run.rs:576-1385`, 810 lines) is one loop. Each pass
does the following:

| lines | what | decision or effect |
|---|---|---|
| 593-600 | executors planned from memory start away | decision on `e.answered()` |
| 624-634, 697-707, 731-739 | survey what each store holds | effect (`survey`, `run.rs:534`) |
| 651-716 | take the evaluator's growths, re-estimate, `sched.grow` | decision on a channel |
| 721-751 | join machines that answered | decision on `e.answered()`, `e.look_for()` |
| 754-758 | capacity from the load sampler | decision on `e.capacity()` (`load::capacity`, `src/load.rs:180`, is pure) |
| 763-798 | withdraw runs from a machine whose owner said no | decision on `e.owner_says_no()`, effect `cancel.fire()` |
| 809-833 | stragglers and the critical path's head | decision |
| 834-881 | build the `Placer` | decision |
| 882-904 | admit; fail what no machine can build | decision (`Scheduler::admit`, `src/sched.rs:252`) |
| 910-967 | races and hedges | decision |
| 968-1086 | options, `Live`, spawn: stage then `BuildPathsWithResults` | effect |
| 1087-1105 | wait on the completion channel, or a 5 s / 50 ms tick | effect (clock) |
| 1106-1157 | a run ends: drop, cancel the losers, `find_lost` + `lose` | decision, with `find_lost` (`run.rs:98`) probing |
| 1158-1180 | requeue a lost job, `MAX_ATTEMPTS` | decision |
| 1184-1319 | history, holdings, early copy home | decision (record) + effect (copy) |
| 1358-1365 | `sched.complete`, re-estimate, re-rank | decision |
| 1369-1375 | copy the roots home | effect |

`sched.rs` and `cost.rs` already have no IO. `place.rs` has none either,
but it takes `&[Executor]` (`src/place.rs:173`), the live handle with its
transport, connection pool and sampler. It only reads `host`, `speed`,
`physical_cores`, `platform` and `is_spare()`. `sched.rs:641` already has a
`simulate` for the scheduler core, but it uses `first_fit` and leaves out
placement, races, losses and learning. It is the drift this design avoids.

### The split

There are two changes, in this order.

**1. `executor::Profile`.** This is what a machine is, as plain data:
`name`, `host`, `cap`, `physical_cores`, `platform`, `speed`, `role`.
`Executor` (`src/executor.rs:17`) holds a `Profile` plus what is live:
`transport`, `watch`, `reached`, the pool, the gate and the look.
`Placer::executors` becomes `&[Profile]`, and so do `place::crowding`,
`per_path` and `link_prior` (`place.rs:34-93`). There are 107 field reads
to change across `place.rs` (27), `run.rs` (43), `main.rs` (28),
`stream.rs` (6) and `stage.rs` (3), all mechanical (`e.host` becomes
`e.profile.host`). `cost::Seat` (`src/cost.rs:142`) stays. It is the
estimate's view and is built from a `Profile`.

**2. `drive::Core` and `drive::World`.** This is a new module,
`src/drive.rs`. `Core` owns everything `Driver::run` keeps across passes:
`Scheduler`, `estimates`, `attempts`, `running` (the placer's ends),
`live` (each run's ticket, executor, start and crowd, without its `Cancel`),
`next_ticket`, `needs`, `Holdings` and the `Report`. It borrows
`&mut Plan`, the derivations, `&mut History` and `&[Profile]`. Its two
entry points hold the loop body as it is today:

```rust
impl Core<'_> {
    /// One pass: growths, joins, capacity, withdrawals, admission, races.
    /// Ends with every launch and cancel handed to `world`.
    pub fn round(&mut self, world: &mut dyn World);
    /// A run ended: drop, win, requeue or fail; record; re-rank.
    pub fn finish(&mut self, done: Done, world: &mut dyn World);
    pub fn finished(&self) -> bool;
    pub fn report(self) -> Report;
}

/// Everything the decisions ask of the outside, and everything they do to it.
pub trait World {
    fn now(&self) -> Duration;
    /// The machine answered since last asked (`Executor::answered`); asks again if not.
    fn answered(&mut self, e: ExecutorId) -> Option<Answer>;
    /// Recent load readings, for `load::capacity`; None where unwatched.
    fn readings(&self, e: ExecutorId) -> Option<&VecDeque<load::Reading>>;
    /// Which of these up executors no longer answer (`find_lost`).
    fn probe(&mut self, up: &[ExecutorId]) -> Vec<ExecutorId>;
    /// What each store holds of `paths`, into `holdings` (`survey`).
    fn survey(&mut self, on: &[ExecutorId], paths: &BTreeSet<StorePath>, holdings: &mut Holdings);
    fn went_away(&mut self, e: ExecutorId);
    /// Stage, then run; a `Done` comes back through the caller's loop.
    fn launch(&mut self, l: Launch);
    fn cancel(&mut self, ticket: u64);
    /// Copy outputs home early (`goes_home`); failure is not the run's.
    fn copy_home(&mut self, outs: BTreeSet<StorePath>);
    /// More of the plan from the evaluator, if any came.
    fn growth(&mut self) -> Option<Growth>;
}
```

`Launch` is the `(Admission, raced, Options, need, request)` that is built
today at `run.rs:972-1048`. `Done` and `JobError` (`run.rs:197-223`) become
public, with `ended` and `started` as `Duration`s from `world.now()`.
`owner_says_no` is `readings().back().nah`, which is what
`Watch::says_no` (`src/load.rs:331`) already reads. Building `Options` stays
in the core, because what a build is told (`cores`, `substitute = false`) is
a decision.

`RealWorld` holds what `Driver::run` keeps for effects: the executors, the
`thread::scope`, the channel, each live run's `Cancel`, `t0`, the
`Prefetching` and the `Sources`. Its loop becomes:

```rust
thread::scope(|s| {
    let mut world = RealWorld::new(s, executors, local, …);
    while !core.finished() {
        core.round(&mut world);
        match world.next_done(tick) { Some(d) => core.finish(d, &mut world), None => continue }
    }
});
```

`SimWorld` implements the same trait over a virtual clock (an event queue
keyed `(Duration, seq)`) and the executor model below. Its loop is the same
three lines, except that `next_done` pops the next event and moves the clock
to it, ticking every 5 s as the real loop does.

Three rules keep the shared code deterministic:

- No `HashMap` or `HashSet` on the decision path. Today there are none in
  `sched.rs`, `place.rs`, `cost.rs`, `history.rs`, `stage.rs` or `run.rs`.
- Time comes only from `world.now()`. Today `Instant` appears on the
  decision path only as `run.rs:636` (`t0`). `stage.rs` keeps its
  `Instant`s, because staging is the world's.
- `Holdings` stays behind a `Mutex`, which the real world's job threads
  need and which costs the sim nothing. The sim world's staging marks
  holdings as `stage::stage` does.

Not chosen:

- An event/command inversion, where the core returns
  `Vec<Command>` and takes `Event`s, with no trait. It is cleaner to test,
  but `find_lost` runs inside completion handling, before the requeue
  (`run.rs:1168-1176`). As commands, that becomes a round trip that defers
  the requeue to a later event and changes the order of decisions. The
  extraction would then not be a move, and a move is what makes "no
  behaviour change" checkable.
- A second driver written for the sim. It is what `sched.rs:641` is, and it
  has already drifted. It has no placement, races or learning.

### As built (steps 2 and 3)

The split went in as designed, with these differences:

- `Profile` has `name`, `host`, `cap`, `physical_cores`, `platform`,
  `speed` and `role`, and `seat()` gives the estimates' `cost::Seat`. The
  placer, `crowding`, `per_path` and `link_prior` take it. 71 field reads
  became `e.profile.*`, rewritten by a script from rustc's error columns;
  `place.rs`'s tests build `Profile`s with no transport.
- `World` has more methods than sketched, each the one call the loop made:
  `start` (time zero comes after the first survey, as `t0` did), `reached`
  and `watched` (read once, at the start, and by the "nothing runs" check),
  `look_for` apart from `answered` (setup asks without looking again),
  `feed` returning `Feed::{Growth, Empty, Ended}` in place of `growth`,
  `copy_roots_home`, `next_done`, and `settle`. `settle` joins every job
  thread before the roots are copied home, which `thread::scope` did when
  it ended; without it the copy could overlap a cancelled run still
  cutting its connection.
- `readings` returns the deque by value: the sampler's is behind a mutex.
  `load::capacity` and the owner's no are read from it in the core, so
  `Executor::capacity`, `owner_says_no` and `Watch::capacity` are gone.
- `Holdings` is not owned by `Core`. It is a `&Mutex<Holdings>` that the
  core and the world both borrow, since the real world's job threads hold
  it for the length of the thread scope.
- The caller's loop has a fourth call, `Core::tick`, which is the
  "admitted nothing and nothing runs" check and the 5 s / 50 ms choice.

`Core`'s methods open by binding its fields to the names the loop's locals
had, so each body is the loop's text moved; where the loop assigned a
local (`total += …`, `estimates = …`) the method assigns through the field.

The move was checked in two commits. The first left the loop as one
function in `drive.rs` and only swapped its effects for `world.*` calls,
then recorded, through a scripted world, the decisions of five `sched.rs`
test plans (`src/drive/tests.rs`, `tests/data/drive/`). The second split
that function into `Core`, and the recorded logs did not change. Moving
`HEDGE_SHARE`, `RACE_MARGIN`, `TICK` or the crowding history learns from
each changes them, so the test does see the decisions.

On the real pool the first round cannot be byte-identical from run to run,
whatever the code: a fresh salt reorders the drv paths, so builds tied on
rank (all of `wide`'s are "typical" against the live history) are admitted
in a different order, and the first load reading, which covers the
planning just before, moved home's room by up to 0.7 cores between runs.
With the same history and frozen machine descriptions, wide runs before
the `Profile` split, after it, and after the move all placed and started
the same three jobs with the same terms to 0.1 s when home's owner read
1.16-1.22 cores; one that read 1.65 charged its second build 3 cores
instead of 4 and held the third back, as `load::capacity` gives. The
gate 2 replay (step 5) is what makes this check exact.

### Size


| change | moved | edited | new |
|---|---|---|---|
| `Profile` split | 0 | about 110 field reads, 5 files | about 40 lines |
| `drive::Core` + `World` | about 560 lines out of `run.rs` | about 60 call sites to `world.*` | about 150 lines (trait, `Launch`, `RealWorld` glue) |
| record v2 | 0 | `run.rs` launch and finish, `telemetry.rs:100` | about 200 lines |
| `SimWorld`, executor model, truth table, Nix policy, `sim` command | 0 | 0 | about 1,500 lines + tests |

The changes to existing files are about 900 lines, nearly all moved or
renamed. `run.rs` drops to about 350 lines: `RealWorld`, `build`,
`build_on`, `Cancel` and `survey`. *As built it went from 1,397 lines to
471: `RealWorld` is about 200 of them, one method per `World` call, and
`Driver::run`, which builds it, 55. `drive.rs` (1,585 lines) is the moved
code with about 150 lines of trait and types and about 150 of `Core`
plumbing.*

### What depends on the work in flight

Two other agents are changing `src/history.rs`, `src/cost.rs`,
`src/worker/*` and the record call sites in `run.rs` (1184-1283). The
extraction comes after both land:

- The core's `finish` contains those `record_*` call sites. Moving them
  while they change would merge in conflict twice. The extraction is a move
  of whatever they leave.
- `cost::estimate_all` and `cost::ranks` are called from the core
  (`run.rs:683-686`, `1363-1364`) and from `SimWorld` setup. The sim uses
  whatever signature they leave. If `Seat` gains fields, `Profile` supplies
  them.
- `worker/*`: if remote cpu becomes measured (today `cpu_s` is `null` on
  every ssh executor), the executor model gets each build's parallelism on
  every host instead of only on luna. The model below works without it.
- `70666d4` (an ssh host's cpu request comes from a host that measured it)
  changes the charges that mixed-1's replay will see. That is question 1
  below.

## The executor model

The simulator keeps two things separate:

- the **truth**, which is how long a job really takes on a host. It is
  fitted from recorded runs and never shown to the scheduler.
- the **beliefs**, which are `History`, read and written by the shared
  decision code exactly as in a real run.

A model whose truth came from the scheduler's own cost model would only
validate itself.

### Which contention model

`bench/sim/fit_contention.py` holds out one run of each set at a time. It
fits each build's solo time on each host from the set's other runs, then
predicts the held-out time as `solo × max(1, load / physical cores)`, with
load measured four ways over the build's life in the held-out trace:

```
$ cd bench/results && ../sim/fit_contention.py '2026-12-1*-wide-*' 2026-12-10-wide-two1 2026-12-11-mixed-1
```

| load counted as | 16 wide sets (1,757 builds) | `two1` (147) | `mixed-1` (38) |
|---|---|---|---|
| nothing (no contention) | median 1.09x, p90 1.48x | 1.17x, 1.88x | 1.31x, 3.33x |
| runs overlapping | 1.07x, 1.38x | 1.08x, 1.56x | 1.23x, 3.61x |
| their cpu charges (`place::crowding`'s input) | 1.10x, 1.46x | 1.22x, 1.80x | 1.53x, 4.30x |
| **their measured parallelism** (`cpu_s / wall` on luna, 1.0 unknown) | **1.06x, 1.28x** | **1.09x, 1.49x** | **1.18x, 3.96x** |

Error is `max(predicted / real, real / predicted)`. Parallelism-weighted
processor sharing is best on every group of wide sets. Charges are worse
than counting nothing, because on ssh executors every charge was a flat 1.0
core (the bug `70666d4` fixed). The scheduler's own crowding therefore read
the wrong thing on remote hosts, and this is evidence of that, apart from
the simulator.

### The model

For each executor:

- **CPU.** This is processor sharing over physical cores. Each run `r` on
  host `h` has a solo duration `D(r, h)` and a parallelism `p(r)`. With
  `L = Σ p(r)` over the runs on `h` (losing race copies included, until
  cancelled), plus the owner's load `o_h(t)`, every run there advances at
  `1 / max(1, L / P_h)` of solo speed. Rates change only at run starts and
  ends and at readings, so the clock jumps between events exactly with no
  time step.
- **Truth table `D(r, h)`.** This is the median solo time from the recorded
  runs, excluding the run being replayed when validating. For a `(job, host)`
  never recorded, it is a per-host-pair log-linear fit over jobs both hosts
  built (`log D_b = a + b log D_a`). `three1` found that one ratio does not
  hold: small builds run alike on luna and saturn, and big ones at half the
  speed. The fit is the world's and has nothing to do with
  `History::compare`.
- **`p(r)`.** This is `cpu_s / wall` from home's cgroup records, the median
  over the set, and 1.0 when a job never ran at home. Remote measurements
  replace it when `worker/*` provides them.
- **Staging.** This is the placer's own formula
  (`per_path × copies + bytes / link`, `place.rs:229-252`) with the link
  rate from the recorded `copy:<host>` history. In the pool sets staging is
  0.0-1.9 s a job, so a cruder model would do. Using the same formula means
  the placer's estimate and the world's truth differ only by the link
  rates, which are recorded.
- **Load readings.** Every 5 s, `SimWorld` produces a `load::Reading` per
  watched executor: `owner_cpu_milli` from the recorded readings (or a
  scenario), `build_cpu_milli = 1000 × min(L, threads)`, and `nah` from the
  scenario. `load::capacity` (`src/load.rs:180`) turns readings into
  capacity unchanged. This loop matters: on a watched machine, the room the
  scheduler sees includes what its builds really use, so the model's
  parallelism feeds back into admission as it does for real.
- **Races and cancels.** Both copies load their hosts. A cancel takes
  effect at the winner's end plus the recorded cancel latency (in mixed-1,
  under 2 ms, `2020.333` against `2020.335`).
- **Machines leaving and joining.** This is a timeline from the record
  (`lose` and `join` events) or from a scenario. When a machine leaves at
  `t`, its runs end `Lost` at `t + d`, where `d` is the connection break
  (an ssh read error, recorded as the `LOST` line's time against the
  machine's last reading). `probe` then reports it lost, and its holdings
  are forgotten (`Holdings::forget`). A joining machine answers `answered()`
  at its scripted time. Its first `survey` sees what it held before.
- **Noise.** A multiplicative lognormal factor per run, with σ fitted to the
  held-out residuals of the parallelism model (median 1.06x on the wide
  sets puts σ near 0.09) and drawn from a ChaCha RNG seeded per (seed, run,
  ticket). It is deterministic per seed, and a copy started later doesn't
  change any other run's draw.

Substitution and disk are left out of version 1. The pool sets have no
substitutes after their warm-up, and the update and precompile sets are
bound by luna's root SSD and spinning disk (`update-8` against `update-9`).
A disk model is phase 2: a shared byte rate per host with its own processor
sharing, fed by the cgroup `io_bytes` the local records already have.

### As built (step 4)

The model is in `src/sim/`: `set.rs` reads a set's rounds, `truth.rs`
fits the solo times, `model.rs` is the processor sharing on a clock that
jumps from event to event, and `open.rs` replays a round with every
decision forced. The model sees no owner load on version 1 records: they
have no readings, so whatever the owner used is folded into the fitted solo
times.

- A version 1 round's executors come from its log's header lines. Before
  physical cores were probed (`roots1`, `crowd2`, `three1`, `three2`) the
  header read `8 cores at speed 0.54`; those take half the threads, which is
  what luna, Callisto and saturn have.
- `dag_from_expr.py` now also writes each node's `preferLocalBuild`,
  `enableParallelBuilding` and required features (from structured attrs
  where a derivation has them). Its output for both bench expressions is
  kept in `bench/sim/dags/`, so no replay needs `nix-instantiate`.
- Staging takes the recorded median for the job on that host, else the
  host's median. Version 1 records have no input sizes, so the placer's
  byte formula has nothing to work with.

Gate 1 (`sim::gates::gate1_holds`, a `cargo test`) over the same rounds
and builds as the fit script, warm-ups included:

| group | builds | median | p90 | bound | fit script (static) |
|---|---|---|---|---|---|
| wide, 13 sets with rounds | 1,757 | 1.063x | 1.294x | 1.10x, 1.35x | 1.06x, 1.28x |
| `two1` | 147 | 1.097x | 1.522x | 1.12x, 1.60x | 1.09x, 1.49x |
| `mixed-1`, cockatrice and rhystic-tracker | 7 | 1.024x | | 1.10x | |

The "16 wide sets" above were the glob's directories. Three of them
(`local1`, `local2`, `poll1`) have no pool rounds. `mixed-1` has 7 long
builds, not 8: r1's rhystic-tracker on luna is the only time it ran there,
so with r1 held out nothing predicts it. The event loop is a little worse
at p90 than the script's static fit. A build that is predicted late stays
on its machine longer, which loads the builds beside it, so its error
spreads to them.

### What it will not reproduce

- `two1`'s ncurses on Callisto ran 2-3x its estimate with at most 7 builds
  beside it (`two1/NOTES.md`). Load does not explain it (p90 1.49x on
  `two1`). The truth table records it as Callisto's ncurses time, and the
  replay reproduces it only because it happened. It does not appear in a
  counterfactual that moves ncurses elsewhere.
- `mixed-1`'s tail (p90 near 4x on 38 builds). The Go and npm builds there
  have nothing from Callisto's cgroups, and their parallelism defaults to
  1.0. Version 1 gates mixed-1 on makespan and on the two long builds only.

## Validation

There are three gates, in order. A gate failing stops the work after it.
Each number is chosen from what the recorded data shows the model can reach,
with margin, not from what would be convenient.

**Gate 1: the executor model, open loop.** The recorded placements and start
times are forced in, and the sim predicts each build's end. Leave one run
out, as in the spike.

| sets | median error | p90 error |
|---|---|---|
| wide (`roots1` to `full2`, 16 sets) | ≤ 1.10x | ≤ 1.35x |
| `two1` | ≤ 1.12x | ≤ 1.60x |
| `mixed-1`, cockatrice and rhystic-tracker only | ≤ 1.10x | (n = 8) |

The spike already reaches 1.06/1.28 and 1.09/1.49 in Python. The Rust model
has to match it, and it has to do so through the real event loop.

**Gate 2: the shared code, closed loop.** The real decisions are made from
each recorded run's inputs: its plan, the history before it, its profiles
and its readings.

- *The first round, exactly.* With the same inputs at `t = 0`, the sim's
  first `admit` produces the same placements and the same `place` terms, to
  the printed 0.1 s, as the recorded log. This holds for every run of
  `mixed-1`, `two1`, `full1`, `full2` and `three6`. It is a property of
  sharing the code and needs no model. Any mismatch is a bug in the seam or
  in the record.
- *Makespan.* Over 50 seeds per run, `|median(sim) − real| / real ≤ 10%`
  for each set's median run, and no single run off by more than 25%. The
  real round falls within the sim's 5th to 95th percentile for at least 80%
  of rounds. `mixed-1` is tighter, at ≤ 5% on the median: its makespan is two
  builds, and gate 1 covers them.
- *Where work went.* Builds per host within ±2 of the record per run
  (`three6`: saturn 17-19, Callisto 2-3, luna 5-7).
- *A trend in a set.* Replaying a whole set in order, from an empty history
  (warm-up, then r1 to r5, each learning into the history the next reads),
  reproduces `two1`'s slide (158.6 → 216.3 s) as r4-r5 slower than r1-r2.
  This shows learning is wired through, since only the history differs
  between those replays.

**Gate 3: Nix.** This is below.

Sets used: `mixed-1` (two big builds, two machines), `two1` (two machines,
noisy, history-driven), `full1` and `full2` (three machines, steady, against
a steady Nix), and `three6` (three machines with the deployed pool for
Nix). `update-*` and `precompile-*` are not used until the disk model
exists.

### As built (step 5): gate 2 does not hold on these sets

`SimWorld` (`src/sim/world.rs`) is a `drive::World` over the executor
model. `drive::run`, which `build` also runs, makes every decision. The
world adds noise drawn per (seed, job, machine, copy), a reading every 5 s
per watched machine (owner 0, builds' parallelism up to the threads), and
staging at the recorded medians. Every store already holds what the plan
does not build. `triskaidekaphile sim gates` prints every gate, and
`triskaidekaphile sim SET` prints one set's rounds. 50 seeds of all five
sets take 35 s. In `cargo test`, `replays_land_near_every_recorded_round`
replays mixed-1, two1 and full2 in 4 s, unoptimised. It fails if a launch
is lost between the decisions and the world, and it fails if
`HEDGE_SHARE` moves to 0.5.

None of these rounds kept the history it started from, so the replay
rebuilds it. It runs each set in order from an empty history: the warm-up,
then every round up to the judged one, each learning into the history the
next reads. The truth leaves the judged round out. The noise σ is each
job's own where it has four held-out residuals or more, else the set's.
`mixed-1` needs this: its builds of 300 s or more vary by σ 0.025, and its
Go and npm builds under 100 s by about 0.8. The wide sets' σ is about 0.08
at every length.

A (job, machine) pair that a set never timed takes the median of what
its sibling sets recorded there, before any pair fit (`Truth::borrow`).
The siblings are the other wide sets of 10 December; mixed-1 has none. This
came in with step 6. full1's Callisto had timed only builds of 4-34 s, and
the fit through them put diffutils at 118 s on Callisto, which two1 and
roots1 recorded at 55 and 87 s. Gate 1 does not borrow: it predicts only
recorded pairs.

50 seeds a round:

| set | median round, off (bound) | worst round (25%) | real within p5-p95 | builds ±2 | its own schedule |
|---|---|---|---|---|---|
| `mixed-1` | r1, 15.6% (5%): fails | 16.3% | 2 of 3 | 2 of 3 | +1.5 to +4.9% |
| `two1` | r3, 4.1% (10%) | 20.2% | 3 of 5 | 4 of 5 | +5.2 to +12.3% |
| `full1` | r3, 7.5% (10%) | 9.3% | 2 of 5 | 1 of 5 | +2.5 to +46.3% |
| `full2` | r1, 6.6% (10%) | 6.8% | 4 of 5 | 1 of 5 | +1.1 to +27.4% |
| `three6` | r4, 0.3% (10%) | 8.6% | 3 of 5 | 1 of 5 | +1.9 to +9.5% |

So the median and worst-round bounds hold on the four wide sets. Gate 2
fails on four counts:

- the 5% on `mixed-1`;
- 14 of 23 rounds within p5-p95, against 80%;
- builds per machine within ±2 in 9 of 23 rounds;
- the trend. Replaying `two1` in order with one truth and r1's
  machines, r1-r2 come out at a median 193.6 s and r4-r5 at 188.3 s
  (real 160.5 and 214.1). r4-r5 are slower in 32% of seeds.

The sim's three-machine rounds put 0-1 builds on Callisto. The recorded
rounds put 2-5 there. Today's crowding from 1.5 cores per physical core
lets saturn (16 threads, the fastest probe) take 18-21 before its builds
slow.

"Its own schedule" is `open::follow`: the round's own decisions on the
model. Each run goes on its recorded machine, starts its recorded gap
after its inputs' simulated ends, and a losing copy stops when its job's
winner ends. Only the model's times change. It reproduces `mixed-1`
within 5%, and `two1`'s slow r4 and r5 within 8% and 12%. Where the
closed loop is 11-16% off on those rounds, the model is not what differs.
The decisions are.
The `full1` r4 and `full2` r1 outliers have critical chains through jobs
that one machine timed only once or twice.

The decisions differ because none of these rounds ran today's code. The
sets ran 10 and 11 December. Since then, crowding starts at 1.5 charged
cores per physical core instead of 1 (`a19f5b3`), a build's cpu request
on an ssh host comes from a host that measured it (`70666d4`), and cpu
is divided by the walls that measured it (`8252274`). The warm-ups show
it. Each started from an empty history for real as well, with the same
27 builds, so their first rounds are comparable to the log:

| set | placed | same machine | same `run` terms |
|---|---|---|---|
| `two1` | 19 | 13 | 4 |
| `full1` | 19 | 11 | 7 |
| `full2` | 19 | 13 | 6 |
| `three6` | 19 | 13 | 6 |

"Same" here allows for the header's speed, which is printed to two
decimals. Every term matches until a machine's crowding starts. In the
log, saturn's `run` term rises from its 9th build (23.3 s, then 26.2 =
9/8 of it); in the sim, from its 13th. The order differs only among jobs
tied on rank, which the real run broke by drv path and a fresh salt
reshuffles. `mixed-1`'s warm-up also built one-time dependencies, so its
plan is not the replayed one.

`two1`'s slide was its decisions. In r4 and r5 the old code put ncurses
on Callisto beside a crowd whose parallelism-weighted load was 1.8x and
2.9x Callisto's physical cores. Its solo time there fits at 64-72 s, the
same as on luna. Today's decisions crowd it less, so no slide appears,
and the history that differs is not the cause. That is consistent with
the NOTES ("not the number of builds beside it") only if the builds beside
it were heavier than their count, which the cgroup parallelism says they
were.

What gate 2 needs is in step 0: a set run by today's code with each
round's history copied before it, as `bench/pool.sh` would after a
two-line change. Without one, gate 2 can only be failed by the code's own
changes, and the replay can't say whether the seam is exact. The
record-following replay and the warm-ups' first rounds are what these
sets can check, and both point at the decisions, not the model.

Steps 6 and 7 go on regardless of the doc's rule that a failing gate stops
what comes after it. Nix's policy shares only the executor model (gate 1)
with triskaidekaphile, not the decisions. Question 1's answer is
reported with this gate's state beside it.

**A triskaidekaphile bug the replay found.** `store/drv.rs` reads
`enableParallelBuilding`, `preferLocalBuild`, `requiredSystemFeatures`,
`allowSubstitutes`, `pname` and `version` from the derivation's
environment only. A structured-attrs derivation keeps them in `__json`,
so for it they are all unset. In the wide bench, 25 of the 27 builds use
structured attrs. 19 of them set `enableParallelBuilding` and were
charged as serial builds: the warm-ups' "1.0 cores" for ncurses, whose
`.drv` has `"enableParallelBuilding":true` inside `__json`. 283 of the
wide closure's 778 derivations use structured attrs. A
`requiredSystemFeatures` that is lost lets a `kvm` or `big-parallel` build
be placed on a machine without the feature. The DAG files keep both views
(`attrs` as triskaidekaphile reads them, `attrs.*.nix` as Nix does), and
the replay uses triskaidekaphile's, since that is what the recorded runs
did.

## Nix as a baseline

For "triskaidekaphile against Nix" to mean something in simulation, Nix
runs on the same `SimWorld`, as a second policy against the same executor
model. It does not share `sched.rs` or `place.rs`. What it does is read from
the bench's own Nix logs:

- **Order.** Builds start by discovery depth from the root, and by
  derivation name within a depth. In `full2` r1, the 13 leaves started in
  name order (bzip2, diffutils, expat, file, findutils, gnused, jq, libffi,
  libpng, lz4, nettle, patch, zlib). The heads of the chains one level down
  followed in name order (gmp, libxml2, pcre2, xz, zstd), then ncurses, two
  levels down. `mixed-1`'s log is in name order too, after `fluxer`
  (`preferLocalBuild`). This is consistent with Nix's worker ordering ready
  goals by key (`b$<name>$<path>`). Checking that against the Nix source is
  the first task of step 6 below.
- **Placement.** Each build goes to the remote machine with a free slot and
  the lowest `running / max-jobs` (`speedFactor` is 1 everywhere here). In
  `full2` r1, saturn (16 slots) took 9 of the first 13 and Callisto (8) took
  4, which keeps both ratios near 0.5. *(Not so: the hook divides the
  running count by `speedFactor`, which is 2 for saturn. See "As built
  (step 6)".)* Home builds only when no remote slot
  is free and a local slot is (`max-jobs = auto`, 8). In `full2` all 26
  builds went remote. `preferLocalBuild` builds at home. With every slot
  busy the build is postponed and retried every `build-poll-interval` (5 s
  in nixconf, `docs/research/build-overheads.md` item 5).
- **Resources.** Each build gets every thread of its machine (`cores = 0`)
  and uses `p(r)` of them, under the same processor sharing. Nix has no
  per-job charge, which is the point of the comparison.
- **Transfer.** Inputs are copied to the remote before each build, and
  outputs are copied home after it (`copying path … from`). Both use the
  same link model as staging.
- **Per-build overhead.** This is one constant per remote build (the ssh
  session, the build hook and slot locks). It is calibrated on `full1` and
  validated on `full2`, `two1` and `mixed-1`, never fitted to the set it is
  judged on.
- **The deployed pool.** Its probe lowers a peer's max-jobs as the peer's
  load rises. Version 1 models only the static machines file. `three6`'s
  `nix-pool` is used only for direction (gate 3c).

Gate 3:

- (a) Makespan within 5% of `full1` (120.3 s, as calibration), `full2`
  (120.2), `two1` (190.6-191.7, its four steady rounds) and `mixed-1`
  (2,029.8).
- (b) The first wave's machine assignment in `full2` r1 matches the log,
  build for build.
- (c) Direction. Nix with saturn at 4 slots comes out at least 25% slower
  than with 16 (`three6` against `full1`: 180.3 s against 120.3). The sim
  shows triskaidekaphile 8-22% faster than full Nix on `full2` (real: 15%).
  On `two1` the sim claims no difference over 15% either way (real: 4%, in
  noise).

The bench needs one change to give Nix per-build times:
`nix build --log-format internal-json` through a line timestamper into
`$tag-$variant.events.jsonl`. Activity starts and stops (type 105, with the
machine) then give per-build start, end and host, and gate 1 can be run on
Nix's builds too. It is a `bench/pool.sh` change only.

### As built (step 6)

The source (Determinate Nix 3.24.5, `/pool/code/nix-src-cgroup`) bears out
the order and corrects the placement above:

- **Order.** `Worker::run` works its awake goals in a `std::set` ordered by
  `Goal::key()`, which for the goal that builds is `dd$<name>$<path>`. A
  goal's subgoals are made when it first works and are woken in the next
  pass. So builds are tried by their breadth-first depth from the root,
  then by name. The wide root depends directly on 18 of the 26 builds, not
  all of them. Depth 1 is the 13 independent leaves plus five that wait on
  inputs. Depth 2 is gmp, libxml2, pcre2, xz and zstd. ncurses is depth 3.
  That is the log's order.
- **Placement.** `build-remote` takes the machine with a free slot and the
  lowest `load / speedFactor`, where `load` is the number of slots locked,
  not a share of max-jobs. A tie goes to the higher speedFactor, then the
  lower load, then the machines file's order. saturn's speedFactor is 2
  (`env.txt`: `… 2 nixos-test,…`), not 1. That alone gives saturn 9 of the
  first 13 builds and Callisto 4. With no remote slot free, the hook
  declines if a local slot is free, so the build runs at home. Otherwise
  it postpones. A remote build holds no local slot (`childStarted(…,
  inBuildSlot = false)`).
- **Waits.** A postponed goal is tried again only when
  `build-poll-interval` has passed since the waiting began or was last
  woken, not when a slot frees. Postponed goals sit in a `std::set` of
  weak pointers, ordered by address, so their order on a poll is
  arbitrary. The model takes depth, then name.

`src/sim/nix.rs` runs this on the same executor model. Every build is
given all threads and keeps its measured parallelism busy. Nix reads
structured attrs, so its `preferLocalBuild` comes from Nix's view in the
DAG file. Gate 3, 50 seeds, the same truth and noise as the
triskaidekaphile replays:

| check | sim | real | bound | |
|---|---|---|---|---|
| (a) `full1` (calibration) | 121.5 s | 120.3 | 5% | +1.1% |
| (a) `full2` | 120.4 s | 120.2 | 5% | +0.1% |
| (a) `two1`, r1-r4 | 237.8 s (199.8 with no noise) | 191.2 | 5% | +24.4%: fails |
| (a) `mixed-1` | 2,025.3 s | 2,029.8 | 5% | -0.2% |
| (b) `full2` r1, first wave | 19 of 19 on the log's machine | | all | holds in both the log's order and the simulated one |
| (c) deployed pool against full | +6% (129.4 s, 121.5 s) | +50% (`three6` 180.3, `full1` 120.3) | ≥ +25% | fails |
| (c) triskaidekaphile against Nix, `full2` | 16% faster (100.8, 120.4) | 15% | 8-22% | |
| (c) triskaidekaphile against Nix, `two1` | 22% faster (186.1, 237.8) | 4% | within 15% | fails |

- The per-build overhead calibrates to 0.00 s. With none at all, Nix on
  `full1` already comes out 1.1% slow, so the bisection has nowhere to
  go. Whatever Nix spends per remote build (the ssh session, the hook,
  copies in and out), the model's slowness on saturn's crowded runs
  already covers it on `full1`. They can't be told apart here.
- `two1` fails on noise, not policy. Each build lands on the machine the
  log has it on. With no noise the run takes 199.8 s (+4.5%). The noise is
  each job's held-out residual from the triskaidekaphile rounds, which
  includes the model's own error; on `two1` that is large around ncurses
  on Callisto. The maximum over noisy paths then puts the median at
  237.8 s. Real Nix ran `two1` within 1.1 s across four rounds, so its
  run-to-run noise is far below that σ. The noise model conflates "the
  model is wrong about this build" with "this build varies". Telling
  them apart needs repeated rounds of one schedule, which Nix's steady
  sets are.
- The deployed pool fails because its probe is not modelled. `three6`'s
  machines file had Callisto at 2 slots and saturn at 4. Statically that
  costs 6%. The deployed probe also lowers a peer's slots as its load
  rises, including luna's own builds there. That is where the other 44%
  came from, and version 1 leaves it out, as planned. The direction holds.

So the model gives triskaidekaphile's real margin over Nix on `full2`, and
Nix's makespan on `full2` and `mixed-1`, with no fitting to either. On
`two1`, Nix's makespan is within 4.5% only without noise.

### Question 1, from what these sets allow

The variants (`HEDGE_SHARE` off, one long build each) need the decision
constants to be settable from outside `drive.rs`, which is step 7. What
the replays above say about today's code on `mixed-1` (50 seeds a round,
from the history each round's predecessors would have left):

- Its makespan is 1,651-1,798 s against the recorded 1,973-2,143 s,
  about 16% shorter. The recorded rounds' own schedules, replayed on the
  model, come within 1.5-4.9%. So the model reproduces "both on Callisto,
  hedged" as it happened, and the gain is the placement.
- The two long builds win on different machines in 28, 26 and 33 of 50
  seeds. Both win on luna in 19, 2 and 10, and both on Callisto in 3, 19
  and 7. Hedging is still on: the median replay starts 5, 3 and 1.5
  second runs.
- **What rests on fitted times.** With r1 held out, rhystic-tracker on
  luna was never timed there (r1's hedge copy is its only record). Its
  1,091 s is carried from Callisto's 1,435 s by the pair fit, and fitted
  times are 39% of the build seconds in r1's replays. With r2 or r3 held
  out, they are 5% and 8%. The build that ended last had a fitted time in
  no seed: it is cockatrice, recorded on both machines.
- Gate 2 fails on `mixed-1` (15.6% against 5%), and that is this same
  difference. So the 16% is a prediction for step 7's bench set, not a
  validated result.

## What it unlocks

These are the first three questions, each taking hours of bench time today
and minutes in the simulator. Each answer is a prediction, and one bench set
confirms or refutes it.

**1. Two long builds on two machines (`mixed-1`).** In r1 both ~2,000 s
builds started on Callisto, each charged 1.0 core. Both were hedged onto
luna at 331.9 s, and luna's copies won: cockatrice in 1,688 s and
rhystic-tracker in 1,719 s, with Callisto's still running at 2,020 and
2,051 s. In r2 and r3 the hedge started each on the other machine within
0-12 s, so for the whole run each machine built both packages: 2x the work
for one result. `70666d4` now plans the requests at 3.92 and 1.96 cores.
The questions: does that split them one per machine; is the hedge
(`HEDGE_SHARE = 0.97`, `run.rs:345`) worth it when the two heads of the
critical path are within 3% of each other and both are long; and what does
"one each, no hedge" cost against "both, hedged"? The sim replays mixed-1
with each and reports the makespan distribution. Today that takes 15 runs a
variant, 9 hours each.

**2. Race and hedge thresholds.** `STRAGGLER_FACTOR = 2.0`,
`STRAGGLER_MIN_OVER = 30 s`, `RACE_MARGIN = 0.5`, `HEDGE_SHARE = 0.97` and
`HEDGE_MARGIN = 1.5` (`run.rs:324-346`) came from a handful of rounds: "19
second runs in one set", and three cases of ncurses misplaced. mixed-1 r1
started 5 races and 2 hedges, so 7 of its 13 builds had a second copy
(agent-browser, cpa-prometheus, posthog-cli, caddy-cloudflare,
pi-coding-agent, then both long builds); r2 and r3 started 5 and 4. Each copy holds a slot and crowds its host. A sweep over the five
constants on every wide set and mixed-1, 50 seeds each, gives the frontier
between makespan and duplicated cpu-seconds. That is a few thousand
simulated runs, a minute of cpu.

**3. Losing a machine in the middle of a big build.** This is the project's
stated purpose, and the requeue path has never been benched. If a machine
goes away, `lose` (`run.rs:134`) reopens every finished job whose outputs
only it held and that something still needs, and `MAX_ATTEMPTS = 3`
(`run.rs:373`) bounds the retries. On mixed-1 and the wide sets, the sim
drops Callisto or saturn at 25%, 50% and 75% of the run. It answers: how
much a loss costs against a run without that machine; whether hedging the
long builds is the cheap insurance against it (which reverses question 1's
answer on a flaky pool); and whether copying outputs home early (`goes_home`,
`run.rs:86`) should cover more than roots and `preferLocalBuild` consumers.
For real, this would mean switching a machine off mid-run, many times over.

The next in line: easy backfilling against the strict cpu reservation
(`docs/explanation/scheduling.md`, "The reservation is strict"), once the
disk model makes the precompile bench replayable.

## Steps

Each step ends in something checkable, and no step needs the next one to
be useful.

0. **Bench recording (no `src/`).** `pool.sh` and `update.sh` copy the
   history before each run. Nix runs log `internal-json` with timestamps.
   *Check:* one `mixed` or `wide` set with `rN-*.history.json` and
   `rN-nix-*.events.jsonl`, giving per-build Nix start and end.
1. **Record v2** (after the record call-site work in `run.rs` lands).
   `plan`, `executors`, `history_sha256`, `events` and the job fields above.
   *Check:* a new `bench/sim/check_record.py` rebuilds the DAG from a v2
   record of a `wide` run and gets exactly what `dag_from_expr.py` gets; a
   `stream` deploy's record lists its growths.
2. **`Profile` split.** A pure refactor. *Check:* `cargo test`, clippy, and
   one `wide` run whose `place` lines read the same.
3. **`drive::Core` + `World`, `RealWorld`** (after the `history.rs` and
   `cost.rs` work lands). A move. *Check:* a test `World` scripted with
   completions gives the same event log as the move's parent commit, on the
   `sched.rs` test plans; and one `wide` run's first round is byte-identical
   to the run before the change, given the same history file.
4. **`SimWorld` + executor model, open loop.** *Check:* gate 1.
5. **Closed loop, `triskaidekaphile sim`.** *Check:* gate 2. Then
   `cargo test` replays `mixed-1`, `two1` and `full2` (a few seconds) and
   holds the makespan bounds, so a change that breaks the seam fails CI.
6. **Nix policy.** Start by checking goal order against the Nix source.
   *Check:* gate 3.
7. **Question 1**, then confirmation: the sim's predicted best variant and
   its predicted makespan are written down before one `mixed` bench set
   runs. *Check:* the set's median falls within the sim's 5th to 95th
   percentile for that variant.
8. **Disk model** (phase 2), with `precompile-disk-sweep` as its gate: the
   250 / 1,000 / unlimited ordering, 154.0 / 169.4 / 155.0 s.

## Risks

- **The seam is a move into code that is changing.** Steps 1 and 3 wait for
  the history, cost and record work. If they land piecemeal, the extraction
  either waits or merges in conflict. It is the one point where this design
  depends on other people's timing.
- **A model that fits the sets but not the purpose.** All gates use luna,
  Callisto and saturn on 2026-12-09 to -11, mostly autotools C. Two big
  builds (mixed-1) is n = 8 for gate 1. A policy tuned in the sim can
  overfit those machines. Mitigation: every policy change is confirmed by one
  real set (step 7), and the confirmation is recorded against the sim's
  prediction, so the sim's own record of being right accumulates.
- **What the truth table doesn't know.** Counterfactuals put jobs on hosts
  where they never ran, and the per-host-pair fit decides those times. For
  mixed-1 that is exactly question 1 (cockatrice alone on luna was never
  recorded). The answer is reported with the share of its makespan that came
  from fitted times, not recorded ones.
- **Unmodelled causes.** Disk (`update-8`), the SSD's cleanup, the network
  (one `rustc` download at 1.8 MB/s for 147 s), and `two1`'s Callisto
  ncurses. Version 1 can't see them, and a policy whose effect works through
  them (`--net-slots`, the disk cap, prefetch) is out of scope until phase 2.
- **Nix's order is read from logs.** If goal order is not "depth, then
  name", gate 3(b) catches it in step 6 before any comparison is published.
