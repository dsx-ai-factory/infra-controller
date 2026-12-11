# `nico-admin-cli mlx profile`

*[Hardware commands](../../hardware.md) › [mlx](./mlx.md) › **profile***

## NAME

nico-admin-cli-mlx-profile - Configuration profile management

## SYNOPSIS

```text
nico-admin-cli mlx profile [-h|--help] <subcommands>
```

## DESCRIPTION

Configuration profile management

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli mlx profile list
nico-admin-cli mlx profile show my-profile
nico-admin-cli mlx profile sync 12345678-1234-5678-90ab-cdef01234567 0000:01:00.0 --profile-name my-profile
nico-admin-cli mlx profile compare 12345678-1234-5678-90ab-cdef01234567 0000:01:00.0 --profile-name my-profile
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`sync`](./mlx-profile-sync.md) | Synchronize a profile to a device on a given machine |
| [`compare`](./mlx-profile-compare.md) | Compare a profile to a device on a given machine |
| [`show`](./mlx-profile-show.md) | Show profile details |
| [`list`](./mlx-profile-list.md) | List all available profiles |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
