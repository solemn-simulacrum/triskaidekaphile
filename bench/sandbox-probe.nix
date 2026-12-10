# The cheapest build there is, with as many inputs as you like: what Nix
# itself costs per build (sandbox, registration, cleanup), with nothing
# else in the way.
#
# `deps` trivial derivations become inputs of the probe, so the sandbox
# bind-mounts that many store paths (one mount each,
# linux-derivation-builder.cc doBind). Build them once, then time probes:
# each new `salt` is a new derivation over the same, valid inputs.
#
# /bin/sh is the sandbox's own (sandbox-paths, busybox on NixOS), so
# nothing here needs nixpkgs, a substituter or the network.
{
  salt,
  deps ? 0,
}:
let
  dep =
    i:
    derivation {
      name = "sbx-dep-${toString i}";
      system = builtins.currentSystem;
      builder = "/bin/sh";
      args = [
        "-c"
        "echo ${toString i} > $out"
      ];
    };
in
derivation {
  name = "sbx-probe";
  system = builtins.currentSystem;
  builder = "/bin/sh";
  args = [
    "-c"
    "echo $salt > $out"
  ];
  inherit salt;
  inputs = builtins.genList dep deps;
}
