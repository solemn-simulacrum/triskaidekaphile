# local1: luna alone, `41eb923`

| | r1 | r2 | r3 | mean |
|---|---|---|---|---|
| nix-local | 308.3 | 298.2 | 299.7 | 302.1 |
| triskaidekaphile-local | 310.7 | 316.9 | 311.7 | 313.1 |

triskaidekaphile is 3.6% slower on one machine, against 22% in set 1 (luna at 800 MHz,
before load-aware capacity and cpu overcommit). Both are near the floor:
2,186 cpu-seconds on 8 threads is at least 273 s, and the critical chain
(ncurses, readline, lua) ends at about 308 s. triskaidekaphile keeps 12 builds running
until the chains run out. Its own startup and teardown on one machine
take 1.6 s. luna's load from other sessions was 11-19 throughout.
