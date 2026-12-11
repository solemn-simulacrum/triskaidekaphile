# What the evaluator could tell the scheduler

Research note, 2026-12-10. The question: if triskaidekaphile only works
with iets, what can iets tell it, or do with it, that finished `.drv` files
can't, and does any of it make `eval + build` finish sooner? Ideas ranked,
one prototyped end to end, numbers from luna.

Short version (updated in the afternoon; the sections at the end have
the second round):

- **End to end on a NixOS system after a library change, luna alone,
  `nix build` still wins** (268.9 and 266.3 s against 320 to 344 s for
  iets feeding triskaidekaphile). The planning side now starts the
  changed package 4.3 to 6.9 s in, against Nix's 8.8 to 9.0 s. The loss is
  after that, on the execution side: triskaidekaphile charged moby, the
  critical path, the whole machine and held it 80 s behind bind.
- **The real iets feed works**: 3,838 derivations, none announced before
  it was in the store; it costs iets 0.1 s. iets' tests and lints pass.
- **Planning v3** decides from answers remembered across runs and infers
  "new" from new inputs, so the 12 rounds of narinfo misses a changed
  library caused are one; the plan is done 1.7 to 2.1 s after the start
  of the evaluation, warm (batch: 2.3 to 12 s on a busy luna).

Morning version:

- **On one NixOS config, iets evaluates faster than the scheduler plans.**
  nixos-server on luna: iets 1.16 s (4 workers), Nix 4.27 s. Then
  `triskaidekaphile plan` takes 1.9 s with a warm narinfo cache and 8.0 s
  with a cold one. The evaluation isn't the thing to hide; the planning
  after it is.
- **Streaming hides planning, if it's lazy about caches.** The first
  version asked the caches about every derivation as it arrived and was
  *slower* than batch (11.5 s from the start of the evaluation, cold,
  against batch's 9.2 s), because 3,419 of
  the 3,838 derivations are cached build-time tail that the batch planner
  never asks about. The second only asks about what something wants: plan
  done 4.2 s after the evaluation cold (batch: 8.0 s), 1.1 to 2.9 s warm
  (batch: 1.9 s, so about even), with the first builds known 0.3 s into
  the evaluation.
- **Where streaming really pays** is a long evaluation: many roots
  (eval-jobs, CI), IFD, or Nix as the evaluator. A controlled test with
  a 5.6 s evaluation in front of a 10 s build: 18.5 s batch, 12.6 s
  streamed.
- **Built**: `triskaidekaphile stream` (JSON lines on stdin, builds while
  the evaluator runs, nix-eval-jobs lines work too), an iets patch that
  feeds it (`IETS_DRV_FEED`, type-checks, not run), and a shim for stock
  Nix (`bench/nix-feed.sh`).

## What the scheduler has today

`triskaidekaphile build DRV...` starts after the evaluator has exited:

```
evaluate ──> write .drv + sources ──> tk reads the closure ──> tk asks valid/substitutable ──> build
   E                  U                         R                        Q                     B
```

Total is `E + U + R + Q + B`. Everything the scheduler knows comes from the
`.drv` files and the store's answers. What it can't know from those:

- anything before the evaluation ends (nothing reaches it until then);
- what the evaluator is blocked on (IFD);
- where a derivation came from: attribute path, source position, which
  local files went into it, how big its sources are;
- what changed since the last evaluation of the same thing.

On nixos-server (numbers below): E is 1.2 s with iets, 4.3 s with Nix; U
is up to 0.7 s; R is 1.6 s and Q 0.3 s warm or 6.4 s cold in a debug
build. With iets, `R + Q` is bigger than `E`.

## The ideas, ranked by expected gain

### 1. Stream: hand derivations over as they're made

**Saves** up to `E + U + R + Q`, minus what can't start before the roots
are known. On nixos-server with iets that came to nothing warm and about
4 s cold: small next to builds of minutes, but it's most of the wait on a
no-op or tiny rebuild. It's big where the evaluation is long:

- **Many roots.** `iets eval-jobs` over a CI attrset or `checks` evaluates
  for tens of seconds to minutes, and nothing builds until it's done.
  nix-fast-build exists for exactly this with Nix.
- **Nix as the evaluator**: 3.7x slower than iets on nixos-server on luna.
- **IFD-heavy evaluations**, long because they wait on builds (idea 2).

**Granularity.** Per attribute needs no iets change: `iets eval-jobs`
already registers each batch's closures with the daemon
(`jobs/instantiate.rs`) and prints `{"attr", "drvPath"}` lines, which
`triskaidekaphile stream` reads as roots. Per derivation needs a hook in
`derivationStrict`; that's the patch below.

**The hard part is deciding what's needed before the roots are known.**
The batch planner goes consumers first, so a dependency that only a
substituted path needs is never built or asked about (the whole bootstrap
chain under a cached gcc). A stream arrives inputs first.

The first rule I tried asked the caches about each derivation on arrival
and built at once whatever no cache had. It's a good bet (an
input-addressed output path hashes in the whole input closure, so a
consumer can only be cached if this exact derivation was built), but
asking is the expensive part. It was slower than batch.

The rule now, per derivation as it arrives:

| what's known | decision | why |
|---|---|---|
| every output valid at home | nothing | |
| `allowSubstitutes = false`, not valid | **build now** | Nix never substitutes these, so no cache need be asked; they're `writeText`, `runCommandLocal`, unit files: tiny |
| otherwise | nothing yet, caches not asked | most of the closure is cached build-time tail nobody will want |

When something is built, or a root is named, what it wants is resolved
from there down, one cache query per level (as `plan::plan` does): cached
outputs become substitutes, the rest are run (fixed-output ones as
fetches). At `eof` every planned job no root reaches is dropped if it
hasn't started. A wrong bet costs one tiny build and whatever it pulled
in, never a wrong result. On nixos-server, 7 of 53 early builds were
wrong bets (helper scripts like `pythoncheck.sh` that only cached packages
use), pulling 12 substitutes with them.

**Effort.** Scheduler: medium, done. The plan only ever gains nodes whose
dependencies are older (`Plan::append`), so a job already admitted can
never find itself waiting on a new one, and the scheduler takes growth
with `Scheduler::grow`. The driver had to own its plan and stop lending it
to job threads. Evaluator: small (one hook, one thread reusing
`StreamUpload`).

### 2. IFD: build what the evaluator waits on, first

**Saves**: for an IFD-heavy evaluation (haskell.nix, crate2nix,
dream2nix), most of the evaluation is waiting on builds, all on the
critical path. With the scheduler running them, they get placement across
machines and the top of the ready queue. iets already builds imports in
parallel and puts "a build the demand path waits for" first
(`build/realise.rs`, iets docs/explanation/evaluation.md "Builds during
evaluation"), but on one builder, through the daemon. For nixpkgs and
NixOS, where IFD is banned, the gain is zero.

**Messages**: the scheduler has to answer, so the channel becomes two-way
(a socket instead of a pipe):

```
evaluator -> {"ifd": "/nix/store/…-plan.drv", "outputs": ["out"], "blocking": true}
scheduler -> {"built": "/nix/store/…-plan.drv", "ok": true}
scheduler -> {"built": "/nix/store/…-plan.drv", "ok": false, "error": "…"}
```

`blocking` separates the demand path from iets' "certain helper"
prefetches; a blocking IFD and its inputs get an infinite rank. The output
has to end up in the evaluator's store, which is home, and staging already
copies outputs home.

**Effort**: evaluator medium (a `Build` in `realise.rs` that talks to the
socket instead of a daemon), scheduler small once streaming exists (a rank
override and the reply). Worth it only with an IFD-heavy project in mind.

### 3. Skip the store round trip

**Saves** `R`, and with streaming most of it is hidden already:

- The scheduler reads every `.drv` back from disk and parses it: 1.6 s for
  3,751 files in a debug build. The evaluator has the ATerms in memory and
  could put them in the feed (`{"drv": PATH, "aterm": "..."}`). That saves
  the read and nothing else; the daemon still needs the `.drv` to build.
- Not registering `.drv` files at all is possible with the worker
  protocol's `BuildDerivation`, which takes the derivation inline. That
  saves the evaluator's upload (0.3 to 0.5 ms per path at the daemon,
  1.89 s for nixos-server into an empty store per iets'
  docs/explanation/transports.md; 0.7 s on luna) and, more interesting for
  a pool, the `.drv` closure triskaidekaphile stages on every remote
  machine before its first build there. Costs: a trusted user, outputs
  with no deriver (`nix log` and `nix-store -q --deriver` stop working),
  and nothing GC-roots the derivation.
- Output validity can't be skipped: the evaluator doesn't know the store.

**Effort**: inline ATerms are trivial on both sides. `BuildDerivation` is
medium on the scheduler (another request type, no drv staging), nothing
on iets.

### 4. Hints for the estimates and the bets

What iets knows that the scheduler could use:

- **"This derivation is new."** The one hint the measurements say is
  worth having. The lazy planner can only start early what needs no cache
  lookup; a package the user just edited isn't `allowSubstitutes = false`,
  so it waits for a consumer or the end. iets knows when a derivation
  depends on a source it just had to upload (its `StreamUpload` sees which
  paths the daemon lacked). `{"drv": PATH, "fresh": true}` would let the
  scheduler ask the caches about that one at once and build it if they
  miss. Small on both sides.
- **The attribute path** (`DrvInfo::attr`): a better history key than
  pname for `python3Packages.foo` against `python312Packages.foo`. Small
  gain; pname plus shape already hit on most rebuilds.
- **Source sizes**: the `store-add` events report the NAR size of each
  source. A prior for a package never built anywhere (60 s today). Only
  helps cold history.
- **What changed since last time**: free already. Not valid and not cached
  is "new".

### 5. Overlap the cache lookups, not just the evaluation

Mine. With a cold narinfo cache, lookups are the largest single cost:
6.4 s for nixos-server against a 1.2 s evaluation. The lazy stream
planner does them per level as things are wanted. Going further means
guessing what will be wanted (the runtime closure of last time's root,
from history) and asking early. Not tried.

## The prototype

### Protocol

One JSON object per line, evaluator to scheduler:

```
{"drv": "/nix/store/…-foo.drv"}
    The derivation, its .drv closure and its input sources are in the
    home store. Something may need it.
{"want": "/nix/store/…-foo.drv", "outputs": ["out", "man"]}
    A root. "outputs" left out means all of them. Repeatable.
{"eof": true}
    The evaluation is over and every root was named.

{"attr": "…", "drvPath": "/nix/store/…-foo.drv", …}    nix-eval-jobs: a root
{"attr": "…", "error": "…"}                             nix-eval-jobs: a failed attribute
```

Rules:

- A `drv` is only announced once it's in the store. Its inputs may or may
  not have been announced; the scheduler reads whatever it hasn't seen.
  (Determinate Nix logs "instantiated" before its writer thread puts the
  file there, which is how the shim found this rule.)
- Without `eof` the stream broke (the evaluation failed). The scheduler
  starts nothing new, lets what's running finish, and exits non-zero.
- Anything it doesn't understand is an error, not skipped: a typo'd root
  would otherwise be a build that silently didn't happen.

### triskaidekaphile `stream`

`src/stream.rs`. A feed thread reads lines, batches whatever is already
buffered, reads the new `.drv` files (`store::load_more`), asks the home
store which outputs are valid, and plans as in the table above. It sends
what the plan gained to the driver, and holds a temp root at home on
everything it was told about (the evaluator's connection, which held
them, is gone once it exits).

The driver (`src/run.rs`) takes growth between rounds: it appends the
nodes, re-estimates, calls `Scheduler::grow`, and at the end
`Scheduler::unwant` for what no root needs. A job that's already running
when it turns out unwanted finishes; its output is good next time.

`--dry-run` runs the feed alone and prints when each build became known.

Not done: NAR prefetching (decided on the whole plan), temp roots on
remote executors for streamed paths, IFD, the `fresh` hint.

```sh
# stock Nix: scrapes "instantiated 'x' -> '/nix/store/…drv'" from -vv
bench/nix-feed.sh /tmp/server.nix | triskaidekaphile stream

# iets with the patch below (iets answers to nix-instantiate by argv[0])
IETS_DRV_FEED=/dev/fd/3 nix-instantiate /tmp/server.nix 3>&1 >/dev/null \
  | triskaidekaphile stream

# iets eval-jobs, unpatched: a root per attribute as it finishes
iets eval-jobs --flake .#checks | triskaidekaphile stream
```

### The iets side

Branch `drv-feed` in `/pool/dev/iets-fork`, commits `dca60ef` and
`2ee6ae1`, local only:

- `src/drv_feed.rs`: a thread that takes each new derivation path, runs
  the existing `StreamUpload` over a batch of up to 256 (so the `.drv` and
  its sources are registered with the daemon first), then writes
  `{"drv": PATH}`, once per derivation (two fibers can make the same one;
  without that, a small `nix-instantiate` wrote 732 lines for 580
  derivations). `finish` drains the queue and writes the `want` lines and
  `eof`.
- `derivationStrict` tells it about each derivation after
  `record_created` (`src/builtins/derivation.rs`; one `OnceLock` read per
  derivation when it's off).
- `nix-instantiate` starts it when `IETS_DRV_FEED` is set
  (`src/settings.rs`, `src/cli/classic/instantiate.rs`,
  docs/reference/settings.md). `IETS_HANDOFF` was taken (a parallel
  evaluator knob), hence the name.

The iets test suite passes (2,361 passed, 0 failed, 5 ignored;
`cargo test --lib --bins --tests --examples`, the dev profile as its CI
runs it), and so do `cargo clippy --all-targets -- -D warnings`,
`cargo fmt --check` and `ast-grep scan`. There is no iets test of the feed
itself yet; it was checked end to end (below).

## Measurements

All on luna (8 threads, load from other sessions, spinning disk), in the
gaps between benchmark runs, 2026-12-10. triskaidekaphile was a **debug
build**, which makes `R` (parsing) slower than it would be. Workload:
iets' `bench/workloads/nixos-server.nix` with luna's nixpkgs
(`/nix/store/5nkhmqz7…-source`), returning the toplevel. Its closure:
3,751 derivations; the evaluation makes 3,838 (87 it never needs). Against
luna's store: 41 builds, 234 substitutes (252 MiB), 157 derivations valid.

**Evaluation and planning, batch:**

| step | wall |
|---|---|
| `iets eval` drvPath, 4 workers, no cache (3 runs) | 1.18, 1.14, 1.16 s |
| `iets eval`, 1 worker (2 runs) | 2.29, 2.37 s |
| `nix-instantiate` (Determinate Nix 3.24.5), writes the `.drv` files (2) | 4.28, 4.27 s |
| iets as `nix-instantiate`: eval + upload what the daemon lacks, then all present | 1.89, 1.10 s |
| `triskaidekaphile plan`, cold narinfo cache | 7.99 s: 1.58 reading, 6.41 asking |
| `triskaidekaphile plan`, warm | 1.91 s: 1.57 reading, 0.34 asking |

**When the builds are made.** From the `--dump-drvs` file times: iets
makes the first derivation at 0.29 s and the last at 1.18 s, half by
0.67 s. The 40 derivations the plan builds are made between 0.84 s (68%
of the evaluation) and 96%, median 72%: NixOS makes its own files late.
So even a perfect stream can start builds only about 0.4 s early with
iets here.

**Streaming, building nothing** (`stream --dry-run`). iets' feed is
replayed from that timeline (`replay.py`, the same `.drv` paths, already
in the store, so iets' upload costs nothing); Nix through the shim. "After
eval" is when the plan was complete, counted from the end of the
evaluation.

| | after eval | first build known | cache questions |
|---|---|---|---|
| batch, warm | 1.9 s | after eval + 1.9 s | |
| batch, cold | 8.0 s | after eval + 8.0 s | |
| stream v1 (ask on arrival), iets, warm | 1.3 s | after eval + 1.3 s | 3,419 cached answered |
| stream v1, iets, cold | 10.3 s | after eval + 10.3 s | same |
| stream v2 (lazy), iets, warm (4 runs) | 2.9, 1.1, 1.4, 2.1 s | 0.3 s into eval | 3,203 never asked |
| stream v2, iets, cold | 4.2 s | 0.4 s into eval | |
| stream v2, Nix (4.3 s eval), warm (3 runs) | 1.0, 0.7, 0.9 s | 1.1 s into eval | |

The warm v2 runs vary by almost two seconds: the debug build parses
3,838 files more slowly than iets makes them, so the feed ends up behind
the evaluation, and luna had other sessions' load. Warm, v2 is about even
with batch on average; cold, it halves the wait. v1's first builds come
late because its first batch (everything that arrived while it was busy)
had to be asked about in full. In v1 the "first build known" is after the
evaluation; in v2 the early ones are `allowSubstitutes = false` bets.

**End to end, building** (`/tmp/tk-eval/overlap.nix`): a 10 s
`runCommandLocal`, a 4 s burst of evaluation, then a 1 s build that needs
the first. Nix evaluates, salted fresh each run:

| | r1 | r2 |
|---|---|---|
| `nix-instantiate`, then `triskaidekaphile build` | 18.5 s (eval 5.6) | 18.4 s (eval 5.5) |
| `nix-feed.sh \| triskaidekaphile stream` | 12.6 s | 12.5 s |

The 10 s build started 0.2 s in, and the evaluation disappeared behind it.
That's the mechanism working, on a case built to show it.

## Round two: the real feed, and planning without waiting

Afternoon of 2026-12-10, with luna free of benchmarks and
triskaidekaphile and iets both release builds.

### The real feed

The patched iets as `nix-instantiate` with `IETS_DRV_FEED=/dev/fd/3`,
piped through a checker (`/tmp/tk-eval/feedcheck.py`) into `stream`. The
checker tests, as each line arrives, that the announced `.drv` is
already in the store.

- **Small** (`small.nix`: two salted `runCommand`s over nixpkgs' stdenv):
  580 derivations, none missing on arrival, the one `want` the root
  `nix-instantiate` printed, `eof`; the stream built both and the root's
  output. This run found the duplicate lines (152 of 732), fixed since.
- **nixos-server**, three runs each: 3,838 lines, 3,838 distinct, 0 not
  in the store on arrival, one `want` equal to the printed root, one
  `eof`.
- **What the feed costs iets**: `nix-instantiate` of nixos-server takes
  0.70, 0.69, 0.74 s plain and 0.76, 0.82, 0.77 s with the feed written
  to a file. In the pipe, `eof` first came at up to 5.3 s: the stream
  read the pipe from its planning thread, stopped reading while it asked
  the caches, and iets' feed waited on a full pipe. It also started
  reading only after describing its executors. Now a reader thread starts
  before anything else, and `eof` comes at 0.83 to 0.86 s.

### Plan done, from the start of the evaluation

nixos-server with luna's nixpkgs, `stream --dry-run` against iets'
`nix-instantiate` then `triskaidekaphile plan`; a narinfo cache of the
run's own, emptied for "cold":

| | batch | stream |
|---|---|---|
| cold | 5.60 s, 6.37 s | 7.19 s, 7.62 s |
| warm | 2.26, 3.56, 8.00, 11.96 s | **1.67, 1.85, 1.87, 2.09 s** |

The batch runs vary because `plan` asks the local daemon about validity
once per level of the closure walk (307 rounds), and luna's daemon was
busy with other sessions' work; the stream asks about each batch once.
Cold, the stream asks the caches about more paths than batch (345 against
238), mostly the inputs of `allowSubstitutes = false` bets: it is 1.2 to
1.6 s slower.

### Where the narinfo time goes

`plan` now reports it (`narinfo: N rounds, ... asked in M requests`).
luna has 9 substituters; a 404 takes 130 to 240 ms from cache.nixos.org
and cachix even on a kept-alive connection (only the CUDA cache and the
two local ones are faster). Requests already go out 64 at a time with a
persistent answer cache, so volume isn't the problem: **rounds** are. A
path no cache has costs a 404 from all nine, and the top-down walk asks a
level at a time.

On the bench system (`bench/nixos.nix`, nixos-server over a salted
libcap, pinned nixpkgs), with every cached path remembered from earlier,
planning still took 3.3 s of lookups: 12 rounds of 1 to 8 new paths each,
every one a miss everywhere, all of them new only because libcap is.

So the stream planner (v3) decides what it can before asking:

- **Remembered answers** (`Caches::remembered`, no HTTP).
- **New over new**: an input-addressed derivation with an input no cache
  has can't be in a cache either. Its output path hashes in its inputs',
  so a cache could only have it if someone built it over that input. Not
  for fixed-output inputs, whose output path is their hash.
- **Ask from both ends**: each round asks about the top of what's still
  unknown (as before) and, when most answers in the region were
  remembered, the bottom: unknowns whose inputs are all decided. libcap is
  asked about once; everything above it follows without asking. Doing the
  bottom with the caches cold made things far worse (the bottom is then
  the whole build-time tail: 17 s of lookups against 3.9 s), hence the
  "mostly remembered" gate (90%).
- **During the evaluation**, with the caches warm, a derivation never
  heard of whose inputs are all known is asked about as it arrives (up to
  64 per batch). If no cache has it, it's new: it builds right away, and
  everything over it builds as it arrives, without a question. That's the
  "fresh" hint I proposed for iets, derived on the scheduler's side from
  its own memory instead.

### Startup

An empty stream takes 1.1 s (once 8.6 s): describing the executors (the
cpu speed probe) and finding the substituters (`nix config show` plus a
`nix-cache-info` from each of the nine). The reader thread hides this from
the evaluator, but planning can't start before it. The substituter list
could be remembered like the answers; the speed probe is the executor
side's.

### End to end

`bench/e2e.sh` on `bench/nixos.nix`: nixos-server over a salted libcap,
pinned nixpkgs, luna alone, every run a new salt, rotating order after
one uncounted warm-up of `nix` and `iets-stream`. 30 jobs: libcap, then
bind, htop, iputils, slirp4netns and moby, then docker (moby needs libcap,
docker needs moby), and the system's own files. Set
`bench/results/2026-12-10-e2e-nixos-2`, at `f14b78a` plus the bench fixes:

| | r1 wall | r2 wall | libcap starts (r1, r2) |
|---|---|---|---|
| `nix build` (Nix evaluates) | **268.9 s** | **266.3 s** | 8.8 s, 9.0 s |
| iets `nix-instantiate`, then `triskaidekaphile build` | 286.7 s | 330.9 s | 12.0 s, 8.3 s |
| iets feeding `triskaidekaphile stream` | 344.4 s | 320.1 s | **6.9 s, 4.3 s** |

(set 1 stopped after its first round, when bind's test suite failed under
load; bind now builds without its tests.)

**What I own came out ahead.** The changed package starts 2 to 5 s
sooner than with Nix and 1 to 5 s sooner than batch: the stream finds
libcap new while iets is still evaluating (in the warm-up, it was
building 2.4 s in, 4 s before the evaluation ended).

**The total is decided after that, and Nix wins it**, by the execution
side, not the plan. The chain is libcap → moby → docker. Nix starts moby
at 38 s, next to bind. triskaidekaphile, in both variants, charged moby
the whole machine (8.0 cores, learned from earlier runs) and held it
until bind finished: moby started at 115 s (batch, r2), 118 s and 123 s
(stream). That's 80 s of the critical path lost, against 5 s gained
before it. In r1 the batch run charged moby 7.2 cores, got it in at 63 s,
and was the faster of the two triskaidekaphile variants; in r2 both
waited and the stream was 10.8 s faster than batch. Two rounds aren't
enough to put a number on stream against batch; the admission rule is
the bigger lever by far, and it's on the execution side (handed over in
the report).

## Round three: a real deploy

2026-12-11. `bench/update.sh` is a real deploy: nixconf's `update` branch,
five hosts' toplevels, about 710 substituted paths and nothing of note
built, because CI pushed the systems. update-3 had Nix beat iets
eval-jobs plus `triskaidekaphile build` 367 s to 424 on the mean, with
triskaidekaphile starting late: 36 s of evaluation, then 11 to 29 s of
re-reading 34,098 `.drv` files.

### What was wrong with the stream planner

- **The "new over new" inference was unsound** (removed in bdef1c8, by the
  execution side): a miss in every cache is not "nobody built it".
  `allowSubstitutes = false` derivations miss everywhere, and CI pushes
  runtime closures, not build-time inputs. It planned 1,389 builds against
  Nix's 189.
- **Bets on `allowSubstitutes = false`**: every such derivation not valid
  was built as it arrived. On a deploy CI built, all of them sit under
  cached toplevels: 1,372 builds and 3,300 planned jobs no root needed
  (the "1372 run" against "0 builds needed" in the dry run's counts).
  Removed: nothing is planned before a root wants it. What arrives is read,
  checked against the home store and matched with remembered cache hits,
  so a root resolves quickly when it comes; the during-evaluation asking
  and the bottom-up asks went with the inference they served.
- **Remembered misses**: kept an hour, as Nix's negative TTL, and trusted
  by the planner. A deploy is evaluated right when CI pushes its systems,
  and a stale miss turns a substitute into a build. Misses are now kept a
  minute (enough for one run asking twice), and the planner takes only
  remembered hits.

### Not re-reading what iets wrote

- `.drv` files are read by 16 threads (`store::load_with`), for `build` and
  `plan` too.
- The feed carries the derivation: `{"drv": PATH, "aterm": TEXT}`, parsed
  from the line. iets has the ATerm in memory (`DrvInfo::aterm`).
- iets' `eval-jobs` speaks the feed now (iets `drv-feed` branch), when run
  as one process (`--max-memory-size 0`; with worker processes it warns
  and ignores `IETS_DRV_FEED`): each derivation with its ATerm as it is
  made, each job as a `want` once its line is out, `eof` at the end. So
  the stream gets each host's toplevel as soon as that host is evaluated,
  and the substitutions of the first host can start while the others are
  still evaluating.
- `bench/update.sh` has a `tk-stream` variant for it.

### Dry-run counts on the workload

Not measured yet: luna ran benchmarks from 00:38 on (update-5, then
mixed-1 for hours), and the dry runs evaluate five hosts. The script is
ready (`/tmp/tk-eval/upd-dry.sh VARIANT`, then `report`): main's binary
and this branch on eval-jobs lines, this branch on the iets feed, and the
batch planner, each from a copy of the same narinfo cache. Before, as
reported by the execution side on main's binary: "1372 run" on arrival,
"dry run: 0 builds or fetches needed", "5278 jobs planned, 3300 not
needed"; the batch planner: 0 builds, 1,986 substitutes, the toplevels
substituted whole. The unit tests now pin what the dry run should show:
nothing planned before a root, a remembered miss asked again, a cached
toplevel over local-only inputs substituted with nothing unwanted.

### The iets source bug

Not fixed. iets checks that a locked flake input's store path exists on
every evaluation (`source::remote::ensure_readable`) and refetches if not,
so it isn't that. The likely place is `builtins::store_hooks::locate_in`:
when a source's entry has vanished from iets' own input store, it falls
back to the `/nix/store` path ("a build has usually filled it by then");
if luna's GC removed that too, the next copy fails with ENOENT where Nix
would fetch again. Refetching there needs the fetch's attributes, which
`locate` doesn't have. No run kept the error text, so this is a reading,
not a reproduction.

## What's next

1. **iets eval-jobs over many attributes**, where streaming should pay
   most: `iets eval-jobs` on a `checks` set, batch against stream. Needs
   no new code.
2. **Startup**: remember the substituter list between runs; ask the
   execution side whether the speed probe can run after the first jobs
   start.
3. **The batch planner** could take remembered hits, so `build` asks
   less (not the inference: it was unsound).
4. **Cold lookups**: ask fewer substituters about a path that looks new
   (one 404 from the highest-priority cache that has the closure's other
   paths is strong evidence).
5. **IFD**, only if an IFD-heavy project becomes a target.
6. **`BuildDerivation`**, if staging `.drv` closures to remote machines
   shows up in pool traces (execution side).

The scratch scripts behind the numbers are in `/tmp/tk-eval/` on luna;
`bench/e2e.sh` and `bench/nixos.nix` are the repeatable part.
