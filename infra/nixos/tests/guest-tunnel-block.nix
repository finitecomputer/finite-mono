# FIN-979's guest tunnel block on a real NixOS host. A Runner VM carries the
# module and the CVE-2026-98432 barrier's unit; a guest network namespace sits
# on a bridge named nerdctl0, as live Kata guests do (each guest's veth is a
# port of that bridge), and is masqueraded out like nerdctl's default network.
# An "internet" VM echoes TCP on 443 and 7844 and records UDP on 7844 and
# 7845. Neither VM can reach past QEMU.
#
# The test proves: guests can't reach 7844 over TCP (the connection hangs)
# or UDP while 443 still works; the CVE barrier stays the first rule; the
# probe is green only while the block is on; stopping the unit is the whole
# rollback; and turning the block on ends a connection that was already up.
{ nixpkgs }:
let
  pkgs = nixpkgs.legacyPackages.x86_64-linux;
  inherit (pkgs) lib;

  # The installed finite-status bundle for these two modes: its entry point
  # and the modules those modes import.
  statusBundle = lib.fileset.toSource {
    root = ../../../scripts;
    fileset = lib.fileset.unions [
      ../../../scripts/finite-status
      ../../../scripts/finite_status.py
      ../../../scripts/finite_status_tcp_security.py
      ../../../scripts/finite_status_guest_tunnels.py
    ];
  };

  # connect: echo once; exit 0 on echo, 3 on timeout (a hang), 4 otherwise.
  # hold: echo once, print "connected", wait for the flag file, then echo
  # again on the same connection, with the same exit codes.
  tcpClient = pkgs.writeText "tcp-client.py" ''
    import os, socket, sys, time
    mode, host, port = sys.argv[1], sys.argv[2], int(sys.argv[3])

    def echo(connection):
        connection.sendall(b"ping\n")
        if connection.recv(5) != b"ping\n":
            sys.exit(4)

    try:
        connection = socket.create_connection((host, port), timeout=5)
        echo(connection)
        if mode == "hold":
            print("connected", flush=True)
            while not os.path.exists(sys.argv[4]):
                time.sleep(0.2)
            echo(connection)
    except socket.timeout:
        sys.exit(3)
    except OSError as error:
        print(error, file=sys.stderr)
        sys.exit(4)
  '';

  echoServer = pkgs.writeText "echo-server.py" ''
    import socketserver, sys

    class Echo(socketserver.StreamRequestHandler):
        def handle(self):
            for line in self.rfile:
                self.wfile.write(line)

    socketserver.ThreadingTCPServer.allow_reuse_address = True
    socketserver.ThreadingTCPServer(("0.0.0.0", int(sys.argv[1])), Echo).serve_forever()
  '';

  udpRecorder = pkgs.writeText "udp-recorder.py" ''
    import socket, sys
    port = int(sys.argv[1])
    listener = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    listener.bind(("0.0.0.0", port))
    while True:
        data, peer = listener.recvfrom(2048)
        with open(f"/tmp/udp-{port}.log", "ab") as log:
            log.write(data + b"\n")
  '';

  listener =
    kind: script: port:
    lib.nameValuePair "${kind}-${toString port}" {
      wantedBy = [ "multi-user.target" ];
      serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 ${script} ${toString port}";
    };
in
pkgs.testers.runNixOSTest {
  name = "guest-tunnel-block";

  defaults.virtualisation.restrictNetwork = true;

  nodes.internet = {
    networking.firewall.enable = false;
    systemd.services = lib.listToAttrs [
      (listener "tcp-echo" echoServer 443)
      (listener "tcp-echo" echoServer 7844)
      (listener "udp-record" udpRecorder 7844)
      (listener "udp-record" udpRecorder 7845)
    ];
  };

  nodes.runner = {
    imports = [ ../modules/guest-tunnel-block.nix ];
    finite.guestTunnelBlock.enable = true;

    # The CVE barrier's unit as tcp-ip-options-guard.nix declares it, without
    # that module's kernel pin.
    systemd.services.finite-cve-2026-98432 = {
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-pre.target" ];
      before = [ "network-pre.target" ];
      after = [ "systemd-modules-load.service" ];
      unitConfig.DefaultDependencies = false;
      path = [
        pkgs.iptables
        pkgs.procps
      ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      script = builtins.readFile ../../scripts/mitigate-cve-2026-98432;
    };

    boot.kernel.sysctl."net.ipv4.ip_forward" = 1;
    environment.systemPackages = [
      pkgs.iptables
      pkgs.python3
    ];
  };

  testScript = ''
    import json

    guest = "ip netns exec guest"


    def tcp(port):
        """Exit code of one echo from the guest: 0 works, 3 hangs, 4 refused/other."""
        status, _ = runner.execute(f"{guest} python3 ${tcpClient} connect {internet_ip} {port}")
        return status


    def udp_arrives(port):
        internet.succeed(f"rm -f /tmp/udp-{port}.log")
        runner.succeed(
            f"{guest} python3 -c 'import socket; socket.socket(socket.AF_INET, "
            f"socket.SOCK_DGRAM).sendto(b\"quic\", (\"{internet_ip}\", {port}))'"
        )
        # The control port proves the datagram had time to arrive.
        internet.succeed("rm -f /tmp/udp-7845.log")
        runner.succeed(
            f"{guest} python3 -c 'import socket; socket.socket(socket.AF_INET, "
            f"socket.SOCK_DGRAM).sendto(b\"control\", (\"{internet_ip}\", 7845))'"
        )
        internet.wait_until_succeeds("test -s /tmp/udp-7845.log", timeout=30)
        status, _ = internet.execute(f"test -s /tmp/udp-{port}.log")
        return status == 0


    def probe(expected_exit):
        status, output = runner.execute("python3 ${statusBundle}/finite-status --guest-tunnels")
        assert status == expected_exit, (status, output)
        return json.loads(output)["sections"]["guest_tunnels"]


    def raw_rules():
        return runner.succeed("iptables -w 10 -t raw -S PREROUTING").splitlines()


    start_all()
    internet.wait_for_unit("multi-user.target")
    for port in (443, 7844):
        internet.wait_for_open_port(port)
    internet_ip = internet.succeed(
        "ip -4 -o addr show eth1 | awk '{print $4}' | cut -d/ -f1"
    ).strip()
    runner.wait_for_unit("finite-guest-tunnel-block.service")

    # A guest on nerdctl0, routed and masqueraded like nerdctl's default network.
    runner.succeed(
        "ip link add nerdctl0 type bridge",
        "ip addr add 10.4.0.1/24 dev nerdctl0",
        "ip link set nerdctl0 up",
        "ip netns add guest",
        "ip link add veth-guest type veth peer name eth0 netns guest",
        "ip link set veth-guest master nerdctl0 up",
        "ip -n guest addr add 10.4.0.2/24 dev eth0",
        "ip -n guest link set eth0 up",
        "ip -n guest link set lo up",
        "ip -n guest route add default via 10.4.0.1",
        "iptables -w 10 -t nat -A POSTROUTING -s 10.4.0.0/24 ! -o nerdctl0 -j MASQUERADE",
    )

    with subtest("the block is on, after the CVE barrier"):
        rules = raw_rules()
        assert "finite-cve-2026-98432" in rules[1], rules
        assert sum("finite-guest-tunnel-block" in rule for rule in rules) == 4, rules
        section = probe(0)
        assert section["state"] == "blocked", section
        assert section["cve_barrier_first"], section
        assert section["persistent_boot_link"] is not None, section

    with subtest("guests can't reach 7844, and 443 still works"):
        assert tcp(443) == 0
        assert tcp(7844) == 3, "a connection to 7844 should hang"
        assert not udp_arrives(7844)

    with subtest("reapplying adds nothing"):
        runner.succeed("systemctl restart finite-guest-tunnel-block.service")
        assert sum("finite-guest-tunnel-block" in rule for rule in raw_rules()) == 4

    with subtest("stopping the unit is the whole rollback"):
        runner.succeed("systemctl stop finite-guest-tunnel-block.service")
        rules = raw_rules()
        assert not any("finite-guest-tunnel-block" in rule for rule in rules), rules
        assert "finite-cve-2026-98432" in rules[1], rules
        assert probe(1)["state"] == "block-off"
        assert tcp(7844) == 0
        assert udp_arrives(7844)

    with subtest("turning the block on ends a connection that is already up"):
        runner.succeed(
            f"({guest} python3 ${tcpClient} hold {internet_ip} 7844 /tmp/flag; "
            "echo $? > /tmp/hold.rc) > /tmp/hold.log 2>&1 &"
        )
        runner.wait_until_succeeds("grep -q connected /tmp/hold.log", timeout=30)
        probe_flows = probe(1)["flows_to_7844"]
        assert probe_flows >= 1, probe_flows
        runner.succeed("systemctl start finite-guest-tunnel-block.service")
        runner.succeed("touch /tmp/flag")
        runner.wait_until_succeeds("test -s /tmp/hold.rc", timeout=30)
        assert runner.succeed("cat /tmp/hold.rc").strip() == "3", runner.succeed("cat /tmp/hold.log")
        assert probe(0)["state"] == "blocked"
  '';
}
