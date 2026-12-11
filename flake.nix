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
      nixosModules.default = import ./nix/module.nix self;

      overlays.default = final: _prev: {
        triskaidekaphile = self.packages.${final.stdenv.hostPlatform.system}.default;
      };

      packages = forAll (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "triskaidekaphile";
          version = "0.0.0";
          src = self;
          cargoLock.lockFile = ./Cargo.lock;
          # build.rs generates the grpc client from proto/ with protoc; the
          # grpc framing's zstd-sys links the system libzstd, found with
          # pkg-config (the Nix build environment asks it to)
          nativeBuildInputs = [ pkgs.protobuf pkgs.pkg-config ];
          buildInputs = [ pkgs.zstd ];
          # the tests that speak to a daemon skip themselves without one, and
          # the sandbox has none
          doCheck = true;
          meta = {
            description = "A Nix build scheduler: places each derivation on the machine that will finish it first";
            homepage = "https://github.com/solemn-simulacrum/triskaidekaphile";
            mainProgram = "triskaidekaphile";
            platforms = pkgs.lib.platforms.linux;
          };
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
