# mixed-1: the owner's own packages, `b5f4741`

bench/mixed.nix: 12 packages from github:cramt/my-nixpkgs (e5c379f), each
salted so its build is new, their fixed-output dependencies cached: Go
(cpa-prometheus, two terraform providers, caddy-cloudflare), Rust with
npm and Python (rhystic-tracker), npm and bun (pi-coding-agent,
t3code-declare, agentsview), C++/Qt (cockatrice), repacks and binaries
(posthog-cli, agent-browser, fluxer). luna and Callisto (turbo off since
07f17dea), against Nix with each machine at max-jobs = its threads.

| | r1 | r2 | r3 | mean |
|---|---|---|---|---|
| nix-pool-full | 2048.9 | 2025.8 | 2014.7 | 2029.8 |
| triskaidekaphile-pool | 2059.4 | 2195.8 | 1998.0 | 2084.4 |

Even (triskaidekaphile 2.7% slower on the mean, 1 of 3 won). Warm-ups,
which also built the one-time dependencies (Go module and npm fetches,
the Python stack): 2651.7 and 2246.4.

Two builds decide every round: rhystic-tracker (its top-level derivation
is the whole Rust build) and cockatrice, each about 2,000 s on Callisto,
with nothing else past about 800 s. Nix built both on Callisto every
round, as did triskaidekaphile in the end: in r1 cockatrice went to
Callisto (its own record, 1,801 s) over luna (1,087 s, but from another
machine's record, which `Source::doubt` counts at 2x), and a race copy on
luna had run 1,688 s when Callisto finished. In r2 rhystic-tracker was
placed on luna and finished on Callisto.

So on two machines this workload is bound by its two longest builds.
Neither scheduler can do much about that; a faster machine, or the
builds' own parallelism, could. It is the opposite of the wide bench,
which has many builds of similar size.
