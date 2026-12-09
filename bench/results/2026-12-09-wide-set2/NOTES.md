# Set 2: stopped after the warm-up

`b0298fb`, luna on schedutil. Only the warm-up ran:

| variant | wall |
|---|---|
| nix-pool | 484.1 s |
| triskaidekaphile-pool | 2077.5 s |

Not a comparison, for two reasons:

- **Different machines.** Nix's pool used saturn for 14 of its 27 builds and
  Callisto for 3. triskaidekaphile got only Callisto (`TRISKAIDEKAPHILE_BENCH_HOSTS` defaulted
  to it). saturn dropped off the tailnet about 30 minutes later, so the
  remaining rounds would have compared yet another pool.
- **luna's disk.** Another session ran cargo test loops on the same btrfs
  volume as `/pool/nix-build`. I/O pressure "full" was 17% over 5 minutes.
  triskaidekaphile put 10 builds on luna (the faster cpu by probe). `gnused` took 2,073 s
  with 67 s of cpu, `ncurses` 1,224 s, `gnugrep` 1,640 s, while Callisto
  finished its share by 104 s and idled.

What came of it: backup runs for stragglers (`6fd77fd`), and `bench/pool.sh`
giving both pool variants the same reachable machines, re-read before every
run.
