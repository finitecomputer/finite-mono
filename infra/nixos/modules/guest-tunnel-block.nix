# FIN-979: Kata guests may not put their computer on the internet through a
# Cloudflare tunnel. When enabled, drops guest traffic to port 7844 (TCP and
# UDP) in raw PREROUTING, after the CVE-2026-98432 barrier, which stays first,
# and the edge's traffic back to guests on those flows in mangle FORWARD.
#
# Off by default: owners hear first (FIN-981), then the cutoff turns it on in
# kata-runner-host.nix. Runbook: infra/runbooks/guest-tunnel-block.md.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  script = pkgs.writeShellScript "block-guest-tunnels" (
    builtins.readFile ../../scripts/block-guest-tunnels
  );
in
{
  options.finite.guestTunnelBlock.enable = lib.mkEnableOption "dropping Kata guest traffic to Cloudflare's tunnel port 7844";

  config = lib.mkIf config.finite.guestTunnelBlock.enable {
    systemd.services.finite-guest-tunnel-block = {
      description = "Block Kata guests' Cloudflare tunnels (FIN-979)";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-pre.target" ];
      # In place before containerd restarts any guest at boot, and appended
      # after the CVE barrier so that one stays the first rule.
      before = [
        "network-pre.target"
        "containerd.service"
      ];
      after = [
        "systemd-modules-load.service"
        "finite-cve-2026-98432.service"
      ];
      unitConfig.DefaultDependencies = false;
      path = [ pkgs.iptables ];
      # A changed unit restarts after activation instead of stopping before
      # it, so a switch leaves the guests unblocked only for that moment.
      stopIfChanged = false;
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${script} --apply";
        # Stopping the unit, or switching to a closure without it, removes
        # exactly these rules: the whole rollback. ExecStopPost, unlike
        # ExecStop, also runs after a failed start, so a half-applied block
        # never outlives its unit.
        ExecStopPost = "${script} --remove";
      };
    };
  };
}
