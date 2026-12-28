#!/usr/bin/env python3
"""Runs ON a Probe (sent over ssh by deploy/diagnose-pair): measures one direction of one Pair the
way the Agent does, plus what the Agent cannot tell you.

    python3 - ADDRESS PORT COUNT        (the script arrives on stdin)

It makes COUNT TCP handshakes with ADDRESS:PORT, one per second, each from a fresh socket closed
with a reset (as the Agent's TCP Pings are), and waits up to 5 s for each answer. The Agent gives up
after 900 ms and counts the Ping lost, so this separates the two things a "lost" Ping can be:

  late   the answer arrived after 900 ms: the Agent's limit was too short for this path
  never  nothing came back in 5 s: a SYN or SYN-ACK was really dropped on the way

It also runs ICMP ping and, when mtr is installed, the standard ICMP mtr
report used for vendor escalation.
Standard library only.
"""
import socket
import statistics
import struct
import subprocess
import sys
import threading
import time

AGENT_LIMIT = 0.9
WAIT = 5.0


def one(addr, port, family, results, lock):
    s = socket.socket(family, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    s.settimeout(WAIT)
    t0 = time.monotonic()
    try:
        s.connect((addr, port))
        rtt, err = time.monotonic() - t0, None
    except OSError as e:
        rtt, err = None, getattr(e, "strerror", None) or str(e)
    finally:
        s.close()
    with lock:
        results.append((rtt, err, time.time()))


def tool(cmd, out):
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=300)
        out.append(r.stdout.strip() or r.stderr.strip())
    except (OSError, subprocess.TimeoutExpired) as e:
        out.append(f"{cmd[0]}: {e}")


def have(name):
    return subprocess.run(["which", name], capture_output=True).returncode == 0


def main():
    addr, port, count = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    family = socket.AF_INET6 if ":" in addr else socket.AF_INET
    flag = "-6" if family == socket.AF_INET6 else "-4"
    extra = {}
    jobs = [("icmp ping", ["ping", flag, "-n", "-q", "-c", str(count), "-i", "1", addr])]
    if have("mtr"):
        jobs.append(("mtr (ICMP)", ["mtr", flag, "-rwb", "-n", "-c", str(min(count, 100)), addr]))
    threads = []
    for name, cmd in jobs:
        extra[name] = []
        t = threading.Thread(target=tool, args=(cmd, extra[name]))
        t.start()
        threads.append(t)
    results, lock, pingers = [], threading.Lock(), []
    for _ in range(count):
        t = threading.Thread(target=one, args=(addr, port, family, results, lock))
        t.start()
        pingers.append(t)
        time.sleep(1)
    for t in pingers + threads:
        t.join()
    ok = sorted(r for r, _, _ in results if r is not None and r <= AGENT_LIMIT)
    late = sorted(r for r, _, _ in results if r is not None and r > AGENT_LIMIT)
    never = [(e, at) for r, e, at in results if r is None]
    print(f"TCP handshakes to {addr}:{port}: {len(results)} sent")
    print(f"  answered within 900 ms (counted by the Agent): {len(ok)}")
    print(f"  answered LATE, 900 ms to 5 s (the Agent counts these as lost): {len(late)}"
          + (f"  [{', '.join(f'{x * 1000:.0f} ms' for x in late)}]" if late else ""))
    print(f"  NEVER answered in 5 s (really lost): {len(never)}")
    for e, at in never[:10]:
        print(f"    {time.strftime('%H:%M:%S', time.gmtime(at))} UTC  {e}")
    if ok:
        q = statistics.quantiles(ok, n=20) if len(ok) >= 20 else [ok[len(ok) // 2]] * 19
        print(f"  RTT of answered: min {ok[0] * 1000:.1f}  p50 {statistics.median(ok) * 1000:.1f}  "
              f"p95 {q[18] * 1000:.1f}  max {ok[-1] * 1000:.1f} ms")
    for name, out in extra.items():
        print(f"\n--- {name} ---\n{out[0] if out else '(no output)'}")
    if not have("mtr"):
        print("\n(mtr is not installed here; re-run with --install-mtr to add per-hop views)")


main()
