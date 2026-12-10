# Executors over gRPC

`--store grpc://host:port` reaches a machine through
[nix-grpc-store](https://github.com/Mic92/nix-grpc-store)'s
`nix-grpc-daemon` instead of ssh. This page says how, what it changes, and
what it still needs ssh for.

## The transport

nix-grpc-store's `NixRemote.Connect(stream Chunk) returns (stream Chunk)`
is a tunnel for the byte stream `nix-daemon --stdio` exchanges. The server
connects each call to the daemon socket on its machine, where the daemon's
`processConnection` serves it as it serves any local client. So the
worker-protocol client in `src/worker/` runs over it unchanged:
`src/worker/grpc.rs` gives `Connection` a `Read` and a `Write`, as the
socket and the ssh child's pipes do.

- **Framing.** Each direction is one zstd stream (level 1, as the server's
  pump). The writer collects bytes until the protocol flushes, or until
  256 KiB, and sends them compressed with `ZSTD_e_flush` as one `Chunk`.
  A chunk then decodes with the ones before it and needs nothing after it.
  The protocol is request and reply, so a byte that waits in a compressor
  for more input would stall the whole exchange. The reader also asks zstd
  again before it waits on the network whenever the last read filled the
  caller's buffer, since zstd may still hold output then.
- **One channel per host.** Every connection to a host is a new stream on
  one HTTP/2 connection, made on first use and shared afterwards. A new
  `Connection` costs a HEADERS frame and the worker protocol's own
  handshake. It needs no TCP or TLS handshake, ssh session or process.
  tonic reconnects a broken channel on the next call.
- **Threads and blocking IO.** The crate has no async code. A two-thread
  tokio runtime, started on first use, runs the channels and one small
  task per call. The task moves the server's chunks into a bounded queue,
  and the connection's thread reads from that queue. The writer sends into
  another bounded queue that is the call's request stream. Each queue
  holds 4 chunks, so a connection buffers at most about 1 MiB each way.
- **Timeouts as ssh's.** A connect times out after 10 s. HTTP/2 pings
  every 20 s, answered within 20 s, drop a host that vanished during a
  long, silent build. The server sends pings at the same interval and
  accepts them that often.
- **TLS.** The default is TLS against the system's roots.
  `?insecure=1` is plaintext. `ca-cert=`, `client-cert=` and `client-key=`
  name PEM files, with the parameter names nix-grpc-store's own client
  uses. `Connect` needs the server's `trusted` role. A server gives that
  role to an identified client, or to every client when it runs with
  `--trust-clients`. So a TLS deployment needs either client certificates
  or `trustClients`.

The proto is copied to `proto/nix_remote.proto`, with the upstream commit
in its header. `build.rs` generates the client with `protoc`, which the
flake's dev shell and package provide. Only the client is generated:
tonic's transport codegen would add a `NixRemoteClient::connect`
constructor, which collides with the `Connect` RPC's method.

## Cancelling

A `Canceller` on a grpc connection aborts its task. That drops the
response stream, and tonic resets the HTTP/2 stream (`RST_STREAM
CANCEL`). The server's read of the request stream ends, and it shuts the
daemon socket down for writing. The daemon then ends the build. Dropping a
`Connection` does the same, so an abandoned connection never leaves a
build behind.

Measured on luna (`tests/grpc_daemon.rs`, `a_cancelled_call_ends_its_build`):
a build of a silent `sleep 300` was cancelled once its builder process
appeared. The blocked `build_paths` returned at once with
`failed to fill whole buffer`, as it does when a socket is cut. The builder
process was gone 1.0-3.5 s after the cut. Over the socket and over ssh it
is the daemon's `MonitorFdHup`
that notices its client gone. Over grpc the server is the daemon's client.
It ends its side of the socket when the call ends, and the daemon reacts
to that. That was measured with luna's daemon (Determinate Nix 3.24.5,
Nix 2.35.6). It was measured with upstream Nix 2.35.6 too: a user's
`nix-daemon` on its own socket, with `nix-grpc-daemon --proxy-socket`
pointed at it. That daemon logged `interrupted by the user`, and the
builder was gone 3.5 s after the cut.

## Options

Over a socket and over grpc, `SetOptions` reaches the daemon's
`processConnection`, so `Transport::with_options` leaves both unchanged.
Over ssh, a user's `nix-daemon --stdio` keeps `SetOptions` to itself and
needs the options on its command line. Measured against a
`nix-grpc-daemon --trust-clients` on luna (`tests/grpc_daemon.rs`):

- `cores = 3`: the build saw `NIX_BUILD_CORES=3`, on an 8-thread machine.
- `substitute = false`: `QuerySubstitutablePathInfos` for a path that
  cache.nixos.org has returns nothing. With the defaults it returns the path.
  A `substituters = ''` override also returns nothing.
- `builders`: an override naming a builder that cannot exist
  (`ssh-ng://tk-canary.invalid`) made the daemon's build hook try it.
  The log said `cannot build on 'ssh-ng://tk-canary.invalid'`, and the
  daemon built locally. With the default `builders = ''`, the build ran on
  luna, as the cpu model the builder read from `/proc/cpuinfo` showed.
  luna's daemon has `builders = @/run/build-pool/machines`.

The client is trusted (`trusted = Some(true)` in the handshake) only if
the daemon trusts the user that `nix-grpc-daemon` runs as. The NixOS
module runs it as `nix-grpc-daemon`, so that user must be in
`trusted-users` on each machine. Without that, the daemon ignores
untrusted clients' overrides, such as `builders`, and copying unsigned
paths in fails.

## No handshake gate

`Executor::open` lets at most 6 ssh handshakes per machine run at once.
sshd's default `MaxStartups 10:30:100` drops unauthenticated connections
past 10, and a burst of about 20 at a run's start once lost saturn for
the run. A grpc executor is not gated, and neither are the socket or a
chroot store's local child (`handshake_limit`). The limit belongs to sshd,
and over grpc nothing counts unauthenticated starts. A new connection is a
stream on an HTTP/2 connection that is already authenticated. The
server's limits are a stream per call and a daemon worker per stream,
which is the same cost ssh pays per connection. Tested: 40 connections
opened at once over grpc all got through, in 85 ms; so did 20 checkouts
at once through a grpc executor.

## Executor names

An executor's `host` keys its history: link speeds, overrun, job times.
`ssh-ng://HOST` has always been `ssh:HOST`. `grpc://HOST:PORT` is
`ssh:HOST` too, so a machine keeps what was learned about it when it moves
from ssh to grpc, and both transports to one machine share one record.
The port is not part of the key: one machine is one machine. An ssh URL
with a user (`ssh-ng://user@HOST`) keeps `user@` in its key, as before,
and so does not meet its grpc twin. Use the same host name in both URLs.

## What still goes over ssh

gRPC offers no shell. Two things run one on the machine:

- `describe_ssh`: `nproc`, `MemTotal`, the physical cores, `nix config
  show` and the speed probe, once at the start;
- the load sampler (`src/load.rs`), every 5 s for the whole run.

A grpc executor runs both over ssh to the URL's host (`executor::ssh_host`),
with the same options as an ssh store. So a grpc machine must still accept
ssh from the user who runs triskaidekaphile. Only the store traffic
moves to grpc: about 20 ssh sessions at a run's start become 2. The
sampler assumes builds run in `nix-daemon.service`. That is true when
`nix-grpc-daemon` proxies to the system daemon, which is its default. A
server started with `--proxy-store` is not covered.

To drop ssh completely, the server would need a way to answer these
questions. Its `StoreInfo` RPC returns only `trusted`.

## Measured on luna

On 2026-12-10, a `nix-grpc-daemon` (nix-grpc-store 266a14c, built by
`bench/grpc-daemon.nix`) listened on loopback in plaintext with
`--trust-clients`, in front of luna's own daemon. It was compared with
`ssh-ng://luna`, which is ssh to the same machine over its LAN address.
`ssh localhost` is refused for `cramt` there. The daemon listened on
127.0.0.2, which `/etc/hosts` names `luna`, so `grpc://luna:50551` reached
it and `ssh luna` described its machine. The ssh store is 20 connections
of ssh client, sshd session and `nix-daemon --stdio` process. The grpc store
is one TCP connection.

Opening a connection, through the worker protocol's handshake
(`open_time_against_ssh` in `tests/grpc_daemon.rs`, two runs):

| | one at a time, median | min-max | 20 at once through an executor |
|---|---|---|---|
| grpc | 24-28 ms | 15-51 ms | 0.14-0.15 s |
| ssh | 367-410 ms | 323-558 ms | 1.5-1.6 s, 6 at a time through the gate |

The first grpc connection to a host also makes the channel, about 20 ms
more.

Building, home over grpc against home over ssh, alternated:
`bench/straggler.nix` with a new salt each time, eight 1-second leaves and
a root, 8 runs of each (`triskaidekaphile build --no-prefetch --store URL`):

| | the run's jobs (`N jobs in`) | whole command |
|---|---|---|
| grpc | 1.3 s every time | 5.42 s mean |
| ssh | 1.8 s (one 3.1 s) | 6.14 s mean |

The rest of the command is the same for both: planning 587 derivations
against the store (about 2.7 s, through the tunnel on both), and
describing the machine, which is ssh on both. A build whose run takes
minutes would not notice the difference. A run of many small jobs, or a
run's start when every job opens a connection, would.

Beside the local daemon, `--store daemon --store grpc://luna:50551?insecure=1`
built a fan of 24 salted 5-second leaves and its root: 25 jobs in 12.7 s,
5 of them on the grpc executor, which got history key `ssh:luna`.

## Later: the batched copy RPCs

`src/stage.rs` copies a job's missing inputs from a holder in three steps.
It asks `QueryValidPaths` on the destination, then `QueryPathInfo`
pipelined per path on the holder, then sends one `AddMultipleToStore`
stream to the destination with each NAR read through `NarFromPath`. All of
it goes through the tunnel. nix-grpc-store has RPCs for this path
outside the tunnel:

- `QueryValidPaths(paths)` and `QueryPathInfos(paths)`: one round trip
  for a whole closure. Today's pipelined `QueryPathInfo` already costs
  about one round trip per 128 paths, so the gain is small. It would also
  run outside the busy connection, and the reply would be one message.
- `FetchNars(paths)`: the holder streams every NAR as one zstd stream, so
  the compression window spans paths. The data comes after one request,
  while `NarFromPath` waits one round trip per path. Over a WAN that round
  trip per path dominates many small paths. nix-grpc-store's README reports 200 small paths at
  50 ms RTT in 1.3 s, against 11.8 s for a client that waits per path.
- `AddMultipleToStore(stream)`: the same framing the tunnel's op uses,
  compressed as one stream, answered once. For a grpc destination this
  replaces the tunnelled op directly. The server spools uploads and claims
  paths, so two jobs that upload the same path at once do not both write
  it. It downgrades a `write` caller to signature checks, and needs
  `trusted` for unsigned paths, as the tunnel does.

What it would take: generate those clients too, which only needs the
proto that is already copied. Give `stage` a choice per holder and
destination. When both ends are grpc, it would call `FetchNars` on the
holder and pipe each path's frames into `AddMultipleToStore` on the
destination, with infos from `QueryPathInfos`. Their `info` bytes are the
worker protocol's `UnkeyedValidPathInfo`, which `read_path_info` already
parses. When only one end is grpc, it would use that end's RPC and the
worker protocol on the other. Copies to and from home (luna's socket)
stay as they are. The gain is per path, not per byte, so it matters on a
remote link with closures of many small paths, such as the 727 `.drv`
files staged for a Callisto build. It matters little on a LAN, where
`AddMultipleToStore` over the tunnel is already one stream.
