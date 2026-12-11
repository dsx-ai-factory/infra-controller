# Pre-Ingestion Checklist

NVIDIA Infra Controller (NICo) ingestion is designed to handle hosts in most
starting states and to correct divergent settings itself. A machine that was
previously managed by another system, a NICo site that has since been rebuilt,
or a machine that was force-deleted can still carry state that blocks or
confuses ingestion. This page lists the known conditions and how to clear each
one before you [ingest the host](ingesting-hosts.md).

Use this page together with [Adding New Machines to an Existing
Site](../playbooks/stuck_objects/adding_new_machines.md), which covers firmware
and Secure Boot checks, and [Host Ingestion
Failures](../playbooks/stuck_objects/host_ingestion_failures.md), which covers
diagnosing a machine that is already stuck.

## Checklist

Check each item for the host, its BMC, and every DPU BMC before adding the
machine to the Expected Machines table.

| Item | Symptom if skipped | Action |
|---|---|---|
| [BMC credentials match what NICo has](#bmc-credentials) | `Unauthorized` or `AvoidLockout` during exploration | Reset the BMC to factory defaults, or store the BMC's actual password in NICo |
| [BMC addresses do not collide with other leases](#bmc-ip-addresses-and-dhcp-leases) | Duplicate IPs, or an exploration report that belongs to a different device | Release stale leases before resetting a BMC |
| [TPM identity is stable](#tpm-and-host-identity) | The host is recorded with an unexpected host ID, and re-ingestion produces a different one | Use a NICo release that includes the fix, or delete the stale machine record and re-ingest |
| [DPU is in a known state](#dpu-state) | `dpu_nic_mode_unknown` or `dpu_pf0_mac_missing` pairing blockers | Install a fresh DPU OS |

## BMC Credentials

NICo authenticates to each BMC with the factory-default credentials from the
Expected Machines table, then rotates the password to the site-wide credential.
See [What Happens After Approval](ingesting-hosts.md#what-happens-after-approval-ingestion-to-ready).
A BMC whose password was changed earlier fails that first login.

For a **host BMC**, either restore the vendor default username and password, or
put the BMC's real credentials in the Expected Machines entry. See
[Host BMC Password Requirements](../playbooks/stuck_objects/adding_new_machines.md#host-bmc-password-requirements).
If the credential store already has an entry for the BMC, that entry takes
precedence over the Expected Machines entry.

For a **DPU BMC**, either reset it to the default password, or tell NICo the
password it has:

- To reset the BMC, follow [Resetting DPU BMC password to
  default](../playbooks/stuck_objects/adding_new_machines.md#resetting-dpu-bmc-password-to-default---from-dpu-bmc).
- To update the password NICo holds for one BMC, use
  [`nico-admin-cli credential add-bmc`](../manuals/nico-admin-cli/commands/credential/credential-add-bmc.md)
  with `--kind=bmc-root`, the BMC's `--mac-address`, the BMC's actual
  `--username`, and `--password`. Always pass `--username`: if you omit it,
  NICo stores the credential under its own default username, not the BMC's.
  Use `--kind=site-wide-root` only to change the site-wide credential, which
  applies to all BMCs.

  <Note>
  The CLI accepts the password only as the `--password` argument, which can
  appear in process listings and shell history. Run the command only from a
  trusted host and clear the shell history afterward.
  </Note>

NICo cannot recover a BMC password that it was never given. If neither the
default nor the stored password works, reset the BMC.

## BMC IP Addresses and DHCP Leases

NICo allocates BMC addresses through its own DHCP service, and the record of
every lease is in the `nico-api` database. A new NICo site does not inherit
leases from a previous one. This matters when you rebuild a site and reuse the
same hardware:

- A BMC can keep using the address that the previous NICo site gave it.
- After you reset a BMC, the new site can assign it an address that another
  machine still holds from the previous site.

Before resetting any BMC on a rebuilt site, record the address and MAC of each
BMC, confirm that no two devices share an address, and reserve each recorded
address for its MAC or exclude it from the allocatable range. To reserve, add
the Expected Machine entry with its Fixed addresses before the BMC's first
DHCP or Static allocation on the new site and before you reset it. To exclude,
remove the addresses from NICo's allocatable ranges instead. See the [DHCP
Cutover Checklist](ip-and-network-configuration.md#dhcp-cutover-checklist) and
[Expected Machine Interfaces](expected-machine-interfaces.md).

If a collision occurs, follow
[DPU IP Conflicts](../playbooks/stuck_objects/host_ingestion_failures.md#dpu-ip-conflicts)
and [Stale Exploration
Record](../playbooks/stuck_objects/host_ingestion_failures.md#stale-exploration-record).

A reset of the BMC is a different operation from a factory reset. Use the
vendor's supported BMC cold-reset procedure and wait for Redfish to return
before retrying exploration.

## TPM and Host Identity

When the `scout` agent reports back, NICo replaces the temporary predicted host
ID with a stable one derived from the host's DMI serial data or its TPM
certificate. See [What Happens After
Approval](ingesting-hosts.md#what-happens-after-approval-ingestion-to-ready).
If the TPM reports different data on different boots, the stable ID can change
between ingestions, and NICo keeps the ID it recorded first.

Pull request [#3434](https://github.com/dsx-ai-factory/infra-controller/pull/3434)
changed how NICo reads the EK certificate when the standard tool path fails, so
that the fallback produces the same bytes as the normal path. On a release that
includes it, a TPM clear should not be necessary for this symptom.

<Note>
A machine that enrolled through the older fallback may have been recorded with
different bytes than the fixed code produces. Compare the host ID NICo holds
against the ID produced after upgrading before re-ingesting such a machine.
</Note>

Clearing the TPM does not change the host ID NICo has already recorded. On a
release without the fix, deleting the stale machine record and re-ingesting
captures the ID only as it is at that moment. It does not stabilize an ID that
changes between boots, so also resolve the cause of the changing TPM data or
host ID.

To delete the record of a host that is stuck before `Ready`, use the
[Destructive Recovery](../playbooks/stuck_objects/state_machine_debugging.md#destructive-recovery)
steps, after you understand what is blocking it. The unflagged
`machine force-delete` requires that no Instance is attached, may forcibly
restart the host, and is followed by a reboot through the BMC or Redfish so
discovery restarts. The [Decommissioning
Hosts](../decommissioning/hosts.md) procedure applies only to a host that has
reached `Ready`.

If you also need to clear the TPM, use the host vendor's documented procedure.
Many BMCs expose a staged BIOS attribute that clears the TPM at the next
reboot. The attribute name, the Redfish path, and whether an `If-Match` ETag is
required all differ by vendor and firmware, so read the current BIOS settings
from your BMC first and follow your vendor's documentation. Clearing the TPM
destroys keys that the host owns; do it only on a host that is not in use.

## DPU State

A DPU with an unknown or corrupt OS can fail pairing with the host. If Site
Explorer reports `dpu_nic_mode_unknown` or `dpu_pf0_mac_missing`, install the
NICo pre-ingestion BFB image. The procedure and its requirements are in
[Installing a Fresh DPU
OS](ingesting-hosts.md#dpu-related-issues-installing-a-fresh-dpu-os). For
firmware and Secure Boot checks, see [Adding New Machines to an Existing
Site](../playbooks/stuck_objects/adding_new_machines.md).

## Machines Returned by Force Delete

A force-delete leaves the machine in roughly the state it had when it was
deleted. Ingestion is expected to handle that state. If a re-ingested machine
does not reach `Ready`, check the items on this page, then follow [Host
Ingestion Failures](../playbooks/stuck_objects/host_ingestion_failures.md).
