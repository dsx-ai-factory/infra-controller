# `nico-admin-cli machine network`

*[Hardware commands](../../hardware.md) › [machine](./machine.md) › **network***

## NAME

nico-admin-cli-machine-network - Networking information

## SYNOPSIS

```text
nico-admin-cli machine network [-h|--help]
<subcommands>
```

## DESCRIPTION

Networking information

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli machine network status
nico-admin-cli machine network config --machine-id 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`status`](./machine-network-status.md) | Print network status of all machines |
| [`config`](./machine-network-config.md) | Machine network configuration, used by VPC. |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
