# ram3: per-host history, `27c2415`

Same pool and variants as ram2: luna and Callisto, Nix with the pool's
line for Callisto, triskaidekaphile with `--store ssh-ng://`. luna was quiet (load 3-8,
I/O "full" under 10%).

| | r1 | r2 | r3 | mean |
|---|---|---|---|---|
| nix-pool | 255.6 | 238.2 | 275.0 | 256.3 |
| nix-pool-ram | 257.0 | 243.7 | 249.0 | 249.9 |
| triskaidekaphile-pool | 253.6 | 227.8 | 223.2 | 234.9 |
| triskaidekaphile-pool-ram | 241.8 | 225.2 | 225.4 | 230.8 |

triskaidekaphile was faster in all 3 rounds, by 8% on the mean. Placement: Callisto
got 10-12 of the 27 builds (5 in ram2) and finished its last at 124-134 s
of a 210-240 s run. The rest is luna's chains (ncurses, readline, lua;
gmp, mpfr, libmpc) running out with Callisto idle: the end-game that racing
(`run.rs`) goes after next. With luna quiet, the RAM build dir did not
matter for either.
