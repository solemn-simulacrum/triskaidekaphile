# triskaidekaphile

A build scheduler in front of a real Nix store. Nix keeps the store, the
sandbox and garbage collection. triskaidekaphile decides what runs where and when,
and asks the daemon for one node at a time over the worker protocol.

Named after the Magic card [Triskaidekaphile](https://scryfall.com/search?q=%21Triskaidekaphile),
a wizard with no maximum hand size who wants a hand of thirteen cards. This
one wants a handful of computers.

```sh
triskaidekaphile plan  /nix/store/…-foo.drv                    # what would run, how big, in what order
triskaidekaphile build /nix/store/…-foo.drv                    # run it against the local daemon
triskaidekaphile build --store /tmp/chroot /nix/store/…-foo.drv  # or a chroot store
triskaidekaphile build --store daemon --store ssh-ng://host /nix/store/…-foo.drv  # or several
triskaidekaphile build --store daemon --spare ssh-ng://desktop /nix/store/…-foo.drv  # plus what a desktop has idle
bench/nix-feed.sh -A hello '<nixpkgs>' | triskaidekaphile stream   # build while it evaluates (experimental)
triskaidekaphile sim 2026-12-11-mixed-1                        # replay a bench set's rounds against modelled machines
```

`stream` takes derivations as the evaluator makes them, one JSON line
each, and starts what is sure to be needed before the evaluation ends.
iets does it natively with `IETS_DRV_FEED` (a local patch for now);
[docs/research/evaluator-protocol.md](docs/research/evaluator-protocol.md)
has the protocol, what else an evaluator could tell the scheduler, and
what it measured.

## Why

Nix's scheduling is static in three places:

1. **Every job takes one slot.** `max-jobs` × `cores` is fixed, so the
   machine is either oversubscribed or idle. Fixed-output derivations
   (fetchurl, crate vendoring) take build slots while they wait on the
   network, behind a big compile or in front of it.
2. **Order is discovery order.** Except for IFD, the whole closure is known
   before anything builds. The chain that bounds the makespan could start
   first, and every download could start at once.
3. **Remote builders come from static priors**: `speedFactor` and `maxJobs` in
   `/etc/nix/machines`. Nothing in them measures where the inputs already are,
   what the link carries or how fast the machine really is.

triskaidekaphile gives every job a resource vector (cpu, memory, network slot, disk
operations per second), starting from a pessimistic prior and learned from
past runs. History is keyed on the derivation's *shape* (what it is with
its name, version and store paths blanked) together with its pname, so the
same build over changed inputs starts from what it cost last time. Below
that come the pname (with the derivation's role in its package, so a
vendor step is not costed as the build it vendors for), and the shape
alone, so a derivation never built
before but built the same way as one that was (another crate's unpack
build, say) starts from measured costs. A job
is admitted while every dimension has room. Network work and CPU work are
charged to separate budgets. Ready jobs go critical-path first.
[docs/explanation/scheduling.md](docs/explanation/scheduling.md) has the
reasoning, and [ARCHITECTURE.md](ARCHITECTURE.md) is the map of the code.

## Status

**Milestone 1 (one executor): works, benched below.** `plan` reads the
closure, asks the store and its substituters, and classifies every node as a
substitute (one per store path, with its missing references as nodes), a
fetch or a build. It prints counts, the critical path, and each node's charge
and where it came from. `build` runs the plan with one daemon request per
node. Each job's cpu, peak memory and block I/O are measured from a cgroup of
its own (local chroot stores; cpu only for the system daemon) and recorded
per pname and per shape. NARs are downloaded out of reference order into a
local cache, where that beats letting the daemon stream them.

**Milestone 2 (several executors): works, benched on luna and Callisto.**
See [Milestone 2 status](#milestone-2-status).

## Bench numbers

**A real deploy** (`bench/update.sh`): the owner's own nixconf at a commit
not yet deployed (new pins), the systems of five hosts, from the start of
evaluation to every toplevel built, on luna with Callisto as builder;
iets `eval-jobs` then `triskaidekaphile build`, against `nix build` of the
same toplevels. Each run starts from the same store: what the run before
added is deleted again.

| set | when | rounds | `nix build` | iets + `build` | iets + `stream` |
|---|---|---|---|---|---|
| `update-10` | 13:10-14:15, disk trimmed | 4 | 62.4 s | 82.8 s (0 of 4 won) | **52.1 s** (4 of 4 won) |
| `update-9` | 12:30-13:00, disk trimmed | 4 | **59.0 s** | | 63.8 s (1 of 4 won) |
| `update-8` | 10:00-11:30 | 3 | 350.1 s | | **314.5 s** (6 runs, 4 won) |
| `update-7` | 09:00-10:00 | 3 | **333.3 s** | 414.8 s (0 won) | 375.3 s (0 won) |
| `update-6` | morning | 3 | **316.2 s** | 366.1 s (r1; r2 885.9, r3 failed) | 368.0 s (r1, r2) |
| `update-5` | night | 3 | 389.3 s | **278.8 s** (all 3 won) | |
| `update-4` | night | 3 | 364.4 s | **318.0 s** (all 3 won) | |
| `update-3` | evening | 4 | **367.1 s** | 424.2 s (1 of 4 won) | |

It is almost all substitution: about 1 GiB downloaded, 9 GiB unpacked
into luna's store. Through `update-8` that write was the bottleneck: the
root SSD, 85% full and trimmed weekly, cleaned up under it at 34-88 ms per
write, and both tools took 5-6x longer than with a trim first
(`update-9`), with triskaidekaphile's runs spreading from 183.6 to 415.7 s.
On the trimmed disk, over 8 rounds, `stream` took 58.0 s and Nix 60.7
(`update-9`, `update-10`): ahead, not by much, and the two sets differ by
more than that. 64 network slots instead of 24 was slower, and batch mode
(evaluate everything, then substitute) the slowest at 82.8 s. Prefetching NARs
directly paid in batch mode: with it off `update-4` took 431 s, with every
path prefetched 479 s, against 318 for the model's choice.

**Short version, synthetic bench: across three machines, triskaidekaphile is 15% faster than
`nix build` given every machine at its full size (Nix takes 1.18x as long),
and 39% faster than `nix build` with the build pool as it is configured
here, where saturn, a desktop, is listed at 4 jobs (1.65x). Across two
machines, 4% against Nix at full size (`two1`: 188.6 s against 196.4, and
getting worse as its history filled in, see the set's NOTES.md). On one
machine it is even on the same builds (`local2`:
299.7 s against 300.5; 3.6% slower before a build short of cpu could start
at once), and 12% slower on the precompile bench (154.0 s against 138.0).**

**Wide, three machines**: the same bench with saturn (i7-10700K, 8 cores,
16 threads, NVMe, a desktop at its login screen) added to luna and
Callisto, for both. Against Nix with every machine's max-jobs at its thread
count (set `full2` at `c245050`, variant `nix-pool-full`):

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| `nix build`, max-jobs = threads | 120.4 | 120.2 | 120.0 | 120.5 | 120.1 | 120.2 |
| triskaidekaphile | 101.3 | 106.6 | 99.1 | 100.8 | 102.4 | **102.0** |

Against the build pool as nixconf deploys it (set `three6` at `2bfc88f`):

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| `nix build`, build pool | 174.5 | 189.5 | 175.8 | 176.3 | 185.6 | 180.3 |
| triskaidekaphile | 105.9 | 112.7 | 106.3 | 106.4 | 116.6 | **109.6** |

Most of the gap to the deployed pool is its configuration: saturn at 4
jobs, lowered further as its load rises, so Nix sent it 8-14 of the 27
builds. triskaidekaphile reads how much of each machine is free and put
17-19 there. The rest is scheduling: the critical path (ncurses ->
readline -> lua) kept on the machine whose own record says it is fastest,
hedged on a second machine when it starts somewhere less certain, and
leaves with slack kept off it.

Six sets on three machines found what was in the way, each fixed and
measured (`bench/results/2026-12-10-wide-three*/NOTES.md`): comparing
machines by one ratio when small builds run as fast on luna as on saturn
and big ones half as fast (`three1`); about 20 ssh connections at t=0
tripping sshd's `MaxStartups` and losing saturn for the run (`three2`);
crowding counted by threads, not cores (`three2`); every job placed by its
own finish time, slack or not (`three3`, `three4`); a machine that never
built a package winning on a guess over one that had (`three5`).

**Wide, two machines** (`bench/wide.nix`, `bench/pool.sh`, set `roots1` at
`41eb923`): 27 salted nixpkgs builds in chains and leaves, into luna's
daemon, with Callisto (4 cores, 8 threads, SSD) as the second machine for
both. Nix gets it as its build pool lists it (`--builders`, the pool's own
line, whose max-jobs the pool lowers while Callisto is loaded),
triskaidekaphile as `--store ssh-ng://`. Seconds of wall time, 5 counted rounds in
rotating order after one uncounted warm-up:

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| `nix build`, build pool | 227.6 | 227.5 | 235.9 | 264.3 | 235.4 | 238.1 |
| triskaidekaphile | 224.6 | 238.5 | 205.3 | 196.4 | 196.9 | **212.3** |

triskaidekaphile won 4 of 5 rounds, and gets faster as its history fills in over
a set. The set before (`crowd2`, before temp roots were pipelined) went
5 of 5 to triskaidekaphile, 224.2 s against 238.3 s.

luna has the faster cpu but builds on a spinning disk shared with other
work, and Callisto builds on an SSD, which is what most of the work went
into:

- **History per machine** (`ram3`). Normalized by a cpu probe alone, luna's
  disk-bound times read as "this package is slow" everywhere. triskaidekaphile put
  13 of 27 builds on luna, left Callisto idle for 400 s, and lost to Nix
  (`ram2`).
- **Peers** (`peer1`). A package new to a machine is costed from another
  machine's record, times how the two compare on packages both built.
  That moved ncurses, the critical path, to Callisto, but overshot.
- **Crowding** (`crowd1`, `crowd2`). The overshoot put 11 big builds on
  Callisto at once. A build placed beyond one and a half charged cores
  per physical core is now costed at its share of them.

Under load from other sessions on luna, a RAM build dir made
configure-heavy builds about 2.4x faster, for Nix as well (`ram1`). Since
2026-12-12 triskaidekaphile gives a build its machine's RAM build dir when
history says the scratch fits, and otherwise keeps it on disk
([scheduling.md](docs/explanation/scheduling.md)). No bench set has
measured that yet. Every set,
and what each found, is in `bench/results/2026-12-*-wide-*/NOTES.md`.

**Precompile, one machine.** On the precompile bench, the best configuration is 12% slower than `nix build`:
154.0 s against 138.0 s. The traces say why: the critical path is
`llvm-lib`'s download and unpack, then `rustc`'s, then the `crane-utils`
compile, and the store has to register them in that order whatever runs
around them. Meanwhile everything triskaidekaphile adds (a request per node,
startup, contention it allows on the disk) costs a little. Nix's three runs
in this set were within 1.4 s of each other. What triskaidekaphile does better
shows in the traces (the downloads overlap, the unpack builds stay off the
critical compile), not yet in the total.

All runs are on luna: 8 cores, 31 GiB, a spinning disk under the chroot
stores, Determinate Nix 3.24.5 (Nix 2.35.6). Each run uses a fresh, empty
chroot store, so everything is fetched or built every time. The method is in
[docs/explanation/bench.md](docs/explanation/bench.md). Seconds of wall
time, 3 counted rounds, rotating order, after one uncounted warm-up.

**Precompile** (`bench/precompile.nix`): everything numtide/iets' build does
before its dependency compile. That is 314 substitutes (about 520 MiB), 23
crate downloads no cache has, 133 crate unpack builds, and `crane-utils`, a
Rust compile of about 65 s at 4 cores. About 480 jobs.

The latest set, all triskaidekaphile variants with learned history, at commit
`ea8141a`, `bench/results/2026-12-08-precompile-disk-sweep`:

| variant | mean | runs |
|---|---|---|
| `nix build` | 138.0 | 138.8, 137.8, 137.4 |
| triskaidekaphile, disk 250 ops/s (the default for a spinning disk), prefetch | **154.0** | 147.6, 160.5, 153.8 |
| triskaidekaphile, disk 1,000 ops/s, prefetch | 169.4 | 175.9, 158.6, 173.7 |
| triskaidekaphile, disk unlimited, prefetch | 155.0 * | 151.6, 158.3, (281.9) |
| triskaidekaphile, disk unlimited, no prefetch | 168.3 | 166.8, 160.2, 178.0 |

\* Without one run where `rustc` downloaded alone at 1.8 MB/s for 147 s,
with nothing else running, against 5–7 MB/s in the other runs: a network
problem outside the scheduler. With it the mean is 197.3.

What the four changes of this round did:

- **Prefetch** (`src/prefetch.rs`) is worth about 13 s: 155.0 against
  168.3 at unlimited disk. Prefetching *every* substitute was worse than
  none (91 s against 70–90 s to reach `crane-utils`), because the daemon
  unpacks a NAR at 20–36 MB/s, CPU-bound, and streams that unpack during its
  own download. Only paths where `max(d, r) + u < r + max(d, u)` are
  prefetched now ([history.md](docs/explanation/history.md#prefetching-every-substitute)).
- **The disk dimension** helps once costs are learned: 250 ops/s beats
  1,000 and unlimited. Without a cap, about 30 unpack builds run at once,
  and the critical `llvm-lib` substitution slows from 25–33 s to 41–60 s on
  the shared disk. With no history it hurt, because the priors made the
  downloads alone fill the disk budget. An earlier set at 250 ops/s, round
  1 only: `nix` 141.9, cold 151.6, warm 158.1
  (`bench/results/2026-12-08-precompile-final`).
- **Shapes**: all 133 crate unpack builds share one learned profile, so a
  new crate starts from measured costs, not a 60 s prior.
- **Batched staging** is a milestone 2 change; see below.

Two bugs the bench found this round:

- A build that learned a large disk charge from one noisy sample reserved
  the cpu lane while it waited for disk, and the cpu idled behind a single
  download (unpack builds done at 174 s instead of 74 s). Only a cpu
  shortage reserves the cpu lane now.
- Background services held luna's I/O pressure near 10%, above the bench's
  5% "quiet disk" threshold, so every run waited 5 minutes. It is 15% now.

Earlier sets, before these changes, all at commit `1291274` or earlier:

| set | `nix build` | triskaidekaphile, empty history | triskaidekaphile, learned history |
|---|---|---|---|
| `precompile-critical-first` | 143.9 | 143.5 | 155.0 |
| full build (`iets`, `dev` profile), 1 round | 841.3 | 838.2 | 868.8 |

In the full build, the compiles (about 750 s) run alone whatever the
scheduler does. With thin LTO (`profile = "release"`), one triskaidekaphile run
took 1660 s, of which the dependency compile was 921 s and the final crate
583 s. No `nix` run was timed for comparison.

Everything tried, with its numbers, is in
[docs/explanation/history.md](docs/explanation/history.md). The
`unlock-first` set is contaminated by the bench deleting stores between runs
and should not be read as data.

## Milestone 2 status

An executor is any store the worker protocol reaches: the local socket, a
chroot store, or `ssh-ng://host` (`ssh host nix-daemon --stdio`, the same
command Nix runs). Placement picks the executor with the lowest
`wait + ship + run`. Before a job runs, its inputs are made valid on its
executor: substitutable paths are fetched by the executor itself, and
anything else is copied through triskaidekaphile, in one `AddMultipleToStore` stream
per holder: 756 paths (81 MB) into an empty store over ssh in 7.9 s, against
24.0 s one path at a time. Details:
[docs/explanation/executors.md](docs/explanation/executors.md).

Tested on two machines: luna's daemon as home plus
`ssh-ng://saturn.tailaf2719.ts.net` (16 cores), on a fan of four 15-second
8-core builds and a root. Two leaves ran on each machine at once, and the
whole build took 31.8 s. On luna alone the leaves run one at a time, about
60 s. saturn received the new `.drv` files, and its outputs came home
before the root built. The same fan with Callisto (8 threads) as the second
executor took 35.6 s: two leaves on each machine, the root at home, and
Callisto's first leaf staged 708 paths in 0.8 s. This is not a comparison
with Nix's own offloading to the build pool. That bench is still to do.

What the first attempt found: as a user, `nix-daemon --stdio` over ssh is a
client of the host's daemon, not a pipe to it. triskaidekaphile' `SetOptions`
(`builders = ""`) stayed in that proxy, so saturn offloaded the leaf back to
luna through its own build pool. luna's pool lists saturn too, so the two
can pass one build back and forth, each holding its output lock. The run
hung until killed. triskaidekaphile now runs `nix-daemon --option builders ''` on
ssh executors, which the proxy does forward.

Reachability on 2026-12-08:

- Callisto (8 threads, 16 GiB, a build-pool member since 2026-12-08) first
  refused ssh as `cramt`. Callisto accepts the key; luna's ssh config only
  offered it to a fixed list of hosts (`hosts/luna/home.nix` in nixconf),
  and Callisto was not in it yet. nixconf `a1e6162b` adds it. `cramt` is in
  `trusted-users` there.
- saturn was offline when this thread started (last seen 13 h before) and
  came up later in the day. ganymede was offline throughout (last seen 19
  days before).
- ssh from luna works as `cramt` to `saturn.tailaf2719.ts.net` and to
  `luna.tailaf2719.ts.net`, but not to `localhost`. `cramt` is in
  `trusted-users` on saturn, which copying unsigned paths in requires.
- The pool's machines file uses `ssh-ng://nix-ssh@HOST` with
  `/etc/ssh/ssh_host_ed25519_key`, which only root can read. triskaidekaphile runs as
  the user, so it reaches the hosts as `cramt`.
- The pool is `modules/networking/build-pool.nix` in nixconf. An earlier
  version of this README said nixconf had no such file: it was read from a
  checkout 1,011 commits behind origin.

Before saturn came up, every multi-executor test used luna twice: the local
daemon, plus `ssh-ng://luna.tailaf2719.ts.net?remote-store=<empty chroot
store>`. That run is where staging to an empty store was measured.

## On NixOS

The flake has a package, an overlay and a module:

```nix
{
  inputs.triskaidekaphile.url = "github:solemn-simulacrum/triskaidekaphile";
  # in a nixosSystem's modules:
  #   triskaidekaphile.nixosModules.default
}
```

```nix
programs.triskaidekaphile = {
  enable = true;
  # the first is home: the plan is made against it, the outputs end up there
  stores = [ "daemon" "grpc://builder:50051?insecure=1" "ssh-ng://other-builder" ];
  # desktops: only what their owner leaves idle
  spares = [ "ssh-ng://desktop" ];
  # optional: iets with the derivation feed, to build while it evaluates
  evaluator = iets.packages.${pkgs.system}.default;
};
```

The machines go to `/etc/triskaidekaphile/machines`, which every command
reads when it is given no `--store` or `--spare`:

```sh
triskaidekaphile build $(nix-instantiate '<nixpkgs>' -A hello)
iets eval-jobs --flake .#hydraJobs | triskaidekaphile stream
```

For an ssh store, the user running triskaidekaphile has to be a trusted
user there. For a grpc one, the host runs nix-grpc-store's daemon with
`trustClients`. Builds are placed, copied and fetched on whichever machine
will finish them first, as measured on the way (`docs/explanation/`).

## Watching the fleet

`triskaidekaphile top` shows every machine and every build on it, live,
in the manner of btop: a graph of each machine's busy cores with the Nix
daemon's share drawn brighter, a bar per core, memory and pressure, then
the builds across the fleet (cpu now, cpu time, memory, what each one is
running) and the process tree of the selected one. `triskaidekaphile ps`
prints the same once. Both watch the machines file, or `--store` and
`--spare` URLs, over the same transports a run uses.

The builds come from Determinate Nix's `QueryActiveBuilds` (the data
behind its `nix ps`); upstream Nix can't list its builds, and such a
machine shows its load alone. A build with no live process for over a
minute is marked wedged (`docs/explanation/executors.md`). Watching keeps
no machine awake. A machine that is off shows as away, not as an error:
`ps` gives it 3 s (none once it has never answered: 1.4 s for `ps` with
ganymede off for weeks, against 3.0 s), and `top` picks it up within 15 s
of it waking.

## In daily use

Since 2026-12-12, nixconf (the fleet this was built for) evaluates with iets
and builds with triskaidekaphile day to day. `tri build .#attr` there is
`iets-feed eval-jobs | triskaidekaphile stream` dressed as `nix build`, and
`just deploy` builds every host's profile through it before deploy-rs
activates. deploy-rs's own evaluation goes through iets too: `tri`, run as
`nix`, rewrites deploy-rs's `nix eval --json .#deploy --apply F` into an
iets `--expr`, with the same JSON byte for byte. It hands everything else to
nix, along with any failure and any `.drv` not yet in the store.

First numbers, luna and callisto, deploys that change nothing:

| builder | build step | deploy-rs | total |
|---|---|---|---|
| nix | 0 s | 52.0 s | 52.0 s |
| tri, nix evaluating for deploy-rs | 9.2 s | 51.9 s | 61.0 s |
| tri, iets evaluating for deploy-rs | 9.2 s | 18.8 s | 28.0 s |

Those tri runs waited 3.9 s before their first job: 3 s of start grace for
machines that were asleep, and every machine described again. A machine
described before is now planned for from memory and joins when its
handshake answers (0.2 s), so the run starts at once and the build step is
the evaluation: 5.8 s for callisto's profile, iets alone taking 5.8–6.1 s.
Each deploy reports these phases
as `deploy_duration_seconds{builder,phase,tri_ok}`, so the comparison keeps
going with real deploys (nixconf's Grafana has a triskaidekaphile dashboard).

## What each run reports

Every `build` and `stream` run sends its numbers where the fleet's already
go: OTLP/HTTP to `OTEL_EXPORTER_OTLP_ENDPOINT`, else the collector on
`127.0.0.1:4318` (`OTEL_SDK_DISABLED=true` turns it off). It sends a trace
for Tempo: a `TkRun` span, with a `TkBuild`, `TkSubstitute`, `TkFetch`,
`TkImport` or `TkPrefetch` span per job, carrying where it ran, its
expected and actual time, staging, cpu and memory. It sends gauges for
Prometheus:
`tk_run_duration_seconds` (the whole process, evaluation included),
`tk_run_jobs_duration_seconds`, `tk_run_before_jobs_seconds`,
`tk_run_first_job_seconds`, `tk_run_planned`, `tk_run_failed`,
`tk_run_requeued`, `tk_run_executors{state}`, and per kind and executor
`tk_run_class_{jobs,duration_seconds,expected_seconds,stage_seconds,cpu_seconds}`.
All are labelled `cmd`, `ok` and `purpose`
(`TRISKAIDEKAPHILE_PURPOSE`: `deploy` from nixconf's `just deploy`, else
`adhoc`). The last 500 runs are also kept as JSON under
`$XDG_STATE_HOME/triskaidekaphile/runs/`. A run never waits more than a
few seconds on any of it, and never fails for it.

## Building

```sh
nix develop --command cargo build --release
nix develop --command cargo test
nix develop --command bench/run.sh 2 bench/iets.nix
```

## Licence and iets

The style, and the reading of the worker protocol, come from
[numtide/iets](https://github.com/numtide/iets) (LGPL-2.1-or-later): its
`src/remote/worker/` client and its `src/store/` formats, and the
`executors` branch's `docs/executors-proposal.md`, which this builds on.
No iets code was copied. triskaidekaphile' protocol client and ATerm reader are
written from Nix's protocol and format, so iets' licence does not bind this
crate. If code is ever copied from iets, those files keep its header, and
the crate goes LGPL-2.1-or-later. A licence for triskaidekaphile itself is not
chosen yet.
