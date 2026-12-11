# update-10: more slots, and batch prefetch, on a trimmed disk

As update-9 (luna trimmed before every run, now update.sh's default),
13:10-14:15, 4 rounds of four variants.

| | r1 | r2 | r3 | r4 | mean | won against Nix |
|---|---|---|---|---|---|---|
| nix | 59.0 | 64.6 | 60.7 | 65.4 | 62.4 | |
| tk-stream | 56.0 | 52.4 | 50.5 | 49.4 | **52.1** | 4 of 4 |
| tk-stream-wide (`--net-slots 64`) | 59.0 | 52.9 | 61.6 | 59.3 | 58.2 | 3 of 4 |
| tk (batch, prefetching) | 87.9 | 81.1 | 79.1 | 83.1 | 82.8 | 0 of 4 |

The 64-slot runs did log `64 net slots` (checked during r1, after
update-8's ignored flag).

- `stream` won every round here, by 16% on the mean. In update-9 Nix
  won 3 of 4 (59.0 against 63.8). Over the 8 trimmed rounds: `stream`
  58.0, Nix 60.7. Ahead, not by much, and the sets differ by more than
  the variants do; the cause of that is open.
- 64 slots is worse than 24. update-9's full 24 slots weren't the
  limit: more workers at once only contend for the same daemon, disk and
  cpu.
- Batch mode with prefetching is the slowest: it evaluates everything
  before substituting anything (about 30 s), and its prefetch (274 of 705)
  doesn't win that back. Streaming is what pays on this workload.
