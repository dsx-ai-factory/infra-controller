# `nico-admin-cli instance update-spx-config`

*[Tenant commands](../../tenant.md) › [instance](./instance.md) › **update-spx-config***

## NAME

nico-admin-cli-instance-update-spx-config - Update instance SPX
configuration

## SYNOPSIS

```text
nico-admin-cli instance update-spx-config <-i|--instance>
<--config> [-h|--help]
```

## DESCRIPTION

Update instance SPX configuration

## OPTIONS

`-i, --instance <INSTANCE>`

`--config <SPX_JSON>`

SPX configuration in JSON format

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli instance update-spx-config --instance 12345678-1234-5678-90ab-cdef01234567 --config '{"partition_id":"abcdef01-2345-6789-abcd-ef0123456789"}'
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
