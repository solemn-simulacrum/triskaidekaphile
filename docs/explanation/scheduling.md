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

**A build dir in RAM, where it fits.** Under load, luna's configure-heavy
builds ran about 2.4x faster with their scratch tree (Nix's `build-dir`)
on a tmpfs than on its shared spinning disk (`ram1`). But no machine of
the pool has swap, so a full tmpfs fails the build. Every build-pool
member offers a tmpfs at `/nix/var/nix/builds-ram`, a quarter of its RAM
(nixconf). triskaidekaphile finds it when it describes the machine, with
its free space, and gives it to a build per run (`src/scratch.rs`):

- Only a build that history has measured, through its exact or pname key.
  A build never measured stays on disk, and so does one whose run in RAM
  failed on that host before.
- A build that ran in RAM before asks for its peak memory there and a
  quarter more: tmpfs pages count in the build's memory, so the peak bounds
  the scratch. One that ran only on disk asks twice that, for its first
  run in RAM: on disk the page cache of its scratch counted in its peak
  too (within 6% on three builds), unless the kernel took some back.
- It goes in RAM only if both the tmpfs and the machine's memory have
  room for that now. Its memory charge then grows to it. Otherwise it
  builds on disk, as admitted: RAM never makes a build wait.
- A run that fails in RAM is not a failed build. It is built again on
  disk, and on that host it stays on disk from then on.

The decision is made at launch, after admission and placement, so it never
changes where a build goes or when. The override reaches the daemon in
`SetOptions` over a socket and grpc, and on the proxy's command line over
ssh. All three need a trusted client: `build-dir` is a restricted
setting, and an untrusted client's is ignored. A connection that is not
trusted is not sent one. Chroot stores never get one, since their daemon
builds as the user and cannot write root's tmpfs.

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

On a real deploy (five hosts' systems after a pin update, about 710
substitutes, `bench/update.sh`), the rule's choice was what won: 318 s and
279 s against Nix's 364 and 389 (`update-4`, `update-5`). Prefetching none
took 431 s, prefetching all 708 took 479. A prefetched NAR is written
twice, into the NAR cache and then into the store, and with every path
that second write cost more than downloading out of order saved. The NAR
cache defaults to a temporary directory, which on luna is the root SSD
that also holds `/nix/store`. Whether that write is why Nix won the same
deploy in the day (`update-6`, `update-7`) is untested: `update-8` meant
to try the cache in RAM, but `stream` never prefetches, and the run-to-run
spread it found instead is larger than the day/night gap
(`docs/explanation/bench.md`).

**Building while it evaluates.** `triskaidekaphile stream` reads the
evaluator's derivations as they are made, one JSON line each (`{"drv":
PATH}`, `{"want": PATH}`, `{"eof": true}`, or nix-eval-jobs' own lines),
and plans as they come, so substitutions start before the evaluation is
over. iets with the derivation feed (`IETS_DRV_FEED`, the `drv-feed`
branch of our iets fork) writes these, with each derivation's ATerm in the
line so it is not read back from the store. Three rules came out of a real
deploy, where the first version planned 1,372 builds for an update whose
every system CI had already built:

- Nothing is planned before a root wants it. A derivation arriving is read,
  checked against home and matched against what the caches were heard to
  say, no more.
- A derivation is not taken for new because an input missed in the caches.
  Missing from every cache is not "nobody built it": derivations that never
  substitute (`allowSubstitutes = false`: setup hooks, config files) miss
  everywhere, and CI pushes runtime closures, not build-time inputs.
- A remembered miss is trusted for a minute, not an hour: a deploy is often
  evaluated right after CI pushed its systems.

An evaluation that names no roots fails: iets' eval-jobs, every attribute
failed, sent only `eof` down the feed, and the run had ended "0 jobs, 0
failed", a deploy that did nothing and said so successfully.
`docs/research/evaluator-protocol.md` has the protocol and its rounds.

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
