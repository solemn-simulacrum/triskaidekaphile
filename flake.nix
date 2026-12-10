{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in
    {
      packages = forAll (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "triskaidekaphile";
          version = "0.0.0";
          src = self;
          cargoLock.lockFile = ./Cargo.lock;
          # build.rs generates the grpc client from proto/ with protoc
          nativeBuildInputs = [ pkgs.protobuf ];
          # the tests that speak to a daemon skip themselves without one, and
          # the sandbox has none
          doCheck = true;
        };
      });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            clippy
            rustfmt
            hyperfine
            jq
            bc
            protobuf
          ];
          # no nix here: the bench compares against the system's Nix, and
          # triskaidekaphile spawns whichever nix-daemon is on PATH
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });
    };
}
