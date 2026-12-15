# `nico-admin-cli mlx connections`

*[Hardware commands](../../hardware.md) › [mlx](./mlx.md) › **connections***

## NAME

nico-admin-cli-mlx-connections - scout stream agent connection
management

## SYNOPSIS

```text
nico-admin-cli mlx connections [-h|--help]
<subcommands>
```

## DESCRIPTION

scout stream agent connection management

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli mlx connections show
nico-admin-cli mlx connections disconnect 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./mlx-connections-show.md) | Show all active scout stream connections |
| [`disconnect`](./mlx-connections-disconnect.md) | Disconnect a scout stream connection |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
