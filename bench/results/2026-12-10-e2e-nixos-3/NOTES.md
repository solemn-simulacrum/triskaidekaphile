# e2e-nixos-3: end to end on main after the merges, `d6c71cd` + merges

A NixOS server's system (bench/nixos.nix: nixos-server over a salted
libcap) from the start of evaluation to the last build done, on luna
alone. Main now has the iets agent's stream planner (merged from
`evaluator-protocol`), the gRPC transport (unused here), and the change
that lets a build short of cpu start at once (2646bc3).

| | r1 | r2 | r3 | mean | median | changed pkg starts |
|---|---|---|---|---|---|---|
| nix | 247.1 | 238.5 | 270.5 | 252.0 | 247.1 | 8.6-15.0 s |
| iets-batch | 255.3 | 290.4 | 234.9 | 260.2 | 255.3 | 6.0-13.5 s |
| iets-stream | 233.7 | 272.2 | 236.9 | 247.6 | 236.9 | 4.1-4.5 s |

iets-stream won 2 of 3, 2% on the mean, 4% on the median: even with Nix,
within luna's spread (each variant's rounds vary by 30-55 s). Set 2, before
the cpu change, had Nix winning every round by 18-78 s.

What moved: moby, at the head of libcap -> moby -> docker, starts at 31-33 s
(115-123 s in set 2; Nix about 38 s). The stream planner starts the salted
libcap at 4.1-4.5 s, against Nix's 8.6-15.0 s.

What is left: two chains of similar length, bind (one long build, 204-242
s) and libcap -> moby -> docker (done at 228-248 s), both crowded on luna's
4 cores. Placement is the same from round to round (same jobs, same start
times); r2's stream run was slow because its builds ran slower (bind 242
s against 204, docker 98 against 81), with nothing of ours in the way. On
one machine there is little left to schedule; the gains are in how much
the builds themselves cost.
