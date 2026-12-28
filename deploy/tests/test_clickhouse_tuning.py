"""Tests for deploy/controller-clickhouse-tuning.sh with stubbed ClickHouse commands.

Run:  python3 -m unittest discover -s deploy/tests -v
"""

import subprocess
import unittest
from pathlib import Path

from test_installers import BASH, DEPLOY, Sandbox, extract_stub, script

SCRIPT = DEPLOY / "controller-clickhouse-tuning.sh"

EXPECTED_SERVER = {
    "max_server_memory_usage": "4294967296",
    "max_concurrent_queries": "16",
    "background_pool_size": "4",
    "async_insert_threads": "4",
    "uncompressed_cache_size": "268435456",
    "mark_cache_size": "268435456",
    "primary_index_cache_size": "268435456",
    "asynchronous_metrics_update_period_s": "60",
}

EXPECTED_USER = {
    "max_memory_usage": "2147483648",
    "max_memory_usage_for_user": "4294967296",
}

EXPECTED_MERGE_TREE = {
    "number_of_free_entries_in_pool_to_execute_mutation": "4",
    "number_of_free_entries_in_pool_to_execute_optimize_entire_partition": "4",
}


class TuningSandbox(Sandbox):
    def setUp(self):
        super().setUp()
        self.root = self.tmp / "root"
        self.config_d = self.root / "etc/clickhouse-server/config.d"
        self.users_d = self.root / "etc/clickhouse-server/users.d"
        self.backups = self.root / "etc/clickhouse-server/pingmesh-config-backup"
        extract_stub(self.bin)
        script(self.bin / "id", 'if [ "${1:-}" = -u ]; then echo "${STUB_UID:-0}"; exit 0; fi\nexit 1\n')
        script(self.bin / "systemctl", 'echo "systemctl $*" >> "$LOG"\n')
        script(self.bin / "sleep", "exit 0\n")
        script(self.bin / "curl", r'''echo "curl $*" >> "$LOG"
case "$*" in
  *"/ping"*) exit 0 ;;
  *system.server_settings*)
    printf 'max_server_memory_usage\t%s\n' "${EFF_MAX_SERVER_MEMORY:-4294967296}"
    printf 'max_concurrent_queries\t%s\n' "${EFF_MAX_CONCURRENT_QUERIES:-16}"
    printf 'background_pool_size\t%s\n' "${EFF_BACKGROUND_POOL_SIZE:-4}"
    printf 'async_insert_threads\t%s\n' "${EFF_ASYNC_INSERT_THREADS:-4}"
    printf 'uncompressed_cache_size\t%s\n' "${EFF_UNCOMPRESSED_CACHE_SIZE:-268435456}"
    printf 'mark_cache_size\t%s\n' "${EFF_MARK_CACHE_SIZE:-268435456}"
    printf 'primary_index_cache_size\t%s\n' "${EFF_PRIMARY_INDEX_CACHE_SIZE:-268435456}"
    printf 'asynchronous_metrics_update_period_s\t%s\n' "${EFF_ASYNC_METRICS_PERIOD_S:-60}"
    exit 0 ;;
  *system.settings*)
    printf 'max_memory_usage\t%s\n' "${EFF_MAX_MEMORY_USAGE:-2147483648}"
    printf 'max_memory_usage_for_user\t%s\n' "${EFF_MAX_MEMORY_USAGE_FOR_USER:-4294967296}"
    exit 0 ;;
  *system.merge_tree_settings*)
    printf 'number_of_free_entries_in_pool_to_execute_mutation\t%s\n' "${EFF_MERGE_TREE_MUTATION:-4}"
    printf 'number_of_free_entries_in_pool_to_execute_optimize_entire_partition\t%s\n' "${EFF_MERGE_TREE_OPTIMIZE_ENTIRE_PARTITION:-4}"
    exit 0 ;;
esac
exit 0
''')

    def run_tuning(self, *args, **extra):
        env = self.env(PINGMESH_ROOT=str(self.root), **extra)
        return subprocess.run([BASH, str(SCRIPT), *args], env=env,
                              capture_output=True, text=True, timeout=60)

    def restarts(self):
        return [c for c in self.calls() if c.startswith("systemctl restart clickhouse-server")]


class Apply(TuningSandbox):
    def test_apply_installs_and_verifies_all_config_files(self):
        r = self.run_tuning()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        self.assertIn("<max_server_memory_usage>4294967296</max_server_memory_usage>",
                      (self.config_d / "pingmesh-memory.xml").read_text())
        logging = (self.config_d / "pingmesh-logging.xml").read_text()
        self.assertIn("<level>information</level>", logging)
        self.assertIn("<trace_log remove=\"remove\"/>", logging)
        self.assertIn("<processors_profile_log remove=\"remove\"/>", logging)
        self.assertIn("<ttl>event_date + INTERVAL 30 DAY DELETE</ttl>", logging)
        self.assertIn("<ttl>event_date + INTERVAL 7 DAY DELETE</ttl>", logging)
        self.assertIn("<asynchronous_metrics_update_period_s>60</asynchronous_metrics_update_period_s>", logging)
        guardrails = (self.config_d / "pingmesh-guardrails.xml").read_text()
        for key, value in EXPECTED_SERVER.items():
            if key in ("max_server_memory_usage", "asynchronous_metrics_update_period_s"):
                continue
            self.assertIn(f"<{key}>{value}</{key}>", guardrails)
        self.assertIn("<merge_tree>", guardrails)
        for key, value in EXPECTED_MERGE_TREE.items():
            self.assertIn(f"<{key}>{value}</{key}>", guardrails)
        limits = (self.users_d / "pingmesh-limits.xml").read_text()
        for key, value in EXPECTED_USER.items():
            self.assertIn(f"<{key}>{value}</{key}>", limits)
        self.assertEqual(len(self.restarts()), 1)
        self.assertTrue(any("system.server_settings" in c for c in self.calls()), self.calls())
        self.assertTrue(any("system.settings" in c for c in self.calls()), self.calls())
        self.assertTrue(any("system.merge_tree_settings" in c for c in self.calls()), self.calls())
        self.assertEqual(self.run_tuning("--check").returncode, 0)

    def test_background_pool_guardrails_satisfy_merge_tree_startup_sanity(self):
        # ClickHouse refuses to start when these free-entry thresholds exceed
        # background_pool_size * background_merges_mutations_concurrency_ratio
        # (stock ratio 2). The stock defaults are 20 and 25, above 4 * 2 = 8.
        self.assertEqual(self.run_tuning().returncode, 0)
        import xml.etree.ElementTree as ET
        root = ET.parse(self.config_d / "pingmesh-guardrails.xml").getroot()
        pool = int(root.findtext("background_pool_size"))
        slots = pool * 2
        merge_tree = root.find("merge_tree")
        self.assertIsNotNone(merge_tree)
        for key in EXPECTED_MERGE_TREE:
            value = int(merge_tree.findtext(key))
            self.assertGreater(value, 0)
            self.assertLessEqual(value, slots, f"{key} exceeds background pool slots {slots}")

    def test_a_second_apply_is_idempotent_and_does_not_restart_clickhouse(self):
        self.assertEqual(self.run_tuning().returncode, 0)
        before = {f.name: f.read_text() for f in list(self.config_d.glob("*.xml")) + list(self.users_d.glob("*.xml"))}
        r = self.run_tuning()
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        after = {f.name: f.read_text() for f in list(self.config_d.glob("*.xml")) + list(self.users_d.glob("*.xml"))}
        self.assertEqual(before, after)
        self.assertEqual(len(self.restarts()), 1)
        self.assertFalse(self.backups.exists())

    def test_check_reports_config_drift_without_changing_anything(self):
        self.assertEqual(self.run_tuning().returncode, 0)
        self.log.write_text("")
        path = self.config_d / "pingmesh-guardrails.xml"
        good = path.read_text()
        path.write_text(good + "<!-- drift -->\n")
        r = self.run_tuning("--check")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("differs", r.stderr)
        self.assertEqual(path.read_text(), good + "<!-- drift -->\n")
        self.assertEqual(self.restarts(), [])
        path.write_text(good)
        self.assertEqual(self.run_tuning("--check").returncode, 0)

    def test_check_reports_an_effective_value_that_does_not_match(self):
        self.assertEqual(self.run_tuning().returncode, 0)
        r = self.run_tuning("--check", EFF_MAX_SERVER_MEMORY="6442450944")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("effective max_server_memory_usage", r.stderr)

    def test_check_reports_an_effective_merge_tree_value_that_does_not_match(self):
        self.assertEqual(self.run_tuning().returncode, 0)
        r = self.run_tuning("--check", EFF_MERGE_TREE_MUTATION="20")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("effective number_of_free_entries_in_pool_to_execute_mutation", r.stderr)

    def test_failed_config_validation_restores_the_previous_config_and_does_not_restart(self):
        self.config_d.mkdir(parents=True)
        old_memory = "<clickhouse><!-- old --></clickhouse>\n"
        (self.config_d / "pingmesh-memory.xml").write_text(old_memory)
        script(self.bin / "clickhouse-extract-from-config", "exit 1\n")
        r = self.run_tuning()
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("failed validation", r.stderr)
        self.assertEqual((self.config_d / "pingmesh-memory.xml").read_text(), old_memory)
        self.assertFalse((self.config_d / "pingmesh-logging.xml").exists())
        self.assertFalse((self.config_d / "pingmesh-guardrails.xml").exists())
        self.assertFalse((self.users_d / "pingmesh-limits.xml").exists())
        self.assertEqual(self.restarts(), [])
        self.assertTrue(list(self.backups.glob("*/config.d/pingmesh-memory.xml")),
                        "the old config was backed up before being replaced")

    def test_effective_settings_mismatch_after_restart_rolls_back(self):
        self.config_d.mkdir(parents=True)
        old_memory = "<clickhouse><!-- old --></clickhouse>\n"
        (self.config_d / "pingmesh-memory.xml").write_text(old_memory)
        r = self.run_tuning(EFF_MAX_SERVER_MEMORY="6442450944")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("effective settings did not match", r.stderr)
        self.assertEqual((self.config_d / "pingmesh-memory.xml").read_text(), old_memory)
        self.assertFalse((self.config_d / "pingmesh-logging.xml").exists())
        self.assertEqual(len(self.restarts()), 2, "one restart to try the config, one to restore the old one")

    def test_restart_failure_restores_the_previous_config_and_restarts_on_it(self):
        self.config_d.mkdir(parents=True)
        old_memory = "<clickhouse><!-- old --></clickhouse>\n"
        (self.config_d / "pingmesh-memory.xml").write_text(old_memory)
        script(self.bin / "systemctl", r'''echo "systemctl $*" >> "$LOG"
if [ "$1 $2" = "restart clickhouse-server" ] && [ -f "$LOG.fail-once" ]; then
  rm -f "$LOG.fail-once"
  exit 1
fi
exit 0
''')
        (self.log.parent / "calls.log.fail-once").write_text("1")
        r = self.run_tuning()
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("clickhouse-server failed to restart", r.stderr)
        self.assertEqual((self.config_d / "pingmesh-memory.xml").read_text(), old_memory)
        self.assertFalse((self.config_d / "pingmesh-logging.xml").exists())
        self.assertFalse((self.config_d / "pingmesh-guardrails.xml").exists())
        self.assertFalse((self.users_d / "pingmesh-limits.xml").exists())
        self.assertEqual(len(self.restarts()), 2,
                         "one failed restart to try the config, one to restore the old one")

    def test_it_requires_root_and_rejects_unknown_arguments(self):
        r = self.run_tuning(STUB_UID="1000")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("must run as root", r.stderr)
        self.assertFalse(self.config_d.exists())
        r = self.run_tuning("--bogus")
        self.assertEqual(r.returncode, 2)
        self.assertIn("usage", r.stderr)


if __name__ == "__main__":
    unittest.main()
