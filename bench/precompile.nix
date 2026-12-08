# Everything bench/iets.nix does before the first big compile: the toolchain
# substitutes, the crate downloads and unpack builds, and crane-utils (a
# small Rust compile). This is the part a scheduler can change: on the full
# bench, the compiles after it run alone and take most of the time.
{ ... }@args:
let
  iets = import ./iets.nix args;
  pkgs = iets.benchPkgs;
  deps = iets.cargoArtifacts;
in
pkgs.runCommand "iets-precompile"
  {
    # every input of the dependency build: its hooks, the toolchain, the
    # vendored crates, and the dummy source (which crane-utils makes)
    inputs = deps.nativeBuildInputs ++ (deps.buildInputs or [ ]) ++ [
      deps.src
      deps.cargoVendorDir
    ];
  }
  ''
    echo $inputs > $out
  ''
