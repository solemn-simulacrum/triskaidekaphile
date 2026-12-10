# prio1: the critical path at normal priority on saturn, `a9a6dd8`

An experiment, triskaidekaphile only. Every build in this pool runs
`SCHED_IDLE`, nice 19, IO class idle (nixconf's base module), and saturn's
system76-scheduler re-nices processes on top of that. A root loop on saturn
put every process whose sandbox working directory was `/build/ncurses-*`,
`/build/readline-*` or `/build/lua-*` back to `SCHED_OTHER`, nice 0,
best-effort IO, once a second. The build environment has no `name`, so the
directory was the only handle.

| | warmup | r1 | r2 | r3 |
|---|---|---|---|---|
| triskaidekaphile-pool | 238.8 | 111.0 | 243.8 | 96.7 |

The warm-up and r2 do not count: the set started while saturn was busy
with a stopped set's builds, the pool's probe had dropped it, and the bench
fixed the set's hosts as Callisto alone (fixed in de62c2f: named hosts are
the set's). In r1 and r3 ncurses took 64.8 and 63.8 s on saturn, against
72-81 s without the loop (three3). That is about 12 s on the chain, and
the round times (111.0, 96.7) do not show a clear win over three3's
102-110. Doing it for real would need a root service on every machine. Not
pursued; placing less beside the critical path (three4) needs no root.
