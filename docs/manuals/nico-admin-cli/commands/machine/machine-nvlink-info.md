# `nico-admin-cli machine nvlink-info`

*[Hardware commands](../../hardware.md) › [machine](./machine.md) › **nvlink-info***

## NAME

nico-admin-cli-machine-nvlink-info - Show NVLink info for an MNNVL
machine

## SYNOPSIS

```text
nico-admin-cli machine nvlink-info [-h|--help]
<subcommands>
```

## DESCRIPTION

Show NVLink info for an MNNVL machine

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli machine nvlink-info show 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./machine-nvlink-info-show.md) | Show existing NVLink info |
| [`populate`](./machine-nvlink-info-populate.md) | Deprecated compatibility command; NVLink info is populated automatically by NICo |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
