"""Tests for install-controller.sh and remote-setup-controller.sh with stubbed system commands.

These check the scripts' logic and ordering (what is copied, what is configured, that the
firewall is only enabled behind the safety timer, that secrets are cleaned up). They do not
install ClickHouse or touch a real VM: see README, "What is and is not verified".

Run:  python3 -m unittest discover -s deploy/tests -v
"""

import hashlib
import os
import re
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

DEPLOY = Path(__file__).resolve().parent.parent
BASH = shutil.which("bash")


def script(path, text):
    Path(path).write_text("#!/usr/bin/env bash\n" + text)
    Path(path).chmod(0o755)


# A test stand-in for clickhouse-extract-from-config: parses the config.d or
# users.d XML files under PINGMESH_ROOT and returns a dotted key, applying the
# remove="remove" merge attribute. Enough to exercise controller-clickhouse-tuning.sh
# without installing ClickHouse.
CLICKHOUSE_EXTRACT_STUB = r'''#!/usr/bin/env python3
import os, sys, xml.etree.ElementTree as ET

args = sys.argv[1:]
cfg = key = None
try_get = False
i = 0
while i < len(args):
    a = args[i]
    if a in ("--config-file", "-c"):
        cfg = args[i + 1]; i += 2
    elif a in ("--key", "-k"):
        key = args[i + 1]; i += 2
    elif a == "--try":
        try_get = True; i += 1
    else:
        i += 1
if not cfg or not key:
    sys.exit(2)

def merge(dst, src):
    for k, v in src.items():
        if k not in dst:
            dst[k] = v
        elif isinstance(dst[k], dict) and isinstance(v, dict):
            merge(dst[k], v)
        else:
            dst[k] = v

def parse(path):
    try:
        root = ET.parse(path).getroot()
    except Exception as e:
        print(f"config parse failed: {e}", file=sys.stderr)
        sys.exit(1)
    def node(el):
        children = list(el)
        if not children:
            return (el.text or "").strip()
        d = {}
        for c in children:
            if c.attrib.get("remove") is not None:
                d[c.tag] = None
                continue
            sub = node(c)
            if c.tag in d and isinstance(d[c.tag], dict) and isinstance(sub, dict):
                merge(d[c.tag], sub)
            else:
                d[c.tag] = sub
        for k in [k for k, v in d.items() if v is None]:
            del d[k]
        return d
    return node(root)

base = os.path.dirname(cfg)
ddir = os.path.join(base, "users.d" if cfg.endswith("users.xml") else "config.d")
if not os.path.isdir(ddir):
    print("no such config dir", file=sys.stderr)
    sys.exit(1)
merged = {}
for name in sorted(os.listdir(ddir)):
    if name.startswith(".") or not name.endswith(".xml"):
        continue
    part = parse(os.path.join(ddir, name))
    if isinstance(part, dict):
        merge(merged, part)

cur = merged
for part in key.split("."):
    if not isinstance(cur, dict) or part not in cur:
        if try_get:
            sys.exit(0)
        print(f"missing key {key}", file=sys.stderr)
        sys.exit(1)
    cur = cur[part]
if not isinstance(cur, str):
    if try_get:
        sys.exit(0)
    print(f"key {key} is not a leaf", file=sys.stderr)
    sys.exit(1)
print(cur)
'''


def extract_stub(bin_dir):
    path = Path(bin_dir) / "clickhouse-extract-from-config"
    path.write_text(CLICKHOUSE_EXTRACT_STUB)
    path.chmod(0o755)


class Sandbox(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.log = self.tmp / "calls.log"
        self.log.write_text("")

    def env(self, **extra):
        e = {"PATH": f"{self.bin}:{os.environ['PATH']}", "HOME": str(self.tmp), "LOG": str(self.log)}
        e.update(extra)
        return e

    def calls(self):
        return self.log.read_text().splitlines()


class RemoteSetup(Sandbox):
    """remote-setup-controller.sh against a scratch root, with the system commands stubbed."""

    def setUp(self):
        super().setUp()
        self.root = self.tmp / "root"
        self.stage = self.tmp / "stage"
        for d in (self.root / "etc/systemd/system", self.root / "usr/local/bin", self.stage):
            d.mkdir(parents=True)
        # What install-controller.sh copies up.
        script(self.stage / "pingmesh", 'if [ "$1 $2" = "agent version" ]; then echo "pingmesh 0.1.0"; exit 0; fi; exit 1\n')
        (self.stage / "id_ed25519").write_text("PRIVATE-KEY\n")
        (self.stage / "inventory.csv").write_text("metro,ipv4,ipv6\newr,203.0.113.5,\n")
        (self.stage / "controller.toml").write_text('[clickhouse]\npassword = "@CLICKHOUSE_PASSWORD@"\n')
        (self.stage / "controller.nft").write_text("add table inet pingmesh_controller\n")
        (self.stage / "pingmesh-controller.service").write_text("[Unit]\n")
        (self.stage / "pingmesh-controller-firewall.service").write_text("[Unit]\n")
        (self.stage / "controller-clickhouse-tuning.sh").write_text(
            (DEPLOY / "controller-clickhouse-tuning.sh").read_text()
        )
        # Stubs. `install` keeps its real behaviour but ignores -o/-g (no such users here).
        real_install = shutil.which("install")
        script(self.bin / "install", f'args=(); skip=0\nfor a in "$@"; do if [ $skip = 1 ]; then skip=0; continue; fi; '
               f'case "$a" in -o|-g) skip=1;; *) args+=("$a");; esac; done\nexec {real_install} "${{args[@]}}"\n')
        script(self.bin / "id", 'if [ "$1" = -u ]; then echo 0; exit 0; fi; [ -e "$STUB_USER_MADE" ]\n')
        script(self.bin / "useradd", 'echo "useradd $*" >> "$LOG"; touch "$STUB_USER_MADE"\n')
        script(self.bin / "chown", "exit 0\n")
        script(self.bin / "systemctl", 'echo "systemctl $*" >> "$LOG"\n')
        script(self.bin / "nft", 'echo "nft $*" >> "$LOG"\n')
        script(self.bin / "curl", r'''echo "curl $*" >> "$LOG"
case "$*" in
  *system.server_settings*)
    printf "max_server_memory_usage\t4294967296\nmax_concurrent_queries\t16\nbackground_pool_size\t4\nasync_insert_threads\t4\nuncompressed_cache_size\t268435456\nmark_cache_size\t268435456\nprimary_index_cache_size\t268435456\nasynchronous_metrics_update_period_s\t60\n"
    exit 0 ;;
  *system.settings*)
    printf "max_memory_usage\t2147483648\nmax_memory_usage_for_user\t4294967296\n"
    exit 0 ;;
  *system.merge_tree_settings*)
    printf "number_of_free_entries_in_pool_to_execute_mutation\t4\nnumber_of_free_entries_in_pool_to_execute_optimize_entire_partition\t4\n"
    exit 0 ;;
  *system.asynchronous_metrics*)
    printf "0\t8589934592\n"
    exit 0 ;;
esac
exit 0
''')
        script(self.bin / "journalctl", "exit 0\n")
        script(self.bin / "cloud-init", "exit 0\n")
        script(self.bin / "clickhouse-server", "exit 0\n")
        extract_stub(self.bin)
        script(self.bin / "apt-get", 'echo "apt-get $*" >> "$LOG"\n')

    def run_setup(self, **extra):
        env = self.env(PINGMESH_ROOT=str(self.root), PM_STAGE=str(self.stage),
                       STUB_USER_MADE=str(self.tmp / "user-made"), **extra)
        return subprocess.run([BASH, str(DEPLOY / "remote-setup-controller.sh")], env=env,
                              capture_output=True, text=True, timeout=60)

    def test_it_installs_everything_and_wires_the_password_through(self):
        r = self.run_setup()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        etc = self.root / "etc/pingmesh"
        pw = (etc / "clickhouse.password").read_text()
        self.assertRegex(pw, r"^[0-9a-f]{48}$")
        toml = (etc / "controller.toml").read_text()
        self.assertIn(f'password = "{pw}"', toml)
        self.assertNotIn("@CLICKHOUSE_PASSWORD@", toml)
        xml = (self.root / "etc/clickhouse-server/users.d/pingmesh.xml").read_text()
        self.assertIn(hashlib.sha256(pw.encode()).hexdigest(), xml)
        self.assertIn("<ip>127.0.0.1</ip>", xml)
        self.assertIn("127.0.0.1", (self.root / "etc/clickhouse-server/config.d/pingmesh-listen.xml").read_text())
        self.assertEqual((etc / "id_ed25519").read_text(), "PRIVATE-KEY\n")
        self.assertEqual(stat.S_IMODE((etc / "id_ed25519").stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE((etc / "clickhouse.password").stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE((etc / "controller.toml").stat().st_mode), 0o640)
        self.assertTrue((etc / "inventory.csv").exists())
        self.assertTrue((etc / "controller.nft").exists())
        self.assertTrue(os.access(self.root / "usr/local/bin/pingmesh", os.X_OK))
        self.assertFalse((self.root / "usr/local/bin/pingmesh.new").exists())
        self.assertTrue((self.root / "etc/systemd/system/pingmesh-controller.service").exists())

    def test_a_staged_logo_is_installed_and_named_in_the_web_section(self):
        (self.stage / "logo.svg").write_text("<svg/>")
        r = self.run_setup()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        etc = self.root / "etc/pingmesh"
        self.assertEqual((etc / "vultr-logo.svg").read_text(), "<svg/>")
        self.assertIn('[web]\nlogo_path = "/etc/pingmesh/vultr-logo.svg"', (etc / "controller.toml").read_text())
        self.assertEqual(self.run_setup().returncode, 0)  # a re-run does not add a second [web]
        self.assertEqual((etc / "controller.toml").read_text().count("[web]"), 1)

    def test_without_a_logo_the_config_has_no_web_section(self):
        self.assertEqual(self.run_setup().returncode, 0)
        self.assertNotIn("[web]", (self.root / "etc/pingmesh/controller.toml").read_text())

    def test_it_starts_the_controller_but_never_the_firewall(self):
        self.run_setup()
        calls = self.calls()
        self.assertIn("systemctl restart pingmesh-controller", calls)
        self.assertIn("systemctl restart clickhouse-server", calls)
        self.assertIn("systemctl daemon-reload", calls)
        self.assertFalse([c for c in calls if "firewall" in c and "systemctl" in c], calls)
        self.assertIn(f"nft -c -f {self.root}/etc/pingmesh/controller.nft", calls)  # syntax checked first
        self.assertFalse([c for c in calls if c.startswith("apt-get")], "ClickHouse was already installed")

    def test_a_second_run_changes_nothing_that_matters(self):
        self.run_setup()
        pw = (self.root / "etc/pingmesh/clickhouse.password").read_text()
        r = self.run_setup()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual((self.root / "etc/pingmesh/clickhouse.password").read_text(), pw)
        self.assertEqual(len([c for c in self.calls() if c.startswith("useradd")]), 1)

    def test_installs_clickhouse_from_its_repository_when_missing(self):
        (self.bin / "clickhouse-server").unlink()
        script(self.bin / "gpg", 'cat > /dev/null; echo "gpg $*" >> "$LOG"\n')
        # keep the real PATH out of the way for clickhouse-server so it is truly missing
        r = self.run_setup()
        self.assertEqual(r.returncode, 0, r.stderr)
        joined = "\n".join(self.calls())
        self.assertIn("packages.clickhouse.com/rpm/lts/repodata/repomd.xml.key", joined)
        self.assertIn("apt-get install -y -qq clickhouse-server clickhouse-client", joined)
        self.assertIn("packages.clickhouse.com/deb", (self.root / "etc/apt/sources.list.d/clickhouse.list").read_text())

    def test_clickhouse_is_given_an_explicit_memory_budget(self):
        r = self.run_setup()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        xml = (self.root / "etc/clickhouse-server/config.d/pingmesh-memory.xml").read_text()
        self.assertIn("<max_server_memory_usage>4294967296</max_server_memory_usage>", xml)
        self.assertTrue((self.root / "usr/local/sbin/pingmesh-controller-clickhouse-tuning").exists())

    def test_clickhouse_logging_retention_and_guardrails_are_installed(self):
        r = self.run_setup()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        cfg = self.root / "etc/clickhouse-server/config.d"
        logging = (cfg / "pingmesh-logging.xml").read_text()
        self.assertIn("<level>information</level>", logging)
        self.assertIn('<trace_log remove="remove"/>', logging)
        self.assertIn('<processors_profile_log remove="remove"/>', logging)
        self.assertIn("<asynchronous_metrics_update_period_s>60</asynchronous_metrics_update_period_s>", logging)
        self.assertIn("<ttl>event_date + INTERVAL 30 DAY DELETE</ttl>", logging)
        guardrails = (cfg / "pingmesh-guardrails.xml").read_text()
        self.assertIn("<max_concurrent_queries>16</max_concurrent_queries>", guardrails)
        self.assertIn("<background_pool_size>4</background_pool_size>", guardrails)
        self.assertIn("<async_insert_threads>4</async_insert_threads>", guardrails)
        self.assertIn("<number_of_free_entries_in_pool_to_execute_mutation>4</number_of_free_entries_in_pool_to_execute_mutation>", guardrails)
        self.assertIn("<number_of_free_entries_in_pool_to_execute_optimize_entire_partition>4</number_of_free_entries_in_pool_to_execute_optimize_entire_partition>", guardrails)
        self.assertIn("<uncompressed_cache_size>268435456</uncompressed_cache_size>", guardrails)
        self.assertIn("<mark_cache_size>268435456</mark_cache_size>", guardrails)
        self.assertIn("<primary_index_cache_size>268435456</primary_index_cache_size>", guardrails)
        limits = (self.root / "etc/clickhouse-server/users.d/pingmesh-limits.xml").read_text()
        self.assertIn("<max_memory_usage>2147483648</max_memory_usage>", limits)
        self.assertIn("<max_memory_usage_for_user>4294967296</max_memory_usage_for_user>", limits)
        # The deploy path must read back what ClickHouse actually applied.
        self.assertTrue(any("system.server_settings" in c for c in self.calls()), self.calls())
        self.assertTrue(any("system.settings" in c for c in self.calls()), self.calls())
        self.assertTrue(any("system.merge_tree_settings" in c for c in self.calls()), self.calls())

    def test_it_warns_when_clickhouse_sees_less_memory_than_the_budget(self):
        # `curl` answers the asynchronous_metrics query with a cgroup limit of
        # 618 MiB on a host with 8 GB: the shape of a Controller whose database
        # is quietly boxed in.
        script(self.bin / "curl", r'''echo "curl $*" >> "$LOG"
case "$*" in
  *system.server_settings*)
    printf "max_server_memory_usage\t4294967296\nmax_concurrent_queries\t16\nbackground_pool_size\t4\nasync_insert_threads\t4\nuncompressed_cache_size\t268435456\nmark_cache_size\t268435456\nprimary_index_cache_size\t268435456\nasynchronous_metrics_update_period_s\t60\n"
    exit 0 ;;
  *system.settings*)
    printf "max_memory_usage\t2147483648\nmax_memory_usage_for_user\t4294967296\n"
    exit 0 ;;
  *system.merge_tree_settings*)
    printf "number_of_free_entries_in_pool_to_execute_mutation\t4\nnumber_of_free_entries_in_pool_to_execute_optimize_entire_partition\t4\n"
    exit 0 ;;
  *asynchronous_metrics*)
    printf "647893581\t8589934592\n"; exit 0 ;;
esac
exit 0
''')
        r = self.run_setup()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertIn("ClickHouse can see only 617 MiB", r.stdout)
        self.assertIn("4096 MiB this Controller asks for", r.stdout)

    def test_it_is_quiet_when_clickhouse_sees_the_whole_vm(self):
        script(self.bin / "curl", r'''echo "curl $*" >> "$LOG"
case "$*" in
  *system.server_settings*)
    printf "max_server_memory_usage\t4294967296\nmax_concurrent_queries\t16\nbackground_pool_size\t4\nasync_insert_threads\t4\nuncompressed_cache_size\t268435456\nmark_cache_size\t268435456\nprimary_index_cache_size\t268435456\nasynchronous_metrics_update_period_s\t60\n"
    exit 0 ;;
  *system.settings*)
    printf "max_memory_usage\t2147483648\nmax_memory_usage_for_user\t4294967296\n"
    exit 0 ;;
  *system.merge_tree_settings*)
    printf "number_of_free_entries_in_pool_to_execute_mutation\t4\nnumber_of_free_entries_in_pool_to_execute_optimize_entire_partition\t4\n"
    exit 0 ;;
  *asynchronous_metrics*)
    printf "0\t8589934592\n"; exit 0 ;;
esac
exit 0
''')
        r = self.run_setup()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertNotIn("can see only", r.stdout)

    def test_a_binary_that_does_not_run_stops_the_install_before_anything_is_replaced(self):
        script(self.stage / "pingmesh", "exit 127\n")
        old = self.root / "usr/local/bin/pingmesh"
        old.write_text("old-binary")
        r = self.run_setup()
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("does not run on this VM", r.stderr)
        self.assertEqual(old.read_text(), "old-binary")
        self.assertNotIn("systemctl restart pingmesh-controller", self.calls())

    def test_rules_that_do_not_parse_stop_the_install_before_the_controller_restarts(self):
        script(self.bin / "nft", 'echo "nft $*" >> "$LOG"; exit 1\n')
        r = self.run_setup()
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("do not parse", r.stderr)
        self.assertNotIn("systemctl restart pingmesh-controller", self.calls())

    def test_a_controller_that_never_answers_fails_loudly(self):
        script(self.bin / "curl", r'''echo "curl $*" >> "$LOG"
case "$*" in
  *8080*) exit 7 ;;
  *system.server_settings*)
    printf "max_server_memory_usage\t4294967296\nmax_concurrent_queries\t16\nbackground_pool_size\t4\nasync_insert_threads\t4\nuncompressed_cache_size\t268435456\nmark_cache_size\t268435456\nprimary_index_cache_size\t268435456\nasynchronous_metrics_update_period_s\t60\n"
    exit 0 ;;
  *system.settings*)
    printf "max_memory_usage\t2147483648\nmax_memory_usage_for_user\t4294967296\n"
    exit 0 ;;
  *system.merge_tree_settings*)
    printf "number_of_free_entries_in_pool_to_execute_mutation\t4\nnumber_of_free_entries_in_pool_to_execute_optimize_entire_partition\t4\n"
    exit 0 ;;
esac
exit 0
''')
        script(self.bin / "sleep", "exit 0\n")
        r = self.run_setup()
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("did not answer on :8080", r.stderr)


class InstallController(Sandbox):
    """install-controller.sh with ssh and scp replaced by recorders."""

    def setUp(self):
        super().setUp()
        d = self.deploy = self.tmp / "out"
        (d / "keys").mkdir(parents=True)
        (d / "controllers/ewr").mkdir(parents=True)
        (d / "keys/id_ed25519").write_text("PRIVATE\n")
        (d / "inventory.csv").write_text("metro,ipv4,ipv6\newr,203.0.113.5,\n")
        (d / "controllers/ewr/controller.toml").write_text("primary = true\n")
        (d / "controllers/ewr/controller.nft").write_text("x\n")
        (d / "controllers/ewr/address").write_text("192.0.2.10\n")
        self.binary = self.tmp / "pingmesh"
        script(self.binary, "exit 0\n")
        # ssh: records the remote command; `mktemp -d` returns a stage dir; `bash -s` saves stdin.
        script(self.bin / "ssh", r'''
cmd=""
while [ $# -gt 0 ]; do
  case "$1" in -o|-i) shift 2;; root@*) shift; cmd="$*"; break;; *) shift;; esac
done
echo "ssh $cmd" >> "$LOG"
case "$cmd" in
  mktemp*) echo /root/pingmesh-stage.TEST ;;
  *"bash -s"*) cat > "$SETUP_STDIN" ;;
  *"stop pingmesh-firewall-rollback.timer && echo ok"*) [ "${LOCKED_OUT:-0}" = 1 ] && exit 255; echo ok ;;
esac
exit 0
''')
        script(self.bin / "scp", 'while [ $# -gt 0 ]; do case "$1" in -o|-i) shift 2;; -q) shift;; *) break;; esac; done\n'
               'echo "scp $*" >> "$LOG"\n')
        script(self.bin / "sleep", "exit 0\n")
        self.setup_stdin = self.tmp / "setup-stdin"

    def run_install(self, *args, **extra):
        env = self.env(SETUP_STDIN=str(self.setup_stdin), **extra)
        return subprocess.run([BASH, str(DEPLOY / "install-controller.sh"), str(self.deploy), "ewr",
                               "--binary", str(self.binary), *args],
                              env=env, capture_output=True, text=True, timeout=60)

    def test_a_full_install_copies_runs_setup_then_enables_the_firewall_behind_a_timer(self):
        r = self.run_install()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        calls = self.calls()
        scp = next(c for c in calls if c.startswith("scp"))
        for name in ("pingmesh", "id_ed25519", "inventory.csv", "controller.toml", "controller.nft",
                     "pingmesh-controller.service", "pingmesh-controller-firewall.service",
                     "controller-clickhouse-tuning.sh"):
            self.assertIn(name, scp)
        self.assertIn("root@192.0.2.10:/root/pingmesh-stage.TEST/", scp)
        self.assertEqual(self.setup_stdin.read_text(), (DEPLOY / "remote-setup-controller.sh").read_text())
        i_setup = next(i for i, c in enumerate(calls) if "bash -s" in c)
        i_timer = next(i for i, c in enumerate(calls) if "systemd-run" in c and "--on-active=150" in c)
        i_enable = next(i for i, c in enumerate(calls) if "enable pingmesh-controller-firewall" in c)
        i_cancel = next(i for i, c in enumerate(calls) if "stop pingmesh-firewall-rollback.timer && echo ok" in c)
        self.assertLess(i_setup, i_timer)
        self.assertLess(i_timer, i_enable)  # the safety timer is armed BEFORE the firewall comes on
        self.assertLess(i_enable, i_cancel)  # and cancelled only after a fresh login worked
        self.assertIn("PM_STAGE=/root/pingmesh-stage.TEST", next(c for c in calls if "bash -s" in c))
        self.assertTrue((self.deploy / "controllers/ewr/installed").exists(), "marks the Controller as installed")
        self.assertTrue(any("rm -rf /root/pingmesh-stage.TEST" in c for c in calls), "the stage (it holds the private key) is removed")

    def test_logo_option_copies_the_image_into_the_stage(self):
        logo = self.tmp / "logo.svg"
        logo.write_text("<svg xmlns='http://www.w3.org/2000/svg'/>")
        r = self.run_install("--logo", str(logo))
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertTrue(any(c.startswith("scp") and "logo.svg" in c and "pingmesh-stage.TEST/logo.svg" in c
                            for c in self.calls()))

    def test_the_repos_logo_is_used_by_default_and_no_logo_turns_it_off(self):
        assets = DEPLOY / "assets"
        made = not (assets / "vultr-logo.svg").exists()
        assets.mkdir(exist_ok=True)
        logo = assets / "vultr-logo.svg"
        if made:
            logo.write_text("<svg xmlns='http://www.w3.org/2000/svg'/>")
            self.addCleanup(logo.unlink)
        r = self.run_install()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertTrue(any(c.startswith("scp") and "pingmesh-stage.TEST/logo.svg" in c for c in self.calls()))
        self.log.write_text("")
        r = self.run_install("--no-logo")
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertFalse(any("logo.svg" in c for c in self.calls()))

    def test_logo_that_is_really_a_web_page_is_rejected_before_anything_is_copied(self):
        logo = self.tmp / "logo.svg"
        logo.write_text("<!DOCTYPE html><html>Just a moment...</html>")
        r = self.run_install("--logo", str(logo))
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("web page", r.stderr)
        self.assertFalse(any(c.startswith("scp") for c in self.calls()))

    def test_a_rerun_reloads_the_rules_because_the_unit_is_already_active(self):
        r = self.run_install()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        enable = next(c for c in self.calls() if "enable pingmesh-controller-firewall" in c)
        self.assertIn("start pingmesh-controller-firewall", enable)
        self.assertIn("nft -f /etc/pingmesh/controller.nft", enable)  # what makes new --admin-cidr take effect

    def test_the_stage_with_the_private_key_is_removed_even_when_setup_fails(self):
        script(self.bin / "ssh", (self.bin / "ssh").read_text().split("\n", 1)[1].replace(
            '*"bash -s"*) cat > "$SETUP_STDIN" ;;', '*"bash -s"*) cat > "$SETUP_STDIN"; exit 1 ;;'))
        r = self.run_install()
        self.assertNotEqual(r.returncode, 0)
        self.assertTrue(any("rm -rf /root/pingmesh-stage.TEST" in c for c in self.calls()))
        self.assertFalse(any("systemd-run" in c for c in self.calls()), "no firewall after a failed setup")

    def test_if_you_cannot_log_back_in_it_says_so_and_leaves_the_timer_running(self):
        r = self.run_install(LOCKED_OUT="1")
        self.assertEqual(r.returncode, 1)
        self.assertIn("--admin-cidr", r.stderr)
        self.assertIn("removes the rules in about 2 minutes", r.stderr)

    def test_no_firewall_option_skips_it(self):
        r = self.run_install("--no-firewall")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse(any("firewall" in c and "ssh" in c for c in self.calls()))
        self.assertIn("NOT protected", r.stdout)

    def test_inventory_only_copies_just_the_inventory(self):
        r = self.run_install("--inventory-only")
        self.assertEqual(r.returncode, 0, r.stderr)
        scp = [c for c in self.calls() if c.startswith("scp")]
        self.assertEqual(len(scp), 1)
        self.assertIn("inventory.csv", scp[0])
        self.assertIn("/etc/pingmesh/inventory.csv.new", scp[0])
        self.assertFalse(any("bash -s" in c for c in self.calls()))

    def test_missing_inputs_are_explained_before_anything_is_copied(self):
        (self.deploy / "keys/id_ed25519").unlink()
        r = self.run_install()
        self.assertEqual(r.returncode, 1)
        self.assertIn("keygen", r.stderr)
        self.assertFalse([c for c in self.calls() if c.startswith("scp")])
        (self.deploy / "keys/id_ed25519").write_text("x")
        self.binary.unlink()
        r = self.run_install()
        self.assertIn("deploy/build-release.sh", r.stderr)
        r = subprocess.run([BASH, str(DEPLOY / "install-controller.sh"), str(self.deploy), "nope"],
                           env=self.env(), capture_output=True, text=True)
        self.assertEqual(r.returncode, 1)
        self.assertIn("pingmesh-vultr controllers", r.stderr)


if __name__ == "__main__":
    unittest.main()
