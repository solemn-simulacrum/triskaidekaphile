# update-7: regression or the day?

As update-6 (five hosts' systems from nixconf's `update` branch, eval to
everything built, luna with Callisto), with the build that won update-5
(b5f4741, `tk-old`) beside the current one (88c3e6a, `tk`), to tell a
regression in the merged changes from the conditions of the morning.

| | r1 | r2 | r3 | mean |
|---|---|---|---|---|
| nix | 366.4 | 340.4 | 293.2 | 333.3 |
| tk (current) | 440.4 | 402.7 | 401.2 | 414.8 |
| tk-old (update-5's build) | 427.8 | 426.7 | 352.6 | 402.4 |
| tk-stream | 406.3 | 365.6 | 354.1 | 375.3 |

Not a regression: the build that took 278.8 s against Nix's 389.3 at
01:00-02:00 (update-5) took 402.4 against Nix's 333.3 at 09:00-10:00.
Nix won every round. Streaming is the best of triskaidekaphile's variants,
about 40 s ahead of eval-then-build: it substitutes while iets evaluates.

The day against the night, over every set of the real deploy:

| set | when | nix | triskaidekaphile (batch) |
|---|---|---|---|
| update-3 | evening, luna busy | 367.1 | 424.2 |
| update-4 | night | 364.4 | 318.0 |
| update-5 | night | 389.3 | 278.8 |
| update-6 | morning | 316.2 (r1-r3) | 366.1 (r1) |
| update-7 | day | 333.3 | 414.8 |

What triskaidekaphile does that Nix does not is write each prefetched NAR
twice: into the NAR cache, which defaults to a temporary directory, and on
luna /tmp is the root SSD that also holds /nix/store (80-93% full, IO
pressure 31% averaged over 5 minutes this morning), then into the store.
At night the disk is free and downloading in parallel wins; in the day the
second write costs more than it saves. update-8 tries the NAR cache in
RAM.
