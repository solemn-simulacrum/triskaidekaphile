# Scheduling

Why triskaidekaphile asks the daemon for one node at a time, why it has two lanes,
and why ready jobs go critical-path first.

## What Nix does

The daemon schedules goals as it discovers them. A build takes one of
`max-jobs` slots and is told it may use `cores` cores. Substitutions have
their own pool, `max-substitution-jobs`. Three things follow:

- **Slots are not resources.** A configure script and a `make -j` both take
  one slot. With `max-jobs = 8` and `cores = 0`, eight parallel builds can
  each start eight threads. With `max-jobs = 1`, one serial build leaves
  seven cores idle.
- **A fixed-output derivation is a build.** `fetchurl`, `fetchgit` and crate
  or npm vendoring hold a build slot while they wait on the network. A big
  compile that holds the other slots keeps them waiting, and a burst of
  fetches can keep the compile waiting.
- **Order is discovery order.** No goal knows how long it takes, so the
  chain that bounds the makespan has no priority.

## What triskaidekaphile does instead

**The whole plan is known first.** Except for IFD, the closure is fixed
before anything builds. `plan` asks the store what it has and what its
substituters have, and decides every node before the first job starts. Each
substitutable path is its own node, and so is each missing reference, so the
toolchain's 300 downloads are visible to the scheduler and not hidden inside
one daemon goal.

**One node per request.** Each admitted job is one `BuildPathsWithResults`
on its own connection, and only after its inputs are valid. The daemon never
has a choice to make, so the order is triskaidekaphile's order. A connection is one
daemon worker process with its own build slots, so concurrency is the number
of connections, and triskaidekaphile sets that number.

**A resource vector per job.** Each job is charged `(cpu, memory, network
slots, disk operations per second)` against its executor's capacity. It is admitted only while every
dimension has room. This is how Kubernetes requests and YARN containers
work. Dominant resource fairness is the same idea between users, and there
is only one user here.

**Two lanes.** A substitute, and a fetch that is not CPU-bound, is charged a
network slot and no CPU. A build is charged CPU and no slot. Memory and disk
are charged in both. So a compile that takes all eight cores does not block the
downloads, and 24 downloads in flight do not block the compile. A fetch that
history shows burning more than half a core (a vendoring step that compiles
something, say) moves to the CPU lane, because its demand vector says so
and not because of its class.

**Request and limit.** A build's request (its charge) is learned. Its limit
is the machine: `NIX_BUILD_CORES` is always the executor's core count. A
request learned while the build was capped could never grow past the cap,
so only the request is learned and the limit stays at the machine.

**Critical path first.** Each node's rank is its expected duration plus the
largest rank of anything that needs it (HEFT's upward rank). Ready jobs are
admitted highest rank first. A CPU job that does not fit reserves the CPU
lane: no lower-ranked CPU job starts before it. Without the reservation, a
stream of small builds could keep a big build on the critical path waiting
forever. Network jobs are not held back by it.

**Feed idle cpu.** Upward rank assumes a job can start as soon as its inputs
are ready, and two lanes break that. With learned costs, the toolchain
downloads rank above every crate download and fill the network lane. The cpu
idles, then the crates' unpack builds arrive together and compete with the
critical compile. So while less than half the cpu is in use, a job that is
the last missing input of a build goes ahead of rank, though never ahead
of the critical path itself. [history.md](history.md) has the traces that
showed both halves of that rule.

**Downloads out of order, where it pays.** The daemon substitutes a path's
references before it downloads the path. On the bench, `rustc` cannot
start downloading until `llvm-lib` is valid. triskaidekaphile can download the
compressed NAR itself into a local cache at any time, and the daemon
imports from there (`src/prefetch.rs`). But the daemon streams a substitute,
overlapping download and unpack, and an import unpacks only after the
download. With `r` when the references are valid, `d` the download and `u`
the unpack, a path is prefetched only when `max(d, r) + u < r + max(d, u)`,
with `d` and `u` learned per host. On luna an unpack is CPU-bound in the
daemon at 20–36 MB/s, so the rule prefetches the small libraries that wait
on long chains and lets `llvm-lib` and `rustc` stream.

## What it costs

- **A cold run is pessimistic.** With no history, a build that sets
  `enableParallelBuilding` asks for every core. Such builds then run one at
  a time. This is safe but slow when many small parallel builds are ready
  together. The first run is the price of the second.
- **One request per node.** Each request starts a goal in the daemon. That
  is cheap on a unix socket and over a long-lived ssh connection, but it is
  not free.
- **References first, still.** Registration has to go references first. On
  luna, unpacking `llvm-lib` (618 MB) and `rustc` (1.1 GB) takes as long as
  downloading them, so prefetching cannot take that chain much below
  `llvm-lib`'s download plus `rustc`'s unpack.
- **The reservation is strict.** It is not EASY backfilling. A small job that
  would finish before the big one could start still waits. This is
  conservative, and it is the next thing to change once traces show the
  idle time.
