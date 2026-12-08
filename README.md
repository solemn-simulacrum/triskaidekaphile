# vanalles

A build scheduler in front of a real Nix store. Nix keeps the store, the
sandbox and garbage collection. vanalles decides what runs where and when,
and asks the daemon for one node at a time over the worker protocol.

"vanalles" is a working name.

```sh
vanalles plan  /nix/store/…-foo.drv                    # what would run, how big, in what order
vanalles build /nix/store/…-foo.drv                    # run it against the local daemon
vanalles build --store /tmp/chroot /nix/store/…-foo.drv  # or a chroot store
vanalles build --store daemon --store ssh-ng://host /nix/store/…-foo.drv  # or several
```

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

vanalles gives every job a resource vector (cpu, memory, network slot),
starting from a pessimistic prior and learned per pname from past runs. A job
is admitted while every dimension has room. Network work and CPU work are
charged to separate budgets. Ready jobs go critical-path first.
[docs/explanation/scheduling.md](docs/explanation/scheduling.md) has the
reasoning, and [ARCHITECTURE.md](ARCHITECTURE.md) is the map of the code.

## Status

**Milestone 1 (one executor): works, benched below.** `plan` reads the
closure, asks the store and its substituters, and classifies every node as a
substitute (one per store path, with its missing references as nodes), a
fetch or a build. It prints counts, the critical path and each node's
charge. `build` runs the plan with one `BuildPathsWithResults` per node,
records wall and CPU time per pname, and records bandwidth per host.

**Milestone 2 (several executors): works, tested on luna and saturn, not
benched.** See [Milestone 2 status](#milestone-2-status).

## Bench numbers

**Short version: vanalles is not faster than `nix build` yet.** With no
history it ties. With learned costs it is 8% slower on the bench below, for a
reason the traces pin down: there is no disk dimension.

All runs are on luna: 8 cores, 31 GiB, btrfs, Determinate Nix 3.24.5
(Nix 2.35.6). Each run uses a fresh, empty chroot store, so everything is
fetched or built every time. The method is in
[docs/explanation/bench.md](docs/explanation/bench.md). Seconds of wall
time, 3 counted rounds, rotating order, after one uncounted warm-up:

**Precompile** (`bench/precompile.nix`): everything numtide/iets' build does
before its dependency compile. That is 325 substitutes (523 MiB), 23 crate
downloads no cache has, 133 crate unpack builds, and `crane-utils`, a Rust
compile of about 65 s at 4 cores. 479 jobs.

| variant | mean | min | max |
|---|---|---|---|
| `nix build` | 143.9 | 140.6 | 146.2 |
| vanalles, empty history | 143.5 | 140.0 | 145.7 |
| vanalles, learned history | 155.0 | 153.1 | 156.8 |

`bench/results/2026-12-08-precompile-critical-first`, at commit `1291274`.

**Full build** (`bench/iets.nix`, cargo `dev` profile): the same, plus the
dependency compile and the iets crate. 491 jobs. One counted round, because
a run takes about 14 minutes and the compiles (about 750 s of it) run alone
whatever the scheduler does:

| variant | wall |
|---|---|
| `nix build` | 841.3 |
| vanalles, empty history | 838.2 |
| vanalles, learned history | 868.8 |

`bench/results/2026-12-08-iets`, at commit `9e5b8cc`. With thin LTO
(`profile = "release"`), one vanalles run took 1660 s, of which the
dependency compile was 921 s and the final crate 583 s. No `nix` run was
timed for comparison.

What the traces show (`--trace`, `bench/summary.sh`):

- **The critical path is a chain of downloads, and vanalles cannot shorten
  it.** `llvm-lib` (about 30 s), then `rustc` (35–55 s), then `crane-utils`.
  The daemon substitutes a path's references before it downloads the path,
  so `rustc` cannot start until `llvm-lib` is valid.
- **The learned history makes things worse here.** A crate unpack build uses
  0.25 cores and a lot of disk. Charged what it measured, about 27 run at
  once, and their disk traffic slows the critical `llvm-lib` substitution
  from about 30 s to 40–53 s. With no history, each is charged a core, so
  eight run at once, which is Nix's `max-jobs` by coincidence. The resource
  vector needs its disk dimension, and that needs cgroup accounting to
  measure ([history.md](docs/explanation/history.md#learned-cpu-requests-on-io-bound-builds)).
- **Four things were measured on the way.** Fewer network slots:
  worse. Feeding idle cpu ahead of rank: right idea, but it displaced the
  critical downloads. A flat 2 GiB memory prior: it was the binding limit,
  and once kept the critical compile waiting 49 s with cpu free. And the
  bench itself: deleting each store on btrfs slowed the next run by up to
  2.5×. Each is in [history.md](docs/explanation/history.md). Earlier
  result sets are kept under `bench/results/`. The
  `unlock-first` set is contaminated by the disk problem and should not be
  read as data.

Planning the 1,544-derivation closure takes 0.8 s with a warm narinfo
cache, and 10 s with a cold one, because the daemon asks nine substituters
one path at a time.

## Milestone 2 status

An executor is any store the worker protocol reaches: the local socket, a
chroot store, or `ssh-ng://host` (`ssh host nix-daemon --stdio`, the same
command Nix runs). Placement picks the executor with the lowest
`wait + ship + run`. Before a job runs, its inputs are made valid on its
executor: substitutable paths are fetched by the executor itself, and
anything else is copied through vanalles. Details:
[docs/explanation/executors.md](docs/explanation/executors.md).

Tested on two machines: luna's daemon as home plus
`ssh-ng://saturn.tailaf2719.ts.net` (16 cores), on a fan of four 15-second
8-core builds and a root. Two leaves ran on each machine at once, and the
whole build took 31.8 s. On luna alone the leaves run one at a time, about
60 s. saturn received the new `.drv` files, and its outputs came home
before the root built. This is not a comparison with Nix's own offloading
to the build pool. That bench is still to do.

What the first attempt found: as a user, `nix-daemon --stdio` over ssh is a
client of the host's daemon, not a pipe to it. vanalles' `SetOptions`
(`builders = ""`) stayed in that proxy, so saturn offloaded the leaf back to
luna through its own build pool. luna's pool lists saturn too, so the two
can pass one build back and forth, each holding its output lock. The run
hung until killed. vanalles now runs `nix-daemon --option builders ''` on
ssh executors, which the proxy does forward.

Reachability on 2026-12-08:

- saturn was offline when this thread started (last seen 13 h before) and
  came up later in the day. ganymede was offline throughout (last seen 19
  days before).
- ssh from luna works as `cramt` to `saturn.tailaf2719.ts.net` and to
  `luna.tailaf2719.ts.net`, but not to `localhost`. `cramt` is in
  `trusted-users` on saturn, which copying unsigned paths in requires.
- The pool's machines file uses `ssh-ng://nix-ssh@HOST` with
  `/etc/ssh/ssh_host_ed25519_key`, which only root can read. vanalles runs as
  the user, so it reaches the hosts as `cramt`.
- `/pool/code/nixconf` has no `modules/networking/build-pool.nix` and no
  `hosts/*/host.nix`. The pool exists only as the deployed systemd units
  `build-pool-probe` and `build-pool-load`. nixconf was not changed.

Before saturn came up, every multi-executor test used luna twice: the local
daemon, plus `ssh-ng://luna.tailaf2719.ts.net?remote-store=<empty chroot
store>`. That run is where staging to an empty store was measured.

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
No iets code was copied. vanalles' protocol client and ATerm reader are
written from Nix's protocol and format, so iets' licence does not bind this
crate. If code is ever copied from iets, those files keep its header, and
the crate goes LGPL-2.1-or-later. A licence for vanalles itself is not
chosen yet.
