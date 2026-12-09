# The multi-machine bench: about twenty real nixpkgs packages rebuilt from
# source, in dependency chains and as independent leaves.
#
# Why this one: the other benches are a download chain and one serial
# compile, where a second machine has nothing to do. This is what a rebuild
# after a change to a few libraries looks like: chains (gmp → mpfr → libmpc,
# ncurses → readline → lua, ...) next to independent builds of 10 s to a few
# minutes.
#
# The first version also had openssl → curl → git, sqlite, coreutils, bash,
# gnumake and gawk: one `nix build` with the build pool took over an hour on
# luna and Callisto, too long to repeat.
#
# The salt goes into each rebuilt package and nothing else, so no cache has
# their outputs while every other dependency still comes from the caches. A
# chain is built with `.override`, so a package downstream of a salted one
# links against it and is rebuilt too.
#
# nixpkgs is pinned by hash (the same commit as bench/iets.nix), so the same
# drv paths come out on any machine.
{
  salt ? "triskaidekaphile-wide-1",
}:
let
  nixpkgs = builtins.fetchTarball {
    url = "https://github.com/NixOS/nixpkgs/archive/c555305170f8bdcc9d420912c04cdf3d6d61d08c.tar.gz";
    sha256 = "sha256-P2MPChVGraSc3Lt8RCUpTwu07reSinLxqmVV/rzq2io=";
  };
  pkgs = import nixpkgs {
    system = "x86_64-linux";
    config = { };
    overlays = [ ];
  };
  # Without their test suites: with them, one `nix build` of this set on
  # luna alone took 59 minutes, most of it libarchive's, gmp's, mpfr's and
  # gnugrep's tests (1,000-1,700 cpu-seconds each). The graph and the
  # compiles are the same.
  salted =
    p:
    p.overrideAttrs {
      TRISKAIDEKAPHILE_SALT = salt;
      doCheck = false;
      doInstallCheck = false;
    };

  gmp = salted pkgs.gmp;
  mpfr = salted (pkgs.mpfr.override { inherit gmp; });
  libmpc = salted (pkgs.libmpc.override { inherit gmp mpfr; });

  ncurses = salted pkgs.ncurses;
  readline = salted (pkgs.readline.override { inherit ncurses; });
  lua = salted (pkgs.lua5_4.override { inherit readline; });

  pcre2 = salted pkgs.pcre2;
  gnugrep = salted (pkgs.gnugrep.override { inherit pcre2; });

  libxml2 = salted pkgs.libxml2;
  libxslt = salted (pkgs.libxslt.override { inherit libxml2; });

  xz = salted pkgs.xz;
  zstd = salted pkgs.zstd;
  libarchive = salted (pkgs.libarchive.override { inherit xz zstd libxml2; });

  leaves = map salted (
    with pkgs;
    [
      zlib
      bzip2
      lz4
      libpng
      expat
      jq
      libffi
      gnused
      nettle
      diffutils
      findutils
      patch
      file
    ]
  );
in
pkgs.linkFarmFromDrvs "triskaidekaphile-wide" (
  [
    libmpc
    lua
    gnugrep
    libxslt
    libarchive
  ]
  ++ leaves
)
