# `nico-admin-cli mlx info`

*[Hardware commands](../../hardware.md) › [mlx](./mlx.md) › **info***

## NAME

nico-admin-cli-mlx-info - Device information retrieval

## SYNOPSIS

```text
nico-admin-cli mlx info [-h|--help] <subcommands>
```

## DESCRIPTION

Device information retrieval

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli mlx info device 12345678-1234-5678-90ab-cdef01234567 0000:01:00.0
nico-admin-cli mlx info machine 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli mlx info identities fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`device`](./mlx-info-device.md) | Get MlxDeviceInfo for a device on a machine |
| [`machine`](./mlx-info-machine.md) | Get an MlxDeviceReport for a machine |
| [`identities`](./mlx-info-identities.md) | Show stored NIC identity evidence for a host |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
