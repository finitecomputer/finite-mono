# finite-lat-2 — 64.34.80.19 — THE replacement single app server.
#
# Emergency cutover target for finite-lat-1 (thermal failure, 2026-08-27):
# lat1's full service stack (Core, Postgres, chat, hosted-device, sites,
# Brain, Identity, dashboard, search, Caddy edge, backups, litestream)
# cloned onto the lat3-qualified storage chassis (mirrored root + data,
# dual ESPs, fail-closed storage health), MINUS every Agent Runner piece —
# the runner lane moves to a separate host. Authority:
# ADR 0007.
#
# The host boots in import mode (finite.importMode.enable): product units do
# not start until lat1's state is imported and verified; the go-live closure
# flips that option. Storage identities were captured from the physical
# host in rescue mode on 2026-08-28 (Gate A,
# scripts/capture-lat2-host-evidence) and are reviewed into
# ./storage-ids.nix.
{
  config,
  finitePackages,
  lib,
  pkgs,
  ...
}:
let
  ids = import ./storage-ids.nix;
  paulKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHqbHvWlrXRkTc0403ubkqNE/Ge4YbPvKwWuRBoLPVAW paul@paul.lol";
  austinKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICYF8JxzaET1DBnD1WVVpGBj4Sw76950OYip0TrPk+bV austinkelsay@protonmail.com";
  alexKey = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABgQC67WRctF9vtJU/3z3q0MCNnAJeQUPHOCY8QIhg4ji6L99gH/IRmyiAE3qA9jivIBCVc6PrbBElcC/w36C9+CymLTWT3K9NLSuC91BZWZpp/HWvyQ6+36P9Qru5UsmzKecHEq2UerJhCJR+Y/qU+r1oLxYqIRx5RkfxurI5PbkvM+Z88/7bBYuxQU3e7PzI11M/bqZsxgCIdkGwPalUVv0iKmxhh8U63How4DqpIJf29bYkti7qKdj+mWaixF+chXu4Xo+JTdarLnGYpxnBjDiYbBhsUF0E+zoHiCSomRne9YVNfS4FIfAn7wSVdrgF2h+opBdwNZ2lRr1StK/x/n7qQJ8wlDLl61pWO3dp3ljTCbVRlIu6y2QNHyFgh8298MiUyuKPFSvELsC9EaPxEXNwnE+rYpdP+fve6sbzjt9lNw2SGUHJONEQgM/0QTiPdxetS83aoL+/kKh1AqaLiz9bh5KOi09EfxgYdRWeHdITCufT6j20JNoBcIBJmrEvlSs= alex@AlexLs-MacBook-Pro.local";
  operatorKeys = [
    paulKey
    austinKey
    alexKey
  ];

  # Product units held down while import mode is on: everything that writes
  # user state or serves the edge. Postgres, sshd, and node-exporter stay up
  # (postgres is the pg_restore target); litestream/borg/healthcheck wait
  # with the rest so they never see a half-imported state.
  importModeUnits = [
    "caddy.service"
    "finite-saas-core.service"
    "finitechat-server.service"
    "finitechat-hosted-device.service"
    "finite-brain-app.service"
    "finite-identity.service"
    "podman-finite-saas-dashboard.service"
    "finite-healthcheck.service"
    "finite-healthcheck.timer"
    "finite-postgres-backup.service"
    "finite-postgres-backup.timer"
    "finite-litestream-finite-chat-server.service"
    "finite-litestream-finite-brain.service"
    "finite-litestream-health.service"
    "finite-litestream-health.timer"
    "finite-hosted-web-chat-snapshot.service"
    "finite-hosted-web-chat-snapshot-health.service"
    "finite-hosted-web-chat-snapshot-health.timer"
    "finite-identity-backup.service"
    "finite-identity-backup-health.service"
    "finite-identity-backup-health.timer"
    "borgbackup-job-finite-hosted-web-chat-offsite.service"
    "finite-hosted-web-chat-offsite-health.service"
    "finite-hosted-web-chat-offsite-health.timer"
    "finite-runtime-metrics.service"
    "finite-runtime-metrics.timer"
    "finite-billing-metrics.service"
    "finite-billing-metrics.timer"
  ];
in
{
  imports = [
    ./disko.nix
    ./invariants.nix
    ./storage-health.nix
    ../../modules/import-mode.nix
    ../../modules/finite-saas-core.nix
    ../../modules/billing-metrics.nix
    ../../modules/finite-private-request-diagnostics.nix
    ../../modules/finite-identity.nix
    ../../modules/finitechat-server.nix
    ../../modules/finitechat-hosted-device.nix
    ../../modules/finite-brain.nix
    ../../modules/dashboard.nix
    ../../modules/caddy.nix
    ../../modules/postgres.nix
    ../../modules/backups.nix
    ../../modules/monitoring.nix
    ../../modules/finite-litestream.nix
    ../../modules/finite-mover.nix
    ../../modules/ssh-flood-limits.nix
    ../../modules/tcp-ip-options-guard.nix
    ../../modules/block-sctp-autoload.nix
  ];

  networking.hostName = "finite-lat-2";

  # FIN-39: only the dedicated runtime router is public. Account/Runner
  # authority remains on Core's existing private listener.
  systemd.services.finite-saas-core.environment = {
    FC_CORE_RUNTIME_BIND = "127.0.0.1:4201";
    FC_CORE_HOSTED_HERMES_ORIGINS_JSON = builtins.toJSON {
      finite-lat-3 = "https://agents-lat3.finite.computer";
      finite-lat-4 = "https://agents-lat4.finite.computer";
      finite-lat-5 = "https://agents-lat5.finite.computer";
      finite-lat-7 = "https://agents-lat7.finite.computer";
    };
  };
  services.caddy.virtualHosts."runtime-api.finite.computer".extraConfig = ''
    reverse_proxy 127.0.0.1:4201
  '';

  # Go-live closure (Gate E): the state import passed every verification
  # gate — chat MAX(seq) 206563 exact vs the litestream replica, brain /
  # identity / sites / hosted-device integrity green, Postgres dump
  # restored with the api-keys invariant checked (see the cutover runbook)
  # — so the product stack boots normally against the imported state.
  # The units list is kept for any future re-import scenario.
  finite.importMode = {
    enable = false;
    units = importModeUnits;
  };

  # FIN-463's mover (../../modules/finite-mover.nix), on with the app
  # release that carries finite-mover and Core's runtime-mark-moved-exact
  # (lat2-app-source 500109e4, FIN-492). Each Runner host is reached over
  # wg-finite, its host key read off the box on 2026-11-11 and matched over
  # the overlay.
  #
  # Its timers were turned on on 2026-11-18, once finite.chat knew its npub
  # and the moves done by hand were over: mailbox every 10 s, roster every
  # 10 minutes, sizes nightly, over every live old agent in Core. That is
  # safe while finite.chat sets no phase 2 cutoff (migrations.cutoff_ms):
  # it offers the move only to a person who signs in there, nothing moves
  # until that person presses Upgrade, and no old agent is retired before
  # staff say so. A roster pushed by hand replaces the timer's, so none is
  # pushed while they're on.
  #
  # To stop them, as root:
  #   systemctl stop finite-mover-roster.timer finite-mover-mailbox.timer
  # A mailbox run already going still does every command it finds (up to
  # 256, reading the mailbox again after each). To halt it too:
  #   systemctl stop finite-mover-mailbox.service
  # The move it was in then holds for staff, its old agent perhaps stopped:
  # check it before the timers go back on. A boot starts the timers again;
  # to keep them off, set timers.enable to false and deploy.
  finite.mover = {
    enable = true;
    finiteChat = "https://finite.chat";
    timers.enable = true;
    brainDb = "/var/lib/private/finitebrain/finite-brain.sqlite3";
    core = {
      adminEmail = "austin@finite.vip";
      adminWorkosUserId = "user_01KSNFQE5SSD07EMMKN9GV1H2S";
    };
    hosts = {
      finite-lat-3 = {
        address = "10.254.3.2";
        hostKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHVzCCh0/610YBNMob+CLVSleRE5DCUoHDKentDH6hWk";
      };
      finite-lat-4 = {
        address = "10.254.3.4";
        hostKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDxlqqF27jbkR1e6RZwfVCkpUoY9g7Mg1M+L3xRAis/E";
      };
      finite-lat-5 = {
        address = "10.254.3.5";
        hostKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOV5At4Cvb56W4u8VWSEQyrPjFyzA5ERxV4mqWixenuY";
      };
      finite-lat-7 = {
        address = "10.254.3.6";
        hostKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINrZ2ccP1KZwy7Hh6nKu6yPhtwO95rEruykVcg8sL0Wd";
      };
    };
  };

  # Reuse the existing finitecomputer rsync.net destination account, with a
  # repository dedicated to lat-2 so lat-1's frozen archives are never
  # appended to by a different machine.
  finite.recoveryBackup.borgRepository = "fm2890@fm2890.rsync.net:finitecomputer/finite-lat-2";

  # Continuous chat + Brain SQLite replication. New bucket for the new
  # authority host; lat-1's bucket stays frozen as the outage point-in-time
  # record (the import itself restores FROM finite-lat-1-litestream).
  finite.litestream = {
    enable = true;
    replica = {
      endpoint = "https://objects.chi.storage.sh";
      bucket = "finite-lat-2-litestream";
    };
    dbs = [
      {
        # 9351 predates the per-db split and is referenced by runbooks —
        # keep it stable for the chat instance.
        name = "finite-chat-server";
        path = "/var/lib/private/finite-chat/data/server.sqlite3";
        owningService = "finitechat-server.service";
        metricsAddress = "127.0.0.1:9351";
      }
      {
        name = "finite-brain";
        path = "/var/lib/private/finitebrain/finite-brain.sqlite3";
        owningService = "finite-brain-app.service";
        metricsAddress = "127.0.0.1:9352";
      }
    ];
  };

  assertions = [
    {
      assertion = config.system.nixos.release == "26.05";
      message = "finite-lat-2 must stay on the qualified NixOS 26.05 release pin";
    }
    {
      # lat1 parity: identical module defaults for postgres, caddy, chat.
      # Do not bump while this host is lat1's replacement.
      assertion = config.system.stateVersion == "25.11";
      message = "finite-lat-2 must keep lat1's stateVersion for a behavior-identical service stack";
    }
    {
      assertion = config.fileSystems."/".device == "/dev/md/root";
      message = "finite-lat-2 root must be the named root MD array";
    }
    {
      assertion = config.fileSystems."/data".device == "/dev/md/data";
      message = "finite-lat-2 /data must be the named data MD array";
    }
  ];

  networking.useDHCP = false;
  networking.useNetworkd = true;
  systemd.network.enable = true;
  systemd.network.networks = {
    "10-wan" = {
      # WAN NIC captured in rescue mode 2026-08-28 (enp1s0f1, holds the
      # 64.34.80.19/31 address; gateway .18). IPv6 pending a Latitude
      # console allocation — IPv4-only at go-live, add it as a normal
      # deploy once assigned.
      matchConfig.MACAddress = "7c:c2:55:6e:90:e7";
      address = [
        "64.34.80.19/31"
      ];
      routes = [
        { Gateway = "64.34.80.18"; }
      ];
      networkConfig = {
        DHCP = "no";
        IPv6AcceptRA = false;
      };
      linkConfig = {
        RequiredForOnline = "routable";
        RequiredFamilyForOnline = "ipv4";
      };
    };

    "20-unused-lan" = {
      matchConfig.MACAddress = "7c:c2:55:6e:90:e6";
      networkConfig = {
        DHCP = "no";
        IPv6AcceptRA = false;
        LinkLocalAddressing = "no";
      };
      linkConfig.RequiredForOnline = "no";
    };
  };
  networking.nameservers = [
    "1.1.1.1"
    "8.8.8.8"
  ];

  # This host inherits lat1's role as the wg-finite overlay hub at
  # 10.254.3.1: the Core socket proxy and Identity Authority proxy live
  # here, and the runner hosts (lat3, lat4, and lat5) peer with it.
  networking.wireguard.interfaces."wg-finite" = {
    ips = [ "10.254.3.1/29" ];
    listenPort = 51820;
    privateKeyFile = "/etc/finite/wireguard-private-key";
    peers = [
      {
        # finite-lat-3 runner host.
        publicKey = "zykV8vPF1iaoN6Ycc2QQxEF+T8NHBYq9Qgk81U/V+mk=";
        allowedIPs = [ "10.254.3.2/32" ];
        endpoint = "207.188.7.157:51820";
        persistentKeepalive = 25;
      }
      {
        # finite-lat-4 runner host. Pubkey read live off the box
        # (`wg show wg-finite public-key`, 2026-08-29) after its
        # evacuation; lat4 peers with this hub per its own config.
        publicKey = "q4y+ra4Hp3kUezXLQVtodilm6pFnkyl/1pOLP+ChB2Y=";
        allowedIPs = [ "10.254.3.4/32" ];
        endpoint = "152.236.34.15:51820";
        persistentKeepalive = 25;
      }
      {
        # finite-lat-5: public half of the escrowed OS bootstrap key.
        publicKey = "FpoqgBozVP8xlvmrJ1Ru6HI9o9R1xENh/eGA2U6WHQQ=";
        allowedIPs = [ "10.254.3.5/32" ];
        endpoint = "64.34.93.213:51820";
        persistentKeepalive = 25;
      }
      {
        # finite-lat-7: public half of its unique OS bootstrap key.
        # .6 is the remaining usable address in this /29; .7 is broadcast.
        publicKey = "unTcFY/UDM+QtEcvZsmLKXhl9BmO/kb5n3awrzMbDFw=";
        allowedIPs = [ "10.254.3.6/32" ];
        endpoint = "64.34.89.107:51820";
        persistentKeepalive = 25;
      }
    ];
  };

  # ONLY the edge is public. Everything else is loopback (see port map in
  # ../../README.md).
  networking.firewall = {
    enable = true;
    allowedTCPPorts = [
      22
      80
      443
    ];
    allowedUDPPorts = [ 51820 ];
    # Preserve the live boundary: WireGuard's public UDP listener authenticates
    # configured peer keys and permits endpoint roaming. The source-specific
    # UDP rules below are redundant with allowedUDPPorts, retained for the
    # existing peers. Private Core and Identity ingress is restricted to each
    # authenticated overlay address on wg-finite. extraCommands run before
    # the final reject rule in the iptables firewall.
    extraCommands = ''
      iptables -w -A nixos-fw \
        -s 207.188.7.157/32 -d 64.34.80.19/32 \
        -p udp --dport 51820 \
        -m comment --comment finite-lat3-wg \
        -j nixos-fw-accept
      iptables -w -A nixos-fw \
        -s 10.254.3.2/32 -d 10.254.3.1/32 -i wg-finite \
        -p tcp --dport 14200 \
        -m comment --comment finite-lat3-core \
        -j nixos-fw-accept
      iptables -w -A nixos-fw \
        -s 10.254.3.2/32 -d 10.254.3.1/32 -i wg-finite \
        -p tcp --dport 18790 \
        -m comment --comment finite-lat3-identity \
        -j nixos-fw-accept
      iptables -w -A nixos-fw \
        -s 152.236.34.15/32 -d 64.34.80.19/32 \
        -p udp --dport 51820 \
        -m comment --comment finite-lat4-wg \
        -j nixos-fw-accept
      iptables -w -A nixos-fw \
        -s 10.254.3.4/32 -d 10.254.3.1/32 -i wg-finite \
        -p tcp --dport 14200 \
        -m comment --comment finite-lat4-core \
        -j nixos-fw-accept
      iptables -w -A nixos-fw \
        -s 10.254.3.4/32 -d 10.254.3.1/32 -i wg-finite \
        -p tcp --dport 18790 \
        -m comment --comment finite-lat4-identity \
        -j nixos-fw-accept
      iptables -w -A nixos-fw \
        -s 10.254.3.5/32 -d 10.254.3.1/32 -i wg-finite \
        -p tcp --dport 14200 \
        -m comment --comment finite-lat5-core \
        -j nixos-fw-accept
      iptables -w -A nixos-fw \
        -s 10.254.3.5/32 -d 10.254.3.1/32 -i wg-finite \
        -p tcp --dport 18790 \
        -m comment --comment finite-lat5-identity \
        -j nixos-fw-accept
      iptables -w -A nixos-fw \
        -s 10.254.3.6/32 -d 10.254.3.1/32 -i wg-finite \
        -p tcp --dport 14200 \
        -m comment --comment finite-lat7-core \
        -j nixos-fw-accept
      iptables -w -A nixos-fw \
        -s 10.254.3.6/32 -d 10.254.3.1/32 -i wg-finite \
        -p tcp --dport 18790 \
        -m comment --comment finite-lat7-identity \
        -j nixos-fw-accept
    '';
  };

  # Private finite-lat Runner access to Core (lat3, lat4, and lat5 runners
  # lease creation through this proxy; this host runs no runner itself).
  systemd.sockets.finite-core-private-proxy = {
    description = "Private finite-lat Runner access to Core";
    wantedBy = [ "sockets.target" ];
    listenStreams = [ "10.254.3.1:14200" ];
    socketConfig = {
      Accept = false;
      FreeBind = true;
    };
  };

  systemd.services.finite-core-private-proxy = {
    description = "Proxy the private Runner socket to loopback Core";
    requires = [ "finite-saas-core.service" ];
    after = [ "finite-saas-core.service" ];
    serviceConfig = {
      ExecStart = "${pkgs.systemd}/lib/systemd/systemd-socket-proxyd 127.0.0.1:4200";
      DynamicUser = true;
      NoNewPrivileges = true;
      PrivateTmp = true;
      ProtectSystem = "strict";
      ProtectHome = true;
    };
  };

  # Identity's operator API is intentionally absent from its public Caddy
  # route. Give only the authenticated runner WireGuard peers a private
  # path to the same loopback Authority used by trusted same-host products.
  systemd.sockets.finite-identity-private-proxy = {
    description = "Private finite-lat Runner access to Identity Authority";
    wantedBy = [ "sockets.target" ];
    listenStreams = [ "10.254.3.1:18790" ];
    socketConfig = {
      Accept = false;
      FreeBind = true;
    };
  };

  systemd.services.finite-identity-private-proxy = {
    description = "Proxy the private Runner socket to loopback Identity Authority";
    requires = [ "finite-identity.service" ];
    after = [ "finite-identity.service" ];
    serviceConfig = {
      ExecStart = "${pkgs.systemd}/lib/systemd/systemd-socket-proxyd 127.0.0.1:8790";
      DynamicUser = true;
      NoNewPrivileges = true;
      PrivateTmp = true;
      ProtectSystem = "strict";
      ProtectHome = true;
    };
  };

  services.openssh = {
    enable = true;
    settings = {
      PermitRootLogin = "prohibit-password";
      PasswordAuthentication = false;
      KbdInteractiveAuthentication = false;
    };
    extraConfig = ''
      Match User finite-lnurl-tunnel
        AuthenticationMethods publickey
        AuthorizedKeysFile /etc/finite/lnurl-tunnel.authorized_keys
        AllowTcpForwarding remote
        AllowStreamLocalForwarding no
        GatewayPorts no
        PermitListen 127.0.0.1:11001
        MaxSessions 0
        PermitTTY no
        AllowAgentForwarding no
        X11Forwarding no
      Match all
    '';
  };
  users.groups.finite-lnurl-tunnel = { };
  users.users = {
    root.openssh.authorizedKeys.keys = operatorKeys;
    ubuntu = {
      isNormalUser = true;
      extraGroups = [ "wheel" ];
      openssh.authorizedKeys.keys = operatorKeys;
    };
    finite-lnurl-tunnel = {
      isSystemUser = true;
      group = "finite-lnurl-tunnel";
    };
  };
  security.sudo.wheelNeedsPassword = false;

  boot.loader = {
    timeout = 5;
    efi.canTouchEfiVariables = false;
    grub = {
      enable = true;
      efiSupport = true;
      efiInstallAsRemovable = true;
      configurationLimit = 20;
      mirroredBoots = [
        {
          path = "/boot-a";
          devices = [ "nodev" ];
        }
        {
          path = "/boot-b";
          devices = [ "nodev" ];
        }
      ];
    };
  };

  boot.initrd = {
    systemd.enable = true;
    availableKernelModules = [
      "nvme"
      "xhci_pci"
      "ahci"
      "usbhid"
      "sd_mod"
      "ext4"
      "vfat"
      "md_mod"
      "raid1"
    ];
  };
  # The BMC's ASPEED adapter owns the host console on this chassis class; the
  # unused iGPU has no firmware on this headless server and otherwise logs
  # fatal amdgpu initialization errors on every boot.
  boot.blacklistedKernelModules = [ "amdgpu" ];
  boot.kernelParams = [ "panic=30" ];
  boot.swraid = {
    enable = true;
    mdadmConf = ''
      HOMEHOST <ignore>
      MAILADDR root
      ARRAY /dev/md/root metadata=1.2 UUID=${ids.mdUuids.root}
      ARRAY /dev/md/data metadata=1.2 UUID=${ids.mdUuids.data}
    '';
  };

  fileSystems."/".neededForBoot = true;
  fileSystems."/data".neededForBoot = false;
  fileSystems."/boot-a".neededForBoot = false;
  fileSystems."/boot-b".neededForBoot = false;

  swapDevices = [
    {
      device = "/swapfile";
      size = 64 * 1024;
    }
  ];
  boot.zswap = {
    enable = true;
    compressor = "zstd";
    zpool = "zsmalloc";
    maxPoolPercent = 10;
    acceptThresholdPercent = 90;
    shrinkerEnabled = true;
  };
  boot.kernel.sysctl."vm.swappiness" = 20;
  zramSwap.enable = false;

  services.fstrim.enable = true;
  services.smartd = {
    enable = true;
    autodetect = true;
    notifications.wall.enable = true;
  };
  services.journald.extraConfig = ''
    Storage=persistent
  '';

  systemd.tmpfiles.rules = [
    "d /data/backups 0700 root root - -"
    "z /etc/finite/wireguard-private-key 0600 root root - -"
  ];

  # Container-shaped services (dashboard) run under podman.
  virtualisation.podman.enable = true;
  virtualisation.oci-containers.backend = "podman";

  environment.systemPackages = with pkgs; [
    e2fsprogs
    gptfdisk
    mdadm
    nvme-cli
    pciutils
    python3
    smartmontools
  ];

  time.timeZone = "UTC";
  system.stateVersion = "25.11";
}
