# SPDX-FileCopyrightText: 2027 Chris Palmer
# SPDX-License-Identifier: AGPL-3.0-only

# services.play-by-play: the audiobook and ebook server.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.services.play-by-play;
  address = if lib.hasInfix ":" cfg.address then "[${cfg.address}]" else cfg.address;

  settings = {
    listen = "${address}:${toString cfg.port}";
    scan_interval = cfg.scanInterval;
    inherit (cfg) pairing libraries;
    audible_region = cfg.audibleRegion;
    users = lib.mapAttrs (_: user: { inherit (user) admin; }) cfg.users;
  }
  // lib.optionalAttrs (cfg.uploads != null) { inherit (cfg) uploads; };

  # The one the server may write to, if any.
  writable = lib.optionals (cfg.uploads != null && cfg.libraries ? ${cfg.uploads}) [
    cfg.libraries.${cfg.uploads}
  ];
  unchecked = (pkgs.formats.toml { }).generate "play-by-play-unchecked.toml" settings;

  # Fails the build, not the service, on a configuration the server refuses.
  configFile = pkgs.runCommand "play-by-play.toml" { } ''
    ${lib.getExe cfg.package} --check --config ${unchecked}
    cp ${unchecked} $out
  '';
in
{
  options.services.play-by-play = {
    enable = lib.mkEnableOption "the Play by Play audiobook and ebook server";

    package = mkOption {
      type = types.package;
      description = "pbpd to run.";
    };

    address = mkOption {
      type = types.str;
      default = "127.0.0.1";
      description = ''
        IP address to listen on. It speaks plain HTTP, so put a reverse proxy
        with TLS in front of it.
      '';
    };

    port = mkOption {
      type = types.port;
      default = 8490;
      description = "Port to listen on.";
    };

    libraries = mkOption {
      type = types.attrsOf (types.pathWith { inStore = false; });
      example = {
        books = "/srv/media/Books";
      };
      description = ''
        Folders with books, by name. Audiobooks and ebooks can share one. The
        server only reads them, and needs permission to: see `extraGroups`.
      '';
    };

    uploads = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "books";
      description = ''
        The library admins can add books to from their devices. The server can then
        write to that one, and needs permission to: a folder with the group of
        `extraGroups` that the group can write to, with its setgid bit set so that new
        books get that group too.
      '';
    };

    extraGroups = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "media" ];
      description = "Groups that let the server read the libraries.";
    };

    users = mkOption {
      type = types.attrsOf (
        types.submodule {
          options.admin = mkOption {
            type = types.bool;
            default = false;
            description = "Whether they can change books and approve devices.";
          };
        }
      );
      default = { };
      example = {
        chris.admin = true;
        anna = { };
      };
      description = ''
        Who reads here. Each has their own devices and progress. With none
        there's one admin, `default`. Someone who's taken out can't get in, but
        their progress is kept in case they're put back.
      '';
    };

    scanInterval = mkOption {
      type = types.ints.between 60 86400;
      default = 900;
      description = "Seconds between looking for new books.";
    };

    pairing = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Whether new devices can ask to pair. Without it they get in with a token
        from `pbp add-device`.
      '';
    };

    audibleRegion = mkOption {
      type = types.enum [
        "us"
        "ca"
        "uk"
        "au"
        "fr"
        "de"
        "jp"
        "it"
        "in"
        "es"
      ];
      default = "us";
      description = "The Audible store to look audiobooks up in.";
    };

    backup = {
      enable = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Copy the database, with everyone's progress, into
          `/var/lib/private/play-by-play/backups` on a schedule.
        '';
      };
      schedule = mkOption {
        type = types.str;
        default = "daily";
        description = "When to, as a systemd calendar expression.";
      };
      keep = mkOption {
        type = types.ints.positive;
        default = 14;
        description = "How many copies to keep.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.uploads == null || cfg.libraries ? ${cfg.uploads};
        message = "services.play-by-play.uploads has to be one of its libraries.";
      }
    ];

    # pbp, in the same package.
    environment.systemPackages = [ cfg.package ];

    systemd.services.play-by-play = {
      description = "Play by Play audiobook and ebook server";
      after = [ "network.target" ];
      wantedBy = [ "multi-user.target" ];
      unitConfig.RequiresMountsFor = lib.attrValues cfg.libraries;
      serviceConfig = {
        Type = "notify";
        ExecStart = "${lib.getExe cfg.package} --config ${configFile}";
        Restart = "on-failure";
        RestartSec = 5;
        SupplementaryGroups = cfg.extraGroups;

        DynamicUser = true;
        StateDirectory = "play-by-play";
        StateDirectoryMode = "0700";
        CacheDirectory = "play-by-play";
        CacheDirectoryMode = "0700";
        # Holds the control socket: only root and the service get in.
        RuntimeDirectory = "play-by-play";
        RuntimeDirectoryMode = "0700";
        # New folders in the library have to be open to its readers. What's private has
        # folders nobody else can enter.
        UMask = if cfg.uploads == null then "0077" else "0002";

        # Libraries can be under /home, which is hidden otherwise.
        BindReadOnlyPaths = lib.subtractLists writable (lib.attrValues cfg.libraries);
        BindPaths = writable;
        ReadWritePaths = writable;
        CapabilityBoundingSet = "";
        DevicePolicy = "closed";
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        NoNewPrivileges = true;
        PrivateDevices = true;
        PrivateTmp = true;
        ProcSubset = "pid";
        ProtectClock = true;
        ProtectControlGroups = true;
        ProtectHome = "tmpfs";
        ProtectHostname = true;
        ProtectKernelLogs = true;
        ProtectKernelModules = true;
        ProtectKernelTunables = true;
        ProtectProc = "invisible";
        ProtectSystem = "strict";
        RestrictAddressFamilies = [
          "AF_INET"
          "AF_INET6"
          "AF_UNIX"
        ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [
          "@system-service"
          "~@privileged"
          "~@resources"
        ];
      };
    };

    systemd.services.play-by-play-backup = lib.mkIf cfg.backup.enable {
      description = "Back up the Play by Play database";
      requires = [ "play-by-play.service" ];
      after = [ "play-by-play.service" ];
      startAt = cfg.backup.schedule;
      # As root, to open the control socket. The server writes the copy.
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${cfg.package}/bin/pbp backup --keep ${toString cfg.backup.keep}";
        NoNewPrivileges = true;
        PrivateNetwork = true;
        ProtectHome = true;
        ProtectSystem = "strict";
      };
    };
    systemd.timers.play-by-play-backup = lib.mkIf cfg.backup.enable {
      timerConfig.Persistent = true;
    };
  };
}
