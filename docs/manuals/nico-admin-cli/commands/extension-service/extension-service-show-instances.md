# `nico-admin-cli extension-service show-instances`

*[Tenant commands](../../tenant.md) › [extension-service](./extension-service.md) › **show-instances***

## NAME

nico-admin-cli-extension-service-show-instances - Show instances using
an extension service

## SYNOPSIS

```text
nico-admin-cli extension-service show-instances
<-i|--service-id> [-v|--version]
[-h|--help]
```

## DESCRIPTION

Show the selected service VPC and attachment ID for each instance that
uses the service. Without a version filter, the active attachment is
preferred. If only terminating attachments remain, Core can return any
retained version. A Config Status of Removing indicates asynchronous
cleanup.

## OPTIONS

`-i, --service-id <SERVICE_ID>`

The extension service ID

`-v, --version <VERSION>`

Exact service version, in the form `V<number>-T<timestamp>`

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli extension-service show-instances --service-id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli extension-service show-instances --service-id 12345678-1234-5678-90ab-cdef01234567 --version V1-T1720000000000000
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
