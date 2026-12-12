# `nico-admin-cli machine force-delete`

*[Hardware commands](../../hardware.md) › [machine](./machine.md) › **force-delete***

## NAME

nico-admin-cli-machine-force-delete - Force delete a machine

## SYNOPSIS

```text
nico-admin-cli machine force-delete <--machine>
[-d|--delete-interfaces]
[-b|--delete-bmc-interfaces]
[-c|--delete-bmc-credentials]
[--delete-bmc-suppressions]
[--delete-retained-boot-interfaces]
[--release-preserved-addresses]
[--allow-delete-with-instance-type]
[--allow-delete-with-instance] [--wait-for-instance-dpu]
[--allow-delete-with-orphaned-dpf-crds] [-h|--help]
```

## DESCRIPTION

Force delete a machine

## OPTIONS

`--machine <MACHINE>`

Machine ID, or the IP address, MAC address, or hostname of a non-BMC
interface, of the host or DPU machine to delete. BMC addresses and
hostnames do not match. If no machine matches, Core returns
all_done=true without deleting anything, and the CLI reports success.

`-d, --delete-interfaces`

Delete interfaces.

`-b, --delete-bmc-interfaces`

Delete BMC interfaces.

`-c, --delete-bmc-credentials`

Delete BMC credentials. Only applicable if site explorer has configured
credentials for the BMCs associated with this managed host.

`--delete-bmc-suppressions`

Delete Site Explorer and DHCP BMC suppressions for the host/DPU BMC MACs
and underlay (OOB) MACs so rediscovery is not skipped.

`--delete-retained-boot-interfaces`

Delete retained boot-interface pairs for the host/DPU BMC and interface
MACs. Without this, deleted interfaces keep their boot targets for
re-ingestion.

`--release-preserved-addresses`

Release preserved address reservations for deleted interfaces instead of
parking them. Without this, an address marked for preservation is parked
so the same MAC can reclaim it on re-ingestion.

`--allow-delete-with-instance-type`

Delete Machine with an assigned Instance Type. This flag acknowledges
removing the Instance Type association.

`--allow-delete-with-instance`

Delete Machine with an attached Instance. This flag also allows removing
an assigned Instance Type and removes the attached Instance
control-plane record without first requesting a graceful workload
shutdown; force-delete cleanup may forcibly restart the host.

`--wait-for-instance-dpu`

Wait for all attached DPUs to acknowledge the Admin network
configuration before deleting a host that has an instance when force
deletion starts. Disabled by default. Service VPC interface cleanup
still requires current DPU network and DPF evidence without this flag
unless --allow-delete-with-orphaned-dpf-crds bypasses that cleanup.
Without Service VPC interfaces or a recorded wait, a fresh deletion
without this flag does not wait for DPU acknowledgements. A fresh
deletion without an instance does not wait.

Once recorded, the wait survives retries; omitting this flag cannot
cancel it. Only servers supporting this option enforce a recorded wait.
An older server can complete deletion without acknowledgement, even if a
newer server already recorded the wait.

An unavailable DPU can prevent completion indefinitely. The CLI waits 5
seconds between polling calls, with a nominal 20-minute retry limit. It
checks the limit after RPC calls, so slow calls can extend the total
time. A timeout does not cancel deletion. This flag still applies with
--allow-delete-with-orphaned-dpf-crds and does not replace
--allow-delete-with-instance.

`--allow-delete-with-orphaned-dpf-crds`

Allow force deletion to discard Core-owned Service VPC resources without
confirmed interface cleanup and continue when DPF resources cannot be
removed, including when DPF was used to ingest the host but is disabled
(dpf.enabled = false) in the Core site configuration. Orphaned DPF
resources can remain and require manual cleanup.

Consent applies only to the request that supplies this flag. The CLI
repeats it on each automatic poll. Repeat it on every manual retry until
deletion completes. Omitting it after the machine enters ForceDeletion
with retained Service VPC interfaces returns FailedPrecondition instead
of resuming interface cleanup.

This flag does not cancel a recorded --wait-for-instance-dpu requirement
or replace --allow-delete-with-instance.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli machine force-delete --machine fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli machine force-delete --machine fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg --delete-interfaces
nico-admin-cli machine force-delete --machine fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg --delete-interfaces --delete-bmc-interfaces --delete-bmc-suppressions --delete-retained-boot-interfaces
nico-admin-cli machine force-delete --machine fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg --allow-delete-with-instance-type
nico-admin-cli machine force-delete --machine fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg --allow-delete-with-instance
nico-admin-cli machine force-delete --machine fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg --allow-delete-with-instance --wait-for-instance-dpu
nico-admin-cli machine force-delete --machine fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg --allow-delete-with-instance --allow-delete-with-orphaned-dpf-crds
nico-admin-cli machine force-delete --machine fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg --delete-interfaces --release-preserved-addresses
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
