"""Exercise the actual FIN-979 guard script against a stateful iptables fixture."""

import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "infra/scripts/block-guest-tunnels"
spec = importlib.util.spec_from_file_location(
    "guest_tunnels", ROOT / "scripts/finite_status_guest_tunnels.py"
)
probe = importlib.util.module_from_spec(spec)
sys.path.insert(0, str(ROOT / "scripts"))
spec.loader.exec_module(probe)

BARRIER = probe.CVE_BARRIER[2:]
OTHER = ["-p", "udp", "-j", "ACCEPT"]
# iptables -t raw on one chain: -C/-A/-D by exact specification, as the real
# command matches them. Anything else is a contract violation.
SHIM = r'''
import json, os, sys
from pathlib import Path
p = Path(os.environ['GUARD_STATE'])
s = json.loads(p.read_text())
a = sys.argv[1:]
s['events'].append(a)
assert a[:4] == ['-w', '10', '-t', 'raw'], a
verb, chain, rule = a[4], a[5], a[6:]
assert chain == 'PREROUTING', a
code = 0
if verb == '-C':
    code = 0 if rule in s['rules'] else 1
elif verb == '-A':
    if s.get('fail_append'):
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
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(result.returncode == 0, success, result.stderr)
        return json.loads(self.state_path.read_text()), result

    @property
    def ours(self):
        return [rule[2:] for rule in probe.RULES.values()]

    def test_apply_appends_exactly_the_probes_rules_after_the_cve_barrier(self):
        self.state([BARRIER, OTHER])
        state, _ = self.run_script("--apply")
        # The barrier stays first: the script never inserts.
        self.assertEqual(state["rules"], [BARRIER, OTHER, *self.ours])
        self.assertFalse(any(event[4] == "-I" for event in state["events"]))
        self.run_script("--check")

    def test_repeated_apply_adds_nothing(self):
        self.state([BARRIER])
        first, _ = self.run_script("--apply")
        second, _ = self.run_script("--apply")
        self.assertEqual(second["rules"], first["rules"])
        self.assertEqual(sum(event[4] == "-A" for event in second["events"]), 4)

    def test_apply_repairs_a_partial_block(self):
        self.state([BARRIER, self.ours[1]])
        state, _ = self.run_script("--apply")
        self.assertEqual(sorted(map(tuple, state["rules"])),
                         sorted(map(tuple, [BARRIER, *self.ours])))

    def test_check_fails_while_any_rule_is_missing(self):
        self.state([BARRIER, *self.ours[:3]])
        self.run_script("--check", success=False)

    def test_failed_append_fails_and_keeps_existing_rules(self):
        self.state([BARRIER], fail_append=True)
        state, _ = self.run_script("--apply", success=False)
        self.assertEqual(state["rules"], [BARRIER])

    def test_remove_deletes_every_copy_and_nothing_else(self):
        self.state([BARRIER, *self.ours, OTHER, self.ours[0]])
        state, _ = self.run_script("--remove")
        self.assertEqual(state["rules"], [BARRIER, OTHER])
        self.run_script("--check", success=False)
        # Removing an absent block is a no-op, not an error.
        self.run_script("--remove")

    def test_failed_delete_stops_instead_of_spinning(self):
        self.state([BARRIER, *self.ours], fail_delete=True)
        state, _ = self.run_script("--remove", success=False)
        self.assertEqual(state["rules"], [BARRIER, *self.ours])

    def test_missing_or_invalid_argument_changes_nothing(self):
        for argument in ("", "--invalid"):
            with self.subTest(argument=argument):
                self.state([BARRIER])
                state, result = self.run_script(argument, success=False)
                self.assertEqual(result.returncode, 64)
                self.assertEqual(state["events"], [])


if __name__ == "__main__":
    unittest.main()
