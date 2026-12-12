# More than one executor

What milestone 2 built, how it answers the questions in iets'
[executors proposal](https://github.com/numtide/iets/blob/executors/docs/executors-proposal.md),
and what it does not do yet.

## An executor is a store

An executor is anything the worker protocol reaches:

- `daemon` or `unix:///path`: a daemon's socket.
- `ssh-ng://host`: `ssh host nix-daemon --stdio`, the same command Nix's
  ssh-ng store runs. `remote-program=` and `remote-store=` work as in Nix.
- `grpc://host:port[?insecure=1]`: nix-grpc-store's daemon, the same worker
  protocol through its `Connect` tunnel, every connection a stream on one
  HTTP/2 link (`docs/explanation/grpc.md`).
- `/dir` or `local?root=/dir`: a chroot store, served by a local
  `nix-daemon --stdio --store`.

There is one `Connection` type over every transport. Capacity comes from
the machine: `nproc` (threads), its physical cores (each sysfs
`core_cpus_list` once) and `MemTotal`, read locally or once over ssh.

The first `--store` is home. The plan is made against it, and the roots'
outputs end up there. With no `--store` or `--spare` on the command line,
the machines come from a file, `$TRISKAIDEKAPHILE_MACHINES` or
`/etc/triskaidekaphile/machines`, one `store URL` or `spare URL` a line
(`src/machines.rs`). The NixOS module writes it from
`programs.triskaidekaphile.stores` and `.spares`, so on a configured host a
plain `triskaidekaphile build DRV` uses the pool.

## Validity is per store

This is the hard part of the proposal, and the prototype takes a position on
it. Before a build or fetch runs on an executor, `stage` makes its inputs
valid there:

- the `.drv` closure and the input sources, which are in the local daemon,
  where `nix-instantiate` wrote them;
- the outputs it reads, wherever they were built.

A missing path that a substituter has is fetched by the executor itself:
`QueryValidPaths` with the substitute flag, which is Nix's
`builders-use-substitutes`. That covers what the plan substitutes, and on a
remote executor also anything else a cache has, such as a build tool home
already holds: the caches are asked directly, as the planner asks them. A
build on Callisto that needed cmake used to receive it from luna (78 MB in
11 s over wifi); it now fetches it and its closure, 188 paths, itself, and
only the 727 `.drv` files and sources come from home. A path the executor
fails to substitute is copied after all. Any other missing path is copied from a store
that holds it, through triskaidekaphile. Path infos are asked in pipelined batches.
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

## Machines that come and go

A pool of everyday machines is never all up. On 2026-12-09, of five, luna
and Callisto were; saturn, ganymede and mars were asleep or off.

A machine being off is normal, not an error: the point of a pool is that
someone can open a laptop and have it help with a build already running.

- **At the start**, a machine described before (kept under
  `$XDG_STATE_HOME/triskaidekaphile/machines/`) is planned for as it was
  then, and nothing waits for it: its handshake goes off the run's thread
  and it takes work when that answers, about 0.2 s in for callisto and
  saturn. It is described again in the background, for the runs after.
  Only home, and a machine never described, are waited for, the latter at
  most 3 s (`OPEN_GRACE`) and once: one that does not answer is kept as
  `unanswered`, left out of runs without a wait, and described in the
  background whenever one runs, so the run after it is up plans for it.
  Before, every run waited the full 3 s for any machine that was asleep, and
  described every machine again (`nix config show` and a speed probe,
  1–2 s) before starting: 3.9 s before the first job with ganymede off for
  weeks, against none now. So that a machine on only now and then (a work
  laptop) is known before it next turns up mid-run, `ps` and `top` also
  describe a machine the first time they reach it. Waiting out ssh's 10 s
  connect timeout would cost every run 10 s while one laptop was
  shut. ssh gets `BatchMode`, a 10 s connect timeout and keepalives every
  10 s (`worker::SSH_OPTIONS`), so one that vanishes during a long, silent
  build drops its connection within 30 s.
- **During the run**, a job whose connection breaks is not failed. The daemon
  saying no (a failing build) fails the job; a broken connection, in the
  build or in staging, puts it back. Every idle connection is closed and
  every other executor is probed with a new one. One that does not answer
  is away: it gets no more work, and what it held is forgotten. Each
  finished job whose outputs were only there, and that something still
  needs, runs again; whatever waited on it waits again. A job is put back
  at most 3 times.
- **Joining.** A machine that is away is asked every 15 s (`LOOK_EVERY`),
  off the driver's thread, whether it answers. When it does, the run asks
  what it already holds and places work there like any other machine. Its
  load sampler restarts by itself every 15 s too. In a test with callisto
  blocked for the first 10 s of a 24-job run, it joined at 18.6 s and ran
  6 of the jobs. A machine that joins late gets no temp roots, so a path
  collected under a job there fails that job's staging, and the job is
  placed again. A job that only an away machine can build (its system or
  features) still fails rather than waiting for it.
- **Not too many handshakes at once.** A run opens one connection per job
  it starts, about 20 to saturn at t=0. sshd's default `MaxStartups
  10:30:100` drops unauthenticated connections past 10; one job's staging
  failed, the probe opened into the same burst failed too, and saturn was
  out of the run with 19 of its builds still going (`three2`, 3 of 5
  rounds). So at most 6 handshakes go to one ssh machine at a time, and a
  probe whose connection was reset at once tries again after 1 s and 2 s
  (one that timed out is a machine gone). grpc connections are streams on
  a link already authenticated, and are not gated: 40 opened in 85 ms.
- **Kept awake while used.** The load sampler holds a block inhibitor on
  sleep and idle for as long as it runs, so a desktop at its login screen
  does not suspend under a run (GDM's greeter suspends after 15 minutes).
  The inhibitor watches the sampler's pid rather than being killed by it,
  since a local sampler is SIGKILLed. Over ssh, logind lets a user block
  sleep only with a polkit rule; nixconf's build pool grants it to wheel
  (2f9ac8e8). Without one it fails quietly and nothing changes.
- **What a machine builds** is read from its own `nix config show`:
  `system`, `extra-platforms` and `system-features`. A job only goes where
  its system and `requiredSystemFeatures` are, as Nix decides for a remote
  builder. A job no machine can take fails before the run starts.

- **A cancelled build can wedge its daemon.** triskaidekaphile cancels
  the losing run of a hedged or backed-up job by dropping its connection.
  Determinate Nix 3.24.5 then kills the build's processes from a forked
  child (`killUser`), and its `resetFileTransfer` fork callback
  (`src/libstore/filetransfer.cc`, not in upstream Nix) locks the
  file-transfer mutex in that child. If another thread held it at the
  fork, the child waits forever, and so does the worker: two on luna held
  their build uid, output lock and active-builds entry for 20 hours after
  the gRPC cancel tests of 2026-12-10. Killing the forked child with
  SIGKILL lets the worker finish its cleanup. Builds now run with
  `substitute = false`, which probably keeps their workers out of the
  file-transfer code, and none has wedged since, but that isn't proven.
  `triskaidekaphile top` and `ps` mark a build with no live process for
  over a minute as wedged. Not reported upstream yet.

Tested by taking a store offline mid-build: a fan of four 20 s leaves over
luna's daemon and a second store behind ssh, whose remote command refuses
to start once a file exists. With one leaf finished there and another
building, its daemons were killed and the file created. The building leaf
came back with `failed to fill whole buffer`, the probe failed within
0.6 s, the finished leaf's output (only on the lost store) was rebuilt at
home, then the lost leaf, and the root built with all four.

## Machines that do other things

Charges alone assume a machine does nothing but vanalles' builds. A real
pool's machines do other things: luna is a home server whose services and
other sessions keep 2-3 of its 8 cores busy, and a build uses more than its
average at times. On the wide bench, placing by charges alone, luna "had
room" for every job while it ran eleven builds on top of its services:
`libffi`, expected at 557 s, took 3,082 s, and Callisto sat idle for 48 of
the run's 51 minutes.

So every machine whose builds run in `nix-daemon.service` (the system
daemon, a host over plain `ssh-ng://`) is watched: a sampler on it reports,
every 5 s, the cpu its owner uses and the cpu the daemon's builds use
(`src/load.rs`). A build machine's cpu capacity is what its owner left over
the last 15 s, times 1.5. A build is charged its average parallelism, but
builds alternate serial phases with bursts on every core, and charges
summed to exactly the machine left cores idle: alone on luna, 4-5 builds
ran where Nix ran 8, and took 1,598 s to Nix's 1,309 s. Cpu is shared by
time, so running over costs little; memory is never overcommitted. A build
machine with nothing of ours on it always takes a job, however busy its
owner: once, another load took luna for a while, and the run sat idle for
200 s. A chroot store is not watched: its builds run under vanalles' own
process or a user session, and would read as the owner's. When two
machines would finish a job equally soon, the one with more cpu free gets
it; ties used to go to home.

## Machines slower than they look

A machine's probe and its load can both look fine while its builds crawl.
On 2026-12-09, luna probed as the faster machine (speed 0.55 against
Callisto's 0.89) with cpu to spare. But its build directory shares a btrfs
disk with another session's cargo test loops, Prometheus and the media
stack, and its I/O pressure sat at 17% "full". `gnused` took 2,073 s, 67 s
of it cpu; `ncurses` 1,224 s, `gnugrep` 1,640 s. Callisto finished its own
builds by 104 s and sat idle for the remaining half hour. Nix with its build pool
took 484 s.

The cause there was the disk, but it could as well be an owner, a throttled
cpu, or a flaky link, so the remedy does not guess at it. Builds are pure,
so a job can run in several places at once: whichever run finishes first
completes it, and the others are cancelled. That is a **race**. Every
5 s, after admission (so only room no ready job took), each running build
on the critical path, highest rank first, is checked against every machine
it is not running on. It gets another run there if that would finish,
staging included, in under half the time its best run is expected to
still need. That leaves two cases where a race starts:

- **A straggler.** A run that has gone twice its expected time and at least
  30 s more is expected to need about as long again as it has run. The
  half margin is from the bench: with "sooner" alone, ordinary
  misestimates (up to 1.8× on the wide set) started 19 second runs in one
  set, and the first run won every time.
- **A faster machine came free.** A long build that started on the slower
  machine because the faster one was full, with most of its time to go.

A machine with nothing to do while nothing is ready races anything it
might win, without the margin: its time is free, and the race measures
how the build fares there, which per-host history keeps. A run that fails or loses its
connection while others go on is dropped, not failed.

Cancelling cuts the run's connection. The daemon at the other end notices
its client gone (Nix's `MonitorFdHup`), and kills the build and its output
lock with it. That is what makes the second run's output usable at home
straight away: copying a path into a store waits on a build holding its
lock. On a socket the connection is shut down. Over ssh, and for a local
`nix-daemon --stdio`, the child gets SIGTERM, which Nix turns into an
interrupt. SIGKILL would leave a local daemon's builder running.

Tested with `bench/straggler.nix`: four leaves that sleep 400 s on a chosen
cpu model and 5 s elsewhere.

- **luna slow:** the leaf luna ran got a second run at 70 s (34 s expected).
  The second run finished on Callisto at 76 s, luna's build was stopped,
  and the whole run took 76 s.
- **Callisto slow:** all three of its leaves got second runs on luna. The
  run took 56 s, and no `sleep` was left on Callisto afterwards.

## Build machines and spare machines

Not every machine in a pool is there to build. A build machine (`--store`)
gives builds everything it has. A desktop (`--spare`) can contribute, but
only what its owner is not using, and should stop being given work the
moment they start something.

- **Its room is measured, not assumed.** A sampler runs on the machine over
  the same ssh (`src/load.rs`). Every 5 s it reports the cpu in use outside
  `nix-daemon.service`'s cgroup, which is where Nix's builds run, and the
  memory builds could have. Builds are told apart from the owner, so
  triskaidekaphile' own work does not read as the owner's and shrink the room as it
  fills. The room is the machine minus the owner's highest use over the
  last 15 s, minus one core and 2 GiB always left to them.
- **It is used last.** A job goes to a spare machine only when no build
  machine can start it now and the spare one would finish it sooner than
  waiting. A job never waits for a spare machine, unless only spare
  machines can build it: its room is the owner's to take back.
- **Its builds keep to their cores.** A parallel build asks for every core
  of a machine, which a spare one never has free. It gets the free whole
  cores instead, with its expected time stretched to match, and Nix's
  `cores` is set to that on the remote daemon's command line. Sent over the
  protocol, it is not forwarded: a build sent `cores = 6` on Callisto ran
  with `NIX_BUILD_CORES=8`.
- **Its owner can say no, and the work moves.** When builds start there,
  the owner gets a notification (`notify-send`, if the machine has it)
  saying whose builds they are, with a "Stop, I need it" button. The
  button, or `triskaidekaphile nah [MINUTES]` on the machine, writes the time until
  which the answer is no into `$XDG_RUNTIME_DIR/triskaidekaphile-nah` (an hour by
  default). The sampler reports it within 5 s. The machine then lends
  nothing, and each run there is cut the way a lost race is: its daemon
  kills the build. The job carries on with its other runs, or is placed
  again elsewhere. That does not count as a failed attempt, since nothing
  failed. Builds are pure, so nothing is lost but the time spent.
- **Otherwise, what it already runs, it finishes.** triskaidekaphile does not kill a
  build because the owner's use went up. nixconf runs every host's daemon with
  `nix.daemonCPUSchedPolicy = "idle"` and `daemonIOSchedClass = "idle"`
  (`modules/base/nixos-default.nix`), so a build there gives way to the
  owner at once.

Tested with Callisto as the spare machine and luna's daemon busy with one
of three 8-core leaves: the second went to Callisto as a 6-core build
(8 cores, 0.1 in use, 1 left to the owner) and reported
`NIX_BUILD_CORES=6`. With six cores of owner load running there (shell
loops in a user session), the room was under one core, every placement
showed Callisto as `wait never`, and all three leaves ran on luna.

## The cost model

For a ready job, each executor gets:

```
wait    until it has room for the job's charge, from its running jobs'
        expected ends
ship    per missing path: 0.5 ms locally, 5 ms over ssh (a round trip)
        + bytes it must receive over the copy link
        + bytes it must substitute over its own link
run     expected duration × the host's probed speed × crowding
```

**Crowding** is how much slower each build runs with what is charged there:
1 up to one and a half charged cores per physical core (never more than
the machine's threads), then in proportion. A charge is a build's average
parallelism, and builds' serial phases leave room in each other's, and a
core's second thread adds some. Counting threads first read saturn's 19
builds on 8 cores as hardly crowded, so its records looked slow next to
luna's quiet ones, and crowding moved to physical cores. Fitted over the
bench traces since, predicting one round's build time from another's for
the same build on the same machine (builds of 30 s or more: 1,845 pairs on
luna, 913 on Callisto, 1,227 on saturn), physical cores were off by
1.248x, 1.188x and 1.109x, and one and a half per core by 1.235x, 1.178x
and 1.097x: better on every machine, by 0.3-1.8%, 0.03-1.8% and 0-2.0%
(95%, bootstrap over packages). Threads were no better on luna and saturn
and worse on Callisto. On builds of 120 s or more physical cores fitted
worst. A 4-core, 8-thread machine therefore takes mixed-1's cockatrice
(3.92) and rhystic-tracker (1.96) together uncrowded.

**Short of cpu, a build starts anyway.** Cpu is shared by time, so a
build whose charge does not fit, with at least a core free and memory,
network and disk fitting, starts now, charged what is free and costed at
its full use. Waiting for its whole charge could take until the longest
build there ends: moby, at the head of a NixOS rebuild's critical path,
was charged all 8 of luna's cores and started at 115-123 s behind bind,
where Nix started it at 38 s. With this, luna alone went from 3.6% slower
than Nix to even (`local1`, `local2`).

The choice is not simply the lowest `wait + ship + run`:

- **Slack.** A job's slack is how much later it could finish without the
  run finishing later: the highest rank still ahead less its own, at the
  fastest machine's speed. Each job used to go where it finished first,
  slack or not, which piled 19-22 builds on saturn while Callisto ran 0-2,
  and the head of the critical path ran among them at twice its time
  alone. A leaf finishing at 80 s instead of 40 costs the run nothing.
- **Harm.** Placing a job past a machine's cores slows the critical jobs
  already running there (rank within 10% of the top), each by
  `overlap × (crowding after / before − 1)`.
- **Doubt.** The cheapest of several estimates is most often the one that
  guessed low, and the guesses are the estimates from other machines'
  records. Every bad pick of the three-machine sets was a machine that had
  never built a package beating one that had, by a few seconds, then taking
  2-3x. So an estimate counts at a factor for where it came from
  (`Source::doubt`): own record 1, another machine's carried over 1.5, a
  shared or typical guess 2. And each host's overrun is learned online, the
  80th percentile of actual over expected for builds from its own record
  (`History::overrun`): estimates were as good everywhere in the middle,
  and at the 90th percentile luna's ran 3.1x over, saturn's 2.2x.

So a job costs `max(0, wait + ship + run × risk − slack) + harm`, with
`risk = overrun × doubt`. With no slack, the risk counts relative to the
other candidates' (a factor they all share changes nothing). The lowest
cost wins, the earliest finish breaking ties. If that executor has no room
now, the job waits for it. That is also how a node stays where its inputs
are when that is cheaper: an executor that built the input has nothing to
ship. Ship counts paths and bytes, as the proposal measured. For typical
nixpkgs paths the per-path cost is the larger term.

**The head of the critical path is hedged.** A job ranked within 3% of the
top gets a second run at once on the next-best machine with room, if that
one is expected to take at most 1.5x what the first still needs. The
whole run waits on this job, and its estimate on a machine that never
built it can be far off: ncurses went to luna at 57, 63 and 56 s predicted
and took 182, 128 and 91 s while saturn, at 70-80 s, had room.

Builds and fetches go to the daemon with `substitute = false`: the plan
already asked the caches, and the daemon otherwise asked all nine
substituters again, one after another, before every build, 1.1-1.4 s each.
Over ssh that and `cores` go on the remote `nix-daemon --stdio` command
line, since the proxy keeps `SetOptions` to itself; over grpc `SetOptions`
reaches the daemon.

What each store holds is asked once at the start, for every node's inputs,
with one `QueryValidPaths` per executor. After that it is tracked as jobs and
copies finish. Sizes come from `QueryPathInfo` when a holder answered,
from the substituter's `narSize`, or from a guess: 4 KiB for a `.drv`,
20 MiB for an output that has not been built yet.

Substitutes always run at home. Network work has no inputs to ship, and home
is where the next consumer most likely runs.

`triskaidekaphile build` prints every multi-executor decision with all the terms:

```
place triskaidekaphile-fan-m2b-leaf2: local=wait 60.0+ship 0.0+run 60.0 *ssh:luna…=wait 0.0+ship 0.0+run 60.0
place triskaidekaphile-fan-m2b: *local=wait 0.0+ship 0.1+run 60.0 ssh:luna…=wait 0.0+ship 11.9+run 60.0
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
`nix-daemon --stdio` is a client of the host's daemon, so triskaidekaphile'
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
- **Remote memory and disk.** Remote CPU comes from the daemon's logged
  build result; memory and disk are only measured for local chroot stores,
  because Nix removes a build's cgroup before anyone can read its peak
  (`measurement.md`). The fix belongs in Nix's `destroyCgroup`.
- **Desktops that help, with good UX.** `--spare` already lends only what
  the owner leaves free. What a desktop still needs before "this machine
  of mine can help" works without babysitting:
  - *Staying awake while it holds work.* Desktops suspend: saturn (16
    cores, its owner's main machine) dropped off the tailnet several times
    on 2026-12-09, and a build on a suspended machine is a lost one.
    triskaidekaphile should take an idle inhibitor itself while a job runs
    there and drop it after, so idle-suspend waits, but closing the lid or
    pressing the power button does not. Over ssh it can't yet: logind
    counts an ssh login as neither local nor active, and stock polkit asks
    such a caller for admin auth before it may block sleep
    (`allow_any = auth_admin_keep`). On 2026-12-10, saturn sat at its
    login screen with GDM's auto-suspend due, and only root could hold it
    up. nixconf 2f9ac8e8 lets wheel take the two block inhibitors without
    the prompt on every build-pool member; the inhibitor in
    triskaidekaphile itself is still to do.
  - *Waking it.* A sleeping machine could be woken (Wake-on-LAN, or a
    tailnet peer that does it) when the queue is long enough to be worth it.
  - *Machines with roles in one place.* A file listing each machine,
    build machine or desktop, instead of `--store` and `--spare` flags on
    every run, and the pool's own machines file read as a start.
  - *The owner sees and stops it.* A notification while builds run there,
    and one command, or the machine coming back to use, that drains it.
