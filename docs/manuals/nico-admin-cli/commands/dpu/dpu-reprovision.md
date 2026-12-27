# `nico-admin-cli dpu reprovision`

*[Hardware commands](../../hardware.md) › [dpu](./dpu.md) › **reprovision***

## NAME

nico-admin-cli-dpu-reprovision - DPU Reprovisioning handling

## SYNOPSIS

```text
nico-admin-cli dpu reprovision [-h|--help]
<subcommands>
```

## DESCRIPTION

DPU Reprovisioning handling

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli dpu reprovision list
nico-admin-cli dpu reprovision set --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli dpu reprovision clear --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli dpu reprovision restart --id 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`set`](./dpu-reprovision-set.md) | Set the DPU in reprovisioning mode. |
| [`clear`](./dpu-reprovision-clear.md) | Clear the reprovisioning mode. |
| [`list`](./dpu-reprovision-list.md) | List all DPUs pending reprovisioning. |
| [`restart`](./dpu-reprovision-restart.md) | Restart the DPU reprovision. |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
