# race1: races on, `36cf520`

luna and Callisto, Nix against triskaidekaphile, 4 rounds.

| | r1 | r2 | r3 | r4 | mean |
|---|---|---|---|---|---|
| nix-pool | 255.1 | 245.4 | 229.2 | 254.3 | 246.0 |
| triskaidekaphile-pool | 252.3 | 269.2 | 235.1 | 230.1 | 246.7 |

A tie. ram3's 8% did not hold: both vary by ±20 s from run to run, more
than the gap. Across ram3 and race1 (7 runs each), triskaidekaphile is about 3.5%
faster, within that noise.

Races: 4 started, none won. Each was a straggler on luna, costed with "it
needs as long again as it has run", and finished soon after.

Where the time goes: the critical path is ncurses, readline, lua, and
ncurses alone took 172-180 s on luna with 8-10 builds around it. Callisto
finished its share by about 120 s and idled. Callisto built ncurses in
76-80 s in the ram2 runs that put it there, but the history scaled luna's
record by the cpu probe (luna 1.6x faster) and predicted 272 s for it.
Nix's pool sent ncurses to Callisto. `32c13d7` costs a package new to a
host from another host's record, times how the two compare on packages
both built: on this history, Callisto/luna is 0.70 (median of 12), so
ncurses on Callisto is predicted at 126 s.
