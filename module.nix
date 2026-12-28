{ darwin }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.programs.trix;
  absolutePath = types.strMatching "/.*";
  executable = types.strMatching "/(.*/)?[^/]+";
  argv = types.addCheck (types.nonEmptyListOf types.str) (
    args: executable.check (builtins.head args)
  );
  commands = types.attrsOf (types.uniq argv);
  unitName = "[a-zA-Z0-9_][a-zA-Z0-9_.:@-]*[.](service|socket|target|device|mount|automount|swap|timer|path|slice|scope)";
  units = types.listOf (types.strMatching unitName);

  linuxOptions = {
    activationName = mkOption {
      type = types.strMatching "[a-zA-Z0-9_-]+";
      default = "trix";
      description = "Prefix for the activation lock and transient service. Keep it stable across generations.";
    };
    guards = mkOption {
      type = commands;
      default = { };
      description = "Named argument vectors run by the activation worker to reject unsafe trials.";
    };
    units = mkOption {
      type = units;
      default = [ ];
      description = "System units that must be active.";
    };
    userUnits = mkOption {
      type = types.attrsOf units;
      default = { };
      description = "User units that must be active, grouped by username.";
    };
    statefulUnits = mkOption {
      type = types.listOf (types.strMatching "(system|user)/${unitName}");
      default = [ ];
      example = [ "system/database.service" ];
      description = "Units whose changes require explicit approval and prevent automatic rollback.";
    };
    startupGraceSeconds = mkOption {
      type = types.ints.unsigned;
      default = 60;
      description = "Seconds to allow for health checks to pass during a trial.";
    };
    installBootloader = lib.mkEnableOption "bootloader installation when committing a generation";
  };

  hashedFiles = lib.filterAttrs (
    _: file: file.enable && file.knownSha256Hashes != [ ]
  ) config.environment.etc;
  policy = {
    inherit (cfg)
      requiredPaths
      verifyPaths
      verifyLinks
      checks
      http
      rollback
      ;
    revision = config.system.configurationRevision;
    knownHashes = lib.optionalAttrs darwin (
      lib.mapAttrs' (_: file: lib.nameValuePair file.target file.knownSha256Hashes) hashedFiles
    );
  }
  // (
    if darwin then
      lib.mapAttrs (_: option: option.default) linuxOptions
    else
      builtins.intersectAttrs linuxOptions cfg
  );

  package = pkgs.callPackage ./package.nix {
    inherit (cfg) command;
    settings = pkgs.writeText "trix-settings.json" (
      builtins.toJSON {
        inherit (cfg)
          repository
          command
          branch
          host
          source
          impure
          statusCommand
          previewCommand
          ;
        inherit policy;
      }
    );
  };
  logFile = "${config.system.primaryUserHome}/Library/Logs/trix.log";
in
{
  options.programs.trix = {
    enable = lib.mkEnableOption "trix";
    command = mkOption {
      type = types.strMatching "[a-zA-Z0-9][a-zA-Z0-9._+-]*";
      default = "trix";
      description = "Command name to install alongside trix.";
    };
    repository = mkOption {
      type = absolutePath;
      default = if darwin then "/etc/nix-darwin" else "/etc/nixos";
      description = "Path to the local Git checkout containing the configuration flake.";
    };
    host = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = "Flake configuration name, or null to detect the local hostname.";
    };
    branch = mkOption {
      type = types.str;
      default = "main";
      description = "Git branch to deploy from origin.";
    };
    source = mkOption {
      type = types.enum [
        "origin"
        "checkout"
      ];
      default = "origin";
      description = "Fetch the remote branch or deploy the checkout's committed HEAD.";
    };
    impure = lib.mkEnableOption "impure flake evaluation during preview, prebuild and switch, allowing access to local files and environment variables";
    statusCommand = mkOption {
      type = types.nullOr executable;
      default = null;
      description = "Absolute path to an executable that reports additional host status.";
    };
    previewCommand = mkOption {
      type = types.nullOr executable;
      default = null;
      description = "Absolute path to an executable called with the repository, commit and details flag during preview.";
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
    checks = mkOption {
      type = commands;
      default = { };
      description = "Named health check argument vectors, each starting with an absolute executable path.";
    };
    http = mkOption {
      type = types.attrsOf (types.strMatching "https?://[^[:space:]]+");
      default = { };
      description = "Named HTTP endpoints to probe during health checks.";
    };
    rollback = mkOption {
      type = types.enum ([ "manual" ] ++ lib.optional (!darwin) "automatic");
      default = if darwin then "manual" else "automatic";
      description = "Whether to automatically restore the previous system after a failed trial when safe.";
    };
  }
  // lib.optionalAttrs (!darwin) linuxOptions
  // lib.optionalAttrs darwin {
    interval = mkOption {
      type = types.nullOr types.ints.positive;
      default = null;
      example = 3600;
      description = ''
        Seconds between background prebuilds for `system.primaryUser`.
        Leave null to disable scheduled prebuilds.
      '';
    };
  };

  config = lib.mkIf cfg.enable (
    {
      environment.systemPackages = [ package ];
      environment.etc."trix.json".source = pkgs.writeText "trix.json" (builtins.toJSON policy);
    }
    // lib.optionalAttrs darwin {
      launchd.user.agents.trix = lib.mkIf (cfg.interval != null) {
        managedBy = "programs.trix.interval";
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
    }
  );
}
