# update-3: a real deploy of five hosts, caches fixed, restore fixed

As update-2: nixconf's `update` branch (cb9231da), the systems of callisto,
luna, saturn, mars and ganymede, from the start of evaluation to every
toplevel built, on luna with Callisto as builder. Now both variants have
the flake's caches (nixconf e96054ba), and the restore retries and puts
what other work holds into the baseline (0-1 paths each run here).
Callisto has had turbo off since another session's 07f17dea.

| | r1 | r2 | r3 | r4 | mean |
|---|---|---|---|---|---|
| nix | 370.6 | 432.0 | 292.4 | 373.6 | 367.1 |
| tk (iets eval-jobs, then triskaidekaphile build) | 254.9 | 592.0 | 405.5 | 444.2 | 424.2 |

Nix won 3 of 4, 13% on the mean. triskaidekaphile varies far more
(255-592 s against 292-432).

The work is about 710 substituted paths and nothing of note built: CI
pushed the update's systems, and triskaidekaphile substitutes the
toplevels whole. So this is a test of substitution, and of what comes
before it.

Where triskaidekaphile's time goes, r1 (fast) and r2 (slow):

| | r1 | r2 |
|---|---|---|
| iets eval-jobs, 5 hosts | 35.6 s | 37.6 s |
| planning (reading 34,098 .drv files back) | 11.8 s (10.8) | 30.5 s (29.3) |
| prefetched NARs imported | 240, done at 172 s | 285, done at 442 s |
| substituted by the daemon | 468, done at 189 s | 423, done at 454 s |
| learned download / unpack | 25 / 150 MB/s | 3.2 / 79 MB/s |

luna's disk was slow in r2 (its root SSD is 93% full and other sessions
were working), and triskaidekaphile's path is the more exposed to that:
- Nothing starts until evaluation is over and every .drv has been read
  back from the store: 47-68 s before the first substitution. Nix
  substitutes as soon as its own evaluation is done.
- A prefetched NAR goes to the cache directory, is read back, unpacked
  and handed to the daemon, which writes it again. The daemon substituting
  it itself writes once.

What would close it, in order:
1. Stream: start substituting during evaluation (`triskaidekaphile
   stream`), which also skips the re-read. Its planner is fixed for the
   inference (bdef1c8) but its counts on this workload are still wrong.
2. Hand the parsed derivations over from iets instead of re-reading 34,098
   files.
3. Prefetch on home only when the download is the bottleneck: with the
   learned rates here (3.2 MB/s down, 79 MB/s unpack), the double write
   cost more than downloading out of order saved.
