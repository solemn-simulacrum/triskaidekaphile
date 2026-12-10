# The end-to-end bench: a NixOS system after a change to one low-level
# library, timed from the start of evaluation to the last build done.
#
# Why this one: the other benches start from finished `.drv` files, so they
# can't see the evaluation or the planning, and those are what a scheduler
# fed by the evaluator can hide. A NixOS rebuild after a library changes is
# the everyday case: a few thousand derivations evaluated, most of the
# closure cached or valid, and a fan of real builds above the library.
#
# The system is iets' `bench/workloads/nixos-server.nix` (a server with
# openssh, nginx, postgresql, printing and docker). The library is libcap:
# salted, it rebuilds bind, docker and moby, htop, iputils and slirp4netns,
# and about twenty of the system's own files (counted on 2026-12-10 with
# luna's nixpkgs; the pinned one may differ a little).
#
# nixpkgs is pinned by hash (the commit bench/wide.nix uses), so the same
# drv paths come out on any machine. Every round passes a new salt.
{
  salt ? "triskaidekaphile-nixos-1",
}:
let
  nixpkgs = builtins.fetchTarball {
    url = "https://github.com/NixOS/nixpkgs/archive/c555305170f8bdcc9d420912c04cdf3d6d61d08c.tar.gz";
    sha256 = "sha256-P2MPChVGraSc3Lt8RCUpTwu07reSinLxqmVV/rzq2io=";
  };
in
(import (nixpkgs + "/nixos") {
  system = "x86_64-linux";
  configuration =
    { pkgs, ... }:
    {
      nixpkgs.overlays = [
        (final: prev: {
          libcap = prev.libcap.overrideAttrs {
            TRISKAIDEKAPHILE_SALT = salt;
            # the tests are not the point, and they are slow
            doCheck = false;
          };
          # rebuilt over libcap anyway; its unit tests are timing-sensitive
          # and failed one round of set e2e1 on a loaded luna
          bind = prev.bind.overrideAttrs { doCheck = false; };
        })
      ];
      boot.loader.grub.enable = false;
      fileSystems."/" = {
        device = "none";
        fsType = "tmpfs";
      };
      networking.hostName = "server";
      networking.networkmanager.enable = true;
      system.stateVersion = "25.11";
      nixpkgs.config = {
        allowUnfree = true;
        allowBroken = true;
        allowUnsupportedSystem = true;
      };
      services.openssh.enable = true;
      services.nginx.enable = true;
      services.postgresql.enable = true;
      services.printing.enable = true;
      virtualisation.docker.enable = true;
      users.users.bench = {
        isNormalUser = true;
        extraGroups = [
          "wheel"
          "docker"
        ];
      };
      environment.systemPackages = with pkgs; [
        git
        vim
        ripgrep
        jq
        curl
        wget
        htop
        tmux
        fd
        bat
      ];
    };
}).config.system.build.toplevel
