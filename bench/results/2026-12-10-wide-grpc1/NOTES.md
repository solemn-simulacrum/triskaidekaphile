# grpc1: ssh against gRPC to Callisto, `d1cab59`

luna and Callisto, triskaidekaphile only, the same set with Callisto
reached two ways: `ssh-ng://callisto…` and `grpc://callisto…:50051?insecure=1`
(nix-grpc-store's daemon, nixconf 22ec23b6, plain text on the tailnet,
trusted clients). Describe and the load sampler go over ssh in both.

| | r1 | r2 | r3 | r4 | mean |
|---|---|---|---|---|---|
| ssh | 160.8 | 159.6 | 176.1 | 192.7 | 172.3 |
| gRPC | 173.8 | 172.9 | 177.6 | 163.8 | 172.0 |

Even. The two first rounds had every one of Callisto's builds 3-10 s
slower over gRPC, which looked like the daemon's substituter check
coming back. It does not: a build over gRPC with `TRISKAIDEKAPHILE_LOG=1`
shows narinfo queries only in planning, none between start and done, so
`substitute = false` reaches the daemon. Over all four rounds, Callisto's
builds took 1.012x as long over gRPC as over ssh (geometric mean, 19
packages): no difference.

On this LAN, for a 170 s run, the transport is not what the time goes
into: connections are opened once and pooled, and the copies are 20-24
paths (1-3 s). What gRPC changes is cost per connection (24-28 ms to
open, against 367-410 ms over ssh, measured on luna by the agent that wrote
it) and robustness (no sshd MaxStartups, so no handshake gate). Staging
over its batched RPCs (FetchNars, AddMultipleToStore) is not done, and
would matter on a link with more latency.

Both runs are much faster than the same pair a day earlier (`roots1`,
212.3 s): today's scheduler changes, and Callisto's kernel without the
Retbleed IBRS mitigation (its speed probe went from 0.89 to 0.69).
