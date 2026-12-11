# update-6: the stream planner on a real deploy, `9800fab`

As update-5 (five hosts' systems from nixconf's `update` branch, eval to
everything built, luna with Callisto), after merging the stream fixes
(f1166ad: nothing planned before a root wants it, misses not trusted,
derivations from the feed, `.drv` read by 16 threads), with a third
variant: iets eval-jobs in one process feeding `triskaidekaphile stream`.

| | r1 | r2 | r3 |
|---|---|---|---|
| nix | 282.4 | 322.8 | 343.3 |
| tk (eval-jobs, then build) | 366.1 | 885.9 | failed in 3.1 s |
| tk-stream | 387.0 | 349.0 | "ok" in 5.3 s, with nothing built |

Nix won every round that counts.

What got faster: evaluation and planning. In r1, eval-jobs took 17.1 s
(33.4 in update-5 r1) and planning 1.3 s (7.1): the parallel reads.

What got slower: substitution. Same plan as update-5 r1 (708
substitutes, 240 prefetched), but the daemon's 468 substitutions took
7,564 s together against 3,826 and ended at 331 s against 212. Whether that
was the morning (caches, network, other work on luna) or the merged
changes is not known from this set; update-7 runs the update-5 binary
(b5f4741) beside the current one to tell.

r3: iets' evaluation failed for every host. The restore after Nix's r3
had deleted a flake source Nix's evaluation fetched, and iets trusted its
record of it (the iets bug). batch tk failed, as it should. stream reported
success with 0 jobs: the feed carried no error lines, only `eof`.
Fixed in 88c3e6a: an evaluation that names no roots fails. The bench now
leaves flake sources alone (fe434fa).

r2's batch run (885.9 s) spent it in prefetch and import, done at 636 and
835 s, with the learned download rate at 11.1 MB/s.
