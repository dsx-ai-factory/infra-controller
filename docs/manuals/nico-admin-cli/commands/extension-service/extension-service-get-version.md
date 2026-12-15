# `nico-admin-cli extension-service get-version`

*[Tenant commands](../../tenant.md) › [extension-service](./extension-service.md) › **get-version***

## NAME

nico-admin-cli-extension-service-get-version - Get extension service
version information

## SYNOPSIS

```text
nico-admin-cli extension-service get-version
<-i|--service-id> [-v|--versions]
[-h|--help]
```

## DESCRIPTION

Get extension service version information

## OPTIONS

`-i, --service-id <SERVICE_ID>`

The extension service ID

`-v, --versions <VERSIONS>`

Version strings to get (optional, omit --versions to get all non-deleted
versions)

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli extension-service get-version --service-id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli extension-service get-version --service-id 12345678-1234-5678-90ab-cdef01234567 --versions V1-T1761856992374052,V2-T1761856992374053
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
