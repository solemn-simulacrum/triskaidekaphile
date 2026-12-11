# update-9: the same deploy on a trimmed disk

As update-8 (five hosts' systems from nixconf's `update` branch, luna with
Callisto, 12:29-13:00), 4 rounds of `nix` and `tk-stream`, with
`TK_UPDATE_TRIM=1`: `fstrim /` on luna before every run.

| | r1 | r2 | r3 | r4 | mean |
|---|---|---|---|---|---|
| nix | 57.4 | 57.6 | 64.4 | 56.6 | **59.0** |
| tk-stream | 68.2 | 58.8 | 59.8 | 68.2 | 63.8 |

Against update-8's 340-416 s, every run of both is 5-6x faster. Every run
did the whole set (705 substitutions for triskaidekaphile, 627-635 paths
copied by Nix, nothing held), so this is the disk: update-8 found luna's
root SSD (a Samsung 850 EVO, 85% full, trimmed weekly) at 34-88 ms per
write. The first trim released 43 GiB the drive took as in use; each later
one 31-33 GiB, what the run and its restore churned. The real deploy was
bound by the drive's internal cleanup, not by downloads or scheduling.
nixconf dcfbb58b trims luna hourly.

(`bench/disk.py`'s per-run figures don't hold at this length: Prometheus
scrapes about once a minute, about as long as a run.)

With the disk out of the way, Nix is ahead by 8%, and triskaidekaphile's
limit is its own: after iets' evaluation ends (22-37 s in), exactly 24
substitutions run (`--net-slots`, default 24) until the queue drains, and
300-440 of the 705 start only then. Each is its own daemon worker opening
its own connections to the caches; `stream` never prefetches, so the
shared HTTP agent of batch mode's prefetcher doesn't apply. Next: more net
slots, and batch mode's prefetch, on a trimmed disk.
