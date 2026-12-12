# triskaidekaphile architecture

A map of the crate. The reasoning behind each part is in
`docs/explanation/`. This file says what exists and where it lives.

triskaidekaphile is a build scheduler that sits in front of a real Nix store. Nix
keeps the store, the sandbox and garbage collection. triskaidekaphile decides what
runs where and when, and asks the daemon for one node at a time over the
worker protocol.

## Mission

Nix schedules builds from static numbers: `max-jobs` slots, `cores` per
build, `speedFactor` per machine. Each of these is a guess made before
anything is known. triskaidekaphile replaces the guesses with a resource vector per
job, learned from past runs, and with an ordering taken from the critical
path. Then the downloads run under the compile, the long chain starts first,
and a machine is neither oversubscribed nor idle.

## Goals, in order

1. Never slower than `nix build` on the same closure, cold or warm. Where it
   is slower, the README says so with numbers.
2. Every scheduling decision can be checked: `triskaidekaphile plan` prints the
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
  -> store::load_closure        BTreeMap<DrvPath, Derivation>, each with its shape
  -> plan::plan                 Plan: nodes of Class {Substitute, Fetch, Build}, edges
  -> prefetch + plan::add_prefetches
                                Prefetch nodes for the substitutes worth downloading early
  -> cost::estimate, cost::ranks  Estimate per (node, executor); rank per node
  -> sched::Scheduler           admit ready jobs while every dimension has room
  -> place::Placer              which executor, from wait + ship + run
  -> drive::Core                admit, place, race, learn; effects through a World
  -> run::Driver (RealWorld)    stage inputs, then one daemon request per job
  -> history::History           cpu, memory, disk and wall time per pname+shape, pname+role, shape
```

## Modules

- `store/`: Nix's formats as pure functions. `path.rs` has `StorePath`,
  `DrvPath` (only a `.drv` can be one), `OutputName` and `pname_of`.
  `drv.rs` is the ATerm reader. Its `Outputs` is either input-addressed (a
  path per output) or fixed (exactly one `out`). Anything else is refused.
  `shape.rs` hashes what a derivation is with its identity blanked out, so
  the unpack builds of two different crates share history, and names its
  `Role` in its package (a `-vendor` or `-env` step). `mod.rs` reads a
  closure from the local store's files and folds input kinds into shapes.
- `worker/`: the worker protocol client. `wire.rs` is the framing.
  `mod.rs` has `Transport` (a unix socket, or a child on stdio: ssh-ng and
  local chroot stores) and `Connection`, with the ops triskaidekaphile uses:
  `SetOptions`, `AddTempRoot`, `QueryValidPaths`, `QueryPathInfo`
  (pipelined), `QuerySubstitutablePathInfos`, `NarFromPath`,
  `AddMultipleToStore` and `BuildPathsWithResults`. `with_options` puts
  `cores` and `substitute = false` on a remote `nix-daemon --stdio` command
  line, because the ssh proxy swallows `SetOptions`. `grpc.rs` is the third
  transport: the same protocol through nix-grpc-store's `Connect` stream,
  zstd per direction, one HTTP/2 channel per host shared by every
  connection. `cgroup.rs` puts each
  local `nix-daemon --stdio` child in a cgroup and reads a job's cpu, peak
  memory and block I/O from it. `procfs.rs` is the cpu fallback: the daemon
  worker's reaped-children counters. `usage.rs` says which of these
  measured a job, and so which fields it has; over ssh and grpc only the
  CPU the daemon logs as `nix.build.result` (`stringly-results`).
- `plan.rs`: classifies a closure against one store. It decides derivations
  consumers first, then expands each substituted path's missing references
  into nodes. `worth_prefetching` and `add_prefetches` add prefetch nodes.
  Its `StoreQuery` trait is the seam for tests.
- `prefetch.rs`: substituters from `nix.conf`, signed narinfos, and the
  per-run `file://` NAR cache the home daemon imports from.
- `cost.rs`: `Resources` (cpu, memory, network slots, disk operations per
  second), `Lane` (which budget a job is charged to), `Estimate` (charge,
  duration, and where they came from), the priors, and the critical-path
  rank.
- `history.rs`: the JSON history file. Jobs are keyed on kind, system,
  pname and shape, then on pname and role, then on shape alone. Cpu and
  disk operations are kept with the wall time of the runs that measured
  them (`Rate`); a version 1 file is migrated on load. Runs whose build
  dir was in RAM keep their memory peak apart (`Sample::ram`), since it
  counts their scratch, and a run that failed in RAM marks the job for
  disk on that host (`Footprint::Refused`). Times are in
  the seconds of a speed-1.0 host. Links (download, copy and unpack rates)
  are keyed on host. A host's speed is not history: it is probed each run
  (`executor::Machine::speed`).
- `scratch.rs`: whether a build's build dir goes in its machine's RAM
  dir (a tmpfs nixconf mounts at `/nix/var/nix/builds-ram`): what it needs
  there, from its memory peak in RAM, or twice its peak on disk for a first
  run; a build no run measured stays on disk. The scheduler admits the
  build first and then moves it to RAM only if the tmpfs and the memory
  have room (`Scheduler::scratch_in_ram`), so RAM never makes a build wait.
- `sched.rs`: the scheduler core, with no IO and no clock. It holds job
  states (`Blocked`, `Ready`, `Running`, `Done`), executor usage and health,
  admission, failure propagation, and the way back: a job put back after a
  lost connection, and finished jobs reopened when their outputs were lost.
  A running job may have a second run on another executor (a backed-up
  straggler); either run can complete it. A placer function decides where a
  ready job goes. Tested by simulation.
- `place.rs`: the multi-executor cost model. A candidate costs
  `wait + ship + run × crowding`, crowding from 1.5 charged cores per
  physical core. A
  build short of cpu starts anyway, charged what is free. Lateness is
  measured against the job's slack, `harm` is what a placement does to the
  critical jobs already running, and `risk` is the host's overrun quantile
  times how much the estimate's source is doubted. A spare machine only
  gets what the build machines cannot start. The why and the numbers:
  `docs/explanation/executors.md`.
- `load.rs`: what a machine has free now. A sampler on each machine reports,
  every 5 s, the cpu its owner uses, the cpu the Nix daemon's builds use and
  the memory builds could have; a build machine lends all of that, a spare
  one less.
- `stage.rs`: makes a job's `.drv` closure and inputs valid on its executor:
  the executor substitutes what it can, the rest is copied in one stream per
  holder.
- `executor.rs`: an executor is a `Profile` (what the machine is: host,
  capacity in cores, memory and disk operations from the store's backing
  device, physical cores, platform, probed speed, role, and the RAM build
  dir its description found), plus a transport and a connection pool
  matched by options. The placer and the estimates
  read only the profile. It also implements `StoreQuery`.
- `drive.rs`: the run's decisions. `Core` keeps the scheduler, the
  estimates, what runs where and the report; each `round` takes the
  evaluator's growths, joins machines, reads their room, withdraws what an
  owner wants back, admits and places, and starts races; `finish` handles a
  run that ended, wins and cancels, losses and requeues, and records what
  it measured into history. Every 5 s it also looks for stragglers, starts
  their second runs, and cancels whichever run of a job loses. The head of
  the critical path is hedged on a second machine when that is likely to
  finish sooner. Builds and fetches run with `substitute = false`: the plan
  already decided what substitutes. Everything it asks of the machines and
  does to them goes through a `World`, and time comes only from
  `World::now`, so a scripted or simulated world gets the same decisions
  (`docs/research/simulator.md`).
- `run.rs`: the real `World`. Admitted jobs run on scoped threads and their
  completions come back on a channel; it probes, surveys and cancels on
  the executors' connections, and copies outputs home.
- `record.rs`: the run's record, `--trace` and `runs/*.json`: the plan with
  its edges, the executors' profiles, the digest of the history it read,
  and every decision in order.
- `stream.rs`: `triskaidekaphile stream`, building while the evaluator
  still evaluates. The line protocol (`{"drv"}`, `{"want"}`, `{"eof"}`,
  and nix-eval-jobs lines), and a planner that reads each derivation as
  it arrives. Nothing is planned before a root wants it; then its closure
  is checked against the home store and the substituters, misses kept for
  a minute. A miss does not make its dependents new. An evaluation that
  ends without naming a root fails rather than succeeding with nothing.
  The plan only ever gains nodes whose dependencies are older
  (`Plan::append`), so the scheduler takes them with `Scheduler::grow`.
  The design and the numbers: `docs/research/evaluator-protocol.md`.
- `machines.rs`: the machines file, `/etc/triskaidekaphile/machines`
  (`store URL` and `spare URL` lines), read when the command line names no
  store. The NixOS module (`nix/module.nix`) writes it.
- `fleet.rs`: what every machine is doing now, for `ps` and `top`: a
  thread per machine asking its daemon for active builds once a second,
  and one reading `/proc` snapshots through a small script, rates worked
  out here. `worker/active.rs` is the `QueryActiveBuilds` reply, typed.
- `tui.rs`: `top`'s screen (ratatui) and `ps`'s text.
- `telemetry.rs`: each run's trace (a `TkRun` span, a span per job) and
  gauges, over OTLP/HTTP JSON to the machine's collector, and a JSON copy
  under `$XDG_STATE_HOME/triskaidekaphile/runs/`.
- `main.rs`: the command line.

## Where the explanations are

| question | page |
|---|---|
| Why per-node requests, two lanes and critical-path order? | `docs/explanation/scheduling.md` |
| Where do the costs come from, and how wrong can they be? | `docs/explanation/measurement.md` |
| How does the bench stay repeatable? | `docs/explanation/bench.md` |
| What does more than one executor take? | `docs/explanation/executors.md` |
| What was tried and measured, and why it went? | `docs/explanation/history.md` |
| What does a build cost besides the build? | `docs/research/build-overheads.md` |
| What could the evaluator tell the scheduler? | `docs/research/evaluator-protocol.md` |
| Can dependents start before a build ends (cargo's pipelining)? | `docs/research/pipelined-derivations.md` |
| How would scheduling be tested without the bench (replay simulator)? | `docs/research/simulator.md` |
| How does the gRPC transport work? | `docs/explanation/grpc.md` |

## Conventions

- Rust 2024, `cargo clippy` clean, `cargo fmt`.
- Builds and tests run through `nix develop --command`.
- Comments say why. A pin or a workaround names its upstream issue and when
  it can go.
- A number in the README comes from a run that was watched, with the command
  that produced it.
