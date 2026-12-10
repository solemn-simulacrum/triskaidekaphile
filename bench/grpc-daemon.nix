# nix-grpc-daemon from a checkout of github:Mic92/nix-grpc-store, built
# against nixpkgs' release Nix, as its docker image is. Its flake's own
# `default` builds against Nix master, which compiles Nix first.
#
#   nix build --impure --file bench/grpc-daemon.nix --argstr src /pool/dev/nix-grpc-store
#   ./result/bin/nix-grpc-daemon --listen 127.0.0.1:50051 --trust-clients
{
  src ? "/pool/dev/nix-grpc-store",
}:
let
  f = builtins.getFlake "git+file://${src}?shallow=1";
  pkgs = f.inputs.nixpkgs.legacyPackages.${builtins.currentSystem};
  scope = pkgs.callPackage "${f}/nix/packages" {
    inherit (pkgs) nix nix-eval-jobs nix-fast-build;
    nixPackages = {
      inherit (pkgs.nix.libs) nix-store nix-util;
      nix-everything = pkgs.nix;
    };
  };
in
scope.imagePackage
