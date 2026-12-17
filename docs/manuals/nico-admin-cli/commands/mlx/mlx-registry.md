# `nico-admin-cli mlx registry`

*[Hardware commands](../../hardware.md) › [mlx](./mlx.md) › **registry***

## NAME

nico-admin-cli-mlx-registry - Variable registry operations

## SYNOPSIS

```text
nico-admin-cli mlx registry [-h|--help] <subcommands>
```

## DESCRIPTION

Variable registry operations

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli mlx registry list 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli mlx registry show 12345678-1234-5678-90ab-cdef01234567 my-registry
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`list`](./mlx-registry-list.md) | List all available registries |
| [`show`](./mlx-registry-show.md) | Show details of a specific registry |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
