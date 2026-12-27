# `nico-admin-cli host reprovision clear`

*[Hardware commands](../../hardware.md) › [host](./host.md) › [reprovision](./host-reprovision.md) › **clear***

## NAME

nico-admin-cli-host-reprovision-clear - Clear the reprovisioning mode.

## SYNOPSIS

```text
nico-admin-cli host reprovision clear <-i|--id>
[-u|--update-firmware] [-h|--help]
```

## DESCRIPTION

Clear the reprovisioning mode.

## OPTIONS

`-i, --id <ID>`

Machine ID for which reprovisioning should be cleared.

`-u, --update-firmware`

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli host reprovision clear --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli host reprovision clear --id 12345678-1234-5678-90ab-cdef01234567 --update-firmware
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
