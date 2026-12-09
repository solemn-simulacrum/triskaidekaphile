# Stragglers on demand, to check backup runs end to end: each leaf sleeps
# `slow` seconds on a machine whose cpu model matches `on`, and 5 s anywhere
# else. A second run elsewhere should finish first, and the first run's
# build should be gone from the slow machine afterwards.
#
#   nix-instantiate bench/straggler.nix --argstr salt $RANDOM
#   nix-instantiate bench/straggler.nix --argstr on i7-6700HQ   (Callisto slow)
{
  pkgs ? import <nixpkgs> { },
  on ? "i7-4770K", # luna
  slow ? 400,
  leaves ? 4,
  salt ? "0",
}:
let
  leaf =
    i:
    pkgs.runCommand "straggler-${toString i}" { inherit salt; } ''
      if grep -q '${on}' /proc/cpuinfo; then sleep ${toString slow}; else sleep 5; fi
      echo ${toString i} > $out
    '';
in
pkgs.linkFarm "stragglers" (
  map (i: {
    name = "l${toString i}";
    path = leaf i;
  }) (pkgs.lib.range 1 leaves)
)
