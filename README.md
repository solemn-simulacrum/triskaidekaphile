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

**Milestone 2 (several executors): works, but only tested against luna
itself.** See [Milestone 2 status](#milestone-2-status).

BENCH_PLACEHOLDER

## Milestone 2 status

An executor is any store the worker protocol reaches: the local socket, a
chroot store, or `ssh-ng://host` (`ssh host nix-daemon --stdio`, the same
command Nix runs). Placement picks the executor with the lowest
`wait + ship + run`. Before a job runs, its inputs are made valid on its
executor: substitutable paths are fetched by the executor itself, and
anything else is copied through vanalles. Details:
[docs/explanation/executors.md](docs/explanation/executors.md).

The build pool is not reachable. On 2026-12-08:

- `saturn.tailaf2719.ts.net` and `ganymede.tailaf2719.ts.net` were offline on
  the tailnet (last seen 13 h and 19 days before). `ssh` to them timed out,
  and `/run/build-pool/machines` was empty, because the probe found nobody.
- ssh from luna to luna works as `cramt` over the tailnet name, but not as
  `localhost`.
- The pool's machines file uses `ssh-ng://nix-ssh@HOST` with
  `/etc/ssh/ssh_host_ed25519_key`, which only root can read. vanalles runs as
  the user, so on the pool it would need `cramt`'s key accepted by
  `nix-ssh`, or `cramt` in `trusted-users` on each builder. The trust is
  needed because copying an unsigned path in requires a trusted client.
- `/pool/code/nixconf` has no `modules/networking/build-pool.nix` and no
  `hosts/*/host.nix`. The pool exists only as the deployed systemd units
  `build-pool-probe` and `build-pool-load`. nixconf was not changed.

So every multi-executor test so far uses luna twice: the local daemon, plus
`ssh-ng://luna.tailaf2719.ts.net?remote-store=<empty chroot store>`. That
tests the ssh transport, per-store validity, staging and placement. It
cannot test speedup.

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
