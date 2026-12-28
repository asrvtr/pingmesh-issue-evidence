"""Tests for deploy/probe-reboot-evidence.sh and deploy/collect-probe-reboot-evidence.

The host collector runs against a scratch PINGMESH_ROOT with stubbed tc/dmesg/
systemctl/pingmesh; the operator tool runs against a recorder ssh, so these tests
check every check and the exact read-only remote commands without touching a Probe.

Run:  python3 -m unittest discover -s deploy/tests -v
"""

import hashlib
import importlib.machinery
import importlib.util
import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

from test_probe_tuning import EXPECTED_SYSCTL, script

DEPLOY = Path(__file__).resolve().parent.parent
EVIDENCE_SH = DEPLOY / "probe-reboot-evidence.sh"
COLLECT = DEPLOY / "collect-probe-reboot-evidence"
TUNING = DEPLOY / "probe-tuning.sh"
SH = shutil.which("sh")
TUNING_KEYS = re.findall(r"^(net\.[a-z0-9_.]+)\s*=", TUNING.read_text(), re.M)


def load_collect_module():
    loader = importlib.machinery.SourceFileLoader("collect_probe_reboot_evidence", str(COLLECT))
    module = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
    loader.exec_module(module)
    return module


def tsv(evidence):
    return "".join(f"r\t{k}\t{v}\n" for k, v in evidence.items())


def base_evidence(**overrides):
    evidence = {
        "schema": "1",
        "boot_id": "11111111-1111-1111-1111-111111111111",
        "uptime_seconds": "600",
        "kernel": "6.8.0-test",
        "hostname": "probe-jnb",
        "module_loaded": "1",
        "hashsize": "32768",
        "conntrack_count": "1200",
        "conntrack_max": "65536",
        "dmesg_table_full": "0",
        "softnet_dropped": "0",
        "nic_rx_dropped": "0",
        "nic_tx_dropped": "0",
        "nic_rx_errors": "0",
        "nic_tx_errors": "0",
        "qdisc_dropped": "0",
        "qdisc_overlimits": "0",
        "sysctl_conf_sha256": "a" * 64,
        "modprobe_conf_sha256": "b" * 64,
        "modules_load_conf_sha256": "c" * 64,
        "agent_active": "active",
        "agent_version": "pingmesh 0.7.1 (export format 2)",
        "agent_last_export": "1766400000",
        "firewall_generation": "4",
        "firewall_applied_at": "1766399999",
    }
    for key, value in EXPECTED_SYSCTL.items():
        evidence[f"sysctl:{key}"] = value
    evidence.update({k: str(v) for k, v in overrides.items()})
    return evidence


class EvidenceSandbox(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.root = self.tmp / "root"
        self.bin = self.tmp / "bin"
        self.log = self.tmp / "calls.log"
        self.bin.mkdir(parents=True)
        self.log.write_text("")
        self.populate()

    def sysctl_file(self, key):
        return self.root / "proc/sys" / key.replace(".", "/")

    def populate(self):
        for key, value in EXPECTED_SYSCTL.items():
            path = self.sysctl_file(key)
            path.parent.mkdir(parents=True, exist_ok=True)
            raw = "10240\t65535\n" if key == "net.ipv4.ip_local_port_range" else value + "\n"
            path.write_text(raw)
        self.write("proc/sys/kernel/random/boot_id", "11111111-1111-1111-1111-111111111111\n")
        self.write("proc/uptime", "1234.56 999.00\n")
        self.write("proc/sys/kernel/osrelease", "6.8.0-test\n")
        self.write("proc/sys/kernel/hostname", "probe-jnb\n")
        self.write("proc/sys/net/netfilter/nf_conntrack_count", "1200\n")
        self.write("proc/modules", "nf_conntrack 123 1 nfnetlink\n")
        self.write("sys/module/nf_conntrack/parameters/hashsize", "32768\n")
        self.write("proc/net/softnet_stat", "00000000 0000000a 00000000\n")
        for name, value in {
            "rx_dropped": "0", "tx_dropped": "2", "rx_errors": "1", "tx_errors": "0",
        }.items():
            self.write(f"sys/class/net/eth0/statistics/{name}", value + "\n")
        self.write("etc/sysctl.d/99-pingmesh-tuning.conf", "sysctl-d\n")
        self.write("etc/modprobe.d/nf_conntrack.conf", "modprobe\n")
        self.write("etc/modules-load.d/nf_conntrack.conf", "modules-load\n")
        self.write("var/lib/pingmesh-agent/last-export", "1766400000\n")
        self.write("var/lib/pingmesh-agent/firewall-applied", "4 1766399999\n")

        script(self.bin / "tc", r'''cat <<'EOF'
qdisc fq_codel 0: parent 1: limit 10240p
 Sent 1 bytes 2 pkt (dropped 2, overlimits 1 requeues 0)
EOF
''')
        script(self.bin / "dmesg", r'''printf '%s\n' \
  'nf_conntrack: table full, dropping packet' \
  'nf_conntrack: table full, dropping packet' \
  'unrelated line'
''')
        script(self.bin / "systemctl", r'''if [ "$1 $2" = "is-active pingmesh-agent.service" ]; then echo active; exit 0; fi
exit 3
''')
        script(self.bin / "pingmesh", r'''if [ "$1 $2" = "agent version" ]; then echo "pingmesh 0.7.1 (export format 2)"; exit 0; fi
exit 1
''')

    def write(self, rel, text):
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def env(self):
        return {"PATH": f"{self.bin}:{os.environ['PATH']}", "PINGMESH_ROOT": str(self.root),
                "LOG": str(self.log)}

    def run_evidence(self):
        return subprocess.run([SH, str(EVIDENCE_SH)], env=self.env(),
                              capture_output=True, text=True, timeout=60)

    def parse(self, stdout):
        out = {}
        for line in stdout.splitlines():
            parts = line.split("\t", 2)
            self.assertEqual(parts[0], "r", line)
            out[parts[1]] = parts[2]
        return out

    def files(self):
        return {str(p.relative_to(self.root)): p.read_bytes()
                for p in sorted(self.root.rglob("*")) if p.is_file()}


class HostEvidence(EvidenceSandbox):
    def test_it_reports_every_tuning_value_boot_fact_counter_hash_and_agent_field(self):
        before = self.files()
        r = self.run_evidence()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertEqual(r.stderr, "")
        got = self.parse(r.stdout)
        self.assertEqual(got["schema"], "1")
        self.assertEqual(got["boot_id"], "11111111-1111-1111-1111-111111111111")
        self.assertEqual(got["uptime_seconds"], "1234")
        self.assertEqual(got["kernel"], "6.8.0-test")
        self.assertEqual(got["hostname"], "probe-jnb")
        self.assertEqual(got["module_loaded"], "1")
        self.assertEqual(got["hashsize"], "32768")
        for key, value in EXPECTED_SYSCTL.items():
            self.assertEqual(got[f"sysctl:{key}"], value, key)
        self.assertEqual(got["conntrack_count"], "1200")
        self.assertEqual(got["conntrack_max"], "65536")
        self.assertEqual(got["dmesg_table_full"], "2")
        self.assertEqual(got["softnet_dropped"], "10")
        self.assertEqual(got["nic_rx_dropped"], "0")
        self.assertEqual(got["nic_tx_dropped"], "2")
        self.assertEqual(got["nic_rx_errors"], "1")
        self.assertEqual(got["nic_tx_errors"], "0")
        self.assertEqual(got["qdisc_dropped"], "2")
        self.assertEqual(got["qdisc_overlimits"], "1")
        for key, rel in {
            "sysctl_conf_sha256": "etc/sysctl.d/99-pingmesh-tuning.conf",
            "modprobe_conf_sha256": "etc/modprobe.d/nf_conntrack.conf",
            "modules_load_conf_sha256": "etc/modules-load.d/nf_conntrack.conf",
        }.items():
            want = hashlib.sha256((self.root / rel).read_bytes()).hexdigest()
            self.assertEqual(got[key], want, key)
        self.assertEqual(got["agent_active"], "active")
        self.assertEqual(got["agent_version"], "pingmesh 0.7.1 (export format 2)")
        self.assertEqual(got["agent_last_export"], "1766400000")
        self.assertEqual(got["firewall_generation"], "4")
        self.assertEqual(got["firewall_applied_at"], "1766399999")
        self.assertEqual(self.files(), before, "the evidence collector must not change the host")

    def test_unreadable_or_missing_sources_are_na_and_never_fail_collection(self):
        script(self.bin / "dmesg", "exit 1\n")
        script(self.bin / "tc", "exit 1\n")
        script(self.bin / "systemctl", "exit 3\n")
        script(self.bin / "pingmesh", "exit 1\n")
        for rel in (
            "proc/sys/kernel/random/boot_id",
            "proc/net/softnet_stat",
            "sys/module/nf_conntrack/parameters/hashsize",
            "sys/class/net/eth0/statistics/rx_dropped",
            "etc/sysctl.d/99-pingmesh-tuning.conf",
            "var/lib/pingmesh-agent/last-export",
            "var/lib/pingmesh-agent/firewall-applied",
        ):
            (self.root / rel).unlink()
        r = self.run_evidence()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        got = self.parse(r.stdout)
        for key in (
            "boot_id", "hashsize", "softnet_dropped", "nic_rx_dropped",
            "dmesg_table_full", "qdisc_dropped", "qdisc_overlimits",
            "sysctl_conf_sha256", "agent_active", "agent_version",
            "agent_last_export", "firewall_generation", "firewall_applied_at",
        ):
            self.assertEqual(got[key], "na", key)

    def test_every_probe_tuning_sysctl_key_is_in_the_snapshot(self):
        got = self.parse(self.run_evidence().stdout)
        self.assertEqual({k[len("sysctl:"):] for k in got if k.startswith("sysctl:")},
                         set(TUNING_KEYS))


class CollectSandbox(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.log = self.tmp / "calls.log"
        self.log.write_text("")
        self.deploy = self.tmp / "pingmesh-deploy"
        (self.deploy / "controllers/ewr").mkdir(parents=True)
        (self.deploy / "controllers/ewr/address").write_text("192.0.2.10\n")
        (self.deploy / "controllers/ewr/installed").write_text("")
        (self.deploy / "inventory.csv").write_text(
            "metro,ipv4,ipv6\newr,203.0.113.5,\njnb,203.0.113.6,2001:db8::6\n"
        )
        self.check_out = self.tmp / "check.out"
        self.check_err = self.tmp / "check.err"
        self.check_out.write_text("")
        self.check_err.write_text("")
        self.evidence_file = self.tmp / "evidence.tsv"
        self.evidence_file.write_text(tsv(base_evidence()))
        script(self.bin / "ssh", r'''
printf '%s\n' "ssh $*" >> "$LOG"
cat >/dev/null
case "$*" in
  *"--check"*)
    cat "$CHECK_OUT"; cat "$CHECK_ERR" >&2; exit "${CHECK_RC:-0}" ;;
  *"sh -s"*)
    cat "$EVIDENCE_FILE"; exit "${EVIDENCE_RC:-0}" ;;
  *) echo "unexpected ssh args: $*" >&2; exit 99 ;;
esac
''')

    def env(self, **extra):
        e = {
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "HOME": str(self.tmp),
            "LOG": str(self.log),
            "CHECK_OUT": str(self.check_out),
            "CHECK_ERR": str(self.check_err),
            "CHECK_RC": "0",
            "EVIDENCE_FILE": str(self.evidence_file),
            "EVIDENCE_RC": "0",
        }
        e.update({k: str(v) for k, v in extra.items()})
        return e

    def run_collect(self, *args, **extra):
        return subprocess.run(
            ["python3", str(COLLECT), str(self.deploy), *args],
            env=self.env(**extra), capture_output=True, text=True, timeout=60,
        )

    def set_evidence(self, evidence):
        self.evidence_file.write_text(tsv(evidence))

    def baseline(self, evidence, name="baseline.json", metro="jnb", phase="pre"):
        path = self.tmp / name
        path.write_text(json.dumps({
            "schema": 1, "metro": metro, "phase": phase,
            "evidence": evidence, "ok": True,
        }) + "\n")
        return path

    def calls(self):
        return self.log.read_text().splitlines()

    def report(self, path):
        return json.loads(path.read_text())

    def check(self, report, name):
        return next(c for c in report["checks"] if c["name"] == name)


class CollectTool(CollectSandbox):
    def test_pre_records_a_read_only_snapshot_with_two_bounded_ssh_checks(self):
        out = self.tmp / "pre.json"
        r = self.run_collect("--metro", "jnb", "--phase", "pre", "--output", out)
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        rep = self.report(out)
        self.assertTrue(rep["ok"], rep["checks"])
        self.assertEqual(rep["phase"], "pre")
        self.assertEqual(rep["metro"], "jnb")
        self.assertEqual(rep["canonical_check"]["exit_code"], 0)
        self.assertEqual(rep["evidence"]["boot_id"], "11111111-1111-1111-1111-111111111111")
        self.assertEqual(rep["evidence"]["sysctl:net.netfilter.nf_conntrack_max"], "65536")
        calls = self.calls()
        self.assertEqual(len(calls), 2, calls)
        for call in calls:
            self.assertIn("BatchMode=yes", call)
            self.assertIn("root@192.0.2.10", call)
            self.assertIn("root@203.0.113.6", call)
            self.assertNotIn("reboot", call)
            self.assertNotIn("ssh -s", call)
        self.assertIn("timeout 180 bash -s -- --check", calls[0])
        self.assertIn("timeout 120 sh -s", calls[1])
        self.assertNotIn("--check", calls[1])

    def test_pre_fails_when_canonical_check_reports_drift_but_still_collects_evidence(self):
        out = self.tmp / "pre.json"
        r = self.run_collect("--metro", "jnb", "--phase", "pre", "--output", out,
                             CHECK_RC="1", CHECK_ERR="nf_conntrack_max is '7680', expected '65536'")
        self.assertEqual(r.returncode, 1)
        rep = self.report(out)
        self.assertFalse(rep["ok"])
        check = self.check(rep, "tuning_check")
        self.assertFalse(check["ok"])
        self.assertIn("nf_conntrack_max is '7680'", check["detail"])
        self.assertEqual(len(self.calls()), 2)

    def test_post_boot_requires_the_boot_id_to_have_changed(self):
        old = base_evidence(boot_id="old-boot", uptime_seconds="500000")
        baseline = self.baseline(old, "pre.json")
        out = self.tmp / "post-boot.json"
        r = self.run_collect("--metro", "jnb", "--phase", "post-boot",
                             "--baseline", baseline, "--output", out)
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        rep = self.report(out)
        self.assertTrue(rep["ok"], rep["checks"])
        self.assertTrue(self.check(rep, "boot_id_changed")["ok"])
        self.assertIn("old-boot -> 11111111", self.check(rep, "boot_id_changed")["detail"])
        self.assertTrue(self.check(rep, "no_table_full_since_boot")["ok"])

    def test_baseline_from_another_metro_or_phase_is_refused_before_ssh(self):
        wrong_metro = self.baseline(base_evidence(boot_id="old-boot"), "pre-ewr.json",
                                    metro="ewr", phase="pre")
        r = self.run_collect("--metro", "jnb", "--phase", "post-boot",
                             "--baseline", wrong_metro)
        self.assertEqual(r.returncode, 2)
        self.assertIn("baseline metro", r.stderr)
        self.assertEqual(self.calls(), [])

        wrong_phase = self.baseline(base_evidence(boot_id="old-boot"), "wrong-phase.json",
                                    metro="jnb", phase="post-boot")
        r2 = self.run_collect("--metro", "jnb", "--phase", "post-boot",
                              "--baseline", wrong_phase)
        self.assertEqual(r2.returncode, 2)
        self.assertIn("baseline phase", r2.stderr)
        self.assertEqual(self.calls(), [])

        post_refill_wrong_phase = self.baseline(base_evidence(), "pre-for-refill.json",
                                                metro="jnb", phase="pre")
        r3 = self.run_collect("--metro", "jnb", "--phase", "post-refill",
                              "--baseline", post_refill_wrong_phase)
        self.assertEqual(r3.returncode, 2)
        self.assertIn("baseline phase 'pre' must be 'post-boot'", r3.stderr)
        self.assertEqual(self.calls(), [])

        same = base_evidence(boot_id="same-boot")
        self.set_evidence(same)
        baseline_same = self.baseline(base_evidence(boot_id="same-boot"), "same.json")
        out2 = self.tmp / "post-boot-same.json"
        r2 = self.run_collect("--metro", "jnb", "--phase", "post-boot",
                              "--baseline", baseline_same, "--output", out2)
        self.assertEqual(r2.returncode, 1)
        rep2 = self.report(out2)
        self.assertFalse(rep2["ok"])
        self.assertFalse(self.check(rep2, "boot_id_changed")["ok"])

    def test_post_boot_fails_on_table_full_or_missing_module_and_high_conntrack(self):
        baseline = self.baseline(base_evidence(boot_id="old-boot"), "pre.json")
        cases = [
            ({"boot_id": "new-boot", "dmesg_table_full": "1"}, "no_table_full_since_boot"),
            ({"boot_id": "new-boot", "module_loaded": "0"}, "module_loaded"),
            ({"boot_id": "new-boot", "hashsize": "32768"}, None),
            ({"boot_id": "new-boot", "conntrack_count": "40000"}, "conntrack_headroom"),
            ({"boot_id": "new-boot", "hashsize": "8192"}, "hashsize_32768"),
        ]
        for i, (overrides, expected_fail) in enumerate(cases):
            with self.subTest(overrides=overrides):
                self.set_evidence(base_evidence(**overrides))
                out = self.tmp / f"case{i}.json"
                r = self.run_collect("--metro", "jnb", "--phase", "post-boot",
                                     "--baseline", baseline, "--output", out)
                rep = self.report(out)
                if expected_fail is None:
                    self.assertEqual(r.returncode, 0, r.stdout)
                    self.assertTrue(rep["ok"])
                else:
                    self.assertEqual(r.returncode, 1)
                    self.assertFalse(self.check(rep, expected_fail)["ok"])

    def test_post_refill_passes_only_when_same_boot_agent_exported_and_counters_are_unchanged(self):
        baseline = self.baseline(base_evidence(agent_last_export="100"), "post-boot.json",
                                 phase="post-boot")
        current = base_evidence(agent_last_export="400", conntrack_count="2500")
        self.set_evidence(current)
        out = self.tmp / "post-refill.json"
        r = self.run_collect("--metro", "jnb", "--phase", "post-refill",
                             "--baseline", baseline, "--output", out)
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        rep = self.report(out)
        self.assertTrue(rep["ok"], rep["checks"])
        self.assertIn("2500/65536", self.check(rep, "conntrack_headroom")["detail"])
        self.assertIn("last-export 100 -> 400", self.check(rep, "agent_last_export_advanced")["detail"])

        failures = [
            ({"boot_id": "different-boot"}, "same_boot_as_baseline"),
            ({"agent_active": "inactive"}, "agent_active"),
            ({"agent_last_export": "100"}, "agent_last_export_advanced"),
            ({"qdisc_dropped": "1"}, "counters_unchanged"),
            ({"nic_rx_errors": "1"}, "counters_unchanged"),
            ({"dmesg_table_full": "1"}, "counters_unchanged"),
            ({"conntrack_count": "0"}, "conntrack_headroom"),
            ({"conntrack_count": "40000"}, "conntrack_headroom"),
        ]
        for i, (overrides, expected_fail) in enumerate(failures):
            with self.subTest(overrides=overrides):
                current = {
                    "boot_id": "11111111-1111-1111-1111-111111111111",
                    "agent_last_export": "400",
                }
                current.update(overrides)
                self.set_evidence(base_evidence(**current))
                out = self.tmp / f"fail{i}.json"
                r = self.run_collect("--metro", "jnb", "--phase", "post-refill",
                                     "--baseline", baseline, "--output", out)
                self.assertEqual(r.returncode, 1, r.stdout)
                rep = self.report(out)
                self.assertFalse(rep["ok"])
                self.assertFalse(self.check(rep, expected_fail)["ok"], expected_fail)

    def test_missing_or_na_evidence_fails_completeness(self):
        baseline = self.baseline(base_evidence(), "post-boot.json", phase="post-boot")
        missing = base_evidence(agent_last_export="400")
        del missing["qdisc_dropped"]
        self.set_evidence(missing)
        out = self.tmp / "missing.json"
        r = self.run_collect("--metro", "jnb", "--phase", "post-refill",
                             "--baseline", baseline, "--output", out)
        self.assertEqual(r.returncode, 1)
        rep = self.report(out)
        check = self.check(rep, "evidence_complete")
        self.assertFalse(check["ok"])
        self.assertIn("qdisc_dropped", check["detail"])

        self.set_evidence(base_evidence(agent_last_export="400",
                                        **{"sysctl:net.ipv4.tcp_fin_timeout": "na"}))
        out2 = self.tmp / "na.json"
        r2 = self.run_collect("--metro", "jnb", "--phase", "post-refill",
                              "--baseline", baseline, "--output", out2)
        self.assertEqual(r2.returncode, 1)
        rep2 = self.report(out2)
        self.assertFalse(self.check(rep2, "sysctl_values_recorded")["ok"])
        self.assertIn("sysctl:net.ipv4.tcp_fin_timeout",
                      self.check(rep2, "evidence_complete")["detail"])

    def test_usage_and_inventory_errors_are_refused_before_ssh(self):
        r = self.run_collect("--metro", "jnb", "--phase", "post-boot")
        self.assertEqual(r.returncode, 2)
        self.assertIn("requires --baseline", r.stderr)
        self.assertEqual(self.calls(), [])

        r2 = self.run_collect("--metro", "jnb", "--phase", "pre",
                              "--baseline", self.tmp / "unused.json")
        self.assertEqual(r2.returncode, 2)
        self.assertIn("does not take --baseline", r2.stderr)
        self.assertEqual(self.calls(), [])

        baseline = self.baseline(base_evidence(), "post-boot.json", phase="post-boot")
        r3 = self.run_collect("--metro", "jnb", "--phase", "post-refill",
                              "--baseline", self.tmp / "absent.json")
        self.assertEqual(r3.returncode, 2)
        self.assertIn("cannot read baseline", r3.stderr)
        self.assertEqual(self.calls(), [])

        r4 = self.run_collect("--metro", "nrt", "--phase", "pre")
        self.assertEqual(r4.returncode, 1)
        self.assertIn("not in", r4.stderr)
        self.assertEqual(self.calls(), [])

    def test_max_conntrack_pct_flag_changes_the_headroom_limit(self):
        out = self.tmp / "pre.json"
        r = self.run_collect("--metro", "jnb", "--phase", "pre",
                             "--output", out, "--max-conntrack-pct", "1")
        self.assertEqual(r.returncode, 1)
        rep = self.report(out)
        self.assertFalse(self.check(rep, "conntrack_headroom")["ok"])
        self.assertIn("<= 1%", self.check(rep, "conntrack_headroom")["detail"])


class SshResultTest(unittest.TestCase):
    def test_timeout_and_oserror_become_bounded_results(self):
        module = load_collect_module()

        def timeout_run(*args, **kwargs):
            raise subprocess.TimeoutExpired(args[0], kwargs.get("timeout", 0),
                                            output=b"out", stderr=b"err")

        result = module.ssh_result(timeout_run, ["ssh"], "script", timeout=5)
        self.assertEqual(result.returncode, 124)
        self.assertIn("out", result.stdout)
        self.assertIn("timed out after 5s", result.stderr)

        def os_run(*args, **kwargs):
            raise OSError("no ssh")

        result2 = module.ssh_result(os_run, ["ssh"], "script")
        self.assertEqual(result2.returncode, 127)
        self.assertIn("no ssh", result2.stderr)


class RunbookAndScriptContract(unittest.TestCase):
    def test_scripts_are_syntax_clean_and_share_the_same_17_sysctl_keys(self):
        self.assertEqual(subprocess.run([SH, "-n", str(EVIDENCE_SH)]).returncode, 0)
        compile(COLLECT.read_text(), str(COLLECT), "exec")
        module = load_collect_module()
        self.assertEqual(set(module.EXPECTED_SYSCTL_KEYS), set(TUNING_KEYS))
        self.assertEqual(set(module.EXPECTED_SYSCTL_KEYS), set(EXPECTED_SYSCTL))

    def test_runbook_has_the_bounded_canary_sequence_and_states_issue_28_stays_open(self):
        runbook = (DEPLOY.parent / "docs/runbooks/probe-tuning-reboot.md").read_text()
        for needle in (
            "deploy/collect-probe-reboot-evidence",
            "--phase pre",
            "--phase post-boot",
            "--phase post-refill",
            "systemctl reboot --no-block",
            "deadline=$(( $(date +%s) + 600 ))",
            "timeout 630 deploy/collect-probe-reboot-evidence",
            "timeout 960 sleep 900",
            "--max-conntrack-pct",
            "Refs #28",
            "No canary reboot has been performed",
            "never reboots",
        ):
            self.assertIn(needle, runbook, needle)
        self.assertNotIn("Closes #28", runbook)
        self.assertNotIn("Closes #28", (DEPLOY.parent / "README.md").read_text())


if __name__ == "__main__":
    unittest.main()
