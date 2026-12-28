# 21: Install guide and Vultr provisioning scripts

**What to build:** Someone with a Vultr account and this repository can get a working Pingmesh by following `README.md`, with no knowledge of the codebase.
- **README:** step-by-step install covering the Vultr API key, SSH keys, provisioning the Controller and Probe VMs, the netfilter rules and who applies them, day-2 operations, troubleshooting, and what is not verified.
- **`deploy/pingmesh-vultr`:** provisions through the Vultr API. Footprints: `--global`, `--continent`, `--metro` (one or several), `--interactive`, `--exclude`; manual VMs through `user-data` and `inventory --add`. Plan rule as ADR/ticket 12, per Metro, with pins. Idempotent; shows cost; asks before creating or deleting. Writes the CSV Inventory (ADR-0007).
- **`deploy/install-controller.sh`:** installs a Controller (ClickHouse, binary, key, config, systemd units, nftables) and turns its firewall on behind a safety timer.
- **Cloud-init (both the script's and `fleet::cloud_init`):** install `nftables`, turn ufw off.

**Blocked by:** None (tickets 12, 18 and 19 are done).

**Status:** resolved, with the limits under "Not verified".

- [x] README: install steps, SSH keys, netfilter, day-2, troubleshooting.
- [x] Provisioning: global, per continent, single Metro, interactive, manual; idempotent; cost shown; dry run.
- [x] Controller install: ClickHouse, service, firewall with safety timer, stage with the private key removed.
- [x] Tests: `python3 -m unittest discover -s deploy/tests` (fake Vultr API; stubbed system commands; `nft -c` on the generated rules).

## Answer

**Found while building:**
- Milan (`mxp`) has no shared-CPU plan in Vultr's public plan list, so the ADR rule skips it. A per-Metro pin (any non-IPv6-only plan offered there) overrides it.
- Vultr's stock Ubuntu may ship with ufw enabled. A packet must be accepted by every firewall hooked on input, so ufw would drop the Agent's port even with the Agent's nftables table allowing it. The image may also lack `nft`. Both cloud-inits now fix that.
- Spec out-of-scope item "Infrastructure-as-code for the Controllers' own VMs and ClickHouse" is narrowed accordingly.

**Not verified (no API key, no VM, no Docker in the build sandbox):**
- Vultr `POST /instances`, `POST /ssh-keys`, `DELETE /instances/{id}` and the instance fields, against a live account (fake server only; same gap as ticket 12's `unverified/` fixtures).
- The cloud-init on a live VM; the ClickHouse apt repository steps and the XML user's grants on a live VM; the systemd units; an end-to-end run.
- The change to `fleet::cloud_init` compiles but its crate's tests were not run (they need a ClickHouse container).
