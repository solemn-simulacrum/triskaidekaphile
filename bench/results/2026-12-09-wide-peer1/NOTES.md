# peer1: peers, `32c13d7`

| | r1 | r2 | r3 | r4 |
|---|---|---|---|---|
| nix-pool | 235.7 | 222.3 | 244.3 | 235.7 |
| triskaidekaphile-pool | 246.6 | 307.2* | 302.6 | 303.9* |

\* Callisto failed pool.sh's single reachability check before these runs
(an empty last column in `times.tsv`), so triskaidekaphile ran on luna alone. Not a
comparison; pool.sh now tries three times.

r3 is the real finding. Peer ratios came from leaves Callisto built with
few builds beside them (Callisto/luna 0.5-0.7), and applied to every
package they made Callisto look better for all of them. The placer put
11 builds on Callisto (8 threads, 4 cores) at once, inside its 1.5x cpu
overcommit: every one ran about twice its estimate (ncurses 259 s against
143 expected), while luna idled. The placer assumed a build runs as fast
on a full machine as on an empty one. `fa8c636` costs a build placed into
the overcommit at its share of the cores, and takes that crowding out of
the times it records.
