# Agent-pulled signed configuration over HTTPS

Relates to [ADR-0002](0002-long-running-agent-pulled-over-ssh.md) (the fleet's first channel), [ADR-0003](0003-two-controllers-manual-primary.md) (two independent Controllers, Primary chosen by hand), [ADR-0006](0006-host-firewall-instead-of-vultr-firewall-group.md) (host firewall), and [`crate::config_pull`](../../crates/controller/src/config_pull.rs) / [`pingmesh_export::config_pull`](../../crates/export/src/config_pull.rs).

## Context

Every Agent already runs continuously: it builds its pingers from `config.json`, re-reads it locally, measures on its own clock, buffers 24 h of Windows and fails closed only when no `export` has been pulled for 24 h. Changing its peer list or limits today requires the Primary to run `pingmesh agent apply-config` over an inbound SSH session (`AgentTransport::apply_config`, `SshTransport`). That means every Probe must accept inbound SSH from the Controllers and the config channel shares the management channel. Rollout of a new peer list is also serialised through one Controller.

The goal of issue #36 is an opt-in, outbound-only configuration control plane that keeps the existing measurement, export, firewall, rate-limit, failure and upgrade designs intact. Export collection, traces, upgrades and Kafka remain out of scope.

## Decision

### Transport and per-Probe identity

- **HTTPS pull, outbound from the Probe.** An opted-in Agent polls one or both Controllers (`urls`, tried in order) with `GET /agent/config/<metro>`. The Controller listens on a dedicated `[config_pull] bind` address; it never initiates a connection to the Probe for config.
- **TLS server authentication is mandatory.** Agents pin a configured CA (`ca_cert`) and keep normal hostname/IP validation on (`rustls` webpki against the configured certificate's subject/SAN). Plain `http://` is refused. Certificate rotation is a normal TLS server-certificate replacement and Agent restart; the CA is local, root-owned configuration.
- **Per-Probe bearer tokens.** Each Probe has a token file (`token_file`, recommended mode 0600); the Controller keeps one `<metro>.token` under `tokens_dir` and compares in constant time. The token file is re-read on every poll, so **rotation is replacing the file** and **revocation is removing or changing it** (the Probe gets 401/403, keeps its last-known-good config, and retries with backoff). A token for another Metro is rejected (401/403), and a valid envelope for another Metro is additionally rejected by the Agent's signed `metro` binding.
- **mTLS was considered and deferred.** Per-Probe client certificates would add a CA, issuance/rebirth lifecycle and cert reload to every Probe; the bearer token plus the signed, Metro-bound envelope gives an explicit revocable identity over an already-authenticated TLS channel with far less fleet machinery. mTLS can be added behind the same endpoint later without changing the envelope.

### Signed config envelope

`ConfigEnvelope` is canonical compact JSON with a versioned schema:

| Field | Meaning |
|---|---|
| `schema_version` | Envelope schema, currently 1. An unknown version is refused. |
| `format_version` | `AgentConfig` payload format, currently 1. |
| `metro` | Target Probe identity. Must match both the request path and the Agent's local `metro`. |
| `generation` | Monotonically increasing `u64`, starting at 1. |
| `author` | Controller identity that authored the generation (e.g. `ewr`). |
| `issued_at` | Unix seconds the Primary issued it; a value >300 s ahead of the Agent clock is refused. |
| `key_id` | Identifier of the Ed25519 signing key. Unknown ids fail closed. |
| `payload_sha256` | Lowercase hex SHA-256 of the exact UTF-8 payload bytes. |
| `payload` | Canonical JSON text of `AgentConfig`, carried as a string so whitespace/order/unknown-field games cannot change what was signed without changing the digest. |
| `signature` | Lowercase hex Ed25519 signature over a domain-separated canonical header (`pingmesh.agent-config.envelope.v1\0` + the fields above except `signature`). |

- **Size limits.** An envelope body is capped at 512 KiB before JSON parsing; the payload is capped at 256 KiB before signing and after verification. HTTP responses are read with the same bound; oversize bodies fail closed.
- **Verification order.** Decode with caps → schema/format → Metro match → generation non-zero / author / issued-at skew → payload cap → SHA-256 match → trusted `key_id` → Ed25519 signature → parse `AgentConfig` → payload `AgentConfig.metro` matches envelope `metro`. Anything else (tampered signature, wrong key, malformed config, oversize, wrong Probe, older or forked generation) leaves `config.json` and the firewall untouched.
- **Key rotation.** Both Controllers and Agents carry a `trusted_keys` map. Add the new public key to both Controllers and rollout it to Agent `agent-pull.json` files *before* changing the Primary's `signing_key_id`; keep the old key trusted until every Probe has the new trust set, then remove it. No online key-revocation list is needed for a key compromise if the trust-set update is rolled out; emergency response is remove the key id from Agent config and rotate the token/TLS cert too.

### Monotonic generation, replay and deliberate rollback

- The Agent persists `config-source.json` (`generation`, `payload_sha256`, `key_id`, `author`, `issued_at`) only after a generation is applied. A generation **lower** than the persisted high-water mark is refused (`older config generation ... refused`). A generation **equal** to the high-water mark with the same payload is a no-op (`Unchanged`, also served as HTTP 304 via `If-None-Match`); an equal generation with a different payload is refused as a replay/fork.
- **Genuine rollback is a new, higher generation.** An operator who wants to roll back to yesterday's config publishes yesterday's `AgentConfig` as generation `N+1`; every Agent accepts it as newer. Replaying or rewinding an older envelope, or editing `current.json` backwards, is refused by the Controller store and by Agents.
- **Local SSH rollback stays possible.** `pingmesh agent apply-config` over SSH still writes `config.json` and applies the firewall immediately, and it does **not** lower or clear `config-source.json`. A later poll of the same server generation is `Unchanged` and cannot silently undo the SSH rollback. Pull takes over again when a new higher generation is published or the pull drop-in is re-enabled. Disabling pull is immediate rollback (`shadow: true` or remove the drop-in).

### Canonical storage and two Controllers

- **One canonical directory per fleet**, `[config_pull] storage_dir`, replicated between the Controllers (shared storage or an operator/VCS sync; the binary itself does not replicate it). Layout per Metro:
  - `g<20-digit generation>-<first 16 hex of payload_sha256>.json` — immutable generation bytes, created with `create_new` and `fsync`;
  - `current.json` — exact canonical bytes served, replaced atomically by rename.
- **Only the Primary publishes.** `[config_pull]` validation refuses a `signing_key_file`/`signing_key_id`/`author` on a non-Primary Controller, and `publish-config`/fleet publishing require `primary = true`. A secondary serves the shared directory read-only.
- **Both Controllers serve byte-identical generations.** Both read the same `current.json`; the ETag is derived from both the generation and the signed payload digest (`"<20-digit generation>-<payload_sha256>"`), and `X-Config-Generation` names the generation. Including the generation means a newer generation with an unchanged payload gets a new ETag and is fetched (200) rather than hidden behind a 304. `serve_bytes` re-verifies the stored envelope and checks every generation file: two files for the same generation with different hashes are a **fork** and are refused (503) rather than served. `current.json` must match its immutable generation file and must not be behind the highest stored generation.
- **Manual Primary failover.** Stop the old Primary's config publishing (or remove its signing key) before moving the key; ensure the canonical directory is fully replicated; compare `sha256sum <storage>/<metro>/current.json` on both Controllers before enabling `distribution = "pull"` on the new Primary. If two Primaries ever publish the same next generation independently, the store detects two hashes for that generation and fails closed instead of serving either.

### Polling, jitter, ETag and failure behaviour

- Default `poll_interval_secs = 300`, `jitter_secs = 30`. Jitter is deterministic from `metro` and poll index over `0..=jitter_secs`, so Probes configured identically do not poll in lockstep and a restart cannot synchronise them into a thundering herd.
- The Agent sends `If-None-Match` with the ETag of its last accepted generation (`"<20-digit generation>-<payload_sha256>"`); a `304` means that exact generation and payload are still current (`Unchanged`). A newer generation always gets a `200`, even if its payload digest is unchanged, so a deliberate rollback/reapply or key rotation at generation `N+1` is applied and recorded. On any failure it uses exponential backoff from 5 s to 300 s (both configurable). Request/TLS timeout defaults to 10 s.
- With multiple `urls`, a network error, 401/403, invalid envelope or **stale/forked** generation from one Controller is logged and the next Controller is tried. If every Controller fails, the last-known-good `config.json`, `config-source.json` and firewall stay exactly as they were, and the error is logged; scheduled Pings continue because `run` only reads the local `config.json`.
- If Controllers disagree, the Agent only ever moves to a higher valid generation. A lagging Controller returning an older generation is refused, then the other URL is tried; no downgrade occurs.
- **The fail-closed watchdog is unchanged.** Pulling configuration never records an `export` and never writes `last-export`; `pingmesh agent export` is still the only thing that resets the 24 h fail-closed timer. Conversely, a successful export while config polling is down keeps the Agent measured and pinging with its last-known-good config.

### When a downloaded generation is applied and firewall safety proof

1. Verify the envelope and monotonic generation (nothing mutated).
2. If the pulled config has a `HostFirewall`, require a **local pre-apply management-access proof** from the Agent's root-owned `agent-pull.json`: `required_management_ips` must be non-empty, the firewall's `ssh_port` must equal the local `management_ssh_port`, and the firewall must admit SSH from every required management IP (via `controller_ips` or `admin_cidrs`). This replaces the old `SSH_CONNECTION` session check for the pull path; any failure refuses the whole generation before `nft` is run, so previous rules and config stay together.
3. Apply the firewall transaction (`nft -f` replaces the Agent's `inet pingmesh` table atomically), record `firewall-applied`.
4. Atomically replace `config.json`, then write `config-source.json`. The running Agent notes the changed config on its next 500 ms tick and runs its existing apply path: pingers/listeners update, and new peers still get the 120 s `PEER_WARMUP` (ADR-0009). Configuration changes therefore do not create rollout-induced loss.

The legacy SSH `apply-config` keeps its `firewall::check_session` unchanged, so old push and new pull coexist during rollout. `apply_config` does not touch `config-source.json`.

### Shadow mode and fleet distribution modes

- `agent pull-config --shadow` (or `shadow: true` in the local pull config) verifies and compares the fetched generation with the active `config.json`, writes `shadow-config.json` (`generation`, hashes, `equivalent`, `issued_at`), and never touches `config.json`, `config-source.json` or nftables. Every poll refreshes `shadow-config.json` including 304/same-generation polls, recomputing `equivalent` against the active config so an SSH rollback or drift is visible. This is migration stage 2.
- `[config_pull] distribution` controls what the Primary's fleet reconciliation does once `bind` is enabled: `ssh` (default: unchanged), `dual` (publish signed generation + keep SSH `apply-config` as rollback), `pull` (publish only; retire routine SSH config push). In `dual` mode a publish failure is reported but does not skip the SSH `apply-config` rollback push, and the next reconcile retries publishing. SSH is still used for export collection, traces, upgrades and emergency management in every mode.

## Threat model

| Asset / goal | Threat | Mitigation | Residual / operator action |
|---|---|---|---|
| Config authenticity and integrity | Network attacker (MITM) or compromised network path | Pinned CA + hostname TLS; Ed25519 signature over domain-separated header; SHA-256 payload binding; schema/format checks; max sizes | Trust comes from the CA and `trusted_keys` files; protect them as root-owned config |
| Wrong Probe / cross-Probe replay | Stolen or misrouted response or token | TLS + per-Probe bearer token; signed `metro` must match request path and Agent identity; server only serves `/agent/config/<metro>` after token check | Bearer token theft grants read of that Metro's signed config until rotated; rotate token file |
| Rollback / replay attack | Old valid generation replayed by a rogue or stale server | Persisted generation high-water mark; equal generation with different hash refused as fork; ETag is only a cache hint; Controller store refuses same-generation forks | Deliberate rollback is a new higher generation, never a rewrite of history |
| Malicious or mistaken firewall change | Signed but destructive firewall config (wrong Controller IP, changed SSH port) | Local `agent-pull.json` `required_management_ips`/`management_ssh_port` proof before mutation; fail before nft; SSH session check still guards push | Keep local pull config immutable/root-only and include every management path |
| Malformed / oversize config | Crash or resource exhaustion | 512 KiB body cap before parse, 256 KiB payload cap, bounded HTTP headers/response, JSON schema/size validation | A compromised signing key can still send syntactically valid but operationally bad config; rotate key and roll back as N+1 |
| Forked config after failover | Two Primaries publish different generation N | Only Primary may hold signing key (load-time refusal); store detects two hashes for a generation and fails closed; failover procedure compares current hash | Operator must replicate canonical dir before failover; a shared single-writer key is the real guard |
| Confidentiality of config/token | Eavesdropping on the management network | TLS for all config/token traffic; tokens and signing seed not logged | Tokens are bearer credentials in files; filesystem permissions matter |
| Controller/server key compromise | Attacker serves forged config | Unknown `key_id`/invalid signature refused; trust-set rotation plus re-provisioning | No OCSP/CRL; remove key id from Agent trust set and rotate TLS/token |
| Denial of service against Controller endpoint | Connection flood / slowloris | Connection semaphore (64), TLS handshake timeout 10 s, request read timeout 5 s, header cap 16 KiB, request size cap | No per-IP rate limit in this increment; bind the listener behind the Controller's network/firewall policy |
| Agent disk tampering | Local attacker rewrites `config.json` or `config-source.json` | Root-owned state dir; signatures only protect downloads, not local root | Same trust as OS root/SSH management |
| Watchdog coupling | Config outage stops pinging or config poll resets fail-closed | Pull never writes `last-export`; `export` remains the only watchdog input; failed pull leaves `config.json` | Existing 24 h fail-closed test still applies |

## Considered options

- **Pushing signed config over the existing SSH channel.** Keeps one channel but does not remove inbound SSH or the Controller's privileged login; rejected by the goal.
- **Serving config from ClickHouse or per-Controller independent stores.** Rejected because two independently authored stores can fork silently on failover; the immutable generation store with hash-in-name and fork refusal is simpler to audit.
- **Client certificates (mTLS) first.** Stronger credential separation, deferred for fleet certificate lifecycle; the bearer-token + signed-envelope path is explicit and revocable now and mTLS can be layered on later.
- **Accepting equal generation with changed payload or allowing generation rewind for rollback.** Rejected: that is exactly replay/fork. Rollback is represented as a new generation.
- **Using only the local firewall list (`controller_ips`) to prove management safety.** Rejected: that list comes from the very signed config being applied. The proof comes from root-owned local pull config instead.
- **Recording config polls in `last-export`.** Rejected: the fail-closed watchdog means "a Controller is collecting results", not "a Controller is reachable for config".

## Consequences

- Existing deployments are unchanged until `[config_pull]` is configured and a Probe opts in with `--pull-config` (or `agent pull-config`). SSH push remains available as the rollback path for the whole migration.
- The canonical store must be replicated between the two Controllers; the binary checks forks/inconsistency but does not copy files.
- Operators have several small files to provision per Probe (CA, token, trusted keys, local pull config with required management IPs) and per Controller (TLS cert/key, token directory, signing seed on the Primary only).
- The HTTPS endpoint uses a small purpose-built HTTP/1.1 handler (GET only, bounded headers/body) rather than the UI router; it is opt-in on its own bind address.
- Migration stages, exact commands, logs/files to inspect, rollback drill and retirement gate are in [`docs/runbooks/config-pull-migration.md`](../runbooks/config-pull-migration.md).
