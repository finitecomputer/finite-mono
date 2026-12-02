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

RAW = ("raw", "PREROUTING")
MANGLE = ("mangle", "FORWARD")
BARRIER = shlex.join(module.CVE_BARRIER)
TUNNEL = ("ipv4     2 tcp      6 431999 ESTABLISHED src=10.4.0.5 dst=198.41.192.7 "
          "sport=40000 dport=7844 src=198.41.192.7 dst=203.0.113.2 sport=7844 "
          "dport=40000 [ASSURED] mark=0 use=1")
QUIC = ("ipv4     2 udp      17 29 src=10.4.0.6 dst=198.41.200.13 sport=51000 "
        "dport=7844 [UNREPLIED] src=198.41.200.13 dst=203.0.113.2 sport=7844 dport=51000 mark=0 use=1")
# Traffic answered from port 7844 is not a guest dialing out to it.
REPLY = ("ipv4     2 tcp      6 100 ESTABLISHED src=198.51.100.9 dst=10.4.0.5 "
         "sport=7844 dport=443 src=10.4.0.5 dst=198.51.100.9 sport=443 dport=7844 mark=0 use=1")
OFF = {"ActiveState": "inactive", "WantedBy": "", "FragmentPath": ""}


class GuestTunnelsTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.ours = {
            chain: [shlex.join(rule) for (t, c, rule) in module.RULES.values() if (t, c) == chain]
            for chain in module.CHAINS
        }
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

    def listings(self, raw=None, mangle=None):
        return {
            RAW: "\n".join([BARRIER, *self.ours[RAW]] if raw is None else raw),
            MANGLE: "\n".join(self.ours[MANGLE] if mangle is None else mangle),
        }

    def verdict(self, unit=None, conntrack="", **chains):
        return module.verdict(self.listings(**chains), self.unit if unit is None else unit,
                              conntrack, root=self.root)

    def test_declarative_block_after_the_barrier_is_green(self):
        result = self.verdict()
        self.assertEqual((result["status"], result["state"]), ("green", "blocked"))
        self.assertTrue(result["cve_barrier_first"])
        self.assertEqual(len(result["rules_present"]), 8)
        self.assertEqual(result["persistent_boot_link"],
                         f"/etc/systemd/system/multi-user.target.wants/{module.UNIT}")

    def test_shipped_off_is_red_block_off(self):
        result = self.verdict(unit=OFF, raw=[BARRIER], mangle=[])
        self.assertEqual((result["status"], result["state"]), ("red", "block-off"))
        self.assertTrue(result["cve_barrier_first"])

    def test_each_missing_rule_is_red(self):
        for chain in module.CHAINS:
            for missing in self.ours[chain]:
                with self.subTest(rule=missing):
                    kept = [rule for rule in self.ours[chain] if rule != missing]
                    result = (self.verdict(raw=kept) if chain == RAW
                              else self.verdict(mangle=kept))
                    self.assertEqual((result["status"], result["state"]),
                                     ("red", "block-incomplete"))

    def test_a_rule_for_another_port_bridge_or_direction_is_not_evidence(self):
        for chain, old, new in ((RAW, "7844", "7845"), (RAW, "nerdctl0", "eth0"),
                                (RAW, "DROP", "ACCEPT"), (MANGLE, "REPLY", "ORIGINAL"),
                                (MANGLE, "-o nerdctl0", "-i nerdctl0")):
            with self.subTest(change=new):
                rules = [self.ours[chain][0].replace(old, new), *self.ours[chain][1:]]
                result = (self.verdict(raw=rules) if chain == RAW else self.verdict(mangle=rules))
                self.assertEqual(result["status"], "red")

    def test_an_earlier_rule_that_might_skip_the_block_is_unknown_not_green(self):
        # Without simulating the firewall the probe can't tell an ACCEPT for
        # loopback from one for guests, or what another chain does.
        for earlier in ("-A {chain} -s 10.4.0.0/24 -j ACCEPT", "-A {chain} -i lo -j ACCEPT",
                        "-A {chain} -j RETURN", "-A {chain} -j guest-allow",
                        "-A {chain} -g guest-allow"):
            for chain in module.CHAINS:
                with self.subTest(earlier=earlier, chain=chain):
                    rule = earlier.format(chain=chain[1])
                    ours = self.ours[chain]
                    rules = [*ours[:1], rule, *ours[1:]]
                    result = self.verdict(raw=rules) if chain == RAW else self.verdict(mangle=rules)
                    self.assertEqual(result["status"], "unknown")
                    self.assertEqual(result["state"], "earlier-rule-may-skip-block")
                    self.assertEqual(result["earlier_rules_unverified"], [f"{chain[0]}: {rule}"])

    def test_rules_that_cannot_skip_the_block_and_later_accepts_are_fine(self):
        rules = ["-A PREROUTING -p udp -j NOTRACK", BARRIER, *self.ours[RAW],
                 "-A PREROUTING -j ACCEPT"]
        mangle = ["-A FORWARD -j MARK --set-xmark 0x1/0xffffffff", "-A FORWARD -p tcp",
                  *self.ours[MANGLE]]
        result = self.verdict(raw=rules, mangle=mangle)
        self.assertEqual(result["status"], "green", result)
        self.assertFalse(result["cve_barrier_first"])

    def test_hand_applied_rules_without_the_unit_do_not_survive_reboot(self):
        result = self.verdict(unit=OFF)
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

    def test_collector_reads_both_chains_the_unit_and_conntrack(self):
        properties = "\n".join(f"{key}={value}" for key, value in self.unit.items())
        listings = self.listings()
        report, run = self.collect([listings[RAW], listings[MANGLE], properties], TUNNEL)
        section = report["sections"]["guest_tunnels"]
        self.assertEqual((report["overall_status"], report["exit_code"]), ("green", 0))
        self.assertEqual(section["flows_to_7844"], 1)
        self.assertEqual([call.args[0] for call in run.call_args_list[:2]], [
            ("iptables", "-w", "10", "-t", "raw", "-S", "PREROUTING"),
            ("iptables", "-w", "10", "-t", "mangle", "-S", "FORWARD"),
        ])
        self.assertEqual(run.call_args_list[2].args[0][:3], ("systemctl", "show", module.UNIT))

    def test_collector_without_conntrack_still_judges_the_rules(self):
        report, _ = self.collect([BARRIER, "", "ActiveState=inactive\nWantedBy=\nFragmentPath=\n"])
        section = report["sections"]["guest_tunnels"]
        self.assertEqual((report["overall_status"], section["state"]), ("red", "block-off"))
        self.assertIsNone(section["flows_to_7844"])

    def test_unknown_exits_2(self):
        properties = "\n".join(f"{key}={value}" for key, value in self.unit.items())
        listings = self.listings(mangle=["-A FORWARD -j ACCEPT", *self.ours[MANGLE]])
        report, _ = self.collect([listings[RAW], listings[MANGLE], properties])
        self.assertEqual((report["overall_status"], report["exit_code"]), ("unknown", 2))

    def test_collector_failure_is_unknown(self):
        with mock.patch.object(module.subprocess, "run",
                               side_effect=subprocess.CalledProcessError(4, "iptables")):
            report = module.collect(root=self.root)
        self.assertEqual((report["overall_status"], report["exit_code"]), ("unknown", 2))


if __name__ == "__main__":
    unittest.main()
