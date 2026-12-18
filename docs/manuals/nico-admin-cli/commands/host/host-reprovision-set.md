# `nico-admin-cli host reprovision set`

*[Hardware commands](../../hardware.md) › [host](./host.md) › [reprovision](./host-reprovision.md) › **set***

## NAME

nico-admin-cli-host-reprovision-set - Set the host in reprovisioning
mode.

## SYNOPSIS

```text
nico-admin-cli host reprovision set <-i|--id>
[-u|--update-firmware] [--update-message]
[-h|--help]
```

## DESCRIPTION

Set the host in reprovisioning mode.

## OPTIONS

`-i, --id <ID>`

Machine ID for which reprovisioning is needed.

`-u, --update-firmware`

`--update-message <UPDATE_MESSAGE>`

If set, a HostUpdateInProgress health alert will be applied to the host

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli host reprovision set --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli host reprovision set --id 12345678-1234-5678-90ab-cdef01234567 --update-firmware
nico-admin-cli host reprovision set --id 12345678-1234-5678-90ab-cdef01234567 --update-message "Quarterly firmware refresh"
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
