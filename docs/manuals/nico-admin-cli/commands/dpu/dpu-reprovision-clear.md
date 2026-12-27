# `nico-admin-cli dpu reprovision clear`

*[Hardware commands](../../hardware.md) › [dpu](./dpu.md) › [reprovision](./dpu-reprovision.md) › **clear***

## NAME

nico-admin-cli-dpu-reprovision-clear - Clear the reprovisioning mode.

## SYNOPSIS

```text
nico-admin-cli dpu reprovision clear <-i|--id>
[-u|--update-firmware] [-h|--help]
```

## DESCRIPTION

Clear the reprovisioning mode.

## OPTIONS

`-i, --id <ID>`

DPU Machine ID for which reprovisioning should be cleared, or host
machine id if all DPUs should be cleared.

`-u, --update-firmware`

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli dpu reprovision clear --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli dpu reprovision clear --id abcdef01-2345-6789-abcd-ef0123456789
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
