"""Tests for deploy/pingmesh-vultr against a fake Vultr API on localhost.

Run:  python3 -m unittest discover -s deploy/tests -v

The regions, plans and OS fixtures are trimmed copies of the live public API
(GET /regions, /plans, /os). The instance and ssh-key endpoints are a fake:
their shapes follow Vultr's documented API but have not been checked against a
live account (see README, "What is and is not verified").
"""

import importlib.machinery
import importlib.util
import io
import subprocess
import json
import os
import re
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

HERE = Path(__file__).resolve().parent
FIX = HERE / "fixtures"


def load_tool():
    path = str(HERE.parent / "pingmesh-vultr")
    loader = importlib.machinery.SourceFileLoader("pingmesh_vultr", path)
    spec = importlib.util.spec_from_loader("pingmesh_vultr", loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


tool = load_tool()


class FakeVultr:
    """In-memory Vultr: public listings from fixtures; keys and instances are mutable."""

    KEY = "test-key"

    def __init__(self):
        self.regions = json.loads((FIX / "regions.json").read_text())["regions"]
        self.plans = json.loads((FIX / "plans.json").read_text())["plans"]
        self.os = json.loads((FIX / "os.json").read_text())["os"]
        self.instances = {}
        self.ssh_keys = {}
        self.calls = []  # (method, path, body)
        self.next_id = 1
        self.fail_create = set()  # regions whose create returns 400
        self.polls_until_active = 1
        self.never_active = set()  # regions whose VMs stay in "pending" forever
        self.require_auth = True
        self.page_size = None  # force paging when set
        self.ignore_tag_filter = False  # a server that returns every instance, whatever the tag

    def handler(fake):
        class H(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def _send(self, code, obj):
                data = json.dumps(obj).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def _route(self, method):
                u = urlparse(self.path)
                q = {k: v[0] for k, v in parse_qs(u.query).items()}
                path = u.path.removeprefix("/v2")
                n = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(n)) if n else None
                fake.calls.append((method, path, body))
                public = path in ("/regions", "/plans", "/os")
                if not public and fake.require_auth:
                    if self.headers.get("Authorization") != f"Bearer {fake.KEY}":
                        return self._send(401, {"error": "Invalid API token.", "status": 401})
                if method == "GET" and path == "/regions":
                    return self._list("regions", fake.regions, q)
                if method == "GET" and path == "/plans":
                    return self._list("plans", fake.plans, q)
                if method == "GET" and path == "/os":
                    return self._list("os", fake.os, q)
                if method == "GET" and path == "/ssh-keys":
                    return self._list("ssh_keys", list(fake.ssh_keys.values()), q)
                if method == "POST" and path == "/ssh-keys":
                    k = {"id": f"key-{len(fake.ssh_keys) + 1}", **body}
                    fake.ssh_keys[k["id"]] = k
                    return self._send(201, {"ssh_key": k})
                if method == "GET" and path == "/instances":
                    items = [i for i in fake.instances.values() if fake.ignore_tag_filter or q.get("tag") in i["tags"]]
                    for i in items:
                        fake.tick(i)
                    return self._list("instances", items, q)
                if method == "POST" and path == "/instances":
                    if body["region"] in fake.fail_create:
                        return self._send(400, {"error": "Invalid region", "status": 400})
                    i = fake.new_instance(body)
                    return self._send(202, {"instance": i})
                m = re.fullmatch(r"/instances/([^/]+)", path)
                if method == "DELETE" and m:
                    fake.instances.pop(m.group(1), None)
                    self.send_response(204)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                self._send(404, {"error": "not found", "status": 404})

            def _list(self, field, items, q):
                size = fake.page_size or int(q.get("per_page", 100))
                start = int(q.get("cursor", 0))
                page = items[start : start + size]
                nxt = str(start + size) if start + size < len(items) else ""
                self._send(200, {field: page, "meta": {"total": len(items), "links": {"next": nxt, "prev": ""}}})

            def do_GET(self):
                self._route("GET")

            def do_POST(self):
                self._route("POST")

            def do_DELETE(self):
                self._route("DELETE")

        return H

    def new_instance(self, body):
        n = self.next_id
        self.next_id += 1
        i = {
            "id": f"inst-{n}",
            "region": body["region"],
            "plan": body["plan"],
            "label": body["label"],
            "tags": body["tags"],
            "os_id": body["os_id"],
            "status": "pending",
            "power_status": "stopped",
            "main_ip": "0.0.0.0",
            "v6_main_ip": "",
            "_polls": 0,
            "_body": body,
        }
        self.instances[i["id"]] = i
        return i

    def tick(self, i):
        i["_polls"] += 1
        if i["region"] in self.never_active:
            return
        if i["_polls"] >= self.polls_until_active:
            n = int(i["id"].split("-")[1])
            i.update(status="active", power_status="running", main_ip=f"203.0.113.{n}",
                     v6_main_ip=f"2001:db8::{n}")

    def creates(self):
        return [b for m, p, b in self.calls if m == "POST" and p == "/instances"]


class TtyOut(io.StringIO):
    """A stdout that looks like a UTF-8 terminal."""

    encoding = "utf-8"

    def isatty(self):
        return True


class Base(unittest.TestCase):
    def setUp(self):
        self.fake = FakeVultr()
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), self.fake.handler())
        threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True).start()
        self.addCleanup(self.server.shutdown)
        self.addCleanup(self.server.server_close)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.out = os.path.join(self.tmp.name, "out")
        self.url = f"http://127.0.0.1:{self.server.server_port}/v2"
        self.pub = self.write_key("a", "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIControllerKey pingmesh-controller")
        self.admin = self.write_key("b", "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOperatorKey me@laptop")

    def write_key(self, name, text):
        p = os.path.join(self.tmp.name, name + ".pub")
        Path(p).write_text(text + "\n")
        return p

    def run_tool(self, *argv, key="test-key", stdin="", tty_out=False, push_rc=None):
        """`push_rc`: {metro: exit code} for the inventory push to that Controller (default 0)."""
        self.pushes = []

        def fake_run(cmd, *a, **kw):
            self.pushes.append(cmd)
            return subprocess.CompletedProcess(cmd, (push_rc or {}).get(cmd[2], 0))

        out, err = (TtyOut() if tty_out else io.StringIO()), io.StringIO()
        stdin_f = io.StringIO(stdin)
        stdin_f.isatty = lambda: bool(stdin)
        env = {"VULTR_API_KEY": key} if key else {}
        import contextlib

        with contextlib.redirect_stderr(err):
            code = tool.main(
                [argv[0], "--api-url", self.url, "--out", self.out, *argv[1:]],
                env=env, stdin=stdin_f, stdout=out, sleep=lambda s: None, run=fake_run,
            )
        return code, out.getvalue(), err.getvalue()

    def probe_args(self, *extra):
        return ["up", "--controller-key", self.pub, "--admin-key", self.admin, "--yes", *extra]

    def inventory(self):
        return tool.read_inventory(os.path.join(self.out, "inventory.csv"))[1]


class PlanSelection(unittest.TestCase):
    """Against the real plan list: the same rule as the Controller's own adapter."""

    @classmethod
    def setUpClass(cls):
        cls.plans = json.loads((FIX / "plans.json").read_text())["plans"]

    def test_cheapest_shared_ipv4_plan_wins_and_never_ipv6_only_or_free(self):
        p = tool.choose_plan(self.plans, "ewr")
        self.assertEqual(p["id"], "vc2-1c-0.5gb")  # $3.5; the $2.5 -v6 plan is IPv6-only
        for region in ("sea", "fra", "mia"):  # the free plan is offered here, and is never picked
            self.assertNotIn("free", tool.choose_plan(self.plans, region)["id"])

    def test_every_public_region_but_milan_gets_a_shared_plan(self):
        # Milan (mxp) offers only optimised plans in the captured data, so the rule finds none.
        regions = json.loads((FIX / "regions.json").read_text())["regions"]
        without = []
        for r in regions:
            p = tool.choose_plan(self.plans, r["id"])
            if p is None:
                without.append(r["id"])
                continue
            self.assertIn(p["type"], tool.SHARED_CPU_TYPES)
            self.assertIn(r["id"], p["locations"])
        self.assertEqual(without, ["mxp"])

    def test_the_regional_price_is_used(self):
        sao = next(p for p in self.plans if p["id"] == "vc2-1c-1gb")
        self.assertEqual(tool.plan_price(sao, "sao"), 7.5)  # priced higher there
        self.assertEqual(tool.plan_price(sao, "ewr"), 5.0)

    def test_a_pin_overrides_and_a_bad_pin_is_refused(self):
        self.assertEqual(tool.choose_plan(self.plans, "ewr", "vc2-1c-2gb")["id"], "vc2-1c-2gb")
        with self.assertRaises(tool.Fatal):
            tool.choose_plan(self.plans, "ewr", "vc2-1c-0.5gb-v6")
        with self.assertRaises(tool.Fatal):
            tool.choose_plan(self.plans, "ewr", "no-such-plan")
        not_in_hnl = next(p for p in self.plans if "hnl" not in p["locations"] and p["type"] == "vc2")
        with self.assertRaises(tool.Fatal):  # a real plan, but not offered in that Metro
            tool.choose_plan(self.plans, "hnl", not_in_hnl["id"])
        # a Metro with no shared plan can still get a Probe by pinning one of its other plans
        voc = tool.choose_plan(self.plans, "mxp", "voc-c-1c-2gb-25s-amd")
        self.assertEqual(voc["type"], "voc")

    def test_controller_plan_meets_the_minimum(self):
        p = tool.choose_plan(self.plans, "ewr", None, tool.CONTROLLER_MIN_VCPU, tool.CONTROLLER_MIN_RAM_MB)
        self.assertGreaterEqual(p["vcpu_count"], 4)
        self.assertGreaterEqual(p["ram"], 8192)

    def test_ties_go_to_less_memory_then_id(self):
        plans = [
            {"id": "b", "type": "vc2", "vcpu_count": 1, "ram": 2048, "monthly_cost": 5, "locations": ["x"]},
            {"id": "a", "type": "vc2", "vcpu_count": 1, "ram": 1024, "monthly_cost": 5, "locations": ["x"]},
            {"id": "c", "type": "vc2", "vcpu_count": 1, "ram": 1024, "monthly_cost": 5, "locations": ["x"]},
            {"id": "weird", "type": "newtype", "vcpu_count": 1, "ram": 1, "monthly_cost": 1, "locations": ["x"]},
        ]
        self.assertEqual(tool.choose_plan(plans, "x")["id"], "a")


class Selection(unittest.TestCase):
    regions = json.loads((FIX / "regions.json").read_text())["regions"]

    def pick(self, **kw):
        base = dict(use_global=False, metros=[], continents=[], exclude=[])
        return tool.pick_regions(self.regions, **{**base, **kw})

    def test_global_is_every_region(self):
        self.assertEqual(set(self.pick(use_global=True)), {r["id"] for r in self.regions})

    def test_one_metro_continent_and_exclude(self):
        self.assertEqual(self.pick(metros=["nrt"]), ["nrt"])
        eu = self.pick(continents=["europe"])
        self.assertTrue(eu and all(r["continent"] == "Europe" for r in self.regions if r["id"] in eu))
        self.assertEqual(len(self.pick(continents=["North America"])), 11)
        self.assertNotIn("fra", self.pick(continents=["Europe"], exclude=["fra"]))
        self.assertEqual(self.pick(continents=["asia"], metros=["fra"]).count("fra"), 1)

    def test_unknown_metro_or_continent_is_refused(self):
        with self.assertRaises(tool.Fatal):
            self.pick(metros=["zzz"])
        with self.assertRaises(tool.Fatal):
            self.pick(continents=["atlantis"])

    def test_interactive_answers(self):
        ordered = tool.region_order(self.regions)
        ids = [r["id"] for r in ordered]
        self.assertEqual(tool.parse_picks("1 3", ordered), [ids[0], ids[2]])
        self.assertEqual(tool.parse_picks("2-4", ordered), ids[1:4])
        self.assertEqual(tool.parse_picks("fra, nrt", ordered), [i for i in ids if i in ("fra", "nrt")])
        self.assertEqual(len(tool.parse_picks("all", ordered)), len(ids))
        self.assertEqual(set(tool.parse_picks("australia", ordered)), {"mel", "syd"})
        with self.assertRaises(tool.Fatal):
            tool.parse_picks("999", ordered)
        with self.assertRaises(tool.Fatal):
            tool.parse_picks("nonsense", ordered)


class CloudInit(unittest.TestCase):
    def test_it_installs_keys_chrony_and_nftables_and_turns_ufw_off(self):
        k1 = "ssh-ed25519 AAAAkey1 pingmesh-controller"
        ud = tool.cloud_init([k1])
        self.assertTrue(ud.startswith("#cloud-config\n"))
        self.assertIn("  - chrony\n", ud)
        self.assertIn("  - nftables\n", ud)
        self.assertIn("  - mtr-tiny\n", ud)  # path traces need it
        self.assertIn("ufw --force disable", ud)
        self.assertIn(k1, ud)
        self.assertIn("ssh_pwauth: false", ud)

    def test_probe_cloud_init_installs_and_runs_the_shared_kernel_tuning(self):
        k1 = "ssh-ed25519 AAAAkey1 pingmesh-controller"
        ud = tool.cloud_init([k1])
        script = (HERE.parent / "probe-tuning.sh").read_text()
        self.assertIn(f"write_files:\n  - path: {tool.PROBE_TUNING_PATH}\n", ud)
        self.assertIn("    permissions: '0755'\n    content: |\n", ud)
        indented = "".join(("      " + l if l else "") + "\n" for l in script.splitlines())
        self.assertIn(indented, ud)
        self.assertIn(f'  - "{tool.PROBE_TUNING_PATH}"\n', ud)
        for line in (
            "net.netfilter.nf_conntrack_max = 65536",
            "net.netfilter.nf_conntrack_buckets = 32768",
            "net.netfilter.nf_conntrack_tcp_timeout_established = 300",
            "net.netfilter.nf_conntrack_tcp_timeout_time_wait = 30",
            "net.netfilter.nf_conntrack_tcp_timeout_fin_wait = 30",
            "net.netfilter.nf_conntrack_tcp_timeout_close = 5",
            "net.netfilter.nf_conntrack_tcp_timeout_syn_sent = 30",
            "net.netfilter.nf_conntrack_tcp_timeout_syn_recv = 30",
            "net.netfilter.nf_conntrack_tcp_timeout_last_ack = 15",
            "net.netfilter.nf_conntrack_udp_timeout = 15",
            "net.netfilter.nf_conntrack_icmp_timeout = 15",
            "net.netfilter.nf_conntrack_generic_timeout = 120",
            "net.ipv4.tcp_max_syn_backlog = 4096",
            "net.core.netdev_max_backlog = 4096",
            "net.ipv4.tcp_max_tw_buckets = 65536",
            "net.ipv4.tcp_fin_timeout = 15",
            "net.ipv4.ip_local_port_range = 10240 65535",
            "options nf_conntrack hashsize=32768",
        ):
            self.assertIn(line, ud)

    def test_controller_cloud_init_does_not_install_the_probe_tuning(self):
        ud = tool.cloud_init(["ssh-ed25519 AAAAkey1 admin"], probe=False)
        self.assertNotIn(tool.PROBE_TUNING_PATH, ud)
        self.assertNotIn("nf_conntrack", ud)
    def test_public_keys_are_validated(self):
        with tempfile.TemporaryDirectory() as d:
            priv = Path(d, "k")
            priv.write_text("-----BEGIN OPENSSH PRIVATE KEY-----\nxx\n")
            with self.assertRaises(tool.Fatal):
                tool.read_pubkeys([str(priv)])
            bad = Path(d, "bad.pub")
            bad.write_text("ssh-ed25519 AAAA 'quote\n")
            with self.assertRaises(tool.Fatal):
                tool.read_pubkeys([str(bad)])
            with self.assertRaises(tool.Fatal):
                tool.read_pubkeys([os.path.join(d, "missing.pub")])


class Provisioning(Base):
    def test_one_metro_creates_one_vm_and_writes_the_inventory(self):
        code, out, err = self.run_tool(*self.probe_args("--metro", "nrt"))
        self.assertEqual(code, 0, err)
        creates = self.fake.creates()
        self.assertEqual(len(creates), 1)
        c = creates[0]
        self.assertEqual((c["region"], c["plan"], c["tags"], c["enable_ipv6"]), ("nrt", "vc2-1c-1gb", ["pingmesh"], True))  # Tokyo has no 0.5 GB plan
        self.assertEqual((c["label"], c["hostname"]), ("pingmesh-nrt", "pingmesh-nrt"))
        self.assertEqual(c["os_id"], 2284)
        self.assertEqual(c["backups"], "disabled")
        self.assertEqual(len(c["sshkey_id"]), 2)  # the Controllers' key and the operator's
        ud = __import__("base64").b64decode(c["user_data"]).decode()
        self.assertIn("AAAAC3NzaC1lZDI1NTE5AAAAIControllerKey", ud)
        self.assertIn(tool.PROBE_TUNING_PATH, ud)
        self.assertIn("net.netfilter.nf_conntrack_max = 65536", ud)
        self.assertEqual(self.inventory(), [{"metro": "nrt", "ipv4": "203.0.113.1", "ipv6": "2001:db8::1"}])
        self.assertIn("a Mesh needs at least two Probes", out)

    def test_rerunning_creates_nothing_and_adding_a_metro_creates_only_that_one(self):
        self.run_tool(*self.probe_args("--metro", "ewr,fra"))
        self.assertEqual(len(self.fake.creates()), 2)
        code, out, _ = self.run_tool(*self.probe_args("--metro", "ewr,fra"))
        self.assertEqual(code, 0)
        self.assertEqual(len(self.fake.creates()), 2)
        self.run_tool(*self.probe_args("--metro", "ewr,fra,nrt"))
        self.assertEqual([c["region"] for c in self.fake.creates()], ["fra", "ewr", "nrt"])
        self.assertEqual({r["metro"] for r in self.inventory()}, {"ewr", "fra", "nrt"})

    def test_global_creates_one_probe_per_public_metro(self):
        code, out, err = self.run_tool(*self.probe_args("--global"))
        self.assertEqual(code, 0, err)
        regions = {r["id"] for r in self.fake.regions} - {"mxp"}  # Milan has no shared-CPU plan
        self.assertIn("skipped mxp", out)
        self.assertEqual({c["region"] for c in self.fake.creates()}, regions)
        self.assertEqual(len(self.fake.creates()), len(regions))
        self.assertEqual({r["metro"] for r in self.inventory()}, regions)
        self.assertTrue(all(r["ipv4"] and r["ipv6"] for r in self.inventory()))

    def test_continent_and_exclude(self):
        self.run_tool(*self.probe_args("--continent", "europe", "--exclude", "fra"))
        got = {c["region"] for c in self.fake.creates()}
        eu = {r["id"] for r in self.fake.regions if r["continent"] == "Europe"}
        self.assertEqual(got, eu - {"fra", "mxp"})  # mxp: no shared-CPU plan, skipped

    def test_dry_run_and_plan_change_nothing(self):
        for argv in (["up", "--global", "--dry-run"], ["plan", "--continent", "asia"]):
            code, out, err = self.run_tool(*argv)
            self.assertEqual(code, 0, err)
            self.assertIn("nothing created", out)
        self.assertEqual(self.fake.creates(), [])
        self.assertFalse(os.path.exists(os.path.join(self.out, "inventory.csv")))
        self.assertEqual(self.fake.ssh_keys, {})
        self.assertRegex(out, r"about \$\d+\.\d\d/month")

    def test_without_confirmation_nothing_is_created(self):
        args = ["up", "--controller-key", self.pub, "--admin-key", self.admin, "--metro", "ewr"]
        code, _, err = self.run_tool(*args)  # no --yes, stdin is not a terminal
        self.assertEqual(code, 1)
        self.assertIn("--yes", err)
        code, _, err = self.run_tool(*args, stdin="n\n")
        self.assertEqual(code, 1)
        self.assertEqual(self.fake.creates(), [])
        code, _, err = self.run_tool(*args, stdin="y\n")
        self.assertEqual(code, 0, err)
        self.assertEqual(len(self.fake.creates()), 1)

    def test_interactive_pick(self):
        code, out, err = self.run_tool(*self.probe_args("--interactive"), stdin="fra nrt\n")
        self.assertEqual(code, 0, err)
        self.assertEqual({c["region"] for c in self.fake.creates()}, {"fra", "nrt"})

    def test_no_selection_and_no_terminal_is_an_error_not_a_guess(self):
        code, _, err = self.run_tool(*self.probe_args())
        self.assertEqual(code, 1)
        self.assertIn("--global", err)
        self.assertEqual(self.fake.creates(), [])

    def test_a_plan_can_be_pinned_per_metro_or_for_all(self):
        self.run_tool(*self.probe_args("--metro", "ewr,fra", "--plan", "fra=vc2-1c-2gb"))
        plans = {c["region"]: c["plan"] for c in self.fake.creates()}
        self.assertEqual(plans, {"ewr": "vc2-1c-1gb", "fra": "vc2-1c-2gb"})
        code, _, err = self.run_tool(*self.probe_args("--metro", "nrt", "--plan", "vc2-1c-0.5gb-v6"))
        self.assertEqual(code, 1)
        self.assertIn("IPv6-only", err)

    def test_probes_default_to_at_least_1_gb_because_ubuntu_24_04_needs_1000_mb(self):
        # ewr's cheapest plan overall is the 0.5 GB one, which Vultr refuses for this image
        self.run_tool(*self.probe_args("--metro", "ewr"))
        c = self.fake.creates()[0]
        self.assertEqual(c["plan"], "vc2-1c-1gb")
        plan = next(p for p in self.fake.plans if p["id"] == c["plan"])
        self.assertGreaterEqual(plan["ram"], tool.PROBE_MIN_RAM_MB)
        code, out, _ = self.run_tool("regions", key="")
        self.assertNotIn("0.5gb", out)
        # a lower floor is still possible, on purpose
        self.run_tool("down", "--metro", "ewr", "--yes")
        self.run_tool(*self.probe_args("--metro", "ewr", "--min-ram", "512"))
        self.assertEqual(self.fake.creates()[-1]["plan"], "vc2-1c-0.5gb")

    def test_a_metro_with_no_plan_is_skipped_and_the_rest_created(self):
        for p in self.fake.plans:
            p["locations"] = [l for l in p["locations"] if l != "ewr"]
        code, out, err = self.run_tool(*self.probe_args("--metro", "ewr,fra"))
        self.assertEqual(code, 0, err)
        self.assertIn("skipped ewr", out)
        self.assertEqual([c["region"] for c in self.fake.creates()], ["fra"])

    def test_a_missing_controller_key_is_explained_before_anything_is_created(self):
        code, _, err = self.run_tool("up", "--admin-key", self.admin, "--yes", "--metro", "ewr")
        self.assertEqual(code, 1)
        self.assertIn("keygen", err)
        self.assertEqual(self.fake.creates(), [])
        self.assertEqual(self.fake.ssh_keys, {})

    def test_vms_that_are_not_ours_are_never_counted_or_listed(self):
        self.fake.new_instance({"region": "ewr", "plan": "vc2-1c-1gb", "label": "someone-elses-web",
                                "tags": ["web"], "os_id": 2284})
        self.fake.ignore_tag_filter = True
        code, out, err = self.run_tool(*self.probe_args("--metro", "ewr"))
        self.assertEqual(code, 0, err)
        self.assertEqual(len(self.fake.creates()), 1)  # a Probe is still created in ewr
        self.assertNotIn("inst-1", Path(self.out, "inventory.csv").read_text())
        self.assertEqual([r["metro"] for r in self.inventory()], ["ewr"])
        self.assertEqual(self.inventory()[0]["ipv4"], "203.0.113.2")

    def test_ssh_keys_are_registered_once(self):
        self.run_tool(*self.probe_args("--metro", "ewr"))
        self.run_tool(*self.probe_args("--metro", "fra"))
        self.assertEqual(len(self.fake.ssh_keys), 2)

    def test_the_default_controller_key_from_keygen_is_used(self):
        os.makedirs(os.path.join(self.out, "keys"))
        Path(self.out, "keys", "id_ed25519.pub").write_text("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGenerated pingmesh-controller\n")
        code, _, err = self.run_tool("up", "--admin-key", self.admin, "--yes", "--metro", "ewr")
        self.assertEqual(code, 0, err)
        ud = __import__("base64").b64decode(self.fake.creates()[0]["user_data"]).decode()
        self.assertIn("AAAAIGenerated", ud)

    def test_a_vm_that_is_slow_to_start_is_waited_for(self):
        self.fake.polls_until_active = 4
        code, out, err = self.run_tool(*self.probe_args("--metro", "ewr"))
        self.assertEqual(code, 0, err)
        self.assertIn("1/1 ready", out)
        self.assertNotIn("\x1b", out)  # not a terminal: plain text only

    def install_controller(self, *metros):
        for m in metros:
            d = Path(self.out, "controllers", m)
            d.mkdir(parents=True, exist_ok=True)
            (d / "installed").write_text("")

    def test_up_pushes_the_inventory_to_each_installed_controller(self):
        self.install_controller("ewr", "fra")
        Path(self.out, "controllers", "sjc").mkdir(parents=True)  # made, but never installed: skipped
        code, out, err = self.run_tool(*self.probe_args("--metro", "ewr"))
        self.assertEqual(code, 0, err)
        self.assertEqual([c[2:] for c in self.pushes], [["ewr", "--inventory-only"], ["fra", "--inventory-only"]])
        self.assertEqual(self.pushes[0][1], self.out)
        self.assertIn("join the Mesh", out)

    def test_no_push_leaves_the_controllers_alone(self):
        self.install_controller("ewr")
        code, _, err = self.run_tool(*self.probe_args("--metro", "ewr", "--no-push"))
        self.assertEqual(code, 0, err)
        self.assertEqual(self.pushes, [])

    def test_before_the_controllers_are_installed_nothing_is_pushed_and_you_are_told_what_is_next(self):
        code, out, err = self.run_tool(*self.probe_args("--metro", "ewr"))
        self.assertEqual(code, 0, err)
        self.assertEqual(self.pushes, [])
        self.assertIn("install-controller.sh", out)

    def test_a_controller_that_cannot_be_reached_is_reported_with_the_manual_command(self):
        self.install_controller("ewr", "fra")
        code, out, err = self.run_tool(*self.probe_args("--metro", "ewr"), push_rc={"fra": 1})
        self.assertEqual(code, 0, err)  # the Probes exist and are recorded either way
        self.assertEqual(len(self.pushes), 2)  # fra failing does not stop ewr, or the reverse
        self.assertIn("Could not push to: fra", out)
        self.assertIn(f"deploy/install-controller.sh {self.out} fra --inventory-only", out)
        self.assertNotIn("Both Controllers now have", out)

    def test_the_inventory_command_and_push_command_push_too(self):
        self.run_tool(*self.probe_args("--metro", "ewr"))
        self.install_controller("ewr")
        code, _, err = self.run_tool("inventory")
        self.assertEqual(code, 0, err)
        self.assertEqual(len(self.pushes), 1)
        code, _, err = self.run_tool("push")
        self.assertEqual(code, 0, err)
        self.assertEqual(len(self.pushes), 1)
        code, _, err = self.run_tool("push", "--dry-run")
        self.assertEqual(self.pushes, [])

    def test_the_ready_vms_are_pushed_even_when_another_times_out(self):
        self.install_controller("ewr")
        self.fake.never_active = {"lax"}
        code, _, err = self.run_tool(*self.probe_args("--metro", "ewr,lax"), "--timeout=-1")
        self.assertEqual(code, 1)
        self.assertEqual(len(self.pushes), 1)

    def test_the_default_wait_is_five_minutes(self):
        args = tool.build_parser().parse_args(["up"])
        self.assertEqual(args.timeout, 300)

    def test_a_vm_that_never_comes_up_does_not_stop_the_others_being_recorded(self):
        self.fake.never_active = {"lax"}
        code, out, err = self.run_tool(*self.probe_args("--metro", "ewr,lax,atl"), "--timeout=-1")
        self.assertEqual(code, 1)
        self.assertIn("timed out", err)
        self.assertIn("lax", err)
        self.assertEqual(sorted(r["metro"] for r in self.inventory()), ["atl", "ewr"])
        self.assertIn("recorded", out)
        # Re-running once lax is up adds it, creating nothing twice.
        self.fake.never_active = set()
        code, out, err = self.run_tool(*self.probe_args("--metro", "ewr,lax,atl"))
        self.assertEqual(code, 0, err)
        self.assertEqual(len(self.fake.creates()), 3)
        self.assertEqual(sorted(r["metro"] for r in self.inventory()), ["atl", "ewr", "lax"])

    def test_the_ready_count_covers_every_vm_of_the_run_including_ones_that_already_exist(self):
        # An earlier run created atl and ord and then stopped; this run only creates ewr.
        for m in ("atl", "ord"):
            self.fake.new_instance({"region": m, "plan": "vc2-1c-1gb", "label": f"pingmesh-{m}",
                                    "tags": ["pingmesh"], "os_id": 2284})
        self.fake.polls_until_active = 3
        code, out, err = self.run_tool(*self.probe_args("--metro", "ewr,atl,ord"))
        self.assertEqual(code, 0, err)
        self.assertEqual(len(self.fake.creates()), 1)
        self.assertIn("/3 ready", out)
        self.assertIn("3/3 ready", out)
        self.assertNotIn("1/1 ready", out)
        for m in ("atl", "ewr", "ord"):
            self.assertIn(f"  {m}: ready", out)

    def test_plain_output_logs_each_change_once(self):
        self.fake.polls_until_active = 3
        code, out, _ = self.run_tool(*self.probe_args("--metro", "ewr"))
        self.assertEqual(code, 0)
        self.assertEqual(out.count("  ewr: creating"), 1)
        self.assertEqual(out.count("  ewr: ready"), 1)

    def test_on_a_terminal_each_vm_gets_a_colored_bar_redrawn_in_place(self):
        self.fake.polls_until_active = 3
        code, out, err = self.run_tool(*self.probe_args("--metro", "ewr,atl"), tty_out=True)
        self.assertEqual(code, 0, err)
        self.assertIn("\x1b[32m", out)  # green for ready
        self.assertIn("\x1b[33m", out)  # yellow while creating
        self.assertIn("\x1b[3A", out)  # moved up over the 2 rows and the summary to redraw
        self.assertIn("\u2588" * 20, out)  # a full bar
        self.assertIn("2/2 ready", out)

    def test_no_color_keeps_the_bars_but_drops_the_colors(self):
        out = TtyOut()
        p = tool.Progress(out, env={"NO_COLOR": "1", "TERM": "xterm"})
        p.show([("ewr", 0.5, "booting", "booting, no address yet")], "  0/1 ready")
        p.show([("ewr", 1.0, "ready", "ready")], "  1/1 ready")
        text = out.getvalue()
        self.assertNotIn("\x1b[3", text)  # no color codes (cursor moves are still used)
        self.assertIn("\u2588" * 10 + "\u2591" * 10, text)
        self.assertIn("1/1 ready", text)
        dumb = tool.Progress(TtyOut(), env={"TERM": "dumb"})
        self.assertFalse(dumb.color)

    def test_an_api_refusal_is_reported_with_the_cause(self):
        self.fake.fail_create = {"ewr"}
        code, _, err = self.run_tool(*self.probe_args("--metro", "ewr"))
        self.assertEqual(code, 1)
        self.assertIn("Invalid region", err)

    def test_a_bad_key_hints_at_the_ip_allowlist(self):
        code, _, err = self.run_tool(*self.probe_args("--metro", "ewr"), key="wrong")
        self.assertEqual(code, 1)
        self.assertIn("Access Control", err)

    def test_no_key_is_explained(self):
        code, _, err = self.run_tool(*self.probe_args("--metro", "ewr"), key="")
        self.assertEqual(code, 1)
        self.assertIn("VULTR_API_KEY", err)

    def test_paged_listings_are_followed(self):
        self.fake.page_size = 5
        self.run_tool(*self.probe_args("--global"))
        self.assertEqual(len(self.fake.creates()), len(self.fake.regions) - 1)  # not Milan

    def test_regions_lists_every_metro_without_a_key(self):
        code, out, err = self.run_tool("regions", key="")
        self.assertEqual(code, 0, err)
        for r in self.fake.regions:
            self.assertIn(r["id"], out)
        self.assertIn("vc2-4c-8gb", out)


class Inventory(Base):
    def test_hand_added_rows_and_columns_survive_a_rewrite(self):
        os.makedirs(self.out)
        Path(self.out, "inventory.csv").write_text(
            "# my sites\nmetro,ipv4,ipv6,name,continent,latitude,longitude\n"
            "xyz1,198.51.100.7,2001:db8:7::7,Example site,Asia,1.29,103.85\n"
        )
        self.run_tool(*self.probe_args("--metro", "ewr"))
        rows = {r["metro"]: r for r in self.inventory()}
        self.assertEqual(rows["xyz1"]["name"], "Example site")
        self.assertEqual(rows["xyz1"]["latitude"], "1.29")
        self.assertEqual(rows["ewr"]["ipv4"], "203.0.113.1")
        self.assertEqual(rows["ewr"]["name"], "")

    def test_manual_add_and_remove_need_no_api_key(self):
        code, _, err = self.run_tool("inventory", "--add", "fra=192.0.2.5+2001:db8::5", "--add", "ewr=192.0.2.6", key="")
        self.assertEqual(code, 0, err)
        self.assertEqual({r["metro"]: (r["ipv4"], r["ipv6"]) for r in self.inventory()},
                         {"fra": ("192.0.2.5", "2001:db8::5"), "ewr": ("192.0.2.6", "")})
        code, _, err = self.run_tool("inventory", "--remove", "fra", key="")
        self.assertEqual([r["metro"] for r in self.inventory()], ["ewr"])
        code, _, err = self.run_tool("inventory", "--add", "fra=not-an-ip", key="")
        self.assertEqual(code, 1)

    def test_inventory_from_the_api_picks_up_vms_made_by_hand(self):
        self.fake.new_instance({"region": "sgp", "plan": "vc2-1c-1gb", "label": "pingmesh-sgp",
                                "tags": ["pingmesh"], "os_id": 2284})
        code, out, err = self.run_tool("inventory")
        self.assertEqual(code, 0, err)
        self.assertEqual([r["metro"] for r in self.inventory()], ["sgp"])

    def test_rows_follow_continent_then_city_order_and_the_csv_parses_as_the_controller_expects(self):
        self.run_tool(*self.probe_args("--metro", "nrt,ewr,fra"))
        text = Path(self.out, "inventory.csv").read_text()
        self.assertEqual(text.splitlines()[0], "metro,ipv4,ipv6")
        order = [r["metro"] for r in self.inventory()]
        self.assertEqual(sorted(order), ["ewr", "fra", "nrt"])
        self.assertEqual(order, ["nrt", "fra", "ewr"])  # Asia, Europe, North America


class Controllers(Base):
    def args(self, *extra):
        return ["controllers", "--admin-key", self.admin, "--yes", *extra]

    def test_admin_cidr_is_required(self):
        code, _, err = self.run_tool(*self.args())
        self.assertEqual(code, 1)
        self.assertIn("--admin-cidr", err)
        self.assertEqual(self.fake.creates(), [])

    def test_it_creates_two_controllers_and_writes_their_files(self):
        code, out, err = self.run_tool(*self.args(
            "--admin-cidr", "198.51.100.9", "--admin-cidr", "2001:db8:ffff::/48",
            "--allowed-host", "pingmesh.as20473.net"))
        self.assertEqual(code, 0, err)
        creates = self.fake.creates()
        self.assertEqual([(c["region"], c["plan"], c["tags"]) for c in creates],
                         [("ewr", "vc2-4c-8gb", ["pingmesh-controller"]),
                          ("fra", "vc2-4c-8gb", ["pingmesh-controller"])])
        ud = __import__("base64").b64decode(creates[0]["user_data"]).decode()
        self.assertIn("AAAAIOperatorKey", ud)
        self.assertNotIn("ControllerKey", ud)  # Controllers do not need the Probes' login key
        self.assertNotIn(tool.PROBE_TUNING_PATH, ud)  # and do not get the Probe kernel tuning
        ewr = Path(self.out, "controllers", "ewr")
        fra = Path(self.out, "controllers", "fra")
        t_ewr, t_fra = (ewr / "controller.toml").read_text(), (fra / "controller.toml").read_text()
        self.assertIn("primary = true", t_ewr)
        self.assertIn("primary = false", t_fra)
        for t in (t_ewr, t_fra):
            for ip in ("203.0.113.1", "2001:db8::1", "203.0.113.2", "2001:db8::2"):
                self.assertIn(f'"{ip}"', t)
            self.assertIn('admin_cidrs = ["198.51.100.9/32", "2001:db8:ffff::/48"]', t)
            self.assertIn('allowed_hosts = ["pingmesh.as20473.net"]', t)
        self.assertEqual((ewr / "address").read_text().strip(), "203.0.113.1")
        nft = (ewr / "controller.nft").read_text()
        self.assertIn("198.51.100.9/32", nft)
        self.assertIn("2001:db8:ffff::/48", nft)
        self.assertIn("policy drop", nft)

    def test_rerunning_creates_nothing_and_a_probe_run_is_not_confused_with_controllers(self):
        self.run_tool(*self.args("--admin-cidr", "198.51.100.9"))
        self.run_tool(*self.args("--admin-cidr", "198.51.100.9"))
        self.assertEqual(len(self.fake.creates()), 2)
        self.run_tool(*self.probe_args("--metro", "ewr"))  # a Probe in the same Metro as a Controller
        self.assertEqual(len(self.fake.creates()), 3)
        self.assertEqual(self.fake.creates()[-1]["tags"], ["pingmesh"])
        self.assertEqual([r["metro"] for r in self.inventory()], ["ewr"])

    def test_an_operator_key_is_required(self):
        code, _, err = self.run_tool("controllers", "--admin-cidr", "198.51.100.9", "--yes")
        self.assertEqual(code, 1)
        self.assertIn("--admin-key", err)

    def test_allowed_hosts_accepts_several_and_refuses_non_bare_names(self):
        code, _, err = self.run_tool(*self.args(
            "--admin-cidr", "198.51.100.9",
            "--allowed-host", "pingmesh.as20473.net", "--allowed-host", "ui.internal"))
        self.assertEqual(code, 0, err)
        toml = (Path(self.out) / "controllers" / "ewr" / "controller.toml").read_text()
        self.assertIn('allowed_hosts = ["pingmesh.as20473.net", "ui.internal"]', toml)
        for bad in ("https://pingmesh.example.net", "pingmesh.example.net:8080",
                    "pingmesh.example.net/path", "ops@pingmesh.example.net"):
            code, _, err = self.run_tool(*self.args(
                "--admin-cidr", "198.51.100.9", "--allowed-host", bad))
            self.assertEqual(code, 1, bad)
            self.assertIn("--allowed-host", err)
            self.assertIn("bare host name", err)

    def test_other_metros_and_a_pinned_plan(self):
        code, _, err = self.run_tool(*self.args("--admin-cidr", "198.51.100.9", "--metro", "ams,sgp",
                                                "--controller-plan", "vc2-6c-16gb"))
        self.assertEqual(code, 0, err)
        self.assertEqual([(c["region"], c["plan"]) for c in self.fake.creates()],
                         [("ams", "vc2-6c-16gb"), ("sgp", "vc2-6c-16gb")])
        self.assertTrue((Path(self.out) / "controllers" / "ams" / "controller.toml").exists())


class Teardown(Base):
    def test_down_deletes_only_the_selected_probes_and_updates_the_inventory(self):
        self.run_tool(*self.probe_args("--metro", "ewr,fra,nrt"))
        code, out, err = self.run_tool("down", "--metro", "fra", "--yes")
        self.assertEqual(code, 0, err)
        left = {i["region"] for i in self.fake.instances.values()}
        self.assertEqual(left, {"ewr", "nrt"})
        self.assertEqual({r["metro"] for r in self.inventory()}, {"ewr", "nrt"})

    def test_down_leaves_controllers_unless_asked(self):
        self.run_tool("controllers", "--admin-key", self.admin, "--yes", "--admin-cidr", "198.51.100.9")
        self.run_tool(*self.probe_args("--metro", "ewr"))
        self.run_tool("down", "--global", "--yes")
        self.assertEqual({i["tags"][0] for i in self.fake.instances.values()}, {"pingmesh-controller"})
        self.run_tool("down", "--controllers", "--yes")
        self.assertEqual(self.fake.instances, {})

    def test_down_needs_to_be_told_what_and_needs_confirmation(self):
        self.run_tool(*self.probe_args("--metro", "ewr"))
        self.assertEqual(self.run_tool("down", "--yes")[0], 1)
        self.assertEqual(self.run_tool("down", "--metro", "ewr")[0], 1)  # not a terminal, no --yes
        self.assertEqual(self.run_tool("down", "--metro", "ewr", stdin="no\n")[0], 1)
        self.assertEqual(len(self.fake.instances), 1)
        self.assertEqual(self.run_tool("down", "--metro", "ewr", "--dry-run")[0], 0)
        self.assertEqual(len(self.fake.instances), 1)
        self.assertEqual(self.run_tool("down", "--metro", "ewr", stdin="delete 1\n")[0], 0)
        self.assertEqual(len(self.fake.instances), 0)


class Rendering(unittest.TestCase):
    def test_controller_nft_is_valid_nftables(self):
        import shutil, subprocess

        if not shutil.which("nft"):
            self.skipTest("nft not installed")
        text = tool.controller_nft(["198.51.100.9/32", "203.0.113.0/24", "2001:db8::/32"])
        r = subprocess.run(["nft", "-c", "-f", "-"], input=text, capture_output=True, text=True)
        if "Operation not permitted" in r.stderr:
            self.skipTest("nft needs CAP_NET_ADMIN here")
        self.assertEqual(r.returncode, 0, r.stderr)

    def test_controller_toml_is_valid_toml_with_the_expected_keys(self):
        try:
            import tomllib
        except ImportError:
            self.skipTest("tomllib needs Python 3.11")
        d = tomllib.loads(tool.controller_toml(True, ["192.0.2.1", "2001:db8::1"], ["198.51.100.9/32"]))
        self.assertTrue(d["primary"])
        self.assertEqual(d["fleet"]["inventory"], "csv")
        self.assertEqual(d["fleet"]["agent_tcp_port"], 7070)
        self.assertEqual(d["fleet"]["agent_udp_port"], 7071)
        self.assertEqual(d["fleet"]["controller_ips"], ["192.0.2.1", "2001:db8::1"])
        self.assertEqual(d["fleet"]["firewall"], "host")
        self.assertEqual(d["ssh"]["host_key_checking"], "accept-new")
        self.assertNotIn("allowed_hosts", d["http"])
        d = tomllib.loads(tool.controller_toml(
            True, ["192.0.2.1", "2001:db8::1"], ["198.51.100.9/32"], ["pingmesh.as20473.net"]))
        self.assertEqual(d["http"]["allowed_hosts"], ["pingmesh.as20473.net"])

    def test_generated_controller_toml_documents_issue_69_keys_by_section(self):
        text = tool.controller_toml(True, ["192.0.2.1"], ["198.51.100.9/32"])
        sections = {}
        current = None
        for line in text.splitlines():
            stripped = line.strip()
            if stripped.startswith("[") and stripped.endswith("]"):
                current = stripped.strip("[]")
                sections[current] = []
            elif current:
                sections[current].append(line)
        expected = {
            "http": {
                "read_timeout_ms": "30000",
                "slow_request_ms": "5000",
                "cancel_grace_ms": "250",
            },
            "clickhouse": {
                "connect_timeout_ms": "2000",
                "read_timeout_ms": "120000",
                "write_timeout_ms": "120000",
                "ddl_timeout_ms": "300000",
                "migration_timeout_ms": "21600000",
                "slow_query_ms": "1000",
                "cancel_timeout_ms": "2000",
            },
            "triage": {
                "day_timeout_ms": "25000",
                "every_pair_timeout_ms": "60000",
            },
        }
        for section, keys in expected.items():
            body = "\n".join(sections[section])
            for key, default in keys.items():
                self.assertIn(f"# {key} = {default}", body,
                              f"{section}.{key} default missing from generated controller.toml")
        # The new keys are documented as optional/commented so the defaults
        # apply and v0.16.2 (deny_unknown_fields) can parse the file after a
        # rollback that removes them.
        self.assertIn("deny_unknown_fields", text)
        self.assertIn("docs/runbooks/query-lifecycle.md", text)
        self.assertIn("docs/adr/0021-query-deadlines-cancellation-and-safe-errors.md", text)
        self.assertIn("GET handlers return a safe 504", text)
        self.assertIn("never KILL writes/DDL/migrations", text)
        try:
            import tomllib
        except ImportError:
            return
        d = tomllib.loads(text)
        for section, keys in expected.items():
            for key in keys:
                self.assertNotIn(key, d.get(section, {}),
                                 f"{section}.{key} must stay commented in the generated file")


if __name__ == "__main__":
    unittest.main()
