# update-2: a real deploy of five hosts, first try

nixconf's `update` branch (cb9231da: tack pins of 2026-12-10 03:17, not yet
deployed), every x86 host's system (callisto, luna, saturn, mars,
ganymede), from the start of evaluation to every toplevel built, on luna
with Callisto as builder. bench/update.sh.

| | r1 | r2 | r3 |
|---|---|---|---|
| nix | 805.8 | 254.2 | 318.9 |
| tk (iets eval-jobs, then triskaidekaphile build) | 661.5 | 841.3 | 354.9 |

Only r1 is a clean comparison. Both runs started from the snapshot:
triskaidekaphile 18% faster (661.5 against 805.8). After it, the restore
could not delete about 1,200 of the paths each run added: your other T3
sessions' dev shells (`node scripts/check-changed.ts`, vite) were using the
same nodejs and libraries, so the store kept them. Nix's r2 started with
1,295 of its own r1 paths still there, hence 254 s. r3 had both variants
start with about 1,180, and Nix was 11% faster.

What the runs were made of: almost all substitution, not building. Since
the dry runs of the afternoon, luna's min-free GC (its root SSD is 93%
full) had dropped about 42,000 paths, so the update needed about 1,900 of
them. triskaidekaphile substitutes the toplevels whole, since CI pushed
them, where Nix builds the 189 small derivations NixOS marks
`allowSubstitutes = false` and fetches the rest.

Two differences that were not the scheduler:
- Nix used the flake's own `nixConfig` caches (`nix build .#…` with
  accept-flake-config), cache.numtide.com among them: 304 of its r2 paths
  came from there. iets never applies a flake's nixConfig, so
  triskaidekaphile and the daemon ran without them. Fixed in nixconf
  e96054ba: the same caches system-wide, read from flake.nix.
- In r2, triskaidekaphile's own NAR downloads ran at 4.7 MB/s against 25
  MB/s in r1.

Also found on the way, in the stream planner: inferring "new" from a
missed input planned 1,389 builds where Nix's dry run had 189 (fixed in
bdef1c8), and iets trusting a fetched source path that luna's GC had
since deleted, where Nix refetched it (not fixed; iets).

The restore now retries and takes what other work holds into the baseline
(update.sh), and update-3 reruns this with the caches fixed.
