{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.statix-agent;
  json = pkgs.formats.json {};
  defaultPackage = pkgs.callPackage ./package.nix {};
  capabilityPackage = pkgs.writeShellApplication {
    name = "statix-agent-capabilities";
    runtimeInputs = [ pkgs.bash pkgs.coreutils ];
    text = builtins.readFile ../installers/common/statix-agent-capabilities.sh;
  };
  generatedConfig = json.generate "statix-agent.json" cfg.settings;
  runtimeDependencies = with pkgs; [
    cacert
    curl
    dnsmasq
    gawk
    iproute2
    iptables
    lxc
    nginx
    openssh
    pciutils
    procps
    shadow
    sudo
    systemd
    util-linux
    wget
    wireguard-tools
    xz
  ];
  runtimePackage = pkgs.symlinkJoin {
    name = "statix-agent-runtime";
    paths = [ cfg.package capabilityPackage ] ++ runtimeDependencies;
  };
in
{
  options.services.statix-agent = {
    enable = lib.mkEnableOption "Statix agent";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPackage;
      defaultText = lib.literalExpression "pkgs.callPackage ./package.nix {}";
      description = "Statix agent package to run.";
    };

    configFile = lib.mkOption {
      type = lib.types.path;
      default = "/etc/statix/agent.json";
      description = "Path to the Statix agent JSON configuration file.";
    };

    stateDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/statix-agent";
      description = "Persistent state directory used by the Statix agent.";
    };

    settings = lib.mkOption {
      type = lib.types.nullOr json.type;
      default = null;
      description = ''
        Agent configuration rendered as JSON. When unset, configFile is expected
        to be managed externally, for example by sops-nix or agenix.
      '';
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = "statix-agent";
      description = "User that runs the Statix agent service.";
    };

    group = lib.mkOption {
      type = lib.types.str;
      default = "statix-agent";
      description = "Group that runs the Statix agent service.";
    };

  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.settings == null || cfg.configFile == "/etc/statix/agent.json";
        message = "services.statix-agent.settings currently writes /etc/statix/agent.json; use configFile with an externally managed file for other paths.";
      }
    ];

    users.groups = {
      ${cfg.group} = {};
    };
    users.users.${cfg.user} = {
      isSystemUser = true;
      group = cfg.group;
      home = cfg.stateDir;
    };

    environment.systemPackages = [
      runtimePackage
    ];

    environment.etc = lib.optionalAttrs (cfg.settings != null) {
      "statix/agent.json" = {
        source = generatedConfig;
        user = cfg.user;
        group = cfg.group;
        mode = "0400";
      };
    };

    systemd.tmpfiles.rules = [
      "d ${cfg.stateDir} 0700 ${cfg.user} ${cfg.group} - -"
    ];

    systemd.services.statix-agent = {
      description = "Statix Agent";
      documentation = [ "https://statix.se/docs/nodes/nixos" ];
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];

      environment = {
        STATIX_AGENT_CONFIG = toString cfg.configFile;
        STATIX_AGENT_STATE_DIR = cfg.stateDir;
        STATIX_LXC_HELPER_PATH = "${runtimePackage}/bin/statix-agent-lxc";
        HOME = cfg.stateDir;
      };

      path = [ runtimePackage ];

      serviceConfig = {
        Type = "simple";
        ExecStart = "${lib.getExe cfg.package} run";
        Restart = "always";
        RestartSec = "5s";
        KillSignal = "SIGINT";
        TimeoutStopSec = "20s";
        User = cfg.user;
        Group = cfg.group;
        WorkingDirectory = cfg.stateDir;
        RuntimeDirectory = "statix-agent";
        RuntimeDirectoryMode = "0700";
        ReadWritePaths = [ cfg.stateDir ];
        NoNewPrivileges = false;
        Delegate = true;
        PrivateTmp = true;
        PrivateDevices = false;
        ProtectHome = "read-only";
        ProtectSystem = "strict";
        ProtectKernelModules = true;
      };
    };

  };
}
