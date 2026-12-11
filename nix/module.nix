# programs.triskaidekaphile: the binary, the machines it builds on, and
# optionally an evaluator to feed it.
#
#   programs.triskaidekaphile = {
#     enable = true;
#     stores = [ "daemon" "grpc://callisto:50051?insecure=1" ];
#     spares = [ "ssh-ng://saturn" ];
#   };
#
# then `triskaidekaphile build /nix/store/…drv` uses those machines without
# flags, and `iets eval-jobs … | triskaidekaphile stream` builds while it
# evaluates.
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.triskaidekaphile;
in
{
  options.programs.triskaidekaphile = {
    enable = lib.mkEnableOption "triskaidekaphile, a Nix build scheduler across machines";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "triskaidekaphile.packages.\${system}.default";
      description = "The triskaidekaphile package.";
    };

    stores = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ "daemon" ];
      example = [
        "daemon"
        "grpc://builder.example:50051?insecure=1"
        "ssh-ng://other-builder.example"
      ];
      description = ''
        The machines builds run on, as store URLs: `daemon` (this machine),
        `ssh-ng://HOST` (its Nix over ssh; the user needs to be a trusted user
        there), `grpc://HOST:PORT` (nix-grpc-store's daemon). The first is
        home: the plan is made against it and the outputs end up there.
      '';
    };

    spares = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "ssh-ng://desktop.example" ];
      description = ''
        Machines that only lend what their owner leaves idle, such as
        desktops: a job goes there only when no store above can start it
        now, within the cpu and memory measured free there.
      '';
    };

    evaluator = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = null;
      example = lib.literalExpression "iets.packages.\${system}.default";
      description = ''
        An evaluator to install alongside. With iets built with the
        derivation feed (`IETS_DRV_FEED`), `triskaidekaphile stream` starts
        building and substituting while it still evaluates.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.stores != [ ];
        message = "programs.triskaidekaphile.stores needs at least one store: the first is home.";
      }
    ];

    environment.systemPackages = [ cfg.package ] ++ lib.optional (cfg.evaluator != null) cfg.evaluator;

    # read when a command names no --store or --spare (src/machines.rs)
    environment.etc."triskaidekaphile/machines".text =
      lib.concatMapStrings (s: "store ${s}\n") cfg.stores
      + lib.concatMapStrings (s: "spare ${s}\n") cfg.spares;
  };
}
