"""Tests for upgrade-cluster.sh and diagnose-pair, with ssh, scp and curl replaced by recorders.

Run:  python3 -m unittest discover -s deploy/tests -v
"""

import hashlib
import importlib.machinery
import importlib.util
import os
import shutil
import subprocess
import threading
import time
import unittest
from pathlib import Path

from test_installers import BASH, DEPLOY, Sandbox, script

BINARY = b"\x7fELF fake pingmesh binary\n"
SHA = hashlib.sha256(BINARY).hexdigest()


class UpgradeCluster(Sandbox):
    def setUp(self):
        super().setUp()
        d = self.deploy = self.tmp / "out"
        for m, addr, primary in (("ewr", "192.0.2.10", False), ("fra", "192.0.2.20", True)):  # the Primary sorts last
            (d / "controllers" / m).mkdir(parents=True)
            (d / "controllers" / m / "address").write_text(addr + "\n")
            (d / "controllers" / m / "installed").write_text("")
            (d / "controllers" / m / "controller.toml").write_text(f"primary = {str(primary).lower()}\n")
        self.binary = self.tmp / "pingmesh"
        self.binary.write_bytes(BINARY)
        # ssh: records "<host> <command>"; answers the few commands the script reads output from.
        script(self.bin / "ssh", r'''
host=""; cmd=""
while [ $# -gt 0 ]; do
  case "$1" in -o|-i) shift 2;; root@*) host="${1#root@}"; shift; cmd="$*"; break;; *) shift;; esac
done
echo "ssh $host $cmd" >> "$LOG"
case "$cmd" in
  *"sha256sum /usr/local/bin/pingmesh"*) echo "${CURRENT_SHA:-0000}"; echo "pingmesh 0.2.0 (export format 1)" ;;
  *"pingmesh.new agent version"*) [ -z "$NEW_BROKEN" ] || exit 1; echo "pingmesh 0.3.0 (export format 2)" ;;
  *"agent version"*) echo "pingmesh 0.3.0 (export format 2)" ;;
  *"upgrade-agents"*) [ -z "$FAIL_ROLLOUT" ] || exit 9 ;;
  *"api/probes"*) [ -z "$FAIL_API" ] || exit 22 ;;
esac
exit 0
''')
        script(self.bin / "scp", 'echo "scp $*" >> "$LOG"\n')
        script(self.bin / "sleep", "exit 0\n")
        # curl: --release downloads. The sha256 file says SHA unless BAD_SUM is set.
        script(self.bin / "curl", r'''
out=""; url=""
while [ $# -gt 0 ]; do case "$1" in -o) out="$2"; shift 2;; -*) shift;; *) url="$1"; shift;; esac; done
echo "curl $url" >> "$LOG"
case "$url" in
  *.sha256) if [ -n "$BAD_SUM" ]; then echo "deadbeef  pingmesh-linux-x86_64" > "$out"; else echo "$GOOD_SUM  pingmesh-linux-x86_64" > "$out"; fi ;;
  *) cp "$BIN_SRC" "$out" ;;
esac
''')

    def run_up(self, *args, **extra):
        env = self.env(BIN_SRC=str(self.binary), GOOD_SUM=SHA, **extra)
        return subprocess.run([BASH, str(DEPLOY / "upgrade-cluster.sh"), str(self.deploy), *args],
                              env=env, capture_output=True, text=True, timeout=60)

    def idx(self, needle, after=0):
        calls = self.calls()
        return next(i for i, c in enumerate(calls) if i >= after and needle in c)

    def test_controllers_are_upgraded_primary_first_then_the_probes_are_rolled_out_from_the_primary(self):
        r = self.run_up("--binary", str(self.binary))
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        i_fra = self.idx("scp"); i_ewr = self.idx("scp", i_fra + 1)
        self.assertIn("192.0.2.20", self.calls()[i_fra])  # the Primary (fra) first, though ewr sorts first
        self.assertIn("192.0.2.10", self.calls()[i_ewr])
        i_roll = self.idx("upgrade-agents")
        self.assertGreater(i_roll, i_ewr)  # Agents only after BOTH Controllers
        roll = self.calls()[i_roll]
        self.assertIn("ssh 192.0.2.20", roll)
        self.assertIn("runuser -u pingmesh", roll)
        self.assertIn("--config /etc/pingmesh/controller.toml", roll)
        self.assertIn("--jobs 4", roll)
        self.assertNotIn("--metro", roll)
        swap = self.calls()[self.idx("pingmesh.prev")]
        self.assertIn("mv -f /usr/local/bin/pingmesh.new /usr/local/bin/pingmesh", swap)
        self.assertIn("systemctl restart pingmesh-controller", swap)

    def test_the_new_binary_is_checked_on_the_vm_before_anything_is_replaced(self):
        r = self.run_up("--binary", str(self.binary), NEW_BROKEN="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("does not run on fra", r.stderr)
        self.assertFalse(any("pingmesh.prev" in c or "upgrade-agents" in c for c in self.calls()))

    def test_a_controller_that_does_not_come_back_gets_its_old_binary_back_and_stops_the_upgrade(self):
        r = self.run_up("--binary", str(self.binary), FAIL_API="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("stopped at fra", r.stderr)
        calls = self.calls()
        self.assertTrue(any("mv -f /usr/local/bin/pingmesh.prev /usr/local/bin/pingmesh" in c for c in calls))
        self.assertFalse(any("192.0.2.10" in c and c.startswith("scp") for c in calls), "ewr is left alone")
        self.assertFalse(any("upgrade-agents" in c for c in calls))
        self.assertEqual(
            sum("api/probes" in c for c in calls),
            900,
            "large partition migrations get the full 30-minute health-check window before rollback",
        )

    def test_a_controller_that_already_has_the_build_is_skipped_unless_forced(self):
        r = self.run_up("--binary", str(self.binary), "--controllers-only", CURRENT_SHA=SHA)
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertIn("already has this build", r.stdout)
        self.assertFalse(any(c.startswith("scp") for c in self.calls()))
        self.log.write_text("")
        r = self.run_up("--binary", str(self.binary), "--controllers-only", "--force", CURRENT_SHA=SHA)
        self.assertEqual(len([c for c in self.calls() if c.startswith("scp")]), 2)

    def test_release_download_is_verified_against_its_published_checksum(self):
        r = self.run_up("--release", "v0.3.0", "--controllers-only")
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        urls = [c for c in self.calls() if c.startswith("curl")]
        self.assertIn("https://github.com/asrvtr/pingmesh/releases/download/v0.3.0/pingmesh-linux-x86_64", urls[0])
        self.assertTrue(urls[1].endswith(".sha256"))
        self.log.write_text("")
        r = self.run_up("--release", "v0.3.0", BAD_SUM="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("does not match its published SHA-256", r.stderr)
        self.assertFalse(any(c.startswith(("ssh", "scp")) for c in self.calls()), "nothing is touched")

    def test_dry_run_changes_nothing(self):
        r = self.run_up("--binary", str(self.binary), "--dry-run")
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertFalse(any(c.startswith("scp") or "restart" in c or "upgrade-agents" in c for c in self.calls()))
        self.assertIn("dry run", r.stdout)

    def test_probes_only_and_a_single_metro_canary(self):
        r = self.run_up("--binary", str(self.binary), "--probes-only", "--metro", "nrt", CURRENT_SHA=SHA)
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertFalse(any(c.startswith("scp") for c in self.calls()))
        self.assertIn("--metro nrt", self.calls()[self.idx("upgrade-agents")])

    def test_rollback_rolls_back_only_the_probes_with_the_old_binary_and_clear_windows(self):
        r = self.run_up("--binary", str(self.binary), "--rollback")
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        calls = self.calls()
        self.assertFalse(
            any("systemctl restart pingmesh-controller" in c or "pingmesh.prev" in c for c in calls),
            f"rollback must not touch the Controllers: {calls}",
        )
        uploads = [c for c in calls if c.startswith("scp") and "pingmesh.rollback" in c]
        self.assertEqual(len(uploads), 1, calls)
        self.assertIn("192.0.2.20:/usr/local/bin/pingmesh.rollback", uploads[0])
        self.assertTrue(any("chmod 0755 /usr/local/bin/pingmesh.rollback" in c for c in calls), calls)
        roll = calls[self.idx("upgrade-agents")]
        self.assertIn("--binary /usr/local/bin/pingmesh.rollback", roll)
        self.assertIn("--rollback", roll)
        self.assertIn("--jobs 4", roll)
        self.assertIn("runuser -u pingmesh", roll)
        self.assertTrue(any("rm -f /usr/local/bin/pingmesh.rollback" in c for c in calls), calls)

    def test_rollback_dry_run_changes_nothing(self):
        r = self.run_up("--binary", str(self.binary), "--rollback", "--dry-run")
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertIn("would upload the older binary", r.stdout)
        self.assertFalse(
            any(c.startswith("scp") or "upgrade-agents" in c for c in self.calls()),
            self.calls(),
        )

    def test_rollback_refuses_controllers_only_and_cleans_up_a_failed_probe_rollback(self):
        r = self.run_up("--binary", str(self.binary), "--rollback", "--controllers-only")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("do not combine", r.stderr)
        self.assertFalse(any(c.startswith(("ssh", "scp")) for c in self.calls()))

        self.log.write_text("")
        r = self.run_up("--binary", str(self.binary), "--rollback", FAIL_ROLLOUT="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("Probe rollback stopped", r.stderr)
        self.assertTrue(
            any("rm -f /usr/local/bin/pingmesh.rollback" in c for c in self.calls()),
            "the uploaded rollback binary is removed even when the rollout fails",
        )

    def test_probes_only_refuses_until_every_controller_runs_the_build_being_rolled_out(self):
        r = self.run_up("--binary", str(self.binary), "--probes-only")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("is not running the build being rolled out", r.stderr)
        self.assertFalse(any("upgrade-agents" in c for c in self.calls()))

    def test_probe_rollout_accepts_an_explicit_job_limit_and_refuses_zero(self):
        r = self.run_up("--binary", str(self.binary), "--probes-only", "--jobs", "2", CURRENT_SHA=SHA)
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertIn("--jobs 2", self.calls()[self.idx("upgrade-agents")])
        self.log.write_text("")
        r = self.run_up("--binary", str(self.binary), "--probes-only", "--jobs", "0", CURRENT_SHA=SHA)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("--jobs must be at least 1", r.stderr)
        self.assertFalse(any("upgrade-agents" in c for c in self.calls()))

    def test_you_must_say_which_build_and_only_one(self):
        self.assertNotEqual(self.run_up().returncode, 0)
        r = self.run_up("--binary", str(self.binary), "--release", "v1.0.0")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("exactly one of", r.stderr)

    def test_controllers_that_were_never_installed_are_not_touched(self):
        (self.deploy / "controllers/ewr/installed").unlink()
        self.run_up("--binary", str(self.binary), "--controllers-only")
        self.assertFalse(any("192.0.2.10" in c for c in self.calls()))


class DiagnosePair(Sandbox):
    def setUp(self):
        super().setUp()
        d = self.deploy = self.tmp / "out"
        (d / "controllers/ewr").mkdir(parents=True)
        (d / "controllers/ewr/address").write_text("192.0.2.10\n")
        (d / "controllers/ewr/installed").write_text("")
        (d / "inventory.csv").write_text("metro,ipv4,ipv6\nitm,203.0.113.1,2001:db8::1\nsea,203.0.113.2,2001:db8::2\nsyd,203.0.113.3,\n")
        loader = importlib.machinery.SourceFileLoader("diagnose_pair", str(DEPLOY / "diagnose-pair"))
        spec = importlib.util.spec_from_loader("diagnose_pair", loader)
        self.mod = importlib.util.module_from_spec(spec)
        loader.exec_module(self.mod)
        self.runs = []

    def fake_run(self, cmd, input=None, **kw):
        self.runs.append((cmd, input))
        return subprocess.CompletedProcess(cmd, 0, stdout="  answered LATE ...: 0\n", stderr="")

    def diag(self, *args):
        import contextlib, io
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = self.mod.main([str(self.deploy), *args], run=self.fake_run)
        return code, out.getvalue()

    def test_both_directions_and_both_families_are_measured_from_the_controller(self):
        code, out = self.diag("itm", "sea", "--count", "30")
        self.assertEqual(code, 0, out)
        probes = [c[-1] for c, _ in self.runs]
        self.assertEqual(len(probes), 4)
        joined = "\n".join(probes)
        self.assertIn("root@203.0.113.1 python3 - 203.0.113.2 7070 30", joined)  # itm -> sea over IPv4
        self.assertIn("root@203.0.113.2 python3 - 2001:db8::1 7070 30", joined)  # sea -> itm over IPv6
        self.assertTrue(all("root@192.0.2.10" in c for c, _ in self.runs))  # always via the Controller
        self.assertTrue(all("-i /etc/pingmesh/id_ed25519" in c[-1] for c, _ in self.runs))
        self.assertTrue(all("def one(" in (i or "") for _, i in self.runs), "the probe script goes over stdin")
        for title in ("itm -> sea  IPv4", "sea -> itm  IPv6"):
            self.assertIn(title, out)

    def test_a_destination_without_ipv6_is_skipped_and_family_can_be_chosen(self):
        code, out = self.diag("itm", "syd", "--family", "both", "--count", "5")
        self.assertEqual(len(self.runs), 3)
        self.assertIn("syd has no IPv6 address, skipped", out)
        self.runs.clear()
        self.diag("itm", "sea", "--family", "6", "--count", "5")
        self.assertEqual(len(self.runs), 2)

    def test_unknown_metros_and_a_missing_controller_are_explained(self):
        code, out = self.diag("itm", "nope")
        self.assertEqual(code, 1)
        self.assertIn("nope is not in", out)
        (self.deploy / "controllers/ewr/installed").unlink()
        code, out = self.diag("itm", "sea")
        self.assertEqual(code, 1)
        self.assertIn("--via", out)
        self.assertEqual(self.runs, [])


class InstallMtr(DiagnosePair):
    def setUp(self):
        super().setUp()
        loader = importlib.machinery.SourceFileLoader("install_mtr", str(DEPLOY / "install-mtr"))
        spec = importlib.util.spec_from_loader("install_mtr", loader)
        self.im = importlib.util.module_from_spec(spec)
        loader.exec_module(self.im)

    def install(self, *args, run=None):
        import contextlib, io
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = self.im.main([str(self.deploy), *args], run=run or self.fake_run)
        return code, out.getvalue()

    def test_every_probe_gets_mtr_through_the_controller_and_a_repeat_is_harmless(self):
        code, out = self.install()
        self.assertEqual(code, 0, out)
        cmds = [c[-1] for c, _ in self.runs]
        self.assertEqual(len(cmds), 3)
        for addr in ("203.0.113.1", "203.0.113.2", "203.0.113.3"):
            self.assertTrue(any(f"root@{addr} " in c for c in cmds), addr)
        self.assertTrue(all("command -v mtr >/dev/null ||" in c and "mtr-tiny" in c for c in cmds))
        self.assertTrue(all(c_[0:1] == ["ssh"] and "root@192.0.2.10" in c_ for c_, _ in self.runs))

    def test_one_metro_can_be_chosen_and_a_failure_is_reported_for_that_metro(self):
        def failing(cmd, input=None, **kw):
            return subprocess.CompletedProcess(cmd, 100, stdout="", stderr="E: unable to locate package mtr-tiny")
        code, out = self.install("--metro", "sea", run=failing)
        self.assertEqual(code, 1)
        self.assertIn("FAIL sea", out)
        self.assertIn("unable to locate", out)
        self.assertNotIn("itm", out)

    def test_an_unknown_metro_is_refused_before_anything_runs(self):
        code, out = self.install("--metro", "nope")
        self.assertEqual(code, 1)
        self.assertEqual(self.runs, [])

    def test_mtr_installs_default_to_four_concurrent_ssh_sessions(self):
        (self.deploy / "inventory.csv").write_text(
            "metro,ipv4,ipv6\n" + "".join(f"m{i},203.0.113.{i},\n" for i in range(1, 7))
        )
        lock = threading.Lock()
        active = 0
        peak = 0

        def concurrent(cmd, input=None, **kw):
            nonlocal active, peak
            with lock:
                active += 1
                peak = max(peak, active)
            time.sleep(0.05)
            with lock:
                active -= 1
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        code, out = self.install(run=concurrent)
        self.assertEqual(code, 0, out)
        self.assertEqual(peak, 4)


if __name__ == "__main__":
    unittest.main()


class Update(UpgradeCluster):
    """deploy/update: build + upgrade-cluster + install-mtr, with the deploy directory remembered."""

    def setUp(self):
        super().setUp()
        (self.deploy / "inventory.csv").write_text("metro,address\nams,198.51.100.1\nsjc,198.51.100.2\n")
        script(self.bin / "python3", 'echo "install-mtr $*" >> "$LOG"\n')
        self.home = self.tmp / "home"
        self.home.mkdir()

    def run_update(self, *args, **extra):
        env = self.env(HOME=str(self.home), XDG_CONFIG_HOME=str(self.home / ".config"), **extra)
        return subprocess.run([BASH, str(DEPLOY / "update"), *args], env=env, capture_output=True, text=True, timeout=60)

    def test_one_command_upgrades_the_controllers_then_the_probes_then_installs_mtr(self):
        r = self.run_update(str(self.deploy), "--binary", str(self.binary))
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        i_scp = self.idx("scp"); i_roll = self.idx("upgrade-agents"); i_mtr = self.idx("install-mtr")
        self.assertLess(i_scp, i_roll)
        self.assertLess(i_roll, i_mtr)
        self.assertIn(str(self.deploy), self.calls()[i_mtr])
        self.assertIn("--jobs 4", self.calls()[i_roll])
        self.assertIn("--jobs 4", self.calls()[i_mtr])

    def test_the_deploy_directory_is_remembered_for_next_time(self):
        self.assertEqual(self.run_update(str(self.deploy), "--binary", str(self.binary)).returncode, 0)
        r = self.run_update("--binary", str(self.binary))  # no directory this time
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertIn(str(self.deploy), r.stdout)

    def test_without_a_remembered_directory_it_says_what_to_do(self):
        r = self.run_update("--binary", str(self.binary))
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("deploy/update ~/pingmesh-deploy", r.stderr)

    def test_options_reach_upgrade_cluster_and_a_dry_run_changes_nothing(self):
        r = self.run_update(str(self.deploy), "--binary", str(self.binary), "--dry-run")
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertFalse(any(c.startswith("scp") or "upgrade-agents" in c or "install-mtr" in c for c in self.calls()))
        self.assertFalse((self.home / ".config" / "pingmesh" / "deploy-dir").exists(), "a dry run remembers nothing")

    def test_a_canary_metro_goes_to_the_rollout_and_skip_mtr_leaves_mtr_out(self):
        r = self.run_update(str(self.deploy), "--binary", str(self.binary), "--metro", "ams", "--skip-mtr")
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertIn("--metro ams", self.calls()[self.idx("upgrade-agents")])
        self.assertFalse(any("install-mtr" in c for c in self.calls()))

    def test_an_explicit_job_limit_reaches_the_rollout_and_mtr_install(self):
        r = self.run_update(str(self.deploy), "--binary", str(self.binary), "--jobs", "2")
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertIn("--jobs 2", self.calls()[self.idx("upgrade-agents")])
        self.assertIn("--jobs 2", self.calls()[self.idx("install-mtr")])

    def test_a_failed_upgrade_stops_before_mtr(self):
        r = self.run_update(str(self.deploy), "--binary", str(self.binary), NEW_BROKEN="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertFalse(any("install-mtr" in c for c in self.calls()))


class UpdateFromACheckout(Sandbox):
    """deploy/update builds only from a checkout that has all of origin/main."""

    def setUp(self):
        super().setUp()
        self.origin = self.tmp / "origin.git"
        self.repo = self.tmp / "repo"
        self.git("init", "-q", "--bare", "-b", "main", str(self.origin))
        self.git("init", "-q", "-b", "main", str(self.repo))
        self.git("remote", "add", "origin", str(self.origin), cwd=self.repo)
        (self.repo / "deploy").mkdir()
        shutil.copy(DEPLOY / "update", self.repo / "deploy" / "update")
        script(self.repo / "deploy" / "upgrade-cluster.sh", 'echo "upgrade-cluster $*" >> "$LOG"\n')
        self.git("add", "-A", cwd=self.repo)
        self.commit("one")
        self.commit("two")
        self.git("push", "-q", "origin", "main", cwd=self.repo)
        self.deploy = self.tmp / "out"
        (self.deploy / "controllers").mkdir(parents=True)

    def git(self, *args, cwd=None):
        ident = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"]
        subprocess.run(["git", *ident, *args], cwd=cwd or self.tmp, env=self.env(), check=True, capture_output=True)

    def commit(self, message):
        self.git("commit", "-q", "--allow-empty", "-m", message, cwd=self.repo)

    def run_update(self, *args):
        cmd = [BASH, str(self.repo / "deploy" / "update"), str(self.deploy), "--skip-mtr", *args]
        return subprocess.run(cmd, env=self.env(), capture_output=True, text=True, timeout=60)

    def assertDeployed(self, r):
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertEqual(len(self.calls()), 1)
        self.assertNotIn("allow-stale", self.calls()[0])

    def test_a_checkout_behind_origin_main_is_refused_even_when_it_was_never_fetched(self):
        # Another clone pushes: this one's own origin/main does not know.
        other = self.tmp / "other"
        self.git("clone", "-q", str(self.origin), str(other))
        self.git("commit", "-q", "--allow-empty", "-m", "three", cwd=other)
        self.git("push", "-q", "origin", "main", cwd=other)
        r = self.run_update()
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("lacks 1 commits of origin/main", r.stderr)
        self.assertIn("pull --ff-only", r.stderr)
        self.assertEqual(self.calls(), [])

    def test_a_current_checkout_and_one_with_commits_of_its_own_are_deployed(self):
        self.assertDeployed(self.run_update())
        self.log.write_text("")
        self.commit("local work")
        self.assertDeployed(self.run_update())

    def test_a_stale_checkout_can_be_deployed_on_purpose_and_a_binary_needs_no_check(self):
        self.git("reset", "-q", "--hard", "HEAD~1", cwd=self.repo)
        self.assertNotEqual(self.run_update().returncode, 0)
        self.assertDeployed(self.run_update("--allow-stale"))
        self.log.write_text("")
        self.assertDeployed(self.run_update("--binary", "x"))

    def test_when_origin_cannot_be_reached_nothing_is_deployed(self):
        shutil.rmtree(self.origin)
        r = self.run_update()
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("cannot fetch origin/main", r.stderr)
        self.assertEqual(self.calls(), [])
