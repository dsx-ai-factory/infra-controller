# `nico-admin-cli instance update-nv-link-config`

*[Tenant commands](../../tenant.md) › [instance](./instance.md) › **update-nv-link-config***

## NAME

nico-admin-cli-instance-update-nv-link-config - Update instance NVLink
configuration

## SYNOPSIS

```text
nico-admin-cli instance update-nv-link-config
<-i|--instance> <--config> [-h|--help]
```

## DESCRIPTION

Update instance NVLink configuration

## OPTIONS

`-i, --instance <INSTANCE>`

`--config <NVLINK_JSON>`

NVLink configuration in JSON format

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli instance update-nv-link-config --instance 12345678-1234-5678-90ab-cdef01234567 --config '{"partition_id":"abcdef01-2345-6789-abcd-ef0123456789"}'
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
