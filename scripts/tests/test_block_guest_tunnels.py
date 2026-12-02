"""Exercise the actual FIN-979 guard script against a stateful iptables fixture."""

import importlib.util
import json
import os
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "infra/scripts/block-guest-tunnels"
sys.path.insert(0, str(ROOT / "scripts"))
spec = importlib.util.spec_from_file_location(
    "guest_tunnels", ROOT / "scripts/finite_status_guest_tunnels.py"
)
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)

BARRIER = ["raw", "PREROUTING", *probe.CVE_BARRIER[2:]]
OTHER = ["mangle", "FORWARD", "-p", "udp", "-j", "ACCEPT"]
# The probe's rules, as the script must write them: table, chain, spec.
OURS = [[table, chain, *rule[2:]] for table, chain, rule in probe.RULES.values()]
# iptables -w 10 -t TABLE on one chain: -S lists it, -A/-D by exact
# specification as the real command matches them. Anything else is a
# contract violation.
SHIM = r'''
import json, os, sys
from pathlib import Path
p = Path(os.environ['GUARD_STATE'])
s = json.loads(p.read_text())
a = sys.argv[1:]
s['events'].append(a)
assert a[:3] == ['-w', '10', '-t'], a
table, verb, chain, spec = a[3], a[4], a[5], a[6:]
assert [table, chain] in [['raw', 'PREROUTING'], ['mangle', 'FORWARD']], a
rule = [table, chain, *spec]
code = 0
if verb == '-S':
    assert spec == [], a
    if s.get('fail_list'):
        code = 4
    else:
        print(f'-P {chain} ACCEPT')
        for r in s['rules']:
            if r[:2] == [table, chain]:
                print(' '.join(['-A', chain, *r[2:]]))
elif verb == '-A':
    if s.get('fail_append_after') is not None and \
            sum(e[4] == '-A' for e in s['events']) > s['fail_append_after']:
        code = 4
    else:
        s['rules'].append(rule)
elif verb == '-D':
    if s.get('fail_delete') or rule not in s['rules']:
        code = 1
    else:
        s['rules'].remove(rule)
else:
    raise AssertionError(a)
p.write_text(json.dumps(s))
sys.exit(code)
'''


class GuardScriptTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.state_path = self.root / "state.json"
        shim = self.root / "iptables"
        shim.write_text(f"#!{sys.executable}\n" + SHIM)
        shim.chmod(0o755)
        self.environment = {
            **os.environ, "PATH": f"{self.root}:{os.environ['PATH']}",
            "GUARD_STATE": str(self.state_path),
        }

    def state(self, rules=(), **extra):
        self.state_path.write_text(json.dumps({"rules": list(rules), "events": [], **extra}))

    def run_script(self, argument, success=True):
        result = subprocess.run(
            ["bash", str(SCRIPT), argument], env=self.environment,
            capture_output=True, text=True, timeout=60,
        )
        self.assertEqual(result.returncode == 0, success, result.stderr)
        return json.loads(self.state_path.read_text()), result

    @staticmethod
    def writes(state, verb):
        return [event for event in state["events"] if event[4] == verb]

    def test_apply_appends_exactly_the_probes_rules_after_the_cve_barrier(self):
        self.state([BARRIER, OTHER])
        state, _ = self.run_script("--apply")
        # The barrier stays first: the script never inserts.
        self.assertEqual(state["rules"], [BARRIER, OTHER, *OURS])
        self.assertFalse(self.writes(state, "-I"))
        self.run_script("--check")
        # The rules the script wrote are the lines the probe looks for.
        listings = {
            (table, chain): "\n".join(shlex.join(["-A", chain, *rule[2:]])
                                      for rule in state["rules"] if rule[:2] == [table, chain])
            for table, chain in probe.CHAINS
        }
        unit = {"ActiveState": "inactive", "WantedBy": "", "FragmentPath": ""}
        self.assertTrue(all(probe.verdict(listings, unit, None)["rules_present"].values()))

    def test_repeated_apply_adds_nothing(self):
        self.state([BARRIER])
        first, _ = self.run_script("--apply")
        second, _ = self.run_script("--apply")
        self.assertEqual(second["rules"], first["rules"])
        self.assertEqual(len(self.writes(second, "-A")), len(OURS))

    def test_apply_repairs_a_partial_block(self):
        self.state([BARRIER, OURS[1], OURS[4]])
        state, _ = self.run_script("--apply")
        self.assertEqual(sorted(map(tuple, state["rules"])),
                         sorted(map(tuple, [BARRIER, *OURS])))

    def test_check_fails_while_any_rule_is_missing(self):
        for missing in OURS:
            with self.subTest(missing=missing):
                self.state([BARRIER, *(rule for rule in OURS if rule != missing)])
                self.run_script("--check", success=False)

    def test_failed_apply_fails_and_remove_clears_what_it_added(self):
        # The unit runs --remove as ExecStopPost, which follows a failed start.
        self.state([BARRIER], fail_append_after=3)
        state, _ = self.run_script("--apply", success=False)
        self.assertEqual(state["rules"], [BARRIER, *OURS[:3]])
        state, _ = self.run_script("--remove")
        self.assertEqual(state["rules"], [BARRIER])

    def test_remove_deletes_every_copy_and_nothing_else(self):
        self.state([BARRIER, *OURS, OTHER, OURS[0], OURS[5]])
        state, _ = self.run_script("--remove")
        self.assertEqual(state["rules"], [BARRIER, OTHER])
        self.run_script("--check", success=False)
        # Removing an absent block is a no-op, not an error.
        self.run_script("--remove")

    def test_failed_delete_stops_instead_of_spinning(self):
        self.state([BARRIER, *OURS], fail_delete=True)
        state, _ = self.run_script("--remove", success=False)
        self.assertEqual(state["rules"], [BARRIER, *OURS])

    def test_an_unreadable_firewall_fails_every_mode_and_writes_nothing(self):
        for argument in ("--apply", "--check", "--remove"):
            with self.subTest(argument=argument):
                self.state([BARRIER, *OURS], fail_list=True)
                state, _ = self.run_script(argument, success=False)
                self.assertFalse(self.writes(state, "-A") or self.writes(state, "-D"))

    def test_missing_or_invalid_argument_changes_nothing(self):
        for argument in ("", "--invalid"):
            with self.subTest(argument=argument):
                self.state([BARRIER])
                state, result = self.run_script(argument, success=False)
                self.assertEqual(result.returncode, 64)
                self.assertEqual(state["events"], [])


if __name__ == "__main__":
    unittest.main()
