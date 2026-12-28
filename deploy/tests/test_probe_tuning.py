"""Tests for deploy/probe-tuning.sh and deploy/install-probe-tuning.

The kernel commands are stubbed (sysctl, modprobe, id) so these tests check the exact
values, the files written, verification and idempotence without touching a host.

Run:  python3 -m unittest discover -s deploy/tests -v
"""

import importlib.machinery
import importlib.util
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

DEPLOY = Path(__file__).resolve().parent.parent
SCRIPT = DEPLOY / "probe-tuning.sh"
SH = shutil.which("sh")

# Every new-host default from todo-conntrack.md.
EXPECTED_SYSCTL = {
    "net.netfilter.nf_conntrack_max": "65536",
    "net.netfilter.nf_conntrack_buckets": "32768",
    "net.netfilter.nf_conntrack_tcp_timeout_established": "300",
    "net.netfilter.nf_conntrack_tcp_timeout_time_wait": "30",
    "net.netfilter.nf_conntrack_tcp_timeout_fin_wait": "30",
    "net.netfilter.nf_conntrack_tcp_timeout_close": "5",
    "net.netfilter.nf_conntrack_tcp_timeout_syn_sent": "30",
    "net.netfilter.nf_conntrack_tcp_timeout_syn_recv": "30",
    "net.netfilter.nf_conntrack_tcp_timeout_last_ack": "15",
    "net.netfilter.nf_conntrack_udp_timeout": "15",
    "net.netfilter.nf_conntrack_icmp_timeout": "15",
    "net.netfilter.nf_conntrack_generic_timeout": "120",
    "net.ipv4.tcp_max_syn_backlog": "4096",
    "net.core.netdev_max_backlog": "4096",
    "net.ipv4.tcp_max_tw_buckets": "65536",
    "net.ipv4.tcp_fin_timeout": "15",
    "net.ipv4.ip_local_port_range": "10240 65535",
}

# The stock values the FRA Probe reported before tuning.
OLD_SYSCTL = {
    "net.netfilter.nf_conntrack_max": "7680",
    "net.netfilter.nf_conntrack_buckets": "7680",
    "net.netfilter.nf_conntrack_tcp_timeout_established": "432000",
    "net.netfilter.nf_conntrack_tcp_timeout_time_wait": "120",
    "net.netfilter.nf_conntrack_tcp_timeout_fin_wait": "120",
    "net.netfilter.nf_conntrack_tcp_timeout_close": "10",
    "net.netfilter.nf_conntrack_tcp_timeout_syn_sent": "120",
    "net.netfilter.nf_conntrack_tcp_timeout_syn_recv": "60",
    "net.netfilter.nf_conntrack_tcp_timeout_last_ack": "30",
    "net.netfilter.nf_conntrack_udp_timeout": "30",
    "net.netfilter.nf_conntrack_icmp_timeout": "30",
    "net.netfilter.nf_conntrack_generic_timeout": "600",
    "net.ipv4.tcp_max_syn_backlog": "128",
    "net.core.netdev_max_backlog": "1000",
    "net.ipv4.tcp_max_tw_buckets": "4096",
    "net.ipv4.tcp_fin_timeout": "60",
    "net.ipv4.ip_local_port_range": "32768\t60999",
}


def script(path, text):
    Path(path).write_text("#!/usr/bin/env bash\n" + text)
    Path(path).chmod(0o755)


def parse_conf(text):
    out = {}
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        key, value = line.split("=", 1)
        out[key.strip()] = " ".join(value.split())
    return out


class TuningSandbox(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.root = self.tmp / "root"
        self.bin = self.tmp / "bin"
        self.log = self.tmp / "calls.log"
        self.state = self.root / "fake-sysctl"
        self.hashsize = self.root / "sys/module/nf_conntrack/parameters/hashsize"
        self.etc_sysctl = self.root / "etc/sysctl.d/99-pingmesh-tuning.conf"
        self.etc_modprobe = self.root / "etc/modprobe.d/nf_conntrack.conf"
        self.etc_modules_load = self.root / "etc/modules-load.d/nf_conntrack.conf"
        for d in (self.bin, self.state):
            d.mkdir(parents=True)
        self.hashsize.parent.mkdir(parents=True)
        self.hashsize.write_text("7680\n")
        for key, value in OLD_SYSCTL.items():
            (self.state / key).write_text(value.replace("\t", " ") + "\n")
        self.log.write_text("")
        self.write_stubs()

    def write_stubs(self):
        real_install = shutil.which("install")
        script(self.bin / "id", 'if [ "${1:-}" = -u ]; then echo "${STUB_UID:-0}"; exit 0; fi\nexit 1\n')
        script(self.bin / "install", f'exec {real_install} "$@"\n')
        script(self.bin / "modprobe", 'echo "modprobe $*" >> "$LOG"\n')
        script(self.bin / "sysctl", r'''
case "${1:-}" in
  --system)
    echo "sysctl --system" >> "$LOG"
    conf="$PINGMESH_ROOT/etc/sysctl.d/99-pingmesh-tuning.conf"
    while IFS= read -r line; do
      case "$line" in ''|'#'*) continue;; esac
      key=$(printf '%s' "${line%%=*}" | tr -d '[:space:]')
      val=$(printf '%s' "${line#*=}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//; s/[[:space:]]\{1,\}/ /g')
      printf '%s\n' "$val" > "$PINGMESH_ROOT/fake-sysctl/$key"
    done < "$conf"
    ;;
  -n)
    cat "$PINGMESH_ROOT/fake-sysctl/$2"
    ;;
  *)
    exit 2
    ;;
esac
''')

    def env(self, **extra):
        e = {"PATH": f"{self.bin}:{os.environ['PATH']}", "HOME": str(self.tmp),
             "LOG": str(self.log), "PINGMESH_ROOT": str(self.root)}
        e.update(extra)
        return e

    def run_tuning(self, *args, **extra):
        return subprocess.run([SH, str(SCRIPT), *args], env=self.env(**extra),
                              capture_output=True, text=True, timeout=60)


class ProbeTuningScript(TuningSandbox):
    def test_it_writes_every_default_to_sysctl_d_and_sets_the_modprobe_hashsize(self):
        r = self.run_tuning()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertEqual(parse_conf(self.etc_sysctl.read_text()), EXPECTED_SYSCTL)
        self.assertEqual(
            [l for l in self.etc_modprobe.read_text().splitlines() if not l.startswith("#")],
            ["options nf_conntrack hashsize=32768"],
        )
        self.assertEqual(self.hashsize.read_text(), "32768\n")
        self.assertEqual(
            [l for l in self.etc_modules_load.read_text().splitlines() if not l.startswith("#")],
            ["nf_conntrack"],
            "nf_conntrack must load in sysinit before systemd-sysctl reads net.netfilter.*",
        )
        calls = self.log.read_text().splitlines()
        self.assertIn("modprobe nf_conntrack", calls)
        self.assertIn("sysctl --system", calls)

    def test_running_it_again_changes_nothing_and_still_verifies(self):
        self.assertEqual(self.run_tuning().returncode, 0)
        sysctl_before = self.etc_sysctl.read_text()
        modprobe_before = self.etc_modprobe.read_text()
        modules_before = self.etc_modules_load.read_text()
        r = self.run_tuning()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertEqual(self.etc_sysctl.read_text(), sysctl_before)
        self.assertEqual(self.etc_modprobe.read_text(), modprobe_before)
        self.assertEqual(self.etc_modules_load.read_text(), modules_before)
        self.assertEqual(self.hashsize.read_text(), "32768\n")
        self.assertEqual(self.run_tuning("--check").returncode, 0)

    def test_check_reports_persisted_file_drift_even_when_runtime_values_match(self):
        self.assertEqual(self.run_tuning().returncode, 0)
        for path in (self.etc_sysctl, self.etc_modprobe, self.etc_modules_load):
            original = path.read_text()
            path.write_text(original + "# local drift\n")
            r = self.run_tuning("--check")
            self.assertNotEqual(r.returncode, 0, f"{path} drift was not reported")
            self.assertIn("differs", r.stderr)
            path.write_text(original)
        self.assertEqual(self.run_tuning("--check").returncode, 0)

    def test_check_before_apply_reports_the_old_values_and_writes_nothing(self):
        r = self.run_tuning("--check")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("nf_conntrack_max is '7680', expected '65536'", r.stderr)
        self.assertIn("nf_conntrack hashsize is '7680', expected '32768'", r.stderr)
        self.assertFalse(self.etc_sysctl.exists())
        self.assertFalse(self.etc_modprobe.exists())
        self.assertFalse(self.etc_modules_load.exists())
        self.assertEqual(self.hashsize.read_text(), "7680\n")

    def test_check_passes_after_apply_and_reports_a_later_drift(self):
        self.assertEqual(self.run_tuning().returncode, 0)
        self.assertEqual(self.run_tuning("--check").returncode, 0)
        self.hashsize.write_text("8192\n")
        r = self.run_tuning("--check")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("hashsize is '8192', expected '32768'", r.stderr)

    def test_a_missing_hashsize_parameter_is_tolerated(self):
        self.hashsize.unlink()
        r = self.run_tuning()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertFalse(self.hashsize.exists())
        self.assertIn("options nf_conntrack hashsize=32768", self.etc_modprobe.read_text())

    def test_it_refuses_to_run_as_a_non_root_user(self):
        r = self.run_tuning(STUB_UID="1000")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("must run as root", r.stderr)
        self.assertFalse(self.etc_sysctl.exists())

    def test_unknown_arguments_are_rejected(self):
        r = self.run_tuning("--bogus")
        self.assertEqual(r.returncode, 2)
        self.assertIn("usage", r.stderr)


class SharedTemplate(unittest.TestCase):
    """Both cloud-init paths and the existing-Probe script use the one file."""

    def test_controller_and_cli_cloud_init_share_probe_tuning_sh(self):
        fleet = (DEPLOY.parent / "crates/controller/src/fleet.rs").read_text()
        self.assertIn('include_str!("../../../deploy/probe-tuning.sh")', fleet)
        cli = (DEPLOY / "pingmesh-vultr").read_text()
        self.assertIn('"probe-tuning.sh"', cli)
        self.assertIn("def probe_tuning_script():", cli)
        installer = (DEPLOY / "install-probe-tuning").read_text()
        self.assertIn('"probe-tuning.sh"', installer)


class InstallProbeTuning(unittest.TestCase):
    """deploy/install-probe-tuning with ssh replaced by a recorder."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.log = self.tmp / "calls.log"
        self.log.write_text("")
        self.stdin = self.tmp / "stdin.txt"
        self.deploy = self.tmp / "pingmesh-deploy"
        (self.deploy / "controllers/ewr").mkdir(parents=True)
        (self.deploy / "controllers/ewr/address").write_text("192.0.2.10\n")
        (self.deploy / "controllers/ewr/installed").write_text("")
        (self.deploy / "inventory.csv").write_text(
            "metro,ipv4,ipv6\newr,203.0.113.5,\nfra,203.0.113.6,2001:db8::6\n"
        )
        script(self.bin / "ssh", r'''
printf '%s\n' "ssh $*" >> "$LOG"
cat > "$STDIN_FILE"
case "$*" in
  *"root@203.0.113.6"*) [ "${FAIL_FRA:-0}" = 1 ] && exit 255 ;;
esac
exit 0
''')

    def env(self, **extra):
        e = {"PATH": f"{self.bin}:{os.environ['PATH']}", "HOME": str(self.tmp),
             "LOG": str(self.log), "STDIN_FILE": str(self.stdin)}
        e.update(extra)
        return e

    def run_tool(self, *args, **extra):
        return subprocess.run(
            ["python3", str(DEPLOY / "install-probe-tuning"), str(self.deploy), *args],
            env=self.env(**extra), capture_output=True, text=True, timeout=60,
        )

    def test_it_streams_the_shared_script_to_every_probe_via_a_controller(self):
        r = self.run_tool("--jobs", "1")
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertEqual(self.stdin.read_text(), SCRIPT.read_text())
        calls = self.log.read_text().splitlines()
        self.assertEqual(len(calls), 2)
        for call in calls:
            self.assertIn("BatchMode=yes", call)
            self.assertIn("ServerAliveInterval=15", call)
            self.assertIn("root@192.0.2.10", call)
            self.assertIn("timeout 180", call)
            self.assertIn("bash -s", call)
            self.assertNotIn("--check", call)
        self.assertTrue(any("root@203.0.113.5" in c for c in calls))
        self.assertTrue(any("root@203.0.113.6" in c for c in calls))
        self.assertIn("ok   ewr", r.stdout)
        self.assertIn("ok   fra", r.stdout)

    def test_it_can_check_without_changing_anything_and_limit_to_one_metro(self):
        r = self.run_tool("--metro", "fra", "--check")
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        calls = self.log.read_text().splitlines()
        self.assertEqual(len(calls), 1)
        self.assertIn("root@203.0.113.6", calls[0])
        self.assertIn("timeout 180 bash -s -- --check", calls[0])
        self.assertEqual(self.stdin.read_text(), SCRIPT.read_text())

    def test_a_failed_probe_is_reported_and_sets_a_failing_exit(self):
        r = self.run_tool("--metro", "fra", FAIL_FRA="1")
        self.assertEqual(r.returncode, 1)
        self.assertIn("FAIL fra", r.stdout)
        self.assertIn("failed on fra", r.stderr)

    def test_an_unknown_metro_is_refused_before_ssh(self):
        r = self.run_tool("--metro", "nrt")
        self.assertEqual(r.returncode, 1)
        self.assertIn("not in", r.stderr)
        self.assertEqual(self.log.read_text(), "")


if __name__ == "__main__":
    unittest.main()
