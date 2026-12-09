# crowd1: crowding in the cost, `fa8c636`

| | r1 | r2 | r3 | r4 |
|---|---|---|---|---|
| nix-pool | 253.4 | 246.2 | 273.6 | 227.5 |
| triskaidekaphile-pool | 245.4 | 304.6* | 247.3 | 301.3* |

\* luna alone, not a comparison. These runs came right after a Nix run,
and the build pool's probe on luna drops a peer from
`/run/build-pool/machines` while it is loaded (it also lowers its
max-jobs, 2 to 1). pool.sh read its hosts from that file, so Callisto was
missing for exactly the runs that followed Nix. peer1's two luna-only runs
were the same thing, not ssh. pool.sh now fixes the set's machines at the
start and waits before each run until all of them are back in the file.

The two valid rounds went to triskaidekaphile (245.4 against 253.4, 247.3 against
273.6). Placement spread: 12-16 builds on luna and 11-15 on Callisto, where
peer1 r3 had 11 big ones on Callisto at once.
