# Measurement

Where a job's cost comes from, and what is still a guess.

## The keys

History is never keyed on the drv path. A drv path changes with every edit
beneath it, so a history keyed on it is empty exactly when it is wanted.
iets' executors proposal makes the same argument. There are three keys
instead, asked in order:

1. **exact**: `build:x86_64-linux:openssl:shape:81a8350dda9cf48f`, the pname
   and the shape together. This is the same derivation but for its inputs'
   store paths and its version. When a library low in the graph changes,
   every derivation above it gets a new drv path and an output no cache
   has, and each of them is still the build it was. Its cost is assumed
   unchanged.
2. **pname**: `build:x86_64-linux:openssl`. The same package built another
   way: other flags, another nixpkgs' recipe. A derivation that is a step
   of its package rather than the package keeps its role in this key:
   `build:x86_64-linux:rhystic-tracker:role:<pname>-<version>-vendor`. The
   role is the name with the pname and version blanked and digits made
   `#` (`src/store/shape.rs`, `Role`), so a version bump, or a Python or
   Perl bump (`python#.#-<pname>-<version>`), keeps it. crane's vendor
   step sets no pname and reads as `rhystic-tracker`, the Rust build's
   pname: before roles it was planned at the build's 3,027 s on luna, and
the critical path of a fresh mixed-1 went from 6,080 s to 5,127. Over the
   84,103 derivations in luna's store, 308 pname records of the bench and
   live histories had a pname that more than one role shares (a package
   and its `-binlore`, `-env`, `-go-modules` or fhsenv parts, `lz4` and
   `python3.14-lz4`). The package itself has no role and keeps its key;
   2 records of one bench history (14 runs) belonged only to roles and are
   no longer found. The exact key needs no role: the shape already tells
   the steps apart.
3. **shape**: `build:x86_64-linux:shape:81a8350dda9cf48f`. The shape is a
   hash of the builder, its arguments, the environment and the kinds of
   input. Store paths, the derivation's own name, pname and version, long
   hashes and URL paths are blanked first, and every fixed-output input
   counts as one kind (`src/store/shape.rs`). A derivation built the same way
   as one seen before gets that one's costs.

On the precompile bench, all 133 crate unpack builds have one shape, all 23
uncached crate downloads have another, and every other derivation has a
shape of its own. A crate never built before therefore starts from the
cohort's measured costs instead of a 60 s prior. Every job is recorded under
all three keys. `triskaidekaphile plan` prints which tier each estimate came from
(`here:…`, `peer:…`, `learned:exact`, `learned:pname`, `learned:shape`, `typical`, `link`, `prior`).

The lower two keys are coarse. Two unrelated derivations can share a pname
or a shape. That is acceptable for a prior, and it must not be trusted as
more than one.

Times are kept in the seconds of a speed-1.0 host: a run's wall and cpu
time are divided by its host's speed before they are recorded, and the
placer multiplies estimates by the speed of the host it considers. A host's
speed is probed at the start of every run, as part of describing the
machine: three runs of a fixed awk loop, the fastest counted, against
250 ms for speed 1.0. It is not learned from builds. It was, from builds
whose expected time was itself a mix of earlier hosts' times, and that
never converged: on the wide bench every host still looked alike while
luna, pinned at 800 MHz by its cpu governor, took 667 ms on the probe
against Callisto's 225 ms, and its builds were that much slower.

A probe ranks machines by cpu alone, and builds are not all cpu. luna
probes 1.6× faster than Callisto, but builds on a spinning disk shared
with other work. Configure-heavy leaves took 2.3× as long there, and
ncurses 168-180 s against Callisto's 76-80 s. History normalized by the
probe alone read that as "gnused is slow" and "ncurses takes 300 s", and
predicted the same for Callisto. triskaidekaphile put 13 of 27 builds on luna and
the critical path with them, and lost to Nix (bench set `ram2`). So
build times are also kept per host, raw, under `KEY@HOST`, and an estimate
for a host takes, in order:

1. **Its own record** (`here:exact`, `here:pname`), as measured there.
2. **A peer's record** (`peer:…`): the package's time on another host,
   carried over by how the two compare (`History::compare`): a line
   through the packages both have built (10 s or more on each, at least
   three), in log time, so that this host's time is a power of the
   other's, with the power held between 2/3 and 1.5. Of several peers,
   the quickest guess counts.
3. **The shared, speed-normalized record**, scaled by the probe. A build
   that ran at under one core on average is taken to have waited on
   something, so a host that never ran it is assumed not to wait: its cpu
   time on one core, but not more than 4× better than it was.

Per-host history alone took the wide bench from losing to Nix to winning
(`ram3`: 234.9 s against 256.3 s), with Callisto getting 10-12 builds
instead of 5. Peers came next, for ncurses: Callisto/luna is 0.70 on the
leaves both built, so ncurses on Callisto is predicted at 126 s, not 272.

That comparison was first a single ratio, the median over the packages in
common, and it broke when saturn joined (`three1`). Small packages took
about as long on luna as on saturn, the big configure-heavy ones twice as
long, and with mostly small ones in common the median came out under 1.
In r2, five of the longest builds started on luna at 57 s predicted and
ran 170-190 s, and the run lost to Nix 209 s to 159 s. The line in log
time lets the ratio grow with the build. Over 256 leave-one-out
predictions from seven sets' histories, its error is 1.22x on average
against 1.29x for the median, 1.51x against 1.75x at the 90th percentile,
and it is no worse in any set.

Rates belong to a host, not to a derivation: download bytes per second
(`local`, `ssh:HOST`), copy bytes per second into a host (`copy:HOST`), and
NAR bytes per second a host unpacks (`unpack:HOST`). Transfers under 1 MiB
are left out, because they measure latency, not bandwidth.

Each new sample gets half the weight (an EWMA with α = 0.5). A package's
build changes between nixpkgs revisions, and the newest number is the best
guess for the next one.

## Wall time

Measured by the client around the daemon request. It includes the daemon's
own overhead for the request: goal setup, the substituter check the daemon
makes before it builds anything, and output registration. That overhead is
real time the job costs, so it belongs in the estimate. Staging inputs onto
another executor is measured separately and left out.

## CPU, memory and disk, from a cgroup

Every local `nix-daemon --stdio` child (a chroot store) goes into a cgroup
of its own (`src/worker/cgroup.rs`). Everything the daemon worker and its
builders do is accounted there, and a connection runs one job at a time. So
the difference across a job is that job:

- **cpu**: `cpu.stat`'s `usage_usec`.
- **memory**: `memory.peak`, which since Linux 6.12 can be reset through the
  file descriptor that reads it. A reset peak starts at the current usage,
  which still holds the page cache of earlier jobs on the connection. So
  what is recorded is the rise above the usage at the start of the job.
- **disk**: `io.stat`, bytes and operations, every device summed.

This needs cgroup v2 with `cpu`, `io` and `memory` delegated to the user,
which systemd's user manager does. triskaidekaphile creates its cgroups beside its
own (a cgroup with processes cannot have children with controllers) and
removes them at exit.

What one precompile run measured (fresh store, luna):

| jobs | n | wall | cpu | disk ops | disk MB |
|---|---|---|---|---|---|
| crate unpack builds | 207 | 1.8 s | 0.76 s | 56 | 1.2 |
| substitutes | 130 | 1.2 s | 0.62 s | 45 | 2.2 |
| crate fetches | 133 | 0.7 s | 0.13 s | 0 | 0.1 |
| `crane-utils` | 1 | 63 s | 280 s | 9,091 | 408 |

(The first two rows include unpack builds and crate fetches that were
substituted instead of run.) On a spinning disk, operations per second are
what run out, not bandwidth. An unpack build moves about a megabyte but
issues about 30 operations a second. So the disk dimension is block
operations per second. Its capacity comes from the store's backing device:
250 for a rotational disk, unlimited otherwise, or `--disk-iops`. Writeback
happens after the write, so a short job's writes can land in the next job's
count on the same connection. Averaged over many jobs and a shared shape,
that washes out.

## CPU time without a cgroup

The daemon reached over its socket runs builds as root in its own cgroup,
and over ssh or grpc the daemon is on another machine. There the figure
comes from the daemon. With `use-cgroups` (which needs the `cgroups`
experimental feature) each build runs in a cgroup of its own
(`nix-daemon.service/nix-build-uid-*`), and the builder's `killSandbox`
reads its CPU time from `cpu.stat` before removing it.

That figure does not come back in the reply. The protocol has fields for
it (worker protocol 1.37), and Nix 2.35 (Determinate Nix 3.24.5) leaves
them empty: a `drv^outputs` request is answered by a
`DerivationTrampolineGoal`, which builds a fresh `BuildResult` from its
subgoals' outcome and copies neither CPU nor start and stop times
(`derivation-trampoline-goal.cc`, `doneSuccess(BuildResult::Success{...})`).
`nix build --json` on the host itself prints `null` for all four. The
building goal does log its full result, CPU included, as a
`nix.build.result` metadata result. Determinate's daemon forwards that to a
client that negotiates the `stringly-results` protocol feature, as a
`STDERR_RESULT_STRINGLY` message with the result as JSON. The ssh proxy (a
user's `nix-daemon --stdio`) is itself such a client of the host's daemon,
and logs on what it is told, so it arrives over ssh too.

triskaidekaphile offers the feature and takes the CPU from the logged result
of the derivation it asked for (`worker::BuildResult::cpu`). Measured on
2026-12-12, a salted derivation that keeps four cores busy for about 20 s,
built once through each transport (`TRISKAIDEKAPHILE_LOG=1` prints the
reply and the logged figure):

| executor | negotiated | CPU in the reply | CPU logged | wall |
|---|---|---|---|---|
| `ssh-ng://callisto` | 1.38 | none | 89.8 s | 23.4 s |
| `grpc://callisto` | 1.38 | none | 90.1 s | 23.0 s |
| `daemon` (luna) | 1.38 | none | 81.7 s | 21.6 s |

Before this, every Callisto record in mixed-1's history had `cpu_s: null`,
and the build's CPU request on Callisto had to be borrowed from luna's
record.

On a daemon with neither `use-cgroups` nor this feature, the fallback reads
the daemon worker from outside. The worker is the process that reaps the
builder. When a process is reaped, the kernel adds its CPU time, and that
of everything it reaped, to the reaper's `cutime` and `cstime` in
`/proc/PID/stat`. A builder that burns four cores for three seconds reads
as 12.1 s through a chroot store's child and 11.9 s through the system
daemon. Over the socket, triskaidekaphile serialises its own connects and
takes the one new `nix-daemon` process that appears as its worker. A
daemon on another machine has no such fallback.

Which source a job's numbers came from is its `Usage`
(`src/worker/usage.rs`): `Cgroup` (all four, a local chroot store),
`Daemon` (the build's own cgroup as the daemon reports it: CPU, and memory
and disk where the daemon has them, below), `Reaped` children (CPU only),
or `Unmeasured`. A field no source reached is absent, so "not measured"
cannot be read as a zero. `--trace` writes it as `measured_by`.

## Memory and disk on another machine

The build's cgroup on the host has `memory.peak` and `io.stat`, readable
by any user while it exists, but Nix removes it when the build ends, before
it replies, and stock Nix reads only `cpu.stat` on the way
(`linux::destroyCgroup`). A reader on the side (a
second ssh, the load sampler, or `QueryActiveBuilds`, which reports each
running build's resident memory) can only sample the cgroup while the
build runs. The last sample misses the final interval, and a sampled peak
misses any spike between samples. A build's memory often peaks at its end,
in the link. A lower bound is the wrong error for a memory request: it
packs builds that then run out of memory. The host's
`nix-daemon.service` cgroup keeps a removed child's CPU and disk counts,
but every concurrent build on the host adds to it, so it says nothing
about one job.

So the fix is in Nix. nixconf carries a patch on its nix-src pin
(`.tack/patches/nix-src/`, not upstream yet) that has `getCgroupStats` read
`memory.peak` and `io.stat` next to `cpu.stat`. They go into `BuildResult`,
and so into the logged `nix.build.result`, as
`"memoryPeak": <bytes>` and `"blockIo": {"readBytes", "writeBytes",
"readOps", "writeOps"}`, every device summed. The wire format is
unchanged; they arrive the same way the CPU time does
(`worker::Built::parse`), and `Usage::Daemon` carries them. In nix-src's
cgroups VM test, a build that holds 200 MB and writes 50 MB with fsync
logs `memoryPeak` 202,735,616 and `writeBytes` 52,428,800 in 13
operations, read by a client through the daemon.

Each one is there only if the daemon enabled that controller for its
builds' cgroups, which it does at startup and only if its service cgroup
is then free of processes. luna's daemon was not after its 2026-12-10
restart: workers of the older daemon were still in it (the unit has
`KillMode=process`), the daemon logged "could not enable cgroup
controllers", and its builds' cgroups have `cpu.stat` and nothing else.
Callisto's have `cpu io memory pids`. A field the daemon did not report
stays absent, and such a job's memory and disk come from the priors or
a local chroot store's record of the same build, as they did for every
remote job before.

Two differences from triskaidekaphile's own cgroup. The build's cgroup is
new for the build, so its `memory.peak` is already the build's own,
without a rise to subtract; and it holds the builder only, not the daemon
worker. `io.stat` is block-layer IO, so writes still dirty in the page
cache when the build ends are not counted (written back later, they are
charged to a cgroup that is gone). Both count tmpfs pages the build
wrote as memory, which is what deciding whether a build's scratch
directory fits in RAM needs.

## Build dirs in RAM and on disk

A build whose build dir was in RAM (`docs/explanation/scheduling.md`)
measures something else. Its memory peak counts its whole scratch tree,
which tmpfs cannot reclaim, and its scratch never reaches the block layer.
On disk the peak counts the scratch's page cache, unless the kernel
reclaimed it, and the scratch shows in `io.stat` as it is written back.
Measured on luna on 2026-12-12, one salted build of each, through the
daemon, the scratch tree's size taken at the end of the build:

| package | scratch | peak on disk | peak in RAM | IO on disk | IO in RAM |
|---|---|---|---|---|---|
| gnused | 20.3 MB | 74.9 MB | 73.9 MB | 10.7 MB | 0.7 MB |
| ncurses | 30.6 MB | 610 MB | 576 MB | 16.7 MB | 3.9 MB |
| pcre2 | 20.8 MB | 1,128 MB | 1,132 MB | 10.5 MB | 5.1 MB |

So a record keeps runs in RAM apart (`Sample::ram`, after
`Measured::scratch`). Mixed in, one run in RAM of a build with a 3 GiB
scratch tree would raise its memory charge on disk by 3 GiB, and its
disk operations would fall to what its outputs need. Wall and cpu time
stay shared: they are what the build takes on that host. A peak in RAM is
kept as the higher of the newest and the average, since it bounds a hard
limit.

Disk writes are no bound on the scratch: gnused wrote 6.5 MB for its
20 MB tree. luna's btrfs compresses with zstd, and a file deleted before
writeback is never written.

CPU time divided by wall time is the build's average parallelism. That is
what its CPU request is learned from. The two are kept together
(`history::Rate`): a record's cpu is divided by the wall time of the runs
that measured it, not by its wall time over every run. A shared record
takes runs from every host, and a host over ssh measures none, so the
old record divided luna's cpu by luna's and Callisto's walls: in mixed-1,
cockatrice read 4.6 cores there against luna's own 3.9. A host that
measures no cpu is charged the build's parallelism from its shared record,
which holds only measured runs; its own record says nothing about cpu.

Version 1 history files had one wall time and an unpaired cpu figure. On
load, a host's own record keeps both (a host measures every run or none:
5 of luna's 1,883 records had no cpu). A shared record whose host records
all measured keeps its pair. One whose host records disagree keeps its
cpu over a wall time rebuilt from the measuring hosts' own parallelism.
Over the bench and live histories that re-paired 8-25 shared records per
multi-host history (5 of 192 in the live file) and dropped none; files
from before host records are kept as they were.

## Priors

Each prior is chosen on the slow, large side. A cold run then oversizes jobs
(less overlap) rather than oversubscribing the machine:

| job | lane | cpu | memory | disk ops/s | duration |
|---|---|---|---|---|---|
| substitute | net | 0 | 128 MiB | 20 | 0.3 s + bytes / 25 MB/s |
| prefetch | net | 0 | 64 MiB | 0 | 0.3 s + bytes / 25 MB/s |
| import from the NAR cache | cpu | 0.5 | 128 MiB | 20 | NAR bytes / 30 MB/s (spinning) or 150 MB/s |
| fetch | net | 0 | 256 MiB | 5 | 10 s |
| build, `preferLocalBuild` | cpu | 0.25 | 256 MiB | 10 | 1 s |
| build, `enableParallelBuilding` | cpu | all cores | 1 GiB per core | 150 | 60 s |
| build | cpu | 1 | 1 GiB | 30 | 60 s |

Once a pname or a shape has samples, the measured numbers replace these:
duration, the CPU request (average cores), memory (the peak plus a quarter)
and disk (average operations per second).

A build no key knows, once history has measured three or more builds of
10 s or longer, is charged the median of those instead of the last two rows:
their median parallelism (at least one core) and median wall time
(`History::typical_build`, shown as `typical`). "Every core for 60 s" made a
cold run build one parallel job at a time per machine, where Nix runs eight,
each on every core.

Estimates are not fixed for the run. After every build or fetch, what is
still to run is costed again, and the critical-path ranks with it, so a
cold run learns from its own first builds: the typical build and the cost
of a shape it has just met.
