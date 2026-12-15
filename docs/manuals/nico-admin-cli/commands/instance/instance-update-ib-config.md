# `nico-admin-cli instance update-ib-config`

*[Tenant commands](../../tenant.md) › [instance](./instance.md) › **update-ib-config***

## NAME

nico-admin-cli-instance-update-ib-config - Update instance IB
configuration

## SYNOPSIS

```text
nico-admin-cli instance update-ib-config <-i|--instance>
<--config> [-h|--help]
```

## DESCRIPTION

Update instance IB configuration

## OPTIONS

`-i, --instance <INSTANCE>`

`--config <IB_JSON>`

IB configuration in JSON format

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli instance update-ib-config --instance 12345678-1234-5678-90ab-cdef01234567 --config '{"partitions":[]}'
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
