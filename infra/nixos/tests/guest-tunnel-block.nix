# FIN-979's guest tunnel block on a real NixOS host. A Runner VM carries the
# module and the CVE-2026-98432 barrier's unit; a guest network namespace sits
# on a bridge named nerdctl0, as live Kata guests do (each guest's veth is a
# port of that bridge), and is masqueraded out like nerdctl's default network.
# An "internet" VM echoes TCP on 443 and 7844 and UDP on 7844 and 7845, and
# on request streams to the guest the way a tunnel's edge pushes requests.
# Neither VM can reach past QEMU.
#
# The test proves: guests can't reach 7844 over TCP (the connection hangs)
# or UDP while 443 still works; the CVE barrier stays the first rule; the
# probe is green only while the block is on; stopping the unit is the whole
# rollback; and turning the block on cuts a tunnel that is already up, in
# both directions.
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

  # server.py PROTO PORT: echoes; after "tick" it also streams ticks to the
  # peer every 0.2 s, as a tunnel's edge pushes requests.
  server = pkgs.writeText "server.py" ''
    import socket, socketserver, sys, threading, time
    proto, port = sys.argv[1], int(sys.argv[2])

    def stream(send):
        for _ in range(600):
            try:
                send()
            except OSError:
                return
            time.sleep(0.2)

    if proto == "tcp":
        class Handler(socketserver.StreamRequestHandler):
            # Like a Go edge: each write leaves at once, unbatched by Nagle.
            disable_nagle_algorithm = True

            def handle(self):
                for line in self.rfile:
                    if line == b"tick\n":
                        threading.Thread(target=stream, daemon=True,
                                         args=(lambda: self.wfile.write(b"tick\n"),)).start()
                    else:
                        self.wfile.write(line)
        socketserver.ThreadingTCPServer.allow_reuse_address = True
        socketserver.ThreadingTCPServer(("0.0.0.0", port), Handler).serve_forever()
    else:
        listener = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        listener.bind(("0.0.0.0", port))
        while True:
            data, peer = listener.recvfrom(2048)
            if data == b"tick":
                threading.Thread(target=stream, daemon=True,
                                 args=(lambda p=peer: listener.sendto(b"tick", p),)).start()
            else:
                listener.sendto(data, peer)
  '';

  # client.py connect PROTO HOST PORT: one echo; exit 0, or 3 if it hangs.
  # client.py hold PROTO HOST PORT FLAG: echo, ask for ticks and see one,
  # print "connected", wait for FLAG, skip 0.5 s in flight, then print how
  # many bytes arrive in the next 3.5 s.
  client = pkgs.writeText "client.py" ''
    import os, socket, sys, time
    mode, proto, host, port = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
    try:
        if proto == "tcp":
            connection = socket.create_connection((host, port), timeout=5)
            connection.sendall(b"ping\n")
            assert connection.recv(5) == b"ping\n"
        else:
            connection = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            connection.settimeout(5)
            connection.connect((host, port))
            connection.send(b"ping")
            assert connection.recv(64) == b"ping"
        if mode == "hold":
            connection.send(b"tick\n" if proto == "tcp" else b"tick")
            assert connection.recv(64).startswith(b"tick")
            print("connected", flush=True)
            while not os.path.exists(sys.argv[5]):
                time.sleep(0.1)
            received, start = 0, time.monotonic()
            connection.settimeout(0.1)
            while time.monotonic() - start < 4:
                try:
                    data = connection.recv(4096)
                except socket.timeout:
                    continue
                if time.monotonic() - start >= 0.5:
                    received += len(data)
            print(f"received {received}", flush=True)
    except socket.timeout:
        sys.exit(3)
    except (OSError, AssertionError) as error:
        print(repr(error), file=sys.stderr)
        sys.exit(4)
  '';

  listener =
    protocol: port:
    lib.nameValuePair "${protocol}-${toString port}" {
      wantedBy = [ "multi-user.target" ];
      serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 ${server} ${protocol} ${toString port}";
    };
in
pkgs.testers.runNixOSTest {
  name = "guest-tunnel-block";

  defaults.virtualisation.restrictNetwork = true;

  nodes.internet = {
    networking.firewall.enable = false;
    systemd.services = lib.listToAttrs [
      (listener "tcp" 443)
      (listener "tcp" 7844)
      (listener "udp" 7844)
      (listener "udp" 7845)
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


    def echo(protocol, port):
        """Exit code of one echo from the guest: 0 works, 3 hangs."""
        status, _ = runner.execute(
            f"{guest} python3 ${client} connect {protocol} {internet_ip} {port}"
        )
        return status


    def probe(expected_exit):
        status, output = runner.execute("python3 ${statusBundle}/finite-status --guest-tunnels")
        assert status == expected_exit, (status, output)
        return json.loads(output)["sections"]["guest_tunnels"]


    def our_rules():
        rules = runner.succeed(
            "iptables -w 10 -t raw -S PREROUTING; iptables -w 10 -t mangle -S FORWARD"
        )
        return [rule for rule in rules.splitlines() if "finite-guest-tunnel-block" in rule]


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
        raw = runner.succeed("iptables -w 10 -t raw -S PREROUTING").splitlines()
        assert "finite-cve-2026-98432" in raw[1], raw
        assert len(our_rules()) == 8, our_rules()
        section = probe(0)
        assert section["state"] == "blocked", section
        assert section["cve_barrier_first"], section
        assert section["persistent_boot_link"] is not None, section

    with subtest("guests can't reach 7844, and 443 still works"):
        assert echo("tcp", 443) == 0
        assert echo("udp", 7845) == 0
        assert echo("tcp", 7844) == 3, "a connection to 7844 should hang"
        assert echo("udp", 7844) == 3

    with subtest("reapplying adds nothing"):
        runner.succeed("systemctl restart finite-guest-tunnel-block.service")
        assert len(our_rules()) == 8, our_rules()

    with subtest("stopping the unit is the whole rollback"):
        runner.succeed("systemctl stop finite-guest-tunnel-block.service")
        assert our_rules() == []
        raw = runner.succeed("iptables -w 10 -t raw -S PREROUTING").splitlines()
        assert "finite-cve-2026-98432" in raw[1], raw
        assert probe(1)["state"] == "block-off"
        assert echo("tcp", 7844) == 0
        assert echo("udp", 7844) == 0

    for protocol in ("tcp", "udp"):
        with subtest(f"turning the block on cuts a {protocol} tunnel that is up, both ways"):
            runner.succeed("systemctl stop finite-guest-tunnel-block.service", "rm -f /tmp/flag")
            runner.succeed(
                f"({guest} python3 ${client} hold {protocol} {internet_ip} 7844 /tmp/flag; "
                "echo $? > /tmp/hold.rc) > /tmp/hold.log 2>&1 &"
            )
            runner.wait_until_succeeds("grep -q connected /tmp/hold.log", timeout=30)
            flows = probe(1)["flows_to_7844"]
            assert flows >= 1, flows
            runner.succeed("systemctl start finite-guest-tunnel-block.service", "touch /tmp/flag")
            runner.wait_until_succeeds("test -s /tmp/hold.rc", timeout=60)
            hold_log = runner.succeed("cat /tmp/hold.log; rm -f /tmp/hold.rc /tmp/hold.log")
            # The edge kept streaming; none of it reached the guest.
            assert "received 0" in hold_log, hold_log
            assert echo(protocol, 7844) == 3
            assert probe(0)["state"] == "blocked"
  '';
}
