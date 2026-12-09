# ram1: RAM build dir on luna, and backups, with a pool that would not hold still

`*-ram` variants build home's jobs in `/run/tk-nix-build` (tmpfs) instead of
`/pool/nix-build` (a spinning disk shared with other sessions' cargo builds).
saturn came back during the set and flapped: the last column of
`times.tsv` is the pool each run got, and r2's `triskaidekaphile-pool` lost saturn 0.4 s
in. luna's I/O load also fell during the set (load 20 to 8). So only runs
with the same pool compare:

| pool besides luna | Nix | triskaidekaphile |
|---|---|---|
| Callisto + saturn | 202.6, 183.4 (`-ram`) | 136.8 |
| saturn | 268.0 | 114.0 (`-ram`) |
| Callisto | 340.2 | 339.2 (`-ram`) |

Backups: 19 second runs started across the set and none finished first.
Ordinary misestimates reach 1.8x, so the 2x trigger with "a job that ran t
needs t more" fired on noise. A second run now has to promise to finish in
half the time the first has run.
