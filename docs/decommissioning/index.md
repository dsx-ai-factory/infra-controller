# Decommission NICo-managed hardware

Decommissioning is NICo's graceful cleanup step before force-deleting
or moving managed hardware. Use this workflow when
you intend one of the following outcomes:

1. The hardware is permanently leaving the site, either because it is moving to a new site or it is leaving service.
2. The hardware will be ingested from a clean pre-ingestion state into the same site.

After decommissioning begins, the hardware performs a series of cleanup steps
and reaches the terminal state `Decommissioning/Decommissioned`. NICo then
performs no further decommissioning actions.

NICo suppresses discovery and responses from its own DHCP service for the
device's associated interfaces until you remove the suppressions with force-delete.
Endpoints can remain reachable if they use static IP addresses or receive an
address from an external DHCP server. Complete any required network changes or
physical hardware removal before force-deleting the device records.

After cleaning up, use [force-delete](#force-delete-after-decommissioning) to remove a decommissioned device and its records from NICo.

## Choose a procedure

The following procedures document the Core `nico-admin-cli` workflow against the NICo
gRPC API.

- [Decommission Managed Hosts and DPUs](hosts.md): reset host firmware configuration,
  SuperNIC lockdown, DPU images, host and DPU BMCs, and managed credentials.
- [Decommission Managed Switches](switches.md): factory-reset NVOS and the switch BMC, then
  remove managed NVOS and BMC credentials.
- [Decommission Managed Power Shelves](power-shelves.md): factory-reset the shelf BMC or
  PMC, then remove its managed BMC credential.

## DHCP Suppression Acknowledgement

During decommissioning, NICo marks DHCP suppression as acknowledged when a DHCP
request for the suppressed MAC reaches the NICo API and NICo refuses address
allocation. The acknowledgement is an internal record. NICo does not send a
DHCPACK message to the device.

Each DHCP wait checks the relevant MAC addresses separately. A recorded DHCP
suppression acknowledgement for decommissioning satisfies the wait for that MAC.
Without that acknowledgement, the MAC must meet all these conditions for the
wait to complete:

- The MAC has at least one recorded interface.
- Every interface for that MAC has a current `static` allocation.
- No current address on those interfaces falls within any configured network prefix.

External fixed addresses normally use the `static-assignments` network segment,
but the wait checks address containment rather than segment membership. Managed
fixed or retained addresses, missing interfaces, and interfaces without a current
static allocation still require acknowledgement. An interface with an external
address in one address family and a managed address in the other also requires
acknowledgement. If acknowledgement is required and no DHCP request reaches the
NICo API, the controller remains in its DHCP wait state.

Verify that the endpoint sends DHCP requests to NICo's DHCP service and that
the service can reach the NICo API. Restore connectivity where either path
is blocked.

Completing the wait without acknowledgement leaves DHCP suppression recorded.
Decommissioning still performs the power cycle, reboot, or factory reset that
precedes each wait.

## Troubleshooting

If decommissioning stops progressing, check the device's controller state and
handler message to identify the blocked operation.

For DHCP wait states, refer to
[DHCP Suppression Acknowledgement](#dhcp-suppression-acknowledgement).

NICo retries temporary failures automatically. If an error persists or the message
requests manual intervention, check connectivity, credentials, and the procedure's
prerequisites. Resolve the reported problem, then monitor the device for progress.

If the workflow cannot recover automatically, resolve the failure and have the
lifecycle owner verify that the blocked cleanup operation completed before
manually advancing the controller state.

Before force-deleting a managed host during recovery, complete the applicable
[sanitization and hardware checks](hosts.md#after-decommissioning). If required
cleanup is still unverified, keep the host out of service and retain its
control-plane records.

If you force-delete and re-ingest a device, meet the prerequisites in the
[procedure for your device](#choose-a-procedure) before requesting
decommissioning again. Force-delete removes records and leaves unfinished
cleanup outstanding.

## Force-delete after decommissioning

Before force-deleting a managed host, complete the
[post-decommissioning verification](hosts.md#after-decommissioning),
including any required sanitization and hardware checks.

Use these commands when you are removing decommissioned hardware from a
site. They remove records associated with the device:
interfaces, suppressions, and retained boot entries where those exist.

Switch and power-shelf force deletion also removes the explored endpoints for
all addresses on their associated BMC interfaces, including IPv4 and IPv6.
This cleanup runs even without `--delete-interfaces`, so rediscovery performs
fresh exploration instead of reusing a completed exploration record. Endpoints
matching an expected power shelf skip pre-ingestion because power shelves use
manual setup.

Host:

```bash
nico-admin-cli -a <api-url> machine force-delete \
  --machine <host-machine-id> \
  --delete-interfaces \
  --delete-bmc-interfaces \
  --delete-bmc-suppressions \
  --delete-retained-boot-interfaces
```

Switch:

```bash
nico-admin-cli -a <api-url> switch force-delete \
  <switch-id> \
  --delete-interfaces \
  --delete-bmc-suppressions
```

Power shelf:

```bash
nico-admin-cli -a <api-url> power-shelf force-delete \
  <power-shelf-id> \
  --delete-interfaces \
  --delete-bmc-suppressions
```

**Expected result**: Control-plane records for that device are removed. If the
hardware is still present, Site Explorer can ingest it from the reset state.
