# ram2: luna and Callisto only, `e5180ff`

The pool is pinned to Callisto (`TRISKAIDEKAPHILE_BENCH_HOSTS`), since saturn flapped
through ram1. luna's I/O load fell during the set (load 20 to 7).

| | r1 | r2 | r3 |
|---|---|---|---|
| nix-pool | 835.6 | 262.8 | 241.0 |
| nix-pool-ram | 345.8 | 222.7 | 238.8 |
| triskaidekaphile-pool | 454.1 | 269.7 FAILED | 429.7 |
| triskaidekaphile-pool-ram | 281.3 | 283.4 FAILED | 325.7 |

Once luna was quiet, Nix won. Two findings:

- **The r2 failures:** "failed to obtain derivation of mpfr-4.2.2.drv". luna's
  root disk crossed `min-free` and the daemon collected 44 GB mid-run,
  including `.drv` files triskaidekaphile had not rooted (only roots and substitutes
  were). Fixed in `a03eac5`: temp roots for every `.drv` and output, on
  every store.
- **Why triskaidekaphile was slower:** it put 13-14 of the 27 builds on luna and only
  the five smallest on Callisto, which finished them by 33 s and idled for
  about 400 s. On luna, 13 configure runs shared the spinning disk: gnused
  took 313 s for 75 s of cpu. History stored that time normalized by the
  cpu probe, so "gnused is slow" was predicted for Callisto too, at 0.89/0.55 of
  luna's figure. Nix sent about half its builds to Callisto. Fixed in
  `27c2415`: history per host, and optimism for a host that never built a
  package.
