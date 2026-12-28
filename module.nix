{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.programs.darwin-deploy;
  absolutePath = types.strMatching "/.*";
  package = pkgs.callPackage ./package.nix {
    inherit (cfg) command;
    settings = pkgs.writeText "darwin-deploy-settings.json" (
      builtins.toJSON {
        inherit (cfg)
          repository
          host
          branch
          command
          ;
      }
    );
  };
  hashedFiles = lib.filterAttrs (
    _: file: file.enable && file.knownSha256Hashes != [ ]
  ) config.environment.etc;
  policy = pkgs.writeText "deploy.json" (
    builtins.toJSON {
      inherit (cfg) requiredPaths verifyPaths verifyLinks;
      knownHashes = lib.mapAttrs' (
        _: file: lib.nameValuePair file.target file.knownSha256Hashes
      ) hashedFiles;
    }
  );
  logFile = "${config.system.primaryUserHome}/Library/Logs/darwin-deploy.log";
in
{
  options.programs.darwin-deploy = {
    enable = lib.mkEnableOption "darwin-deploy";

    command = mkOption {
      type = types.strMatching "[a-zA-Z0-9][a-zA-Z0-9._+-]*";
      default = "darwin-deploy";
      example = "mac";
      description = "Name of the installed command.";
    };

    repository = mkOption {
      type = absolutePath;
      default = "/etc/nix-darwin";
      description = "Path to the local Git checkout containing the configuration flake.";
    };

    host = mkOption {
      type = types.nullOr types.str;
      default = config.networking.localHostName;
      defaultText = lib.literalExpression "config.networking.localHostName";
      description = "Name of the flake's darwinConfigurations entry to deploy.";
    };

    branch = mkOption {
      type = types.str;
      default = "main";
      description = "Git branch to deploy.";
    };

    interval = mkOption {
      type = types.nullOr types.ints.positive;
      default = null;
      example = 3600;
      description = ''
        Seconds between background prebuilds for `system.primaryUser`.
        Leave null to disable scheduled prebuilds.
      '';
    };

    requiredPaths = mkOption {
      type = types.listOf absolutePath;
      default = [ ];
      description = "Absolute paths that must exist before activation.";
    };

    verifyPaths = mkOption {
      type = types.listOf absolutePath;
      default = [ ];
      description = "Absolute paths that must exist after activation.";
    };

    verifyLinks = mkOption {
      type = types.addCheck (types.attrsOf absolutePath) (
        links: lib.all absolutePath.check (builtins.attrNames links)
      );
      default = { };
      description = "Absolute symlink paths and their expected absolute targets after activation.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ package ];
    system.systemBuilderCommands = ''
      ln -s ${policy} "$out/deploy.json"
    '';

    launchd.user.agents.darwin-deploy = lib.mkIf (cfg.interval != null) {
      managedBy = "programs.darwin-deploy.interval";
      path = [
        "/run/current-system/sw/bin"
        "/nix/var/nix/profiles/default/bin"
        "/usr/bin"
        "/bin"
        "/usr/sbin"
        "/sbin"
      ];
      serviceConfig = {
        ProgramArguments = [
          "${package}/bin/${cfg.command}"
          "prebuild"
        ];
        StartInterval = cfg.interval;
        ProcessType = "Background";
        LowPriorityIO = true;
        Nice = 10;
        StandardOutPath = logFile;
        StandardErrorPath = logFile;
      };
    };
  };
}
