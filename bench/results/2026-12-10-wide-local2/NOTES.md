# local2: luna alone, a build short of cpu starts now, `2646bc3`

The wide bench on luna alone, as `local1`, after the change that lets a
build whose cpu charge does not fit start at once, charged what is free,
instead of waiting for its whole charge.

| | r1 | r2 | r3 | mean |
|---|---|---|---|---|
| nix-local | 301.6 | 311.5 | 288.4 | 300.5 |
| triskaidekaphile-local | 301.6 | 296.6 | 301.0 | 299.7 |

Even with Nix (0.3%); `local1` had triskaidekaphile 3.6% slower, 313.1 s
against 302.1. triskaidekaphile went from 310.7-316.9 to 296.6-301.6 s;
Nix's rounds are within the spread they had before.

The change came from the iets agent's end-to-end bench (a NixOS server
rebuild on luna, docs/research/evaluator-protocol.md): moby, at the head
of the critical path, was charged all 8 of luna's cores, waited behind
bind until 115-123 s, and Nix started it at 38 s. On one machine, cpu
shared by time is what Nix does by default, and waiting for a whole
charge was the difference.

The gRPC agent's last test run (a fan of 24 five-second leaves, 12.7 s)
overlapped this set near its start, in the uncounted warm-up.
