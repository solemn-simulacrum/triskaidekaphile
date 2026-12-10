# One real nixpkgs package, rebuilt from source: `attr` with `salt` in its
# environment and its tests off, as in bench/wide.nix, from the same pinned
# nixpkgs. Every new salt is a build no cache has, over the same inputs.
{
  salt,
  attr ? "gnused",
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
in
pkgs.${attr}.overrideAttrs {
  TRISKAIDEKAPHILE_SALT = salt;
  doCheck = false;
  doInstallCheck = false;
}
