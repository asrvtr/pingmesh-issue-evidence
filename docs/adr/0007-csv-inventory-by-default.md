# CSV Inventory by default; Vultr API optional

Vultr API access isn't available everywhere we want Probes, and bulk-provisioning VMs by hand is acceptable. So the default Inventory is a CSV file, one row per Metro: `metro,ipv4,ipv6`, plus optional `name,continent,latitude,longitude` for sites that aren't public regions. The VMs are created by hand with the Controllers' shared SSH keys installed. The Primary walks the CSV, installs the Agent over SSH and pushes peer lists, exactly as it does for VMs it created through the API.

The Vultr API Inventory (ticket 12: plan selection, creating VMs, API Rebuilds) stays as an opt-in mode (`fleet.inventory = "vultr"`). Both modes feed the same Probe list, so everything downstream of the Inventory is identical.

## Consequences

- In CSV mode nothing creates or deletes VMs. A Metro missing from the CSV is simply not a Probe; one that can't be reached is reported and retried.
- A Rebuild is detected when a Metro's address changes in the CSV. `rebuild-probe --record-only` records one for a VM rebuilt behind the same address.
- Both Controllers need the same CSV. Keeping the copies in step is an operational task, for example config management.
