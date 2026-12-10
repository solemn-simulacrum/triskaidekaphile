# What the evaluator could tell the scheduler

Research note, 2026-12-10. The question: if triskaidekaphile only works
with iets, what can iets tell it, or do with it, that finished `.drv` files
can't, and does any of it make `eval + build` finish sooner? Ideas ranked,
one prototyped end to end, numbers where I could get them.

Short version:

- **iets evaluates too fast for eval/build overlap to be a big win on a
  single NixOS config.** iets' own bench has nixos-server at 0.44 s on four
  workers (Nix: 2.13 s). On luna it's MEASURE. The work after the
  evaluation (registering `.drv` files, triskaidekaphile reading them back
  and asking the store and the caches) is as long or longer, and that's
  what streaming hides. MEASURE
- **Streaming pays where evaluation is long**: many attributes (CI,
  `checks`, nixpkgs-review), IFD, or Nix as the evaluator. With
  nix-eval-jobs-style lines it works today with stock iets and no patch.
- **The prototype**: `triskaidekaphile stream` reads one JSON line per
  derivation on stdin and builds while the evaluator is still going; a
  small iets patch (`IETS_DRV_FEED`) and a shim for stock Nix
  (`bench/nix-feed.sh`) produce the lines.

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

## The ideas, ranked by expected gain

### 1. Stream: hand derivations over as they're made

**Saves** up to `E + U + R + Q`, minus whatever of the build can't start
early. For a single NixOS config with iets that's MEASURE (see
Measurements): small next to builds of minutes, but it's the whole wait on
a no-op or tiny rebuild. Where it's big:

- **Many roots.** `iets eval-jobs` over a CI attrset or `checks` evaluates
  for tens of seconds to minutes. Today nothing builds until the last
  attribute is done; streamed, the first attribute's builds start a second
  in. nix-fast-build exists for exactly this with Nix.
- **Nix as the evaluator**: 5x slower than iets on the same config, so 5x
  as much to hide.
- **IFD-heavy evaluations**, where the evaluation itself is long because it
  waits on builds (idea 2).

**Granularity matters.** Per attribute (eval-jobs) needs no new iets code:
`iets eval-jobs` already registers each batch's closures with the daemon
(`jobs/instantiate.rs`) and prints `{"attr", "drvPath"}` lines, and
`triskaidekaphile stream` reads those as roots. Per derivation needs a
hook in `derivationStrict`; that's the iets patch below.

**The hard part is deciding what's needed before the roots are known.**
The batch planner goes consumers first, so a dependency that only a
substituted path needs is never built or even asked about (the whole
bootstrap chain under a cached gcc). Streaming gets inputs first. The rule
the prototype uses, per derivation as it arrives:

| the store and caches say | decision | why |
|---|---|---|
| every output valid | nothing | |
| every missing output in a cache | wait until something built needs it, or a root wants it | most of a cached closure is build-time tail that is never needed |
| not cached, fixed-output | wait until wanted | a consumer may be cached with a different URL behind it; a fetch costs network |
| not cached, input-addressed | **build now** | its output path hashes in its whole input closure, so a consumer can only be cached if someone built this exact derivation, and then the cache usually has it too |

At `eof` the roots are known and every planned job no root reaches is
dropped if it hasn't started. A wrong bet costs one build that wasn't
needed; it never makes a result wrong. MEASURE how often it was wrong.

**Effort.** Scheduler: medium, done in the prototype. The scheduler only
ever gains nodes whose dependencies are older (`Plan::append`), so a job
already admitted can never find itself waiting on a new one, and the
growth is one `Scheduler::grow`. The driver had to own its plan and stop
lending it to job threads. Evaluator: small (one hook, one thread reusing
`StreamUpload`).

### 2. IFD: build what the evaluator waits on, first

**Saves**: for an IFD-heavy evaluation (haskell.nix, crate2nix,
dream2nix), most of the evaluation is waiting on builds, and every second
of it is on the critical path of everything after. With the scheduler
running them, they get placement across machines and the top of the
ready queue. iets already builds imports in parallel and puts "a build the
demand path waits for" first (`build/realise.rs`,
docs/explanation/evaluation.md "Builds during evaluation"), but on one
builder through the daemon, competing with nothing else. For nixpkgs and
NixOS, where IFD is banned, the gain is zero.

**Messages**: the scheduler needs to answer, so the channel becomes
two-way (a socket instead of a pipe):

```
evaluator -> {"ifd": "/nix/store/…-plan.drv", "outputs": ["out"], "blocking": true}
scheduler -> {"built": "/nix/store/…-plan.drv", "ok": true}
scheduler -> {"built": "/nix/store/…-plan.drv", "ok": false, "error": "…"}
```

`blocking` separates the demand path from iets' "certain helper"
prefetches. The scheduler would give a blocking IFD job and its inputs an
infinite rank. The output has to end up in the evaluator's store, which is
home; staging already copies outputs home.

**Effort**: evaluator medium (a `Build` implementation in `realise.rs`
that talks to the socket instead of a daemon), scheduler small once
streaming exists (a rank override and the reply). Worth doing only when
an IFD-heavy project is the target.

### 3. Skip the store round trip

**Saves** `R` and part of `Q`, and the scheduler's half of `U` on remote
machines. Concretely:

- The scheduler reads every `.drv` back from disk and parses it. MEASURE
  for nixos-server: R is small.
- The evaluator has the ATerms in memory. It could put them in the feed
  (`{"drv": PATH, "aterm": "..."}`) and the scheduler would never read a
  file. That saves R and nothing else, because the daemon still needs the
  `.drv` to build it.
- Not registering `.drv` files at all is possible with the worker
  protocol's `BuildDerivation`, which takes the derivation inline. That
  saves the evaluator's upload (0.3 to 0.5 ms per path at the daemon,
  1.89 s for nixos-server into an empty store, per iets'
  docs/explanation/transports.md) and, more interesting for a pool, the
  `.drv` closure triskaidekaphile stages on every remote executor before
  its first build there (hundreds to thousands of paths per machine).
  Costs: `BuildDerivation` needs a trusted user, the outputs have no
  deriver, `nix log` and `nix-store -q --deriver` stop working for them,
  and the derivation isn't GC-rooted anywhere.
- Validity of outputs can't be skipped; the evaluator doesn't know the
  store. iets does ask the daemon about the `.drv` and source paths it
  uploads, which is a different set.

**Effort**: inline ATerms are trivial on both sides. `BuildDerivation` is
medium on the scheduler (a second request type, no drv staging) and
nothing on iets. Gain is a few seconds per run, mostly with remote
machines. Streaming already hides most of R and Q behind the evaluation.

### 4. Hints for the estimates

What iets knows that could improve a cost estimate (docs/explanation/
measurement.md keys history on pname and shape):

- **The attribute path** (`DrvInfo::attr`, filled when a walk reaches the
  derivation). A better history key than pname for things like
  `python3Packages.foo` vs `python312Packages.foo`, and stable across
  renames of the derivation's `name`. Small gain: pname plus shape already
  hit on most rebuilds.
- **Source sizes**: the `store-add` events already report the NAR size of
  each source the evaluation adds. Source size is a decent prior for a
  package never built anywhere ("60 s" is the prior today). Only helps
  cold history, which is rare on a machine that rebuilds the same config.
- **What changed since the last evaluation**: the scheduler already gets
  this for free. Not valid and not cached is exactly "new".
- **Provenance** (which local files a derivation came from): lets a
  scheduler guess which derivations an edit touches before the evaluation
  reaches them. That's speculative pre-building; not worth it while
  evaluation is ~1 s.

**Gain**: seconds at most, and only on cold history. **Effort**: small
(`{"drv": PATH, "attr": "...", "src_bytes": N}` fields, history keys).

### 5. Mine: overlap the cache lookups, not just the evaluation

The scheduler's `Q` is mostly narinfo lookups for missing outputs, one HTTP
request per path at 16 at a time. On a channel bump that's hundreds to
thousands of paths. Streaming starts them during evaluation for free (each
batch asks about its own outputs). A further step is to look up what is
likely to be wanted (the runtime closure of a cached root) before anything
asks. MEASURE size of Q.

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

- A `drv` is only announced once it's in the store, so the scheduler can
  read it like any other `.drv`. Its inputs may or may not have been
  announced; the scheduler reads whatever it hasn't seen.
- Without `eof`, the stream broke (the evaluation failed). The scheduler
  starts nothing new, lets what's running finish, and fails.
- Anything it doesn't understand is an error, not skipped. A typo'd root
  would otherwise be a build that silently didn't happen.

### triskaidekaphile `stream`

`src/stream.rs`. A feed thread reads lines, batches whatever is already
buffered, reads the new `.drv` files (`store::load_more`), asks the home
store and the caches about their outputs, decides each derivation as in
the table above, and sends what the plan gained to the driver. It holds a
temp root at home on everything it was told about, since the evaluator's
own connection (which held them) goes away when it exits.

The driver (`src/run.rs`) takes growth between rounds: appends the nodes,
re-estimates, `Scheduler::grow`, and at the end `Scheduler::unwant` for
what no root needs. A job that is already running when it turns out to be
unwanted finishes; its output is good next time.

Not done: prefetching NARs (`--prefetch` decides on the whole plan),
temp roots on remote executors for streamed paths, and IFD.

```sh
# stock Nix: scrapes "instantiated 'x' -> '/nix/store/…drv'" from -vv
bench/nix-feed.sh /tmp/server.nix | triskaidekaphile stream

# iets with the patch below
IETS_DRV_FEED=/dev/fd/3 iets-as-nix-instantiate /tmp/server.nix 3>&1 >/dev/null \
  | triskaidekaphile stream

# iets eval-jobs, unpatched: one root per attribute as it finishes
iets eval-jobs --flake .#checks | triskaidekaphile stream
```

### The iets side

A local patch in `/pool/dev/iets-fork` (nothing pushed):

- `src/drv_feed.rs`: a thread that takes each new derivation path, runs
  the existing `StreamUpload` over it in batches of up to 256 (so the
  `.drv` and its sources are registered with the daemon first), then
  writes `{"drv": PATH}`. `finish` waits for the queue, writes the `want`
  lines and `eof`.
- `derivationStrict` tells it about each derivation after
  `record_created` (`src/builtins/derivation.rs`, one `OnceLock` read per
  derivation when the feature is off).
- `nix-instantiate` starts it when `IETS_DRV_FEED` is set
  (`src/settings.rs`, `src/cli/classic/instantiate.rs`,
  docs/reference/settings.md).

`IETS_HANDOFF` was taken (it's a parallel-evaluator knob), hence the name.

## Measurements

MEASURE

## What's next

MEASURE
