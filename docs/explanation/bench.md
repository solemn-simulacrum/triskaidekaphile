# The bench

How `bench/run.sh` keeps `nix build` and `triskaidekaphile build` comparable, and
what it can and cannot show. The numbers are in the README.

## A clean store every run

Each run builds into a new, empty chroot store (`local?root=DIR`). Nothing
built or fetched by one run is visible to the next, so every run does all the
work: substitute the toolchain, fetch the uncached crates, build everything
else. A chroot store builds unprivileged on Linux, with the sandbox in a
user namespace, so the bench needs no root and leaves `/nix/store` alone.

- `nix build --store DIR` opens that store in its own process.
- `triskaidekaphile build --store DIR` reaches the same kind of store through
  `nix-daemon --stdio --store DIR` children, one per connection.

Both read `/etc/nix/nix.conf`: the same substituters, `max-jobs = auto`
(8 here), `cores = 0`, and default `max-substitution-jobs` (16). For both,
`NIX_CONFIG` sets `build-dir` to a directory the user can write, and empty
`builders`, so neither hands work to the build pool.

The `.drv` closure is copied into the store before the clock starts
(`nix copy --derivation`), so neither tool is timed on it.

## A pinned derivation nobody caches

`bench/iets.nix` pins numtide/iets, nixpkgs and crane by hash. It builds
iets as iets' own flake does: crane, one fixed-output download per crate,
a dependency build, then the crate. A salt in both crane derivations
changes the two compiles and nothing else. The toolchain and most crates
still come from the binary caches, but no cache has the compiled outputs.

The plan against an empty store: 325 substitutes (523 MiB), 23 crate
downloads no cache has, 133 crate unpack builds, `crane-utils` (a small Rust
compile), the vendor directory, then the two compiles.

Two profiles:

- `release` (what iets ships, thin LTO): the dependency build took 921 s
  and the final crate 583 s, out of 1660 s in total. The first 154 s are the
  part a scheduler can change. After that, one compile runs alone.
- `dev`, the default here: the same compiles without LTO or optimisation,
  so the part before them is a larger share of the total.

`bench/precompile.nix` stops before the dependency build: it is everything
`iets-deps` needs, and nothing after. That isolates the part where the
scheduling differs, and it is cheap enough to repeat.

## Order and warm-up

The variants are `nix`, `triskaidekaphile-cold` (an empty history every run) and
`triskaidekaphile-warm` (the history of every triskaidekaphile run before it). Their order
rotates each round, so neither tool always runs right after the other.

A warm-up round runs first and is not counted. The machine reaches the
caches through two caching proxies (`127.0.0.1:37515`, `:37516`). The first
fetch through them is slower than every later one, and the warm-up absorbs
that for both tools.

## A quiet disk

Each store is several GB on a btrfs filesystem. Deleting one keeps the disk
busy for minutes after `rm` returns. The crate unpack builds are I/O-bound,
and they slowed from about 6 s to 28 s each in the run after a delete. So
stores are deleted only after the whole set. Before each run, the script
calls `sync` and waits until `/proc/pressure/io` shows under 15% for the
last 10 seconds. (It was 5%, until luna's own services held the baseline
near 10%.) Without this, spread within one variant was up to 2.5×. With
it, the last precompile set's spread is under 4 s per variant.

## What it cannot show

- The network is shared. Other traffic on the link lands in some runs and
  not others, so the spread across rounds matters as much as the means.
- It runs one machine. The multi-executor path is tested
  (`executors.md`) but not benched, because the other build machines were
  offline.
