"""FIN-979's probe is green only for a live, unskipped, boot-persistent block."""

import importlib.util
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))
spec = importlib.util.spec_from_file_location(
    "guest_tunnels", SCRIPTS / "finite_status_guest_tunnels.py"
)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

BARRIER = shlex.join(module.CVE_BARRIER)
RPFILTER = "-A PREROUTING -j nixos-fw-rpfilter"
TUNNEL = ("ipv4     2 tcp      6 431999 ESTABLISHED src=10.4.0.5 dst=198.41.192.7 "
          "sport=40000 dport=7844 src=198.41.192.7 dst=203.0.113.2 sport=7844 "
          "dport=40000 [ASSURED] mark=0 use=1")
QUIC = ("ipv4     2 udp      17 29 src=10.4.0.6 dst=198.41.200.13 sport=51000 "
        "dport=7844 [UNREPLIED] src=198.41.200.13 dst=203.0.113.2 sport=7844 dport=51000 mark=0 use=1")
# Traffic answered from port 7844 is not a guest dialing out to it.
REPLY = ("ipv4     2 tcp      6 100 ESTABLISHED src=198.51.100.9 dst=10.4.0.5 "
         "sport=7844 dport=443 src=10.4.0.5 dst=198.51.100.9 sport=443 dport=7844 mark=0 use=1")


class GuestTunnelsTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.ours = [shlex.join(rule) for rule in module.RULES.values()]
        # NixOS's layout: /etc/systemd/system is a store directory whose unit
        # and wants links point at the store.
        source = self.root / f"nix/store/unit-block/{module.UNIT}"
        source.parent.mkdir(parents=True)
        source.write_text("[Service]\nType=oneshot\n")
        directory = self.root / "nix/store/system/etc/systemd/system"
        (directory / "multi-user.target.wants").mkdir(parents=True)
        (directory / module.UNIT).symlink_to(source)
        (directory / f"multi-user.target.wants/{module.UNIT}").symlink_to(source)
        (self.root / "etc/systemd").mkdir(parents=True)
        (self.root / "etc/systemd/system").symlink_to(directory)
        self.unit = {
            "ActiveState": "active", "WantedBy": "multi-user.target",
            "FragmentPath": f"/nix/store/unit-block/{module.UNIT}",
        }

    def verdict(self, rules=None, unit=None, conntrack=""):
        rules = "\n".join([BARRIER, RPFILTER, *self.ours]) if rules is None else rules
        return module.verdict(rules, self.unit if unit is None else unit, conntrack, root=self.root)

    def test_declarative_block_after_the_barrier_is_green(self):
        result = self.verdict()
        self.assertEqual((result["status"], result["state"]), ("green", "blocked"))
        self.assertTrue(result["cve_barrier_first"])
        self.assertEqual(result["persistent_boot_link"],
                         f"/etc/systemd/system/multi-user.target.wants/{module.UNIT}")

    def test_shipped_off_is_red_block_off(self):
        result = self.verdict(rules=BARRIER, unit={"ActiveState": "inactive", "WantedBy": "",
                                                   "FragmentPath": ""})
        self.assertEqual((result["status"], result["state"]), ("red", "block-off"))
        self.assertTrue(result["cve_barrier_first"])

    def test_each_missing_rule_is_red(self):
        for name, missing in zip(module.RULES, self.ours):
            with self.subTest(rule=name):
                rules = "\n".join(rule for rule in self.ours if rule != missing)
                result = self.verdict(rules=rules)
                self.assertEqual((result["status"], result["state"]), ("red", "block-incomplete"))
                self.assertFalse(result["rules_present"][name])

    def test_a_rule_for_another_port_or_bridge_is_not_evidence(self):
        for old, new in (("7844", "7845"), ("nerdctl0", "eth0"), ("DROP", "ACCEPT")):
            with self.subTest(change=new):
                rules = "\n".join([self.ours[0].replace(old, new), *self.ours[1:]])
                self.assertEqual(self.verdict(rules=rules)["status"], "red")

    def test_accept_or_return_before_the_block_skips_it(self):
        for verdict in ("ACCEPT", "RETURN"):
            with self.subTest(verdict=verdict):
                skip = f"-A PREROUTING -s 10.4.0.0/24 -j {verdict}"
                for rules in ([skip, *self.ours], [*self.ours[:2], skip, *self.ours[2:]]):
                    result = self.verdict(rules="\n".join(rules))
                    self.assertTrue(result["accept_before_block"])
                    self.assertEqual(result["status"], "red")

    def test_accept_after_the_block_and_jumps_to_chains_are_fine(self):
        rules = "\n".join([RPFILTER, *self.ours, "-A PREROUTING -j ACCEPT"])
        self.assertEqual(self.verdict(rules=rules)["status"], "green")

    def test_hand_applied_rules_without_the_unit_do_not_survive_reboot(self):
        unit = {"ActiveState": "inactive", "WantedBy": "", "FragmentPath": ""}
        result = self.verdict(unit=unit)
        self.assertEqual((result["status"], result["state"]), ("red", "block-incomplete"))

    def test_runtime_only_unit_is_red(self):
        source = self.root / f"run/systemd/transient/{module.UNIT}"
        source.parent.mkdir(parents=True)
        source.write_text("[Service]\nType=oneshot\n")
        unit = {**self.unit, "FragmentPath": f"/run/systemd/transient/{module.UNIT}"}
        self.assertEqual(self.verdict(unit=unit)["status"], "red")

    def test_flows_count_only_the_original_direction_to_7844(self):
        conntrack = "\n".join([TUNNEL, QUIC, REPLY])
        self.assertEqual(self.verdict(conntrack=conntrack)["flows_to_7844"], 2)
        # Flows are evidence, not the verdict: a blocked tunnel's entry lingers.
        self.assertEqual(self.verdict(conntrack=conntrack)["status"], "green")
        self.assertIsNone(self.verdict(conntrack=None)["flows_to_7844"])

    def collect(self, outputs, conntrack=None):
        if conntrack is not None:
            (self.root / "proc/net").mkdir(parents=True)
            (self.root / "proc/net/nf_conntrack").write_text(conntrack)
        with mock.patch.object(module.subprocess, "run", side_effect=[
            subprocess.CompletedProcess([], 0, stdout=text) for text in outputs
        ]) as run:
            return module.collect(root=self.root), run

    def test_collector_reads_rules_unit_and_conntrack(self):
        properties = "\n".join(f"{key}={value}" for key, value in self.unit.items())
        report, run = self.collect(["\n".join([BARRIER, *self.ours]), properties], TUNNEL)
        section = report["sections"]["guest_tunnels"]
        self.assertEqual((report["overall_status"], report["exit_code"]), ("green", 0))
        self.assertEqual(section["flows_to_7844"], 1)
        self.assertEqual(run.call_args_list[0].args[0],
                         ("iptables", "-w", "10", "-t", "raw", "-S", "PREROUTING"))
        self.assertEqual(run.call_args_list[1].args[0][:3], ("systemctl", "show", module.UNIT))

    def test_collector_without_conntrack_still_judges_the_rules(self):
        report, _ = self.collect([BARRIER, "ActiveState=inactive\nWantedBy=\nFragmentPath=\n"])
        section = report["sections"]["guest_tunnels"]
        self.assertEqual((report["overall_status"], section["state"]), ("red", "block-off"))
        self.assertIsNone(section["flows_to_7844"])

    def test_collector_failure_is_unknown(self):
        with mock.patch.object(module.subprocess, "run",
                               side_effect=subprocess.CalledProcessError(4, "iptables")):
            report = module.collect(root=self.root)
        self.assertEqual((report["overall_status"], report["exit_code"]), ("unknown", 2))


if __name__ == "__main__":
    unittest.main()
