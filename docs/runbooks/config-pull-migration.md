# Runbook: migrating routine config push from SSH to signed HTTPS pull

This is the staged rollout and rollback procedure for issue #36 / [ADR-0017](../adr/0017-agent-pulled-signed-config.md). Nothing in the repository changes production until a Controller has `[config_pull]` configured and an Agent is started with `--pull-config`. Keep SSH `apply-config` as the rollback path until the retirement gate at the end passes.

Throughout:

- `EWR` is the Primary Controller, `FRA` the Secondary. Replace addresses/names with the real ones.
- Controller config: `/etc/pingmesh/controller.toml`; Controller service: `pingmesh-controller`.
- Probe Agent binary: `/usr/local/bin/pingmesh`; Probe state dir: `/var/lib/pingmesh-agent`; Probe service: `pingmesh-agent`.
- Run Controller commands on the VM as:
  `runuser -u pingmesh -- /usr/local/bin/pingmesh controller <command> --config /etc/pingmesh/controller.toml`.

## 0. Pre-flight and backup

1. Confirm both Controllers run the same build that contains `[config_pull]` and `pingmesh agent pull-config`:
   ```
   /usr/local/bin/pingmesh agent version
   ```
2. Save the current SSH-pushed config of the canary Probe so it can be used for rollback and comparison:
   ```
   ssh root@<probe> cat /var/lib/pingmesh-agent/config.json > /root/ams-config-backup-$(date +%F).json
   ```
3. Confirm no `[config_pull]` section is present yet (default is off). With it absent, both Controllers behave exactly as before.

## 1. Provision Controller keys, TLS and tokens (no Agent change yet)

### 1a. Signing key (Primary only)

Generate the Ed25519 signing seed on **EWR only**; keep the seed file off FRA and out of backups that other people can read:

```
runuser -u pingmesh -- /usr/local/bin/pingmesh controller config-keygen \
  --key-id ewr-2026 \
  --seed-file /etc/pingmesh/config-signing.seed
```

Record `public_key_hex` from the output. Never put `config-signing.seed` on FRA; a Secondary with `signing_key_file` is refused at config load so it cannot fork generations.

### 1b. TLS certificate for the dedicated config listener

Use a certificate signed by the internal CA whose certificate Probes will pin as `ca_cert` (or an existing certificate with a DNS name/IP SAN for the Controller). Example with `openssl` (prefer a real CSR/signed cert in production):

```
openssl req -new -newkey ed25519 -nodes -keyout /etc/pingmesh/config-pull.key \
  -out /tmp/config-pull.csr -subj "/CN=cfg.ewr.example.net"
# sign with the internal CA, including SAN DNS:cfg.ewr.example.net:
openssl x509 -req -in /tmp/config-pull.csr -CA /etc/pingmesh/ca.pem \
  -CAkey /etc/pingmesh/ca.key -CAcreateserial \
  -out /etc/pingmesh/config-pull.crt -days 365 \
  -extfile <(printf 'subjectAltName=DNS:cfg.ewr.example.net\nextendedKeyUsage=serverAuth\n')
chown pingmesh:pingmesh /etc/pingmesh/config-pull.{crt,key}
chmod 0640 /etc/pingmesh/config-pull.{crt,key}
```

Install the same certificate/key on FRA (SAN for its own hostname) and place the CA certificate at `/etc/pingmesh/config-pull-ca.pem` on both Controllers and later on every Probe.

### 1c. Per-Probe tokens

On both Controllers create one token file per Probe under `/etc/pingmesh/agent-tokens/`, readable by the Controller user only. The same value goes in that Probe's local `token_file`:

```
install -d -m 0750 -o root -g pingmesh /etc/pingmesh/agent-tokens
for m in ams fra lhr ...; do
  umask 027
  openssl rand -hex 32 > /etc/pingmesh/agent-tokens/$m.token
done
chown -R pingmesh:pingmesh /etc/pingmesh/agent-tokens
```

Never commit these files. Rotation = write a new value on both Controllers and the Probe, then confirm the next poll; revocation = remove the file (the Probe gets 401/403 and keeps its last-known-good config).

### 1d. Canonical store

Create one canonical directory, replicated between EWR and FRA (shared filesystem or your normal file sync). Treat writes as Primary-only; both Controllers must point `storage_dir` at a view of the same directory:

```
install -d -m 0750 -o pingmesh -g pingmesh /var/lib/pingmesh/config-generations
```

### 1e. `controller.toml` on both Controllers

Add the same trust set and store to both; add signing fields only on EWR. Start with `distribution = "ssh"` so reconcile does not publish yet:

```toml
[config_pull]
bind = "0.0.0.0:8443"
storage_dir = "/var/lib/pingmesh/config-generations"
tls_cert = "/etc/pingmesh/config-pull.crt"
tls_key = "/etc/pingmesh/config-pull.key"
tokens_dir = "/etc/pingmesh/agent-tokens"
distribution = "ssh"

[config_pull.trusted_keys]
"ewr-2026" = "<public_key_hex from config-keygen>"

# EWR only:
signing_key_file = "/etc/pingmesh/config-signing.seed"
signing_key_id = "ewr-2026"
author = "ewr"
```

Restart both Controllers and verify:

```
systemctl restart pingmesh-controller
journalctl -u pingmesh-controller -n 50 --no-pager | grep -E 'config pull|serving signed'
```

Expect both EWR and FRA to print `serving signed config pull on https://...:8443`. Only EWR should also print `config pull signing enabled (key_id = "...")`; FRA should print `config pull serving the shared store read-only (no signing key)` instead. Verify a token fetch from an admin host that can reach the listener:

```
curl --fail --silent --show-error \
  --cacert /etc/pingmesh/config-pull-ca.pem \
  -H "Authorization: Bearer $(cat /etc/pingmesh/agent-tokens/ams.token)" \
  https://cfg.ewr.example.net:8443/agent/config/ams | head -c 200
```

Before any publish this returns 404 (`no config`); a missing/wrong token returns 401. Do not proceed to Agent changes until TLS and auth work.

## 2. Publish generation 1 and verify both Controllers

On the Primary, write the exact `AgentConfig` that SSH currently pushes for the canary (same JSON shape as `apply-config` input; the backup from step 0 is a good starting point if it matches the current fleet peer list). Publish it:

```
runuser -u pingmesh -- /usr/local/bin/pingmesh controller publish-config \
  --config /etc/pingmesh/controller.toml --metro ams --file /tmp/ams-agent-config.json
```

Expected output: `published ams generation 1 (<payload_sha256>)`.

Verify both Controllers serve byte-identical bytes and the same hash:

```
# on EWR and on FRA:
sha256sum /var/lib/pingmesh/config-generations/ams/current.json
curl --fail --silent --cacert /etc/pingmesh/config-pull-ca.pem \
  -H "Authorization: Bearer $(cat /etc/pingmesh/agent-tokens/ams.token)" \
  https://<that-controller>:8443/agent/config/ams | sha256sum
```

The two Controller sums must match each other and match `current.json`; `ETag` and `X-Config-Generation: 1` are returned by both. If they differ, stop: replicate `storage_dir` and fix the mismatch before touching an Agent.

## 3. Stage 2: read-only shadow polling on a canary Probe

Create `/etc/pingmesh/agent-pull.json` on the canary (root-owned `0600`), listing both Controller URLs, the pinned CA, this Probe's token file, the same trusted key, local required management addresses, and `"shadow": true`:

```json
{
  "metro": "ams",
  "urls": ["https://cfg.ewr.example.net:8443", "https://cfg.fra.example.net:8443"],
  "ca_cert": "/etc/pingmesh/config-pull-ca.pem",
  "token_file": "/etc/pingmesh/agent-token",
  "trusted_keys": { "ewr-2026": "<public_key_hex>" },
  "poll_interval_secs": 300,
  "jitter_secs": 30,
  "timeout_secs": 10,
  "initial_backoff_secs": 5,
  "max_backoff_secs": 300,
  "required_management_ips": ["<controller-ipv4>", "<controller-ipv6>"],
  "management_ssh_port": 22,
  "shadow": true
}
```

`required_management_ips` are the addresses from which operators/Controllers must always be able to reach SSH on this Probe; a pulled firewall that does not admit all of them is refused before nft runs. Put the token value in `/etc/pingmesh/agent-token` (`0600`).

Run one shadow poll:

```
pingmesh agent pull-config --state-dir /var/lib/pingmesh-agent \
  --config /etc/pingmesh/agent-pull.json --once --shadow
jq . /var/lib/pingmesh-agent/shadow-config.json
journalctl -u pingmesh-agent -n 50 --no-pager | grep 'config pull'
```

Expected: `config pull shadow generation 1 (<hash>); active config <hash> (equivalent)` when the published config matches what SSH pushed. `config.json`, `config-source.json` and `firewall-applied` must be unchanged. To run shadow continuously without applying, add the systemd drop-in from step 4 while leaving `"shadow": true` in the JSON; every poll rewrites `shadow-config.json` only.

Observe for at least one normal fleet reconcile interval plus 24 h (or the agreed canary period):

- `shadow-config.json` generation equals the published generation, `equivalent` is `true`, and its `fetched_at` updates on schedule (including on 304/same-generation polls).
- Agent log contains no `config pull failed`, `invalid config signature`, `older config generation` or `refusing the pulled firewall` lines.
- Controller log contains no `config pull` TLS/request/store errors.
- The Matrix shows no new Unreachable/Degraded Pair state or loss spike on the canary.

## 4. Stage 3: dual distribution for an opt-in cohort

Keep SSH `apply-config` running as rollback. On the Primary switch only the distribution mode:

```toml
# /etc/pingmesh/controller.toml on EWR
[config_pull]
# ... unchanged ...
distribution = "dual"
```

Restart EWR. Now each fleet reconcile publishes a new signed generation whenever the wanted config changes, and still pushes it over SSH. Confirm:

```
journalctl -u pingmesh-controller -n 100 --no-pager | grep -E 'config pull|config generation'
sha256sum /var/lib/pingmesh/config-generations/ams/current.json   # on both Controllers
```

Expect `fleet: <metro>: published signed config generation N (<hash>)` for each Probe whose wanted config changed. If the config did not change, no new generation is published and no publish line is logged (publishing is idempotent). If publishing fails in `dual` mode, the log and Probe notes show `publishing the signed config generation ...; retrying next round`, while SSH `apply-config` still runs and the next reconcile retries publishing.

For each cohort Probe, first take a shadow poll (step 3) against the new generation, then enable apply polling by setting `"shadow": false` in its `agent-pull.json` and installing the drop-in:

```bash
install -d -m 0755 /etc/systemd/system/pingmesh-agent.service.d
cat > /etc/systemd/system/pingmesh-agent.service.d/config-pull.conf <<'DROPIN'
[Service]
ExecStart=
ExecStart=/usr/local/bin/pingmesh agent run --state-dir /var/lib/pingmesh-agent --pull-config /etc/pingmesh/agent-pull.json
DROPIN
systemctl daemon-reload
systemctl restart pingmesh-agent
```

Verify on the Probe:

```
journalctl -u pingmesh-agent -n 100 --no-pager | grep -E 'config pull|pingmesh agent:'
cat /var/lib/pingmesh-agent/config-source.json
cat /var/lib/pingmesh-agent/firewall-applied
ls -l /var/lib/pingmesh-agent/last-export
```

Expected: `config pull applied generation N` (or `unchanged`), `config-source.json` generation N, `last-export` continuing to update from Controller exports (config pull never writes it). A generation change that adds peers still triggers the existing 120 s `PEER_WARMUP`; watch the Matrix/Triage for rollout-induced Unreachable/Degraded states during the peer change and confirm none appear.

### Observability while in shadow/dual/pull mode

There is no dedicated Prometheus endpoint in this increment; use these exact files and logs:

| What | Where / command | Healthy |
|---|---|---|
| Agent poll result | `journalctl -u pingmesh-agent --since -24h \| grep 'config pull'` | periodic `applied`/`unchanged`; no `failed`, `refusing`, `invalid`, `older` |
| Applied generation/hash | `cat /var/lib/pingmesh-agent/config-source.json` | generation == published generation, payload hash matches the digest in `current.json` |
| Shadow comparison | `cat /var/lib/pingmesh-agent/shadow-config.json` | `equivalent: true`, fresh `fetched_at` refreshed on every poll including 304 (shadow mode only) |
| Last-known-good preserved | `cat /var/lib/pingmesh-agent/config.json` | equals last intended config; unchanged across outages/refusals |
| Firewall apply | `cat /var/lib/pingmesh-agent/firewall-applied` | generation increments on an accepted pulled config and when `run` reapplies the stored firewall on start/restart; unchanged on refusal |
| Export watchdog independent | `stat -c '%y' /var/lib/pingmesh-agent/last-export` and `cat /var/lib/pingmesh-agent/last-export` | advances with Controller exports only, never because of a config poll |
| Controller serving | `journalctl -u pingmesh-controller \| grep 'config pull'` | no TLS handshake/request/store errors |
| Primary signing role | `journalctl -u pingmesh-controller \| grep 'config pull signing\|read-only'` | EWR logs signing enabled with its key id; FRA logs read-only serving |
| Both Controllers identical | `sha256sum <storage>/<metro>/current.json` on both; `curl ... \| sha256sum` | all sums match; `X-Config-Generation` matches |
| No rollout loss | Matrix/Triage plus `deploy/diagnose-pair <deploy> <src> <dst>` | no new Unreachable/Degraded spans at generation changes |

Measure poll freshness over 24 h (time between generation publication and `config-source.json` / shadow `fetched_at` updates should be within `poll_interval_secs + jitter_secs + timeout`).

## 5. Rollback procedures

### Immediate, per Probe (no new generation needed)

1. Stop applying pulls: set `"shadow": true` in `/etc/pingmesh/agent-pull.json` and restart `pingmesh-agent`, **or** remove the drop-in `config-pull.conf` and restart. To keep polling read-only, prefer `shadow: true`.
2. Reapply the previous config over SSH (still available throughout migration):
   ```
   ssh root@<probe> '/usr/local/bin/pingmesh agent apply-config --state-dir /var/lib/pingmesh-agent' \
     < /root/ams-config-backup.json
   ```
   `apply-config` writes `config.json` and applies the firewall atomically; it leaves `config-source.json`'s high-water generation alone. Therefore a subsequent poll of the same generation is `Unchanged` and cannot silently undo the SSH rollback.

### Deliberate fleet rollback through pull (preferred once pull is live)

Publish the previous desired config as a **new higher generation** on the Primary:

```
runuser -u pingmesh -- /usr/local/bin/pingmesh controller publish-config \
  --config /etc/pingmesh/controller.toml --metro ams --file /root/ams-config-backup.json
```

Agents accept it because its generation is higher. Never rewind `current.json`, rename generation files or delete `config-source.json`: the Controller store detects same-generation forks and Agents reject older/replayed generations.

### Controller outage or disagreement

Do nothing to config on Probes. Failed polls leave `config.json` and the firewall untouched, scheduled measurements continue, and exports keep the fail-closed watchdog satisfied. If one Controller is behind, Agents refuse its older generation and try the other URL. If both Controllers are unreachable for longer than 24 h, the existing export-based fail-closed behaviour applies as before; a config poll does not reset or replace it.

### Primary failover while config pull is active

1. On the old Primary, remove/stop its signing capability (take out `signing_key_file`/`signing_key_id`/`author` or stop it) before enabling the new Primary.
2. Confirm `storage_dir` is fully replicated; `sha256sum <storage>/<metro>/current.json` must match on both, and there must be only one `g<gen>-*` file per generation.
3. Move `primary = true`, signing seed and signing config to the new Primary; keep the same `trusted_keys`.
4. Restart both. Publish a new generation (or let fleet reconcile publish only if the wanted config changed) and verify the next poll is `applied`/`unchanged` with no fork error.
5. If a fork is reported (`forked generation N`), stop publishing, inspect both `g<N>-*` files, choose the intended generation and publish a new higher generation from the desired `AgentConfig` rather than deleting or editing a generation file.

## 6. Retirement gate for SSH config push

Do **not** set `distribution = "pull"` until all of the following are demonstrated and recorded:

- Every active Probe has `--pull-config`, non-shadow polling, and `config-source.json` at the latest published generation with a matching payload hash.
- Every active Probe has run with `config_pull` for at least 24 h across at least one controller restart/outage; `journalctl` shows no unexplained `config pull failed`, and `last-export` continued to advance within the normal collection cadence.
- Both Controllers' canonical `current.json` hashes matched on every check, and a test publish of a no-op config (or a changed canary config) was accepted by both Agents without fork/stale errors.
- At least one real config generation change (peer add/change) produced no rollout-induced Unreachable/Degraded Pair state and preserved the 120 s new-peer warmup.
- A rollback drill on a canary Probe passed: SSH rollback held against the same generation, and a deliberate `publish-config` of the previous config as the next generation was applied cleanly.
- All Probes' local `agent-pull.json` contain the correct `required_management_ips` and `management_ssh_port`; a test firewall generation omitting them was refused before mutation.
- An operator has confirmed the HTTPS listener is reachable only where intended and that token/TLS/signing-key rotation and revocation procedures have been exercised.

Then set `distribution = "pull"` on the Primary and restart it:

```toml
[config_pull]
distribution = "pull"
```

Verify over the next fleet reconcile that the Controller no longer invokes SSH `apply-config` (only exported/pulled data and management operations), that Agents still receive new generations, and that SSH remains available for export collection, traces, upgrades and emergency `apply-config` rollback. Keep SSH access and the legacy `apply-config` path even after retirement: this migration is about removing routine config push, not removing management access.
