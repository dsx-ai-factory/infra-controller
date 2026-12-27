# Force Deleting and Rebuilding NICo Hosts

Use force deletion to remove NVIDIA Infra Controller (NICo) records for a host
and restart discovery. This can help when a host cannot recover from an error
or a software update requires rediscovery.

## Important Note

Force deletion is for operator recovery, not normal tenant or site-provider
instance release. It skips normal instance cleanup. It does not wipe the tenant
operating system or its data, and it does not ensure that tenant workloads stop.
BIOS cleanup can force-restart the host. Before reuse, verify that no tenant
workload is running, including after any recovery reboot.

To clean the host before removing its records,
[decommission the host](../decommissioning/hosts.md) first. Then follow
[Force Delete After Decommissioning](../decommissioning/index.md#force-delete-after-decommissioning)
for the required flags. The recovery steps below do not apply to decommissioning.

## Core Version Requirement

Server-side Instance consent and the Instance Type override require a Core build
containing [the forced-deletion safeguards in PR #5394](https://github.com/dsx-ai-factory/infra-controller/pull/5394).
Use the per-server `git_sha` verification procedure in
[Optional DPU Acknowledgement Wait](#optional-dpu-acknowledgement-wait), checking
for these changes in each server's build. CLI help or one load-balanced request
does not establish support on every server.

Older Core ignores unknown protobuf fields: it does not enforce the new
attached-Instance consent check or support the new Instance Type override.
REST performs its own checks against REST records before dispatch, but those
checks do not establish Core's current ownership state or replace Core's
server-side enforcement. During a mixed-version rollout, use only endpoints
that reach verified Core builds before relying on these safeguards.

Service VPC interfaces and their cleanup require the Core and DPU agent changes in [Reconcile Service VPC attachment readiness and cleanup](https://github.com/dsx-ai-factory/infra-controller/pull/9364). NICo v2.4.x and earlier releases do not include these changes. NICo v2.4.x rejects new Service VPC attachments. NICo v2.2.x and v2.3.x do not recognize Service VPC interface requirements or VPC selections and can accept a DPF Helm service definition or attachment without them. The NICo v2.5.0 release candidates include them. Before creating Service VPC interfaces, upgrade every Core replica that receives requests or reconciles observations, and the DPU agents on the target hosts, to a release that includes these changes. Stop any Core replica that runs an earlier release. To check a Core replica, run `nico-admin-cli --api-url <server-url> version` against that server and read `build_version` in the `carbide-api` result. To check the DPU agents, run `nico-admin-cli dpu versions` and read the `Agent` column for the target hosts' DPUs.

Do not downgrade any Core replica to a release without these changes while Service VPC interfaces exist or a force deletion is pending. Such a release can replace the complete NVIDIA DOCA Platform Framework (DPF) Helm observation, erasing the Kubernetes Node identity that NICo recorded for each DPU and any detected finalizer-bypass evidence. NICo v2.4.x rejects default force deletion while Service VPC interfaces remain, and earlier releases force-delete the Instance without confirming Service VPC interface cleanup. Such a release also cannot read the `PowerOffObserved` reset phase that a pending force deletion can leave on the host. Before downgrading, detach the networked extension services from Instances that are not terminating and wait for confirmed Service VPC interface cleanup. Finish each pending force deletion with a release that includes these changes by polling until `all_done=true`.

## Force-Deletion Steps

Use these steps to delete the host's records and restart discovery.

### 1. Obtain access to `nico-admin-cli`

Access `nico-admin-cli` on your NICo deployment.

### 2. Execute the `nico-admin-cli machine force-delete` command

The command removes most machine and instance records from the database and cleans up associated CRDs. You can identify the host or DPU by machine ID, or by the hostname, MAC address, or IP address of one of its non-BMC interfaces. BMC addresses and hostnames do not identify a Machine. NICo deletes the host and its DPUs together. If it cannot find a host for the specified DPU, it deletes only that DPU. The response lists the affected machine and instance IDs and, when available, the host's BMC IP. If no Machine matches, the API returns `all_done=true` with no machine IDs and deletes nothing, and the CLI still reports success.

By default, the API rejects a Machine assigned to an Instance Type or attached
to an Instance with `FailedPrecondition`. Add `--allow-delete-with-instance-type`
to remove the Instance Type association. `--allow-delete-with-instance` implies
that override and removes the attached Instance control-plane record without
first requesting a graceful workload shutdown. These checks also apply to the
host when the query identifies one of its DPUs.

By default, retained Service VPC interfaces defer deletion until their cleanup is confirmed. [Default Service VPC Cleanup](#default-service-vpc-cleanup) describes that requirement and the explicit orphan override. If no Service VPC interfaces remain and no earlier force-delete request for the host saved a `--wait-for-instance-dpu` wait, deletion does not wait for a DPU response. To require every attached DPU to acknowledge Admin networking, refer to [Optional DPU Acknowledgement Wait](#optional-dpu-acknowledgement-wait) before running the command.

This example assumes that the host has no Instance Type association or attached
Instance:

```bash
/opt/nico/nico-admin-cli -a https://127.0.0.1:1079 machine force-delete --machine="fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
```

To also remove interfaces, BMC interfaces, BMC suppressions, and retained boot
targets for a full rediscovery, use these flags:

```bash
/opt/nico/nico-admin-cli -a https://127.0.0.1:1079 machine force-delete \
  --machine="fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg" \
  --delete-interfaces --delete-bmc-interfaces \
  --delete-bmc-suppressions --delete-retained-boot-interfaces
```

For re-ingestion, leave the command as shown: deleting an interface parks its Preserved addresses for the same MAC. Use `--release-preserved-addresses` only to free all Preserved addresses attached to the interfaces you are deleting. It requires `--delete-interfaces`, `--delete-bmc-interfaces`, or both. The CLI repeats the flags while polling; if you rerun a pending deletion manually, repeat the flags you intend to apply. To free just one address, let deletion park it, then [inspect and release the matching MAC and IP](../provisioning/expected-machine-interfaces.md#preserve-a-dhcp-address). The force-delete flag does not release addresses that were already parked.

### 3. Power-cycle the host through its BMC

Wait for the force-delete CLI to finish successfully before continuing.

Use [`nico-admin-cli redfish ac-power-cycle`](../manuals/nico-admin-cli/commands/redfish/redfish-ac-power-cycle.md)
with the returned BMC IP and current BMC credentials. This command connects
directly to the BMC and does not require the deleted machine record.

When Site Explorer configured BMC credentials for the host, force-delete
retains the last set in Vault by default so the site controller can continue
to access the device. If no credentials were configured, there is nothing to
retain and the site controller cannot access the BMC through Vault. The
optional `--delete-bmc-credentials` flag deletes configured credentials; do
not use it until any required device recovery is complete.

After the first reboot, the DPU should boot into the NICo discovery image and
start discovery. Reboot a second time to start host discovery. After both steps,
the host should be rebuilt and available.

## Default Service VPC Cleanup

When an Instance retains Service VPC interfaces, force deletion marks the service attachments for removal, marks the Instance for deletion, and requests Admin networking. The API returns `all_done=false` while retaining the Instance, the Machine records, and service-network allocations. The host remains outside `ForceDeletion` so the machine controller can reconcile Service VPC interface cleanup and continue active DPU reprovisioning.

Before reclaiming an attachment, the controller requires current evidence for every DPU recorded for its Service VPC interfaces:

- Placement labels are observed withdrawn from the expected `DPUDevice`.
- DPU network acknowledgements match the required configuration and Service VPC interface UUID set. Whole-Instance retirement on the primary DPU in Admin networking uses the current host-network acknowledgement instead.
- NICo confirms through DPF that the expected `DPUServiceChain` registration, `DPUCluster`, and `ServiceChainSet` still exist, and that the DPU's Kubernetes `Node` keeps the UID that NICo recorded before placing the service, or during cleanup if no UID was recorded earlier (the retained Node). The current `ServiceChainSet` generation acknowledges exclusion before a complete, fresh list confirms no relevant `ServiceChain` remains.

The [service-network acknowledgement contract](../manuals/dpu_extension_service.md#dpf-helm-attachment-status) describes what a DPU network acknowledgement confirms. The acknowledgement does not prove Dynamic Host Configuration Protocol (DHCP) listener readiness or lease delivery, service networking through the Container Network Interface (CNI), Pod health, Host-Based Networking (HBN) health after application, or traffic forwarding.

A missing `DPUDevice`, missing `Node`, or stale acknowledgement does not independently establish cleanup. Persisted evidence of finalizer bypass blocks reclamation even if a later list contains no `ServiceChain`. An unavailable DPU or configured but unreachable DPF observer can leave cleanup pending indefinitely. The controller retains Service VPC interface addresses and any still-referenced shared VPC-DPU loopbacks until cleanup permits reclamation.

These checks require the retained Node to remain present with the same UID. They assume that DPF cleanup finalizers run normally and that no other path forwards the service traffic. NICo cannot detect a manually removed finalizer after the resource is already gone.

If DPF was used to ingest the host and DPF is disabled on the API server (`dpf.enabled = false` in the Core site configuration), force deletion returns `FailedPrecondition` before saving removal or changing the Machine state, whether or not Service VPC interfaces remain. Restore the DPF configuration or explicitly accept orphaned resources as described below. If DPF is enabled but the API server cannot reach it, the API server can accept the initial request and leave cleanup pending.

### Explicit Orphan Override

Use `--allow-delete-with-orphaned-dpf-crds` to skip the Service VPC interface cleanup wait when you accept deletion of the Core-owned Service VPC records and allocations without confirmed Service VPC interface cleanup. The option also permits deletion when DPF is disabled on the API server, or when DPF resource removal fails or remains incomplete. Orphaned DPF resources can remain and require manual cleanup.

The following command also acknowledges deletion of the attached Instance:

```bash
/opt/nico/nico-admin-cli -a https://127.0.0.1:1079 machine force-delete \
  --machine="fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg" \
  --allow-delete-with-instance --allow-delete-with-orphaned-dpf-crds
```

Orphan consent applies only to each request that supplies the flag. Repeat the flag on every manual retry until deletion completes. The CLI repeats the selected flags while polling automatically. After an orphan override enters `ForceDeletion` with retained Service VPC interfaces, omitting the override returns `FailedPrecondition`. The terminal state cannot resume normal Service VPC interface cleanup. The override does not cancel a recorded `--wait-for-instance-dpu` requirement or replace Instance deletion consent.

## Optional DPU Acknowledgement Wait

Deleting records does not prove that a DPU has stopped forwarding tenant traffic. Add `--wait-for-instance-dpu` to require acknowledgement of the current Admin network configuration. The flag defaults to false.

If an instance exists when you start deletion with this flag, the API requests
the Admin network configuration. It keeps the instance and machine records until
every attached DPU confirms that configuration. While waiting, the API returns
`all_done=false`. A new deletion without an instance does not wait, even with
the flag.

This optional wait is separate from default Service VPC interface cleanup. Service VPC cleanup still requires its current network and DPF evidence when this flag is omitted. Conversely, a saved `--wait-for-instance-dpu` wait still applies when `--allow-delete-with-orphaned-dpf-crds` bypasses Service VPC interface cleanup.

Acknowledging Admin networking does not confirm Service VPC interface withdrawal on secondary DPUs when `--allow-delete-with-orphaned-dpf-crds` bypasses Service VPC interface cleanup. Returning to Admin does not shut down the tenant operating system or wipe its data.

**Before you use the wait.** Check the build on every API server that can receive
the command or its retries. Run this read-only command against each server
directly, replacing the example address with that server's endpoint:

```bash
nico-admin-cli --api-url https://api-server.example.com:1079 version
```

Read `git_sha` in the `carbide-api` result. Use your deployment's build records
or source history to confirm that revision includes commit
`47b8097a8252bd866c1fb02942bfe1945cb9be0e` from
[Add an Optional DPU Wait to Machine Force Deletion](https://github.com/dsx-ai-factory/infra-controller/pull/7147).
Checking the CLI's help or one load-balanced request does not confirm support
on every API server. If you cannot verify a server's build, do not rely on the wait.

Older servers ignore both the flag and a wait saved by a newer server. During a
rolling upgrade or after a downgrade, an older server can delete records without
DPU acknowledgement.

Deletion consent and the DPU wait are separate choices:

- `--allow-delete-with-instance` acknowledges deleting an allocated instance.
  It does not enable the wait.
- `--wait-for-instance-dpu` enables the wait. It does not grant deletion consent.

The API enforces deletion consent for machine ID, hostname, MAC address, and IP
address queries, including queries that identify a DPU associated with the host.

To request both, use the following command:

```bash
/opt/nico/nico-admin-cli -a https://127.0.0.1:1079 machine force-delete \
  --machine="fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg" \
  --allow-delete-with-instance --wait-for-instance-dpu
```

**Completion and recovery.** Wait for the CLI to finish successfully before
continuing to the power cycle. It waits 5 seconds between polling calls, with a
nominal 20-minute retry limit.
The CLI checks that limit after each RPC call, so a slow call can extend the
total time. An RPC error also makes the CLI exit and can leave the result unknown.

Stopping the CLI or reaching its time limit does not cancel deletion. After the API saves the wait, the wait remains in effect across retries, API restarts, and later removal of the Instance. Omitting `--wait-for-instance-dpu` on a retry does not cancel it. An unavailable DPU can leave the deletion pending indefinitely. During default Service VPC cleanup, the host remains outside `ForceDeletion` while active DPU reprovisioning can continue. After cleanup or an explicit orphan override, pending Admin-network acknowledgement leaves the host in `ForceDeletion`. You cannot cancel the deletion.

If the command stops before completion, resolve the reported error or restore DPU and DPF communication. Resume pending host deletion with `--machine` set to the printed `managed_host_machine_id` when available. If the deletion targeted a DPU that has no associated host, use the DPU machine ID printed in the response. Preserve all original flags, including any explicit orphan override. If the CLI printed no machine ID, confirm that the IP address, MAC address, or hostname still identifies the original Machine before you pass it to `--machine` again. A value that matches no Machine returns `all_done=true` without deleting anything.

The machine controller reconciles Service VPC interface cleanup in the background, but another force-delete request is required to finish force deletion after cleanup. The CLI sends one on each poll. Keep polling until `all_done=true` and wait for the CLI to finish successfully before power-cycling the host.

## REST API Deletion and Retained-Record Recovery

Provider Admins can force-delete a Machine through
`DELETE /v2/org/{org}/nico/machine/{machineId}?force=true`.
The Site must be Registered when starting a deletion. An assigned Instance Type
requires `allowDeleteWithInstanceType=true`. An attached Instance requires
`allowDeleteWithInstance=true`, which also permits its Instance Type removal.
A loss of capacity below Allocation Constraints separately requires
`allowDeleteWithAllocation=true`. These acknowledgments do not wipe tenant data
or guarantee that the workload stops.

Before contacting Core, REST reports the Machine as `Initializing` with the
message `Machine is being force deleted` and marks it unusable by Tenants.
Automatic and batch Instance placement skip it. A Machine already missing on
Site keeps its status. An Instance override retains the REST records even when
no Instance is attached. An Allocation override retains them when capacity
would be insufficient. Allocation Constraints remain owned by their existing
owners.

HTTP `202` confirms Site deletion completion. It does not mean retained REST
records have been removed. Retained records report the Machine as missing on
Site with status `Error`, as the next inventory would. A retained Machine keeps
counting toward Allocation capacity until its Instance Type association is
removed. HTTP `409` with `Retry-After: 5` means Core confirmed incomplete
cleanup. Wait at least five seconds and repeat the same forced DELETE. The
caller must continue the operation. REST does not schedule another attempt
automatically.

Forced requests for the same Machine join a Core deletion that is still
running. After a timeout or transport error, repeat the forced DELETE. Core
treats a Machine it has already deleted as a completed deletion, so the retry
finishes the REST cleanup.

To remove retained REST records:

1. Have the owners remove the retained Instance. Existing quota guards may
   require the owners to reduce or rebalance Allocation Constraints first.
   This cleanup does not delete Allocation records.
1. Repeat the forced DELETE with `allowDeleteWithInstanceType=true` instead
   of `allowDeleteWithInstance`. Dropping `allowDeleteWithInstance` also drops
   the Instance Type removal it permits, so a retained Instance Type
   association is otherwise rejected. Ordinary
   `DELETE /v2/org/{org}/nico/machine/{machineId}` also removes the records
   once the Machine has been missing on Site for 24 hours without an Instance
   or Instance Type.

If Core rediscovers the Machine before the records are removed, inventory
restores it as a present Machine. A repeated forced DELETE then deletes it on
the Site again. The direct `nico-admin-cli` polling and recovery behavior
described above is separate from this REST workflow.

The REST API does not offer the orphan override. A forced DELETE for a host with retained Service VPC interfaces returns HTTP `409` until [default Service VPC cleanup](#default-service-vpc-cleanup) completes. If DPF was used to ingest the host and DPF is disabled on the API server, Core rejects every forced DELETE for that host, with or without Service VPC interfaces, and REST returns HTTP `412`. A forced DELETE also returns HTTP `412` after an earlier orphan override moved the host to `ForceDeletion` with retained Service VPC interfaces. Repeating the request does not resolve either rejection. Restoring the DPF configuration resolves only the first. To resolve either, finish the deletion with `nico-admin-cli machine force-delete --delete-interfaces --delete-bmc-interfaces` and the [explicit orphan override](#explicit-orphan-override). These options match the interface cleanup that the forced DELETE requests. Then repeat the forced DELETE so REST finishes its cleanup.

## Reinstall OS Steps

Deleting and recreating a NICo instance can take upwards of 1.5 hours. However, if you do not need to change the
PXE image you can reinstall the OS in place and reuse your allocated system. All the other information about your
instance will stay the same. *This procedure will delete any data on the host!*

The following steps can be used to reinstall the host OS on a NICo host:

### 1. Obtain access to the `nico-admin-cli` tool

See nico-admin-cli access on a NICo deployment.

### 3. Execute the `nico-admin-cli instance reboot --custom-pxe` command

```text
nico-admin-cli -f json -c https://127.0.0.1079/ instance reboot --custom-pxe -i 26204c21-83ac-445e-8ea7-b9130deb6315
Reboot for instance 26204c21-83ac-445e-8ea7-b9130deb6315 (machine fm100hti4deucakqqgteo692efnfo7egh7pq1lkl7vkgas4o6e0c42hnb80) is requested successfully!
```
