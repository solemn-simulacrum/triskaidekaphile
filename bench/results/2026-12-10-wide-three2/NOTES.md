# three2: hosts compared by a line in log time, `703e548`

Same machines as three1 (luna, Callisto, saturn at its login screen).

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| nix-pool | 175.7 | 180.7 | 185.1 | 184.3 | 177.3 | 180.6 |
| triskaidekaphile-pool | 126.6 | 155.3 | 163.5 | 116.8 | 125.2 | 137.5 |

triskaidekaphile won 5 of 5, 24% on the mean. Not a test of the new
comparison, though: in r1, r3 and r5 saturn was out of the run from 0.3 s.

| | tri saturn | tri Callisto | tri luna | saturn lost | nix saturn | nix Callisto |
|---|---|---|---|---|---|---|
| r1 | 19 | 0 | 10 | yes | 9 | 4 |
| r2 | 16 | 0 | 11 | | 12 | 3 |
| r3 | 16 | 1 | 14 | yes | 12 | 2 |
| r4 | 27 | 0 | 3 | | 8 | 5 |
| r5 | 17 | 0 | 11 | yes | 12 | 3 |

## saturn lost at t=0

A run opens one connection per job it starts, about 20 to saturn at
t=0. sshd's default `MaxStartups 10:30:100` drops unauthenticated
connections past 10 (`Connection reset by 100.112.11.110 port 22`), the
job's staging fails, and the probe that checks the machine, opened into the
same burst, is reset too. saturn is then lost for the run: what it had
started finishes, nothing new goes there. In r3 ncurses, placed on saturn
at 75 s predicted, moved to luna and took 125 s; the round took 163.5 s
where r4, with saturn kept, took 116.8 s. three1 r1 lost saturn the same
way.

Fixed in 31fa3ec: at most 6 handshakes to one machine at once, and a probe
that tries a connection reset at once again after 1 s and 2 s.

## r2: luna's records against saturn's

With saturn kept, r2 still put ncurses, findutils, gnused, diffutils and
gmp on luna at t=0 (ncurses 63 s predicted against saturn's 75; it took
128). The comparison was carried by records taken under different load:
luna's from r1, where saturn did most of the work and luna ran few builds,
saturn's from runs with 19 builds on it. Crowding then counted threads, 16
on saturn, so 19 builds read as 1.19x crowded and saturn's times were kept
nearly as measured.

Leave-one-out over 1,461 builds in the bench logs (predict a package's time
in one run from another run on the same machine, scaled by the crowding
model): threads 1.46x average error, physical cores 1.42x; Callisto 1.29x
against 1.19x, saturn 1.22x against 1.18x. Fitting each machine's
"builds before they slow down" directly gives Callisto 4 (its cores),
saturn 5-6 (of 8 cores), and nothing for luna, whose times our own load
hardly explains (1.54-1.57x whatever the model): its disk and other work
on it decide. 31fa3ec counts physical cores.
