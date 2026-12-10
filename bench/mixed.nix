# The owner's own packages (github:cramt/my-nixpkgs) as a bench: what a
# rebuild of things actually in use looks like, in every flavour that repo
# has. Go modules, Rust with an npm frontend, npm and bun apps, a Qt/cmake
# C++ app, Electron and AppImage repacks, prebuilt binaries.
#
# The wide bench is all autotools C from nixpkgs, which says little about a
# Go build's single long link, an npm install that is mostly a fixed-output
# fetch, or a repack that is all IO. Each package here gets `salt` in its
# own derivation, so its build is new to every cache, while its fixed-output
# dependencies (vendored Go modules, npm and cargo deps, upstream binaries)
# keep their hashes and come from the caches, as after a version bump.
#
# my-nixpkgs is pinned by commit, and its flake.lock pins nixpkgs, so the
# same drv paths come out on any machine.
{
  salt ? "triskaidekaphile-mixed-1",
  rev ? "e5c379f0c9589576be18e451a1e21395ba6561d3",
  names ? [
    # Go
    "cpa-prometheus"
    "terraform-provider-mimir"
    "terraform-provider-better-uptime"
    "caddy-cloudflare"
    # Rust and npm, with a Python stack
    "rhystic-tracker"
    # npm / bun
    "pi-coding-agent"
    "t3code-declare"
    "agentsview"
    # C++ (cmake, Qt)
    "cockatrice"
    # repacks and prebuilt binaries
    "posthog-cli"
    "agent-browser"
    "fluxer"
  ],
}:
let
  flake = builtins.getFlake "github:cramt/my-nixpkgs/${rev}";
  pkgs = import flake.inputs.nixpkgs {
    system = "x86_64-linux";
    config.allowUnfree = true;
    config.android_sdk.accept_license = true;
    overlays = [ flake.overlays.default ];
  };
  salted = name: pkgs.${name}.overrideAttrs { TRISKAIDEKAPHILE_SALT = salt; };
in
pkgs.linkFarm "triskaidekaphile-mixed" (map (name: { inherit name; path = salted name; }) names)
