"""Read-only FIN-979 evidence: are Kata guests blocked from Cloudflare tunnels?"""

from __future__ import annotations

import shlex
import subprocess
from datetime import datetime, timezone
from pathlib import Path

from finite_status_tcp_security import RULE as CVE_BARRIER, persistent_boot


UNIT = "finite-guest-tunnel-block.service"
PORT = "7844"
CHAINS = (("raw", "PREROUTING"), ("mangle", "FORWARD"))
_VERDICT = ["-m", "comment", "--comment", "finite-guest-tunnel-block", "-j", "DROP"]
# infra/scripts/block-guest-tunnels' rules as the fleet's iptables prints them:
# a guest dialing out to the port, and the edge's side of a flow it opened.
RULES: dict[str, tuple[str, str, list[str]]] = {}
for _bridge in ("nerdctl0", "finite0"):
    for _protocol in ("tcp", "udp"):
        RULES[f"raw/{_bridge}/{_protocol}"] = ("raw", "PREROUTING", [
            "-A", "PREROUTING", "-i", _bridge, "-p", _protocol, "-m", _protocol,
            "--dport", PORT, *_VERDICT,
        ])
        RULES[f"mangle/{_bridge}/{_protocol}"] = ("mangle", "FORWARD", [
            "-A", "FORWARD", "-o", _bridge, "-p", _protocol, "-m", "conntrack",
            "--ctorigdstport", PORT, "--ctdir", "REPLY", *_VERDICT,
        ])
# Targets after which a packet still meets the later rules, or never could.
# Anything else before the block (ACCEPT, RETURN, a jump to another chain)
# might skip it, and the probe can't tell without simulating the firewall.
PASS_THROUGH_TARGETS = {"DROP", "LOG", "NFLOG", "NOTRACK", "CT", "MARK", "CONNMARK", "TRACE"}


def tunnel_flows(conntrack: str) -> int:
    """Count tracked flows whose original direction goes to the tunnel port."""
    count = 0
    for line in conntrack.splitlines():
        # The first dport= is the original direction; the second, the reply.
        ports = [field for field in line.split() if field.startswith("dport=")]
        if ports and ports[0] == f"dport={PORT}":
            count += 1
    return count


def may_skip(rule: list[str]) -> bool:
    if "-g" in rule:
        return True
    if "-j" not in rule[:-1]:
        return False
    return rule[rule.index("-j") + 1] not in PASS_THROUGH_TARGETS


def verdict(listings: dict[tuple[str, str], str], unit: dict[str, str],
            conntrack: str | None, *, root: Path = Path("/")) -> dict:
    """Green only for every rule live, nothing before it that could skip it,
    and a unit that survives a reboot."""
    ordered = {
        chain: [shlex.split(line) for line in listings[chain].splitlines()
                if line.startswith("-A ")]
        for chain in CHAINS
    }
    present = {name: rule in ordered[(table, chain)]
               for name, (table, chain, rule) in RULES.items()}
    unverified = []
    for (table, chain), rules in ordered.items():
        ours = [rule for (t, c, rule) in RULES.values() if (t, c) == (table, chain)]
        last = max((index for index, rule in enumerate(rules) if rule in ours), default=-1)
        unverified += [f"{table}: {shlex.join(rule)}" for rule in rules[:last]
                       if rule not in ours and may_skip(rule)]
    persistence = persistent_boot(unit, root, UNIT)
    boot_attached = (
        "multi-user.target" in unit.get("WantedBy", "").split()
        and persistence["persistent_boot_link"] is not None
    )
    active = unit.get("ActiveState") == "active"
    in_force = all(present.values()) and active and boot_attached
    if in_force and not unverified:
        status, state = "green", "blocked"
    elif in_force:
        status, state = "unknown", "earlier-rule-may-skip-block"
    elif not any(present.values()) and not active:
        status, state = "red", "block-off"
    else:
        status, state = "red", "block-incomplete"
    raw = ordered[("raw", "PREROUTING")]
    return {
        "status": status,
        "state": state,
        "rules_present": present,
        "earlier_rules_unverified": unverified,
        "cve_barrier_first": bool(raw and raw[0] == CVE_BARRIER),
        "unit_active": active,
        "unit_attached_to_boot": boot_attached,
        "unit_fragment": unit.get("FragmentPath"),
        **persistence,
        "flows_to_7844": None if conntrack is None else tunnel_flows(conntrack),
        "flows_note": "tracked flows, not live tunnels: an entry outlives a blocked "
                      "tunnel until conntrack expires it",
        "scope": "Cloudflare tunnels from Kata guests on nerdctl0 and finite0; "
                 "tunnels over 443 or 22 (ngrok and the like) are not blocked",
    }


def collect(*, root: Path = Path("/")) -> dict:
    def run(*args: str) -> str:
        result = subprocess.run(args, capture_output=True, text=True, timeout=15, check=True)
        return result.stdout

    try:
        listings = {
            (table, chain): run("iptables", "-w", "10", "-t", table, "-S", chain)
            for table, chain in CHAINS
        }
        properties = run(
            "systemctl", "show", UNIT,
            "-p", "ActiveState", "-p", "WantedBy", "-p", "FragmentPath",
        )
        unit = dict(line.split("=", 1) for line in properties.splitlines() if "=" in line)
        try:
            conntrack = (root / "proc/net/nf_conntrack").read_text()
        except OSError:
            conntrack = None
        section = verdict(listings, unit, conntrack, root=root)
    except (OSError, subprocess.SubprocessError, ValueError) as error:
        section = {"status": "unknown", "state": "unavailable", "error": str(error)}
    return {
        "schema_version": "finite.status.v1",
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "overall_status": section["status"],
        "exit_code": {"green": 0, "red": 1, "unknown": 2}[section["status"]],
        "sections": {"guest_tunnels": section},
    }
