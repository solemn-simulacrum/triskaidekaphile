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
- It runs one machine. The multi-executor benches below do the rest.

## The benches since

`bench/run.sh` above is the first, on one machine. The ones that came
after, each against Nix on the same machines:

| script | workload | what it is for |
|---|---|---|
| `bench/pool.sh` + `bench/wide.nix` | 27 salted nixpkgs builds in chains and leaves | scheduling across machines; synthetic, all autotools C |
| `bench/pool.sh` + `bench/mixed.nix` | 12 of the owner's my-nixpkgs packages, salted: Go, Rust+npm, npm and bun, C++/Qt, repacks | a real mix; two ~2,000 s builds decide it on two machines |
| `bench/e2e.sh` + `bench/nixos.nix` | a NixOS server's system over a salted libcap, from the start of evaluation | evaluator and scheduler together, on luna alone |
| `bench/update.sh` | the owner's nixconf at a commit not yet deployed, five hosts' systems, from the start of evaluation | a real deploy: mostly substitution |

`pool.sh` gives both sides the same machines, read again before every run
(a set's hosts are fixed at its start, and each run waits until the pool
lists them all), and waits until no build is left on any of them and no
store maintenance (`nix-optimise`, `nix-gc`, `fstrim`) runs. Its
`nix-pool-full` variant is Nix with every machine's max-jobs at its thread
count: against the pool as nixconf deploys it (saturn at 4 jobs), Nix is
handicapped by configuration, not scheduling (`full1`: 39% became 15%).

`update.sh` repeats a real workload by putting the stores back: the valid
paths of every machine are listed before the first run, and after each run
what it added is deleted (`nix-store --delete` refuses anything still
reachable, so nothing in use goes). Three things learned there:

- Other work on the machine holds some of what a run added: luna runs other
  sessions whose dev shells share nodejs and its libraries with a NixOS
  closure. Those join the baseline, logged, rather than letting one variant
  start with a head start (`update-2` r2 had 1,295 such paths, and Nix took
  254 s against 806).
- Flake sources stay. Deleting one that Nix's evaluation fetched left iets'
  cache pointing at a path gone, and its next evaluation failed.
- Both sides need the same caches: `nix build` on a flake applies its
  `nixConfig` substituters, iets and anything else talking to the daemon
  does not. nixconf now sets them system-wide (e96054ba).

On the real deploy triskaidekaphile won at night by 13% and 28%
(`update-4`, `update-5`) and Nix won in the day by 13-20% (`update-3`,
`update-6`, `update-7`). That looked like the time of day, but
triskaidekaphile's own spread is wider than the gap: six runs of one
build of `stream` on the same set took 183.6 to 415.7 s, where Nix took
340.5 to 355.7 (`update-8`). Three rounds can't separate day from night
at that spread. In the slow runs nothing finishes for 20-60 s while 24
substitutions run, then unrelated paths finish in the same second: they
wait on something shared: luna's root SSD, where every path lands. A
deploy unpacks 9 GiB there; the bench deletes as much after each run, and
the drive (an 850 EVO, 85% full, trimmed weekly) then cleans up under the
next run's writes, at 34-88 ms per write with IO stalling everything for
43-67% of the run, Nix included (`bench/disk.py`). With `fstrim /`
before each run (`TK_UPDATE_TRIM=1`, `update-9`), every run of both took
57-68 s instead of 340-416: the deploy was bound by the drive's cleanup.
A real-deploy set now trims before each run; without it, the order of
the runs and the disk's state decide the result.
