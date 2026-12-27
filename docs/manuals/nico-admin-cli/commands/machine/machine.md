# `nico-admin-cli machine`

*[Hardware commands](../../hardware.md) › **machine***

## NAME

nico-admin-cli-machine - Machine related handling

## SYNOPSIS

```text
nico-admin-cli machine [-h|--help] <subcommands>
```

## DESCRIPTION

Machine related handling

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./machine-show.md) | Display Machine information |
| [`states`](./machine-states.md) | Display machine lifecycle states without full records |
| [`network`](./machine-network.md) | Networking information |
| [`health-report`](./machine-health-report.md) | Manage health report sources |
| [`reboot`](./machine-reboot.md) | Reboot a machine |
| [`force-delete`](./machine-force-delete.md) | Force delete a machine |
| [`auto-update`](./machine-auto-update.md) | Set individual machine firmware autoupdate (host only) |
| [`metadata`](./machine-metadata.md) | Edit Metadata associated with a Machine |
| [`hardware-info`](./machine-hardware-info.md) | Update/show machine hardware info |
| [`positions`](./machine-positions.md) | Show physical location info for machines in rack-based systems |
| [`nvlink-info`](./machine-nvlink-info.md) | Show NVLink info for an MNNVL machine |
| [`health-history`](./machine-health-history.md) | Show machine health history |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
