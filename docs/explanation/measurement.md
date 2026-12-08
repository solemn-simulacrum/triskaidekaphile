# Measurement

Where a job's cost comes from, and what is not measured yet.

## The key

History is keyed on job kind, system and pname, for example
`build:x86_64-linux:ripgrep`. It is not keyed on the drv path. A drv path
changes with every edit beneath it, so a history keyed on it is empty
exactly when it is wanted. iets' executors proposal makes the same argument.
Two unrelated derivations can share a pname. That is acceptable for a prior,
and it must not be trusted as more than one.

A substitute's duration belongs to the link, not to the derivation. So
substitutes record bytes per second per host (`local`, `ssh:HOST`).
Downloads under 1 MiB are left out, because they measure latency, not
bandwidth.

Each new sample gets half the weight (an EWMA with α = 0.5). A package's
build changes between nixpkgs revisions, and the newest number is the best
guess for the next one.

## Wall time

Measured by the client around the `BuildPathsWithResults` call. It includes
the daemon's own overhead for the request: goal setup, the substituter
check the daemon makes before it builds anything, and output registration.
That overhead is real time the job costs, so it belongs in the estimate.

## CPU time

The daemon reports a build's user and system CPU time (worker protocol 1.37)
only when it runs builds in cgroups. That is `use-cgroups`, which needs the
`cgroups` experimental feature, and most machines run without it. Luna does.

The fallback reads the daemon worker from outside. The worker behind a
connection is the process that reaps the builder. When a process is reaped,
the kernel adds its CPU time, and that of everything it reaped, to the
reaper's `cutime` and `cstime` in `/proc/PID/stat`. vanalles reads those two
fields before and after a job. The difference is the job's CPU time. A
builder that burns four cores for three seconds reads as 12.1 s through a
chroot store's `nix-daemon --stdio` child and 11.9 s through the system
daemon.

Finding the worker:

- Over `nix-daemon --stdio`, the worker is the child vanalles spawned.
- Over the system socket, the daemon forks a worker per connection. vanalles
  serialises its own connects and takes the one new `nix-daemon` process
  that appears. Another client connecting in the same few milliseconds would
  make the match ambiguous. Then nothing is recorded for that connection.
- Over ssh, the worker is on another machine, and there is no figure. The
  daemon's own figure (cgroups) is used whenever it is present, on every
  transport.

CPU time divided by wall time is the build's average parallelism. That is
what its CPU request is learned from.

## Memory

Not measured. A reaper's `/proc/PID/stat` has no peak RSS for its children.
That figure is only in `getrusage(RUSAGE_CHILDREN)`, which only the reaper
can call. The memory dimension runs on priors: 2 GiB for a build and 256 MiB
for a fetch, against 80% of the machine's RAM. That caps cold concurrency
at about twelve builds on a 31 GB machine. The fix is the daemon's cgroup
accounting, or a cgroup that vanalles owns when it runs the daemon itself.

## Priors

Each prior is chosen on the slow, large side. A cold run then oversizes jobs
(less overlap) rather than oversubscribing the machine:

| job | lane | cpu | memory | duration |
|---|---|---|---|---|
| substitute | net | 0 | 128 MiB | 0.3 s + bytes / 25 MB/s |
| fetch | net | 0 | 256 MiB | 10 s |
| build, `preferLocalBuild` | cpu | 0.25 | 256 MiB | 1 s |
| build, `enableParallelBuilding` | cpu | all cores | 2 GiB | 60 s |
| build | cpu | 1 | 2 GiB | 60 s |

`preferLocalBuild` and `enableParallelBuilding` are only used before there
is history. Once a pname has samples, the measured numbers replace them.
