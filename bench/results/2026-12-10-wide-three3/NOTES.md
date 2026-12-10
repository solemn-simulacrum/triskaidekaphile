# three3: handshake gate and crowding by physical cores, `31fa3ec`

luna, Callisto and saturn (at its login screen), as in three1 and three2.

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| nix-pool | 176.9 | 183.0 | 190.6 | 181.1 | 175.8 | 181.5 |
| triskaidekaphile-pool | 109.0 | 110.4 | 106.6 | 108.4 | 102.1 | 107.3 |

triskaidekaphile won 5 of 5, 41% on the mean: Nix took 1.69x as long.
Every round was 102-110 s, from the first. saturn was never lost (three2
lost it in 3 of 5 rounds). Warm-ups: Nix 156.9 s, triskaidekaphile 117.3 s.

| | tri saturn | tri Callisto | tri luna | nix saturn | nix Callisto |
|---|---|---|---|---|---|
| r1 | 19 | 0 | 8 | 8 | 5 |
| r2 | 22 | 0 | 5 | 8 | 5 |
| r3 | 21 | 1 | 5 | 13 | 2 |
| r4 | 19 | 2 | 6 | 9 | 4 |
| r5 | 19 | 2 | 6 | 13 | 2 |

## What is left: the chain on a crowded machine

The critical path is ncurses -> readline -> lua. Built alone on saturn,
salted, with `--builders ''` and nothing else running, ncurses took 37.5 s
and 38.1 s. In every bench run it shared saturn with 10-12 cores' worth of
leaves and took 72-93 s. readline alone is about 14 s, lua 8 s, so the
chain alone is about 60 s against rounds of about 107 s.

Not cores: a build on a dedicated machine gets `cores` = all its threads,
alone or not. It is cpu share: every build on every machine in this pool
runs `SCHED_IDLE`, nice 19, IO class idle (nixconf's base module,
`nix.daemonCPUSchedPolicy` / `daemonIOSchedClass`), so among themselves
builds share equally, and the one the whole run waits on gets no more than
a leaf. Changing that needs root on the machine (raising a process's
scheduling class), so it is a nixconf matter, not a protocol one.
