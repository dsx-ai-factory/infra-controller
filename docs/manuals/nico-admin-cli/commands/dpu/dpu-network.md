# `nico-admin-cli dpu network`

*[Hardware commands](../../hardware.md) › [dpu](./dpu.md) › **network***

## NAME

nico-admin-cli-dpu-network - Networking information

## SYNOPSIS

```text
nico-admin-cli dpu network [-h|--help] <subcommands>
```

## DESCRIPTION

Networking information

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli dpu network status
nico-admin-cli dpu network config --machine-id 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`status`](./dpu-network-status.md) | Print network status of all machines |
| [`config`](./dpu-network-config.md) | Machine network configuration, used by VPC. |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
