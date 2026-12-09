# The milestone 1 bench: numtide/iets at a pinned commit, built with crane as
# its own flake builds it, with a salt in both crane derivations.
#
# Why this one: 208 crates, each its own fixed-output download, a toolchain
# to substitute, and two real compiles (all dependencies, then the iets crate
# with thin LTO). The salt changes the two compile derivations and nothing
# else, so no binary cache has their outputs, while the downloads and the
# toolchain are what every Rust project pulls.
#
# Every input is pinned by hash, so the same drv paths come out on any machine.
{
  salt ? "triskaidekaphile-bench-1",
  # "release" is what iets ships: thin LTO, about 15 minutes of compile here,
  # which buries everything a scheduler can change. "dev" keeps the same
  # ~200 crates to compile and makes the fetch phase a visible share.
  profile ? "dev",
}:
let
  nixpkgs = builtins.fetchTarball {
    url = "https://github.com/NixOS/nixpkgs/archive/c555305170f8bdcc9d420912c04cdf3d6d61d08c.tar.gz";
    sha256 = "sha256-P2MPChVGraSc3Lt8RCUpTwu07reSinLxqmVV/rzq2io=";
  };
  crane = builtins.fetchTarball {
    url = "https://github.com/ipetkov/crane/archive/5b11710bb76ad7a97764dc630775a89d34d8c019.tar.gz";
    sha256 = "sha256-YWX0RjFUUEPLpV0YAtHc9YNWkcR8Y7RDJ97E5Dmo5gE=";
  };
  iets = builtins.fetchTarball {
    url = "https://github.com/numtide/iets/archive/be6a2f93510e8aed5506ede6c89391dafe15372b.tar.gz";
    sha256 = "0ajffnp751zr6j7z73dx4cnpn4shfs8bn6hhwnkkp8215vxdr38l";
  };
  pkgs = import nixpkgs {
    system = "x86_64-linux";
    config = { };
    overlays = [ ];
  };
in
# `pkgs` rides along so bench/precompile.nix can wrap parts of this build
pkgs.callPackage "${iets}/nix/iets.nix" {
  craneLib = import crane { inherit pkgs; };
  sources = pkgs.callPackage "${iets}/nix/sources.nix" { };
  commonArgs = {
    pname = "iets";
    version = pkgs.lib.fileContents "${iets}/VERSION";
    strictDeps = true;
    TRISKAIDEKAPHILE_BENCH_SALT = salt;
    CARGO_PROFILE = profile;
  };
}
// { benchPkgs = pkgs; }
