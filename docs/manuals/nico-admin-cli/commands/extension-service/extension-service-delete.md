# `nico-admin-cli extension-service delete`

*[Tenant commands](../../tenant.md) › [extension-service](./extension-service.md) › **delete***

## NAME

nico-admin-cli-extension-service-delete - Delete an extension service

## SYNOPSIS

```text
nico-admin-cli extension-service delete <-i|--id>
[-v|--versions] [-h|--help]
```

## DESCRIPTION

Delete an extension service or selected Kubernetes Pod versions. The
initial request fails while an instance retains an active or terminating
attachment to the service or, for Kubernetes Pod services, to one of the
selected versions. For a Kubernetes Pod service, Core commits the
version or service deletion before the command returns, then attempts to
delete stored registry credentials for the deleted versions. The command
still succeeds if credential cleanup fails. For a DPF Helm chart
service, "Delete successful" confirms that Core accepted the request.
Cleanup continues asynchronously, and the service remains visible until
cleanup completes. Use extension-service show to monitor deletion.

## OPTIONS

`-i, --id <SERVICE_ID>`

The extension service ID to delete

`-v, --versions <VERSIONS>`

Version strings to delete (omit to delete all versions). For a
Kubernetes Pod service, a well-formed version string that does not
exactly match an existing version deletes nothing, and the command still
succeeds. For a DPF Helm chart service, supply at most one full
`V1-T<timestamp>` string. Core ignores its timestamp.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli extension-service delete --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli extension-service delete --id 12345678-1234-5678-90ab-cdef01234567 --versions V1-T1761856992374052,V2-T1761856992374053
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
