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

Delete an extension service or selected KubernetesPod versions. For DPF
Helm chart services, the initial request fails while an instance retains
an active or terminating attachment. "Delete successful" confirms
request acceptance. Cleanup continues asynchronously, and the service
remains visible until cleanup completes. Use extension-service show to
monitor deletion.

## OPTIONS

`-i, --id <SERVICE_ID>`

The extension service ID to delete

`-v, --versions <VERSIONS>`

Version strings to delete (omit to delete all versions). For DPF Helm
chart services, supply at most one full V1-T`<timestamp>` string. Its
timestamp is ignored

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli extension-service delete --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli extension-service delete --id 12345678-1234-5678-90ab-cdef01234567 --versions V1-T1761856992374052,V2-T1761856992374053
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
