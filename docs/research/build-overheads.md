# What a Nix build costs besides the build

Research, 2026-12-10. Scheduling is out of scope here. This is everything
else that costs wall time when luna, Callisto or saturn builds one
derivation: the sandbox, the daemon, the store, IO, and kernel and config
settings. It is ranked by expected impact on a rebuild of 20-30 nixpkgs
packages of 10 s to 3 min each, which is what `bench/wide.nix` is.

Nothing here was benchmarked: benches were running on all three machines.
The evidence is Nix's source (Determinate Nix v3.24.5, cloned shallow into
/tmp), the daemons' own OpenTelemetry traces in luna's Tempo, read-only
looks at sysfs and configs, a few dozen narinfo requests, and other
people's published measurements. Every finding has a script under
`bench/` to measure it between bench sets.

Source references are to `DeterminateSystems/nix-src` at tag `v3.24.5`
(Nix 2.35.6), paths under `src/`.

## The ranking

| # | what | expected effect on the wide bench | confidence |
|---|---|---|---|
| 1 | luna's build dir on the shared spinning disk | up to 2.4x on luna's configure-heavy builds under load, nothing when quiet | measured (`ram1`, `ram3`) |
| 2 | the daemon asks 9 substituters, one at a time, before each triskaidekaphile build | 1.1-1.4 s per build on every host, ~4% of a run's critical path | measured (traces) |
| 3 | Retbleed IBRS on Callisto | maybe 3-10% on Callisto's builds | others' numbers |
| 4 | daily `nix-optimise` and other timers landing in a bench | one disturbed round now and then | measured (journal) |
| 5 | `build-poll-interval = 5` | ~2.5 s per wait in Nix's pool, ~0 for triskaidekaphile | source |
| 6 | ssh-ng copies: 2-5 MB/s measured, compression off | a few s where outputs cross machines | one sample each, unexplained |
| 7 | output registration (two reads of each output, two metadata walks) | ~40 ms per 1,000 output files | others' numbers |
| 8 | sandbox setup (namespaces, one bind mount per input) | ~10 ms per build | others' numbers plus a count |
| 9 | kernel and filesystem knobs (dirty ratios, THP, btrfs compression) | small, and on luna superseded by #1 | guess |
| 10 | ccache/sccache in the sandbox | none on a real rebuild; misleading on the bench | reasoning |

Items 7 and 8 are what people usually mean by "Nix overhead". Together
they cost tens of milliseconds per build. For builds of 10 s and up they
are not worth touching, except that `use-cgroups` (in #8) buys a
measurement triskaidekaphile wants anyway.

The daemons run at `SCHED_IDLE` with I/O class idle (nixconf
`modules/base/nixos-default.nix`). That is being tested separately, so it is
only noted under each finding where it changes the picture.

---

## 1. luna's build dir: a busy spinning disk, and an `rm -rf` after every build

**What.** luna's `build-dir = /pool/nix-build` (nixconf
`hosts/luna/configuration.nix`) is on `sdb`, a spinning 3.6 TB btrfs
(`compress=zstd:3,noatime`, mq-deadline) that also holds Prometheus, the
media stack and other sessions' cargo builds. The store itself is on the
SSD (`sda`, ext4). Callisto and saturn leave `build-dir` unset, so they build
in `/nix/var/nix/builds` on their root filesystems: ext4 on an SSD (idle,
I/O pressure 0) and btrfs `zstd:1` on an NVMe that is 92% full.

What lands in the build dir is the unpacked source and every intermediate
file. Outputs do not: the sandbox's `/nix/store` is
`/nix/store/<drv>.chroot/root/nix/store`, on the store's filesystem, "so that
the build outputs can be moved efficiently" (`libstore/unix/build/chroot.cc`,
`chroot-derivation-builder.cc` `prepareSandbox`). So no cross-device copy
happens at the end. The cost is all in the scratch tree.

**Evidence.**

- Bench set `ram1`: building home's jobs in `/run/tk-nix-build` (tmpfs)
  made configure-heavy builds about 2.4x faster under load from other
  sessions, for Nix as well (README). `ram3`: with luna quiet, no
  difference.
- The daemon deletes the build tree synchronously, before it reports the
  build done: `unprepareBuild()` calls `registerOutputs()` and then
  `cleanupBuild(true)`, which does `deletePath(topTmpDir)`
  (`libstore/unix/build/derivation-builder.cc`, lines 195-258 and
  1742-1770). On luna that is an `rm -rf` of an unpacked source tree plus
  objects, on the btrfs HDD where deleting a bench chroot store keeps the
  disk busy for minutes (why `bench/run.sh` deletes at the end and waits for
  I/O pressure to fall). Every build waits for it.
- The daemon's I/O is class idle, and mq-deadline honours I/O priority:
  `/sys/block/sdb/queue/iosched/prio_aging_expire` is 10000, so an idle-class
  request can wait up to 10 s behind best-effort I/O from the other
  services. Page-cache writeback goes out as the flusher's I/O, not the
  build's, but btrfs metadata reads (lookups and unlinks in a cold tree) are
  the build's own.
- btrfs `compress=zstd:3` compresses every intermediate write on a
  4-core machine, for files that are deleted seconds later.

**Impact.** Big when luna is loaded, as it usually is (load 5-8 while
writing this, I/O "some" pressure 6-9%). Nothing when luna is quiet. On
Callisto (idle SSD) there is little to gain. saturn's NVMe is fast, but a
92%-full btrfs allocates slowly; measure before changing anything.

**Risk.**

- tmpfs is RAM. luna has 31 GiB, about 21 GiB available, and **no swap**.
  A build dir that outgrows its tmpfs fails with ENOSPC. Without a size cap,
  or with a cap past what is free, it brings in the OOM killer for luna's
  services. The Windows ISO build (~25 GB, the reason the build dir moved to
  `/pool`) cannot fit.
- `keep-failed` builds stay in RAM until removed (NixOS/nix#6719).
- Nix refuses a `build-dir` with any world-writable ancestor, sticky or not
  (`checkNotWorldWritable`, `derivation-builder.cc:368`, applied when build
  users are in use), so nothing under `/tmp` or `/dev/shm`. Since Nix 2.30
  the default is `/nix/var/nix/builds`, not `$TMPDIR` (release notes
  rl-2.30, "`build-dir` no longer defaults to `$TMPDIR`"); Determinate does
  the same (`LocalBuildStoreConfig::getBuildDir`, `local-store.cc:88`).
- The bench's `/run/tk-nix-build` sits on `/run`, which is capped at 8 GB
  (25% of RAM) and shared with everything else in `/run`. That's fine for an
  experiment, but don't make it the default.

**Declaratively.** A tmpfs of its own on the default path, so the
permission rule holds and nothing else shares it:

```nix
# hosts/luna/configuration.nix
fileSystems."/nix/var/nix/builds" = {
  device = "tmpfs";
  fsType = "tmpfs";
  # Below what luna has free with its services up; a build past it fails
  # with ENOSPC instead of waking the OOM killer.
  options = [ "mode=0755" "size=12G" "noatime" ];
};
nix.settings.build-dir = "/nix/var/nix/builds";
systemd.services.nix-daemon.unitConfig.RequiresMountsFor = [ "/nix/var/nix/builds" ];
```

For builds too big for that, there are three ways out, in order of how
well they fit:

1. **Per job, from triskaidekaphile.** `build-dir` is a setting a trusted
   client may set per connection: `ClientSettings::apply`
   (`libstore/daemon.cc:292-360`) applies any override from a trusted
   client, and each connection is its own forked worker. (Built; see the
   end of this section.) The idea as first written: make it a choice per
   job: a build whose learned footprint fits the tmpfs gets the RAM dir,
   anything else or anything unknown gets `/pool/nix-build`. Over ssh it
   has to go on the remote command line (`--option build-dir …`), like
   `cores`, because a user's `nix-daemon --stdio` proxy does not forward
   `SetOptions`. Two consequences for the scheduler: on a RAM build dir, the
   job's build-dir bytes are memory and must be charged as memory on that
   executor; and the footprint has to come from somewhere. A chroot-store
   job's `memory.peak` includes tmpfs pages (shmem is charged to the
   faulting cgroup), and `io.stat` write bytes give an upper bound. For
   jobs on the system daemon, nixconf's nix-src patch logs the build
   cgroup's `memory.peak` in `nix.build.result`, tmpfs pages included
   (`measurement.md`).
2. **Per command, for plain Nix.** A trusted user can pass
   `--option build-dir /pool/nix-build` to `nix build`, and it is forwarded
   in `SetOptions`. Put that in the justfile recipe that builds the ISO.
3. **Swap behind the tmpfs.** With swap, tmpfs pages can be paged out, so
   a cap above free RAM degrades instead of failing. zram (`zramSwap.enable`)
   compresses objects 2-3x. A swap device on a disk other than `sdb` makes
   the tmpfs a real fallback. Either one changes how luna behaves under
   memory pressure for everything, so this is a host decision, not a build
   one.

If tmpfs is not wanted, the next best thing on luna is to keep the build
dir off `sdb`. Root is 74% full now (57 GB free, not the 93% from before).
Otherwise give `/pool/nix-build` its own subvolume with
`btrfs property set /pool/nix-build compression none`.

**Measure.** `bench/build-ab.sh` rebuilds a real package (default
`gnused`, the kind the wide bench is full of) under two arms, interleaved,
and records I/O pressure and load at each start:

```sh
bench/build-ab.sh -n 5 -t builddir 'build-dir=/pool/nix-build' 'build-dir=/run/tk-nix-build'
```

Run it twice: once with luna as loaded as it usually is, once as quiet as
it gets. `ram1` and `ram3` say the answer depends on exactly that.

**Measured 2026-12-10, afternoon** (`bench/results/2026-12-10-ab-gnused-builddir-*`,
4 builds per arm, interleaved): disk median 50.9 s (49.4-91.5), RAM median
48.2 s (48.1-51.5). In the middle, 5%. The one slow disk build (91.5 s,
load 7.8) was the set's first, and another agent's iets test run and
release build overlapped the set's first minutes, so that outlier is most
likely the compile, not the disk. What this set shows is the 5%, and
nothing about the tail; a rerun on a luna under its usual load is needed
for that.

**Built, 2026-12-12.** The three open questions, answered:

- *A RAM dir the machine offers*: nixconf mounts a tmpfs at
  `/nix/var/nix/builds-ram` on every build-pool member, a quarter of its
  RAM, and leaves Nix's own `build-dir` as it was. triskaidekaphile's
  machine description reports its free space.
- *Which builds fit*: the daemon's `memoryPeak` counts tmpfs pages, so a
  run in RAM measures its scratch. A run on disk counts its scratch's page
  cache, which was within 6% of the RAM peak on three builds, so a first
  run in RAM is given twice its disk peak. Block-IO writes undercount the
  scratch (zstd, and files deleted before writeback), so they are not used.
  A build no run measured stays on disk. A run that fails in RAM is built
  again on disk and kept there on that host.
- *Sharing*: each run in RAM holds its share of the tmpfs until it ends,
  and its memory charge counts it.

The rule is in `docs/explanation/scheduling.md`, and the measurements
are in `docs/explanation/measurement.md`. Checked on luna (before the
tmpfs was deployed, with `TRISKAIDEKAPHILE_RAM_BUILD_DIR=/run/tk-nix-build`):
gnused, known from one disk run at 71.4 MiB, got 179 MiB of the tmpfs, and
its builder's `/build` was a tmpfs. gnugrep, never measured, built on
btrfs. Over ssh-ng and grpc, Callisto's daemon got the override:
pointed at `/dev/shm`, it refused the world-writable path, and both builds
were built again on disk with 0 failed. Whether it pays on a real run
under load is a bench set's to say: `triskaidekaphile-pool` against
`triskaidekaphile-pool-disk` in `bench/pool.sh`.

---

## 2. The substituter check before every triskaidekaphile build

**What.** Before the daemon builds a derivation it tries to substitute the
outputs (`libstore/build/derivation-goal.cc:90`, gated on `useSubstitutes`).
For each output it asks the substituters **one after another**, awaiting
each answer (`substitution-goal.cc:79-110`, the `for (const auto & sub :
subs)` loop around `queryPathInfo`). A miss is remembered in the daemon's
narinfo cache for `narinfo-cache-negative-ttl` (3600 s), but only if this
daemon asked before.

`nix build` warms that cache itself: its `queryMissing` asks the daemon
about everything at the start, in parallel. triskaidekaphile asks the caches
directly at plan time (docs/explanation/history.md, "Asking the
substituters at plan time"), so the daemon's cache is cold when each build
arrives. Nix's own remote builds use `BuildDerivation`
(`nix/build-remote/build-remote.cc:368`), which goes straight to
`DerivationBuildingGoal` and asks nobody. So this cost lands on
triskaidekaphile only.

**Evidence.** Determinate Nix exports a span per narinfo request. From
luna's Tempo, the `SubstitutionGoal` for a build's own output just before
its `Build` span, over the last 8 hours:

| host | client | builds | check, median | build, median |
|---|---|---|---|---|
| luna | triskaidekaphile (`daemon connection`) | 24 | 1,137 ms | |
| luna | `nix build` | 52 | 10 ms | |
| saturn | mostly triskaidekaphile | 79 | 1,116 ms (765-4,022) | 15.8 s |
| callisto | triskaidekaphile | 28 | 1,391 ms (1,211-2,025) | 60.0 s |

One trace, gnused on saturn: hestia x86 18 ms, hestia aarch64 9 ms,
cache.nixos.org 199 ms, then five cachix caches at 152-174 ms each,
cache.nixos-cuda.org 117 ms, 1,163 ms in all, then a 70.6 s build. From
luna, on a kept-alive connection, a 404 takes ~160 ms from cachix, ~130 ms
from cache.nixos.org, ~40 ms from cache.nixos-cuda.org and ~2 ms from the
local hestia.

**Impact.** About 1.2 s per build on every host, before any work. That's
7% of saturn's median build and 2% of Callisto's. On the wide bench's
critical path (chains three or four builds deep, ~100 s runs) that comes to
~4 s, about 4%. Across 27 builds it is ~30 s of machine time.
`SCHED_IDLE` does not touch it: it is network wait.

**Risk.** None to correctness when triskaidekaphile has already decided
the path is not substitutable. With `substitute = false` the daemon also
will not substitute a missing *input*, which staging already makes valid.

**Fix.**

- In triskaidekaphile, not nixconf: send build jobs with `substitute =
  false`. That is a fixed field of `SetOptions`, which any client may set
  (`daemon.cc:302`), but it also turns off substitution in `queryMissing`
  (`Store::substitutePaths`), which staging relies on. So it needs
  connections of its own. The connection pool is already matched by
  options (`src/executor.rs`). Over ssh, the user proxy swallows
  `SetOptions`, so put `--option substitute false` on the remote command
  line, as with `builders` and `cores`. The other route is
  `BuildDerivation`, which `docs/explanation/executors.md` lists under "Not
  done". It skips the check by construction and the `.drv` upload with it.
- In nixconf, for Nix as well: every substituter in the list costs ~160 ms
  per miss, per build, wherever the cache is cold. The list in
  `modules/base/nixos-default.nix` has five cachix caches.
  `nixos-raspberrypi` is only useful for aarch64, and `niri` and `nvf` only
  for those packages. Narrowing the list helps Nix on any cold-cache path
  (remote `BuildPaths`, `nix-store --realise` of a fresh drv). It is a
  convenience tradeoff for you to call, not a fix.

**Measure.** `bench/substituter-misses.sh [HOST...]` prints each
substituter's kept-alive 404 time and their sum per host, then the same
per-build check from Tempo, per host and client. It is cheap and read-only.
For the end-to-end effect:

```sh
bench/build-ab.sh -n 6 -t subcheck 'substitute=true' 'substitute=false'
```

Expect B to be ~1.2 s faster per build and nothing else.

---

## 3. Retbleed IBRS on Callisto

**What.** Callisto (i7-6700HQ, Skylake) reports `retbleed: Mitigation: IBRS`,
plus PTI for Meltdown and buffer clearing for MDS. IBRS on Skylake is the
expensive one. Its kernel has `CONFIG_MITIGATION_CALL_DEPTH_TRACKING=y`
(read from `/proc/config.gz`), so the cheaper `retbleed=stuff` is available.
luna (Haswell) is not affected by Retbleed and pays PTI, retpolines and MDS
clearing. saturn (Comet Lake) has enhanced IBRS and no PTI, and has little
to gain.

**Evidence.** Phoronix on a Skylake Xeon E3 v5: across affected workloads,
the default state ran at 89% of `retbleed=off` and 80% of
`mitigations=off` ([Retbleed impact, Skylake](https://www.phoronix.com/review/xeon-skylake-retbleed/4)).
`retbleed=stuff` (Call Depth Tracking, Linux 6.2+) won back 15% geomean over
the IBRS default ([Call Depth Tracking on Skylake](https://www.phoronix.com/review/skylake-retbleed-stuff/6)).
Those are syscall-heavy workloads. A compile is mostly user time, but
configure scripts, which most of the wide bench's leaves spend their time
in, are fork/exec-bound, and that is where the kernel entry cost shows.

**Impact.** A guess: 3-10% on Callisto's configure-heavy builds, less on
long compiles. It needs a reboot, so it can only be measured across boots.

**Measured 2026-12-10, 21%.** The owner chose `retbleed=off` with
`spectre_v2=retpoline` (nixconf 96385112). A salted gnused built on
Callisto itself (`--builders ''`, max-jobs 1, Callisto otherwise idle), 4
times each side of the reboot: with IBRS 67.7, 72.0, 67.5, 67.5 s (median
67.6); after, 61.5, 53.1, 53.4, 53.4 s (median 53.4; the first is the
page cache cold after boot). Far more than the guess: configure scripts
are nearly all fork/exec and small syscalls. A host setting, not a
scheduler gain, so it stays out of the README's comparisons.

**Risk.** `retbleed=stuff` is still a mitigation, the one upstream offers
for this case. `mitigations=off` is not recommended for luna: it is a
home server with exposed services and it runs builds' arbitrary code.
After boot, check that `/sys/devices/system/cpu/vulnerabilities/retbleed`
says "Mitigation: Stuffing". The kernel only takes `stuff` together with
retpoline for Spectre v2, so set both.

```nix
# hosts/callisto/configuration.nix
boot.kernelParams = [ "spectre_v2=retpoline" "retbleed=stuff" ];
```

**Measure.** `bench/build-ab.sh -n 4 -t boot-ibrs '' ''` on Callisto before
the reboot and `-t boot-stuff` after. `env.txt` records the cmdline and the
mitigations in force. Compare the two sets' medians, and run both while
Callisto is otherwise idle.

---

## 4. Store maintenance in the middle of a bench

**What.** Every host runs `nix-optimise.timer` daily at 03:45 with a
30-minute random delay and `Persistent=true`. `nix-gc.timer` runs Mondays at
00:00 and `fstrim` weekly. Determinate's `nix store optimise` is
multi-threaded (release notes, nix-src#492).

**Evidence.** From the journals: luna's run took 1 min 18 s to 1 min 43 s
of wall time and 2-6.5 CPU-minutes, read 6.7-13.9 GB and peaked at 7-9 GB of
RAM. Callisto's took ~1 min and read 5-16 GB. saturn was asleep at 03:45, so
`Persistent` ran it at **09:07 today**, during the day's benches (1 min 13 s,
3.6 CPU-minutes, 12.8 GB read, 9 GB peak). It runs at the same idle
priority as the builds, so they share the machine evenly.

**Impact.** One round in a set every so often, not a per-build cost. It is
worth knowing when a single round is an outlier.

**Fix.** Have `bench/pool.sh` wait while `nix-optimise`, `nix-gc` or
`fstrim` is active on any of the set's hosts. Its `quiet_machines` is the
place. And/or:

```nix
nix.optimise.dates = [ "Sun 04:00" ];   # weekly instead of daily
systemd.timers.nix-optimise.timerConfig.Persistent = lib.mkForce false;
```

Turning on `auto-optimise-store` instead would move that cost into every
build's registration (`optimisePath` reads and hashes each new file,
`derivation-builder.cc:1658`), which is the wrong place for it.

---

## 5. `build-poll-interval = 5`

**What.** When a goal can't proceed it sleeps in `waitForAWhile`, and the
worker wakes it every `build-poll-interval` seconds
(`libstore/build/worker.cc:415-516`). That happens while waiting for an
output lock held by another process, for a free build user, and for the
build hook to accept ("waiting for a machine to build",
`derivation-building-goal.cc:470, 540, 1035`). The default is 5 s
(`worker-settings.hh:324`).

**Evidence.** luna's traces over 8 hours have 215 "waiting for a machine to
build" spans from Nix's own pool runs, with a median of 10-20 s. Each one
ends on a 5 s tick, so ~2.5 s of each is the poll interval, not the pool.
Every host has 32 nixbld users, so a free build user is never short until 32
builds and fetches run at once on one machine. triskaidekaphile sends
`builders = ""` and never waits on the hook. A lock wait (`addToStore` while
a build holds the lock) is a blocking lock, not this poll.

**Impact.** Close to zero for triskaidekaphile. For Nix's pool, ~2.5 s per
postponed derivation, which makes the baseline in the README's comparison a
bit slower than Nix has to be.

**Fix.** `nix.settings.build-poll-interval = 1;` fleet-wide. Any client may
also send it (`daemon.cc:357` allows it for untrusted clients), so
`bench/pool.sh` could pass `--option build-poll-interval 1` to the Nix arm
to keep the comparison fair.

---

## 6. Copies between stores (ssh-ng)

**What.** Both ends stream: triskaidekaphile reads each NAR with
`NarFromPath` and passes it straight into one `AddMultipleToStore` stream
(executors.md), and the receiving daemon restores while it hashes. Nothing
is compressed. Determinate's `nix copy` writes in parallel, but not through
a daemon (release notes, "Faster `nix copy`"). ssh-ng stores have a
`compress` option that adds `ssh -C`, zlib (`common-ssh-store-config.hh:30`,
`ssh.cc:179`). It is off by default and triskaidekaphile's own ssh argv
(`worker::SSH_OPTIONS`) does not set it either. Nix's ssh substituter has
the same complaint upstream (NixOS/nix#8793). `builders-use-substitutes` is
on for the pool, and triskaidekaphile's staging substitutes on the
executor.

**Evidence.** The learned copy rates are 2.0 MB/s into Callisto (wifi) and
5.3 MB/s into saturn. Each comes from a single run. The tailnet paths are
direct, not relayed. luna is on gigabit and saturn on 2.5 GbE, and both
have CAKE ingress shaping at 1,935 Mbit, which is not the limit. So 5.3 MB/s
on a wired LAN is far below the link. Likely causes, untested: per-path
latency for many small paths, the receiving daemon writing at idle
priority, or userspace WireGuard on the 4770K.

**Impact.** Small on the wide bench (placement shows `ship 0.0` for most
jobs). It matters for roots coming home at the end and for any edge across
machines. Compression helps only where the link is the limit (Callisto's
wifi). On a link that is not the limit, zlib costs CPU and gains nothing.

**Fix.** Measure first. If it pays on Callisto, turn on compression per
host from the learned copy rate (`-o Compression=yes` in triskaidekaphile's
ssh argv for links under ~20 MB/s), not fleet-wide.

**Measure.** `bench/copy-throughput.sh HOST PATH` copies a closure into a
throwaway chroot store on HOST, with and without compression, alternating.
Run it with a few big paths (a compiler) for bandwidth and with many small
ones (a stdenv `.drv` closure) for per-path cost. It writes to HOST's
`/tmp` and deletes, so not while HOST benches.

---

## 7. Output registration

**What.** After the builder exits, for each input-addressed output
(`derivation-builder.cc`, `registerOutputs`):

1. `canonicalisePathMetaData`: a walk that does lchown, chmod and utimes on
   every file (line 1224).
2. `scanForReferences` into a `NullSink`: reads the whole output as a NAR
   and looks for store hashes (line 1246).
3. `hashPath`: reads the whole output as a NAR again, for the SHA-256
   (line 1452).
4. `canonicalisePathMetaData` again (line 1540).
5. `optimisePath`, only with `auto-optimise-store`, which is off on all
   three hosts (line 1658).
6. `registerValidPaths`: one SQLite transaction. The DB is WAL with
   `synchronous = normal` (`local-store.cc:589, 604`), so a commit does not
   fsync and only checkpoints do. `fsync-metadata = true` and
   `fsync-store-paths = false` on all three.

**Evidence.** A rejected upstream PR merged passes 2 and 3 and folded in
1 and 4, with a benchmark of the current code: 4.2 ms for 100 files,
38 ms for 1,000 (GCC-sized), 194 ms for 5,000 (rustc), 405 ms for 10,000
(GHC). One pass would have saved 35-40%
([NixOS/nix#15508](https://github.com/NixOS/nix/pull/15508),
[#15497](https://github.com/NixOS/nix/pull/15497)). Those are hot-cache CPU
times, and right after a build the output is in the page cache.

**Impact.** Tens of milliseconds for the packages in the wide bench. On
luna's daemon at `SCHED_IDLE` under load, those milliseconds can stretch,
but they are not seconds. Not worth a setting. Leave `fsync-metadata` on:
turning it off sets `synchronous = off`, which saves a few checkpoint
fsyncs and risks the store DB on a crash.

**Measure.** `bench/sandbox-overhead.sh` measures this together with item 8
on a trivial output. For a big output, compare `bench/build-ab.sh` times
against the `Build` spans in Tempo, which end after registration.

---

## 8. Sandbox setup

**What.** Per build on Linux (`libstore/linux/build/linux-derivation-builder.cc`):

- the chroot dir, `/nix/store/<drv>.chroot/root`, with `etc/passwd`,
  `etc/group`, `etc/hosts` and `/tmp` (`unix/build/chroot.cc`);
- a helper process that `clone()`s the builder into new PID, mount, IPC,
  UTS, user and network namespaces (no network namespace for fixed-output
  derivations), writes `uid_map` and `gid_map`, and creates the builder
  straight into its cgroup with `CLONE_INTO_CGROUP` when cgroups are on
  (`startChild`);
- in the child, `/` made private and **one bind mount per input path**
  (`open_tree` + `move_mount`, `doBind`), over the closure of the inputs
  plus `sandbox-paths`. Here `sandbox-paths` is `/bin/sh` (busybox), plus
  qemu-aarch64 and `/run/binfmt` on luna and saturn. Then a fresh `/proc`,
  a `/dev` of a few device binds, a tmpfs on `/dev/shm` and a devpts,
  `pivot_root`, and the old root detached;
- seccomp (deny setuid/setgid chmod and xattrs), `no_new_privs`, and a
  Landlock scope for abstract Unix sockets;
- at the end the mount namespace goes away with the builder, and the
  chroot dir is deleted.

Bind mounts scale with the input closure. The gnused build in the trace
above has 9 direct inputs and an 83-path closure (`nix-store -qR` on luna).

**Evidence.**

- A microbenchmark of exactly this (all namespaces, pivot_root, one bind
  per input) on Linux 7.1: 3.2 ms with 10 inputs, 11.6 ms with 100, 79 ms
  with 1,000, 400 ms with 5,000
  ([fzakaria's sandbox-bench](https://gist.github.com/fzakaria/3c9589f17cb54e6e35165e11402686a2)).
- Moving builders into their cgroup through `cgroup.procs` cost 0.7-2.8 ms
  per build in an RCU grace period. Creating them inside it fixed that. With
  10,000 trivial derivations: 164.5 s before, 127.9 s after, 124.6 s with
  `use-cgroups = false` ([NixOS/nix#16933](https://github.com/NixOS/nix/pull/16933),
  from DeterminateSystems/nix-src#738). v3.24.5 has the fix (`cgroupFd` in
  `startChild`). Whole-build overhead there is ~12.5 ms per trivial
  derivation, with or without cgroups.
- Lix halved sandbox launch overhead with vfork: 3,000 trivial derivations
  went from 80 s to 44 s, ~12 ms saved each
  ([Lix change 5030](https://gerrit.lix.systems/c/lix/+/5030)). Upstream
  tracks the same idea in [NixOS/nix#16168](https://github.com/NixOS/nix/issues/16168).
- The old numbers are worse (NixOS/nix#179, 2013-2018: network namespaces
  taking 1-300 ms on 4.x kernels). Nothing suggests that on 7.3.

**Impact.** ~10 ms for a stdenv package, ~80 ms for a 1,000-path closure.
Under 0.1% of a 10 s build. The settings do not change that for ordinary
builds:

- `sandbox = relaxed` only lets `__noChroot` derivations out, and it also
  runs fixed-output derivations without a chroot (`useSandbox =
  isSandboxed() && !noChroot`, `derivation-builder.cc:1840`). That saves
  ~10 ms per fetch and costs purity. No.
- `sandbox = false` saves the ~10 ms and lets builds see the whole system.
  No.
- `use-cgroups = true` (needs `experimental-features = cgroups`;
  `nix-daemon.service` already has `Delegate=yes`) costs ~0.3 ms per build.
  It is still worth having for something else: the daemon then measures
  each build's user and system CPU (`killSandbox`), on every host, and
  logs it as `nix.build.result`, which reaches triskaidekaphile over ssh
  too. That is the remote CPU figure (`docs/explanation/measurement.md`). Builds are also
  killed by `cgroup.kill`, which is cleaner when a race is cancelled.
- `auto-allocate-uids` changes where the uid comes from, not the time. It
  removes the 32-build-user ceiling from item 5, which no host reaches.

```nix
# modules/base/nixos-default.nix, if the CPU figure is wanted
nix.settings = {
  experimental-features = [ "nix-command" "flakes" "cgroups" ];
  use-cgroups = true;
};
```

**Measure.**

```sh
bench/sandbox-overhead.sh -d 100 'sandbox=true' 'sandbox=false'
bench/sandbox-overhead.sh -d 1000 'sandbox=true' 'sandbox=false'
bench/sandbox-overhead.sh 'use-cgroups=false' 'use-cgroups=true extra-experimental-features=cgroups'
```

These run in a fresh chroot store with no daemon and no build users, so
the settings, experimental features included, apply locally. `-s daemon`
runs against the system daemon instead, which never takes experimental
features from a client. Expect differences of milliseconds. Anything larger
would be news.

---

## 9. Kernel and filesystem knobs

None of these is worth a change without a measurement, and on luna item 1
removes most of what they could do.

- **`vm.dirty_*`.** All three hosts run the defaults: `dirty_ratio` 20 and
  `dirty_background_ratio` 10, so ~6 GB and ~3 GB of dirty pages on luna.
  On a slow HDD that allows long writeback stalls. Lower caps
  (`dirty_background_bytes` 64 MB, `dirty_bytes` 256 MB) are the usual HDD
  advice, but they push build intermediates that would have been deleted
  before writeback out to disk. It cuts both ways. Not recommended on its
  own.
- **THP.** All three use `madvise` (shmem and tmpfs `never`). gcc does not
  madvise, so it never gets huge pages. `always` can help compiler-heavy
  loads by a few percent and costs memory and compaction stalls. A
  measurement with `bench/build-ab.sh` across boots would settle it.
  Low priority.
- **btrfs.** Turn compression off for build dirs (luna's
  `/pool/nix-build`): intermediates are written once and deleted.
  `noatime` is already set. `nodatacow` would cut fragmentation for big
  objects, but it also drops checksums. Skip it. saturn's store and build
  dir share a 92%-full btrfs, and a nearly full btrfs is slow to allocate,
  so freeing space there is the cheaper fix.
- **cpufreq.** luna runs `intel_cpufreq` with `schedutil` and was at
  3.7 GHz under load while writing this (measurement.md recalls it pinned at
  800 MHz once). Callisto and saturn run `intel_pstate` with
  `balance_performance`. Nothing to change. The bench probe already catches
  a pinned clock.

---

## 10. ccache or sccache in the sandbox

nixpkgs supports it: `programs.ccache` in NixOS adds the cache dir to
`extra-sandbox-paths`, and the packages it should apply to build with
`ccacheStdenv`.

- **On a real rebuild it barely hits.** A rebuild after a change low in
  the graph gives every package new `-I/nix/store/<hash>-…` paths on its
  command line, so the hashes change. Configure, often most of a 10 s to
  3 min build, is not cached at all.
- **On the bench it would hit almost every time.** The salt changes the
  derivation, not the sources, so the bench would measure the cache, not the
  scheduler.
- **Cost:** a writable dir shared across sandboxed builds, results that
  depend on cache state, and new drv hashes for wrapped packages, so they
  no longer come from cache.nixos.org.

Not recommended here.

---

## Determinate-specific notes

- `build-dir` defaults and the world-writable rule are the same as upstream
  (above).
- `nix store optimise` is multi-threaded (nix-src#492), which is why the
  nightly run takes 2-6 CPU-minutes in 1-2 minutes of wall time (item 4).
- OTLP export is on everywhere (`otlp = true`), to a local agent. It is what
  made items 2 and 5 measurable without running anything. Its own cost was
  not measured. With a local agent it should be small (nixconf
  `modules/services/otel.nix` explains why the agent is local). There are no
  finer spans inside `Build`, so sandbox setup, the build and registration
  cannot be told apart from traces.
- Nothing else in the 3.x release notes touches the cost of a local build.
  The performance items are evaluation, `nix copy` and substitution
  plumbing.

## The scripts

All four print their usage with no arguments and keep results under
`bench/results/DATE-*`. None was run: each passes `bash -n`, the two Nix
files parse, and the argument helpers were checked on their own.

| script | measures | needs |
|---|---|---|
| `bench/sandbox-overhead.sh [-n ITER] [-d DEPS] [-s STORE] A B` | per-build Nix overhead on a trivial derivation (`bench/sandbox-probe.nix`), two settings arms interleaved | nothing but Nix. Defaults to a fresh chroot store under `/pool/dev/vanalles-bench` and removes it after. ~2 × ITER builds of a few ms each |
| `bench/build-ab.sh [-n ITER] [-a ATTR] A B` | a real package (`bench/ab-pkg.nix`, pinned nixpkgs, salted, no tests) rebuilt under two arms into the system daemon | a trusted user, a quiet-ish machine. ~2 × ITER real builds (gnused: ~1 min each on luna) plus their inputs once. Checks a `build-dir` arm against Nix's permission rule first |
| `bench/substituter-misses.sh [HOST...]` | each substituter's 404 time on a kept-alive connection, their serial sum, and the per-build check from Tempo per host and client | ssh to the hosts, curl, python3, Tempo on 127.0.0.1:3200. Read-only and cheap |
| `bench/copy-throughput.sh [-r ROUNDS] HOST PATH` | ssh-ng copy rate of PATH's closure, `compress` off and on | ssh to HOST. Writes the closure into HOST's `/tmp` each round and deletes it |
