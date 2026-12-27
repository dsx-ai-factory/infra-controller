# `nico-admin-cli dpu reprovision restart`

*[Hardware commands](../../hardware.md) › [dpu](./dpu.md) › [reprovision](./dpu-reprovision.md) › **restart***

## NAME

nico-admin-cli-dpu-reprovision-restart - Restart the DPU reprovision.

## SYNOPSIS

```text
nico-admin-cli dpu reprovision restart <-i|--id>
[-u|--update-firmware] [-h|--help]
```

## DESCRIPTION

Restart the DPU reprovision.

## OPTIONS

`-i, --id <ID>`

Host Machine ID for which reprovisioning should be restarted.

`-u, --update-firmware`

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli dpu reprovision restart --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli dpu reprovision restart --id 12345678-1234-5678-90ab-cdef01234567 --update-firmware
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
