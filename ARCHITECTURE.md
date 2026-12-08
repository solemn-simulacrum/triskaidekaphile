# vanalles architecture

A map of the crate. The reasoning behind each part is in
`docs/explanation/`. This file says what exists and where it lives.

vanalles is a build scheduler that sits in front of a real Nix store. Nix
keeps the store, the sandbox and garbage collection. vanalles decides what
runs where and when, and asks the daemon for one node at a time over the
worker protocol.

## Mission

Nix schedules builds from static numbers: `max-jobs` slots, `cores` per
build, `speedFactor` per machine. Each of these is a guess made before
anything is known. vanalles replaces the guesses with a resource vector per
job, learned from past runs, and with an ordering taken from the critical
path. Then the downloads run under the compile, the long chain starts first,
and a machine is neither oversubscribed nor idle.

## Goals, in order

1. Never slower than `nix build` on the same closure, cold or warm. Where it
   is slower, the README says so with numbers.
2. Every scheduling decision can be checked: `vanalles plan` prints the
   classes, the charges, the ranks and the critical path before anything
   runs, and `--trace` records what each job cost.
3. Speak Nix's protocols. No shelling out to `nix` for store work.
4. Small modules, strong types, real tests. A node's class, a job's state
   and the executor it runs on are types, not strings or booleans.

## Non-goals

Owning `/nix/store`. A sandbox. Garbage collection. Serving the worker
protocol to stock `nix` clients (later). Import from derivation.
Content-addressed floating, impure and dynamic derivations: their output
paths are not known before the build, and the parser refuses them.

## Pipeline

```
DRV paths
  -> store::load_closure        BTreeMap<DrvPath, Derivation>  (local .drv files)
  -> plan::plan                 Plan: nodes of Class {Substitute, Fetch, Build}, edges
  -> cost::estimate, cost::ranks  Estimate per (node, executor); rank per node
  -> sched::Scheduler           admit ready jobs while every dimension has room
  -> run::Driver                one BuildPathsWithResults per admitted job
  -> history::History           wall and cpu time per pname, bandwidth per host
```

## Modules

- `store/`: Nix's formats as pure functions. `path.rs` has `StorePath`,
  `DrvPath` (only a `.drv` can be one), `OutputName` and `pname_of`.
  `drv.rs` is the ATerm reader. Its `Outputs` is either input-addressed (a
  path per output) or fixed (exactly one `out`). Anything else is refused.
  `mod.rs` reads a closure from the local store's files.
- `worker/`: the worker protocol client. `wire.rs` is the framing.
  `mod.rs` has `Transport` (a unix socket, or a child on stdio: ssh-ng and
  local chroot stores) and `Connection`, which has the ops the scheduler uses:
  `SetOptions`, `AddTempRoot`, `QueryValidPaths`,
  `QuerySubstitutablePathInfos` and `BuildPathsWithResults`. `procfs.rs`
  reads a builder's CPU time from its daemon worker's reaped-children
  counters.
- `plan.rs`: classifies a closure against one store. It decides derivations
  consumers first, then expands each substituted path's missing references
  into nodes. Its `StoreQuery` trait is the seam for tests.
- `cost.rs`: `Resources` (cpu, memory, network slots), `Lane` (which budget
  a job is charged to), `Estimate` (charge, duration, prior or learned), the
  priors, and the critical-path rank.
- `history.rs`: the JSON history file. Jobs are keyed on kind, system and
  pname. Links are keyed on host.
- `sched.rs`: the scheduler core, with no IO and no clock. It holds job
  states (`Blocked`, `Ready`, `Running`, `Done`), executor usage, admission
  and failure propagation. A placer function decides where a ready job goes.
  Tested by simulation.
- `executor.rs`: an executor is a transport, a capacity and a connection
  pool. It also implements `StoreQuery`, spreading slow queries over several
  connections.
- `run.rs`: the driver. Admitted jobs run on scoped threads, completions
  come back on a channel, and history and the trace are written from the
  main thread.
- `main.rs`: the command line.

## Where the explanations are

| question | page |
|---|---|
| Why per-node requests, two lanes and critical-path order? | `docs/explanation/scheduling.md` |
| Where do the costs come from, and how wrong can they be? | `docs/explanation/measurement.md` |
| How does the bench stay repeatable? | `docs/explanation/bench.md` |
| What does more than one executor take? | `docs/explanation/executors.md` |
| What was tried and measured, and why it went? | `docs/explanation/history.md` |

## Conventions

- Rust 2024, `cargo clippy` clean, `cargo fmt`.
- Builds and tests run through `nix develop --command`.
- Comments say why. A pin or a workaround names its upstream issue and when
  it can go.
- A number in the README comes from a run that was watched, with the command
  that produced it.
