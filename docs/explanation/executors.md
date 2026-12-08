# More than one executor

What milestone 2 built, how it answers the questions in iets'
[executors proposal](https://github.com/numtide/iets/blob/executors/docs/executors-proposal.md),
and what it does not do yet.

## An executor is a store

An executor is anything the worker protocol reaches:

- `daemon` or `unix:///path`: a daemon's socket.
- `ssh-ng://host`: `ssh host nix-daemon --stdio`, the same command Nix's
  ssh-ng store runs. `remote-program=` and `remote-store=` work as in Nix.
- `/dir` or `local?root=/dir`: a chroot store, served by a local
  `nix-daemon --stdio --store`.

There is one `Connection` type over both transports. Capacity comes from the
machine: `nproc` and `MemTotal`, read locally or once over ssh.

The first `--store` is home. The plan is made against it, and the roots'
outputs end up there.

## Validity is per store

This is the hard part of the proposal, and the prototype takes a position on
it. Before a build or fetch runs on an executor, `stage` makes its inputs
valid there:

- the `.drv` closure and the input sources, which are in the local daemon,
  where `nix-instantiate` wrote them;
- the outputs it reads, wherever they were built.

A missing path that a substituter has is fetched by the executor itself:
`QueryValidPaths` with the substitute flag, which is Nix's
`builders-use-substitutes`. Any other missing path is copied from a store
that holds it, through vanalles. Path infos are asked in pipelined batches.
Then each holder's paths go in one framed `AddMultipleToStore` stream,
references first, each NAR read with `NarFromPath` and passed straight
through. 756 paths (81 MB) into an empty chroot store over ssh take 7.9 s;
one `AddToStoreNar` per path took 24.0 s. This is the
proposal's option 2, the client hop. It needs no cache credentials. It needs
the destination to trust the client, since an input-addressed path built
elsewhere has no signature the destination would accept. Option 3 (a cache
as the hub) is not built: there is no push cache in this setup.

So no output is copied home eagerly. It moves when a consumer is placed
somewhere else, and the roots move home at the end.

## The cost model

For a ready job, each executor gets:

```
wait    until it has room for the job's charge, from its running jobs'
        expected ends
ship    per missing path: 0.5 ms locally, 5 ms over ssh (a round trip)
        + bytes it must receive over the copy link
        + bytes it must substitute over its own link
run     expected duration × the host's measured speed
```

The lowest `wait + ship + run` wins. If that executor has no room now, the
job waits for it. That is how a node stays where its inputs are when that is
cheaper: an executor that built the input has nothing to ship. Ship counts
paths and bytes, as the proposal measured. For typical nixpkgs paths the
per-path cost is the larger term.

What each store holds is asked once at the start, for every node's inputs,
with one `QueryValidPaths` per executor. After that it is tracked as jobs and
copies finish. Sizes come from `QueryPathInfo` when a holder answered,
from the substituter's `narSize`, or from a guess: 4 KiB for a `.drv`,
20 MiB for an output that has not been built yet.

Substitutes always run at home. Network work has no inputs to ship, and home
is where the next consumer most likely runs.

`vanalles build` prints every multi-executor decision with all the terms:

```
place vanalles-fan-m2b-leaf2: local=wait 60.0+ship 0.0+run 60.0 *ssh:luna…=wait 0.0+ship 0.0+run 60.0
place vanalles-fan-m2b: *local=wait 0.0+ship 0.1+run 60.0 ssh:luna…=wait 0.0+ship 11.9+run 60.0
```

## What was tested, and on what

**Luna twice.** Before saturn came up, the second executor was luna itself
over the tailnet:
`ssh-ng://luna.tailaf2719.ts.net?remote-store=/pool/dev/vanalles-bench/r1`,
an empty chroot store behind a real ssh session. In the first run of the fan
test (four 8-core leaves, then a root), one leaf went to the empty store.
Staging there copied 756 paths (the stdenv `.drv` closure and sources) in
24 s, about 32 ms per path over ssh. The root ran at home, after copying the
remote leaf's output back.

**Luna and saturn.** Later the same day, with saturn (16 cores) online, the
same fan ran with luna's daemon as home and saturn's daemon behind ssh. Two
leaves ran on each machine and the build took 31.8 s, against about 60 s on
luna alone. The placement log shows the reasoning: saturn won whenever luna
had no room (`wait 60.0` against `wait 0.0`). The root stayed at home, where
three of its four inputs already were.

**Luna and Callisto.** Callisto (8 threads, 16 GiB) joined the pool on
2026-12-08. The same fan took 35.6 s, with two leaves on each machine.
Staging its first leaf copied 708 paths in 0.8 s, against 7.9 s into luna's
chroot store on the spinning disk.

**The offload loop.** The first saturn run hung. As a user,
`nix-daemon --stdio` is a client of the host's daemon, so vanalles'
`SetOptions` with `builders = ""` stayed in that proxy. saturn's daemon
offloaded the leaf to luna through its build pool, luna's pool lists saturn,
and the build had nowhere to finish. ssh executors now start
`nix-daemon --option builders ''`. The proxy forwards its own command-line
overrides, and the hang is gone.

## Not done

- **Subtrees.** Placement is per node and greedy. The proposal argues for
  placing connected subtrees to cut fewer edges. Do that once traces from
  real machines show which cuts the greedy rule makes.
- **`BuildDerivation`.** Sending the derivation inline would skip the `.drv`
  closure upload entirely, as Nix's remote builders do. With batching, that
  upload is a few seconds on a fresh executor and nothing after, so it is
  no longer the first thing to do.
- **Speed priors.** Every host starts at speed 1.0. A prior from core counts,
  or a quick calibration build, would give the first placement something
  to go on.
- **Remote cpu, memory and disk.** They are only measured for local chroot
  stores (`measurement.md`). A remote `nix-daemon --stdio` could be started
  in a cgroup the same way, with a small helper reporting the numbers.
- **Liveness.** An executor that stops answering fails its jobs. It is not
  routed around.
