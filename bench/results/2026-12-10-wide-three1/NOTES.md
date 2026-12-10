# three1: luna, Callisto and saturn, `f5e1666`

The first set with saturn (i7-10700K, 16 threads, NVMe), the user's
desktop, at its login screen with nobody using it.

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| nix-pool | 181.6 | 159.1 | 193.4 | 174.9 | 177.2 | 177.2 |
| triskaidekaphile-pool | 129.8 | 209.3 | 109.7 | 108.7 | 110.4 | 133.6 |

triskaidekaphile won 4 of 5 rounds, 25% on the mean; without r2, 37%.
Warm-ups: Nix 130.9 s, triskaidekaphile 120.6 s on no history.

Where the builds went (Nix's remote builds from `building '…' on`):

| | nix saturn | nix Callisto | tri saturn | tri Callisto | tri luna |
|---|---|---|---|---|---|
| r1 | 8 | 5 | 19 | 0 | 12 |
| r2 | 12 | 3 | 15 | 0 | 12 |
| r3 | 11 | 3 | 22 | 1 | 5 |
| r4 | 8 | 5 | 23 | 1 | 5 |
| r5 | 12 | 3 | 22 | 1 | 5 |

Nix gets saturn at `maxJobs = 4` from nixconf's build pool, scaled down by
the probe as saturn's load rises, and its load is luna's own builds there.
So Nix never sends it more than about a third of the work, and how much
varies run to run (8 to 14 builds, 159 to 193 s). triskaidekaphile reads
saturn's free cpu directly, and once it had history put nearly everything
there: 109-110 s three rounds running.

## r2, and what was wrong in r1

Both came from `History::relative`, one median ratio between two hosts
over the packages both built. Small packages take about as long on luna as
on saturn (bzip2, file, nettle, libxslt: ~0.9); the big configure-heavy
ones twice as long (ncurses, diffutils, gnused, patch, findutils: ~2.1).
After r1 the packages in common were mostly small, the median was under 1,
and luna looked as quick as saturn for everything it had not built.

- r2: ncurses, findutils, gnused, diffutils and patch all started on luna
  at t=0, ncurses predicted at 57 s. They ran 170-190 s. Racing copied
  them to saturn at 140-167 s, which is when a run counts as a straggler
  (twice its estimate); 5 copies won, too late to matter. 209 s.
- r1: saturn ran 14 builds from t=0 and was idle from 80 s. The end of the
  critical path, readline (33 s) and lua (20 s), ran on luna, where
  saturn's own record says 14 s and 7 s.

Replaced in 703e548 by a line through the common packages in log time, so
the ratio grows with build size. Tested before it went in, leave-one-out
over every set's history.json (256 predictions): 1.22x average error
against 1.29x, 1.51x against 1.75x at the 90th percentile, no set worse.
three2 is the same set on the new model.

## Keeping saturn up

GDM's greeter suspends after about 15 minutes. As cramt over ssh, logind
asks for admin auth before it lets anything block sleep
(`allow_any = auth_admin_keep`), so the bench held it with a root
`systemd-inhibit` unit. nixconf 2f9ac8e8 allows wheel to take the block
inhibitors on build-pool members, and since 703e548 the sampler takes one
for as long as a run uses the machine.
