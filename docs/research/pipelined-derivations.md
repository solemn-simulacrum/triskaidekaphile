# Pipelined derivations: starting dependents before a build ends

Research and design, 2026-12-11. Nothing here is built or measured yet.

## The gap

cargo starts a crate's dependents before the crate is finished. rustc
writes the crate's metadata (`.rmeta`) once analysis is done, before
codegen, and says so on stderr (`--json=artifacts`:
`{"artifact":".../libfoo.rmeta","emit":"metadata"}`). Compiling a
dependent needs only its dependencies' metadata; only linking needs their
`.rlib`s. So cargo starts the next rustc while the last one is still in
codegen ("pipelining").

Nix can't. A derivation is done when its builder exits, and the daemon
registers all its outputs together at the end. With one derivation per
crate (`buildRustCrate`, crate2nix), every dependent waits for the whole
of every dependency, codegen included, and the critical path is the sum
of full builds along the deepest chain. The same shape shows up outside
Rust: headers before libraries, a compiler's stage 1 before stage 2, a
package's `dev` output before its documentation.

## The shape: an ordered tuple of outputs

A pipeline derivation returns its outputs as an ordered tuple: the first
is the first stage, the second the second, and so on. Code that depends
only on the first stage can start as soon as that stage is ready.

In the Nix language this is a multi-output derivation with an order on
its outputs:

```nix
mkDerivation {
  pname = "foo";
  outputs = [ "meta" "out" ];   # meta first, then out
  __pipeline = true;
  ...
}
# a dependent that compiles against foo needs only foo.meta
```

It scales to any number of stages: `(D1, (D2, (D3, ...)))` is a cons
list, the same as `outputs = [ "s1" "s2" "s3" ]`. The order need not be a
line either. `docs` and `rlib` can both follow `meta` without depending on
each other. The least the store has to enforce is that an output refers
only to outputs already published, in whatever order the builder
publishes them. A declared order is then a hint to the evaluator and the
scheduler about which outputs come early. Start with the line, since one
builder process mostly runs in sequence, and allow a partial order later.

The rules that make it sound:

- **A published stage is final.** Once the builder says stage k is done,
  it is made read-only and registered. The builder doesn't touch it again.
- **A stage references only earlier stages.** `meta` may not refer to
  `out`, which doesn't exist yet. The tuple's order makes that checkable
  at publish time by scanning references, as the daemon does at the end
  of a build today.
- **A later failure leaves earlier stages valid.** A published `meta` is a
  correct output on its own. The derivation counts as failed, its later
  outputs never appear, and a retry rebuilds only what's missing. With
  content addressing a stage's hash is known when it's published, which
  makes this easier, not harder.
- **It degrades to plain Nix.** On a stock daemon `__pipeline` is just an
  unknown attribute and the derivation builds as an ordinary multi-output
  one: correct, only not early. Nothing breaks for users without
  triskaidekaphile; with it, dependents start sooner.

How a builder says a stage is done: a file descriptor or a socket in the
sandbox (say `$NIX_PIPELINE_FD`) that it writes an output name to. For
Rust, a wrapper reads rustc's `--json=artifacts` lines and writes `meta`
when the `.rmeta` is written.

## What it needs from us

Registering one output while the builder still runs is something the
Nix daemon doesn't do. Two ways in:

1. **Two derivations per crate, now, with no daemon change.** `foo-meta`
   runs rustc with `--emit=metadata` only; `foo` depends on its
   dependencies' `-meta` outputs and builds the rlib; the final binary
   depends on the rlibs. Each crate's frontend then runs twice (more
   total CPU), in exchange for a critical path that is the metadata
   chain plus the longest codegen, not the sum of full builds.
   triskaidekaphile already orders by critical path, so it would run the
   `-meta` chain first and fill free cores with codegen. This is the
   cheap experiment: a `buildRustCrate` variant, measured against cargo
   and plain `buildRustCrate` on one real workspace.
2. **Pipeline derivations proper.** Our own build execution (sandbox,
   build user, output registration) or a patched daemon, so a stage can
   be published mid-build, and a scheduler that treats each stage as its
   own node: a job's `meta` completes, its dependents become ready, the
   job keeps running. No work is done twice. On a remote host the stage
   is copied to its consumers as soon as it's published.

Do 1 first: it says how much shorter the critical path gets on real crate
graphs. If that is large, 2 removes the duplicated frontend work, and the
same machinery serves every other staged build.

## Prior art to read before building

- cargo's pipelining (on by default since Rust 1.38) and the
  `--json=artifacts` notifications it uses.
- Nix's dynamic derivations (RFC 92) and recursive Nix: derivations that
  produce derivations, which is a different problem (graph shape known
  late), not early outputs.
- rules_rust's `pipelined_compilation` setting (Bazel) gives metadata its
  own action, which is option 1 in Bazel's terms. Check how Buck2's Rust
  rules do it too.
