# `nico-admin-cli instance update-extension-services`

*[Tenant commands](../../tenant.md) › [instance](./instance.md) › **update-extension-services***

## NAME

nico-admin-cli-instance-update-extension-services - Replace an
instance's extension services

## SYNOPSIS

```text
nico-admin-cli --cloud-unsafe-op <USERNAME> instance update-extension-services --instance <INSTANCE> <--extension-service <SERVICE_JSON>|--detach-all>
```

## DESCRIPTION

Replace the entire active extension-service list. Use this command only
on non-production sites. Direct changes to Core can leave the cloud
database out of sync. Changing the list requires an instance in Ready
with no deletion request. The CLI submits the full instance config with
the version it read. Core rejects the update if that version changed.
Put --cloud-unsafe-op `<USERNAME>` before instance. Supply one or more
--extension-service selections or use --detach-all. Repeat
--extension-service for each service and version to keep, with one
selection per service ID. Omitted services begin asynchronous
termination. A service/version pair gets a new attachment ID when no
matching record is retained. Reactivating a retained pair without stored
service interfaces reuses its record. To change the VPC for the same
service and version, detach it, wait for service-interface cleanup, then
attach it with the new VPC. New service VPC attachments require
reconciliation for the complete service VPC lifecycle and family
enablement on every target DPU's deployment. Core rejects new service
VPC attachments for either family with FAILED_PRECONDITION while
required reconciliation is unavailable. For an active service VPC
attachment, omit service_vpc_ids or supply an empty array to keep the
stored selection. To look up that ID, run nico-admin-cli instance show
`<INSTANCE_ID>` and read the Service VPC IDs column.

## OPTIONS

`-i, --instance <INSTANCE>`

Instance ID

`--extension-service <SERVICE_JSON>`

Pass a JSON object with service_id, version, and optional
service_vpc_ids. Repeat with a different service ID for each selection.
Copy the full version from the Active Versions column of
extension-service show, including the timestamp in V1-T`<timestamp>` for
DPF Helm. Supply one VPC UUID in service_vpc_ids when adding an
attachment to a service with a registered interface. For services
without a registered interface, omit service_vpc_ids or supply an empty
array. For an active attachment, either form preserves the stored
selection. You can also supply the same VPC ID.

`--detach-all`

Replace the list with an empty list and detach all services

`-h, --help`

Print help (see a summary with '-h')

## Examples

Replace the active list with one Helm extension service without a service VPC requirement:

```sh
nico-admin-cli --cloud-unsafe-op service-vpc-test instance update-extension-services --instance 23072a44-0eb6-4867-9c2d-c65130b7134c --extension-service '{"service_id":"12345678-1234-5678-90ab-cdef01234567","version":"V1-T1720000000000000"}'
```

Replace the active list with one existing service VPC attachment:

```sh
nico-admin-cli --cloud-unsafe-op service-vpc-test instance update-extension-services --instance 23072a44-0eb6-4867-9c2d-c65130b7134c --extension-service '{"service_id":"12345678-1234-5678-90ab-cdef01234567","version":"V1-T1720000000000000","service_vpc_ids":["abcdef01-2345-6789-abcd-ef0123456789"]}'
```

Detach all extension services and start their asynchronous cleanup:

```sh
nico-admin-cli --cloud-unsafe-op service-vpc-test instance update-extension-services --instance 23072a44-0eb6-4867-9c2d-c65130b7134c --detach-all
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
