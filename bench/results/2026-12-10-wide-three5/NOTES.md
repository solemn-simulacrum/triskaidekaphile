# three5: hedging the head of the critical path, `4cb3f3d`

luna, Callisto and saturn (at its login screen).

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| nix-pool | 185.4 | 175.5 | 174.0 | 202.4 | 177.2 | 182.9 |
| triskaidekaphile-pool | 98.8 | 167.3 | 100.2 | 98.5 | 164.6 | 125.9 |

triskaidekaphile won 5 of 5, but two rounds lost 65 s each. The other
three, at 98-100 s, are the best of the day.

## The hedge works

r2: ncurses went to luna; 5 s later the hedge started it on saturn too
("its best run needs ~49s more, here ~67s"), saturn's run finished first
at 66.7 s, luna's was cancelled, and the chain ncurses -> readline -> lua
was done by 92.9 s.

## What lost r2 and r5

Both times big builds went to a machine that had never built them, on an
estimate lower than a machine that had:

- r2: gnused, findutils and gnugrep went to luna within their slack (the
  slack placement of three4) and took 110-161 s. The run waited on them,
  and racing copied them to saturn only at 108-145 s.
- r5: ncurses had 35 s of slack by the ranks, so it was not hedged, and
  went to Callisto on the shared record's 60.0 s against saturn's own
  63.7 s. It took 136 s; gnused, on Callisto at 60.3 s, took 114.7.

Every bad pick of the day was this: three1 r2, three2 r2, three4 r2
(ncurses on luna from a peer's record: 57, 63, 56 s predicted; 182, 128,
91 s taken), and three5 r5. Picking the least of several estimates picks
the one that guessed lowest, and the guesses are the estimates from other
machines' records. 2bfc88f weighs each estimate by how far its kind is to
be trusted (own record 1, peer 1.5, shared or typical 2) and by the host's
own learned overrun, between candidates relative to each other and against
slack as it is.
