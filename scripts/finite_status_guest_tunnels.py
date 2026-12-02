"""Read-only FIN-979 evidence: are Kata guests blocked from Cloudflare tunnels?"""

from __future__ import annotations

import shlex
import subprocess
from datetime import datetime, timezone
from pathlib import Path

from finite_status_tcp_security import RULE as CVE_BARRIER, persistent_boot


UNIT = "finite-guest-tunnel-block.service"
PORT = "7844"
# infra/scripts/block-guest-tunnels' rules as the fleet's iptables prints them.
RULES = {
    f"{bridge}/{protocol}": [
        "-A", "PREROUTING", "-i", bridge, "-p", protocol, "-m", protocol,
        "--dport", PORT, "-m", "comment", "--comment", "finite-guest-tunnel-block",
        "-j", "DROP",
    ]
    for bridge in ("nerdctl0", "finite0")
    for protocol in ("tcp", "udp")
}
# Verdicts in PREROUTING itself end raw processing before a later rule runs.
BYPASS_TARGETS = {"ACCEPT", "RETURN"}


def tunnel_flows(conntrack: str) -> int:
    """Count tracked flows whose original direction goes to the tunnel port."""
    count = 0
    for line in conntrack.splitlines():
        # The first dport= is the original direction; the second, the reply.
        ports = [field for field in line.split() if field.startswith("dport=")]
        if ports and ports[0] == f"dport={PORT}":
            count += 1
    return count


def verdict(rules: str, unit: dict[str, str], conntrack: str | None,
            *, root: Path = Path("/")) -> dict:
    """Green only when every rule is live, nothing skips it, and it survives a reboot."""
    ordered = [shlex.split(line) for line in rules.splitlines() if line.startswith("-A ")]
    present = {name: rule in ordered for name, rule in RULES.items()}
    ours = list(RULES.values())
    last = max((index for index, rule in enumerate(ordered) if rule in ours), default=-1)
    bypassed = any(
        rule[rule.index("-j") + 1] in BYPASS_TARGETS
        for rule in ordered[:last]
        if "-j" in rule[:-1]
    )
    persistence = persistent_boot(unit, root, UNIT)
    boot_attached = (
        "multi-user.target" in unit.get("WantedBy", "").split()
        and persistence["persistent_boot_link"] is not None
    )
    active = unit.get("ActiveState") == "active"
    blocked = all(present.values()) and not bypassed and active and boot_attached
    if blocked:
        state = "blocked"
    elif not any(present.values()) and not active:
        state = "block-off"
    else:
        state = "block-incomplete"
    return {
        "status": "green" if blocked else "red",
        "state": state,
        "rules_present": present,
        "accept_before_block": bypassed,
        "cve_barrier_first": bool(ordered and ordered[0] == CVE_BARRIER),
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
        rules = run("iptables", "-w", "10", "-t", "raw", "-S", "PREROUTING")
        properties = run(
            "systemctl", "show", UNIT,
            "-p", "ActiveState", "-p", "WantedBy", "-p", "FragmentPath",
        )
        unit = dict(line.split("=", 1) for line in properties.splitlines() if "=" in line)
        try:
            conntrack = (root / "proc/net/nf_conntrack").read_text()
        except OSError:
            conntrack = None
        section = verdict(rules, unit, conntrack, root=root)
    except (OSError, subprocess.SubprocessError, ValueError) as error:
        section = {"status": "unknown", "state": "unavailable", "error": str(error)}
    return {
        "schema_version": "finite.status.v1",
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "overall_status": section["status"],
        "exit_code": {"green": 0, "red": 1, "unknown": 2}[section["status"]],
        "sections": {"guest_tunnels": section},
    }
