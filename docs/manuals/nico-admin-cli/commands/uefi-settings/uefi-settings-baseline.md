# `nico-admin-cli uefi-settings baseline`

*[Hardware commands](../../hardware.md) › [uefi-settings](./uefi-settings.md) › **baseline***

## NAME

nico-admin-cli-uefi-settings-baseline - Manage the UEFI settings
baseline stored for each hardware class

## SYNOPSIS

```text
nico-admin-cli uefi-settings baseline [-h|--help]
<subcommands>
```

## DESCRIPTION

Manage the UEFI settings baseline stored for each hardware class

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`list`](./uefi-settings-baseline-list.md) | List every stored UEFI settings baseline |
| [`get`](./uefi-settings-baseline-get.md) | Show the UEFI settings baseline for one hardware class |
| [`fixed`](./uefi-settings-baseline-fixed.md) | List the UEFI settings NICo's drivers own on a hardware class |
| [`create`](./uefi-settings-baseline-create.md) | Store a UEFI settings baseline for a hardware class |
| [`update`](./uefi-settings-baseline-update.md) | Replace the settings of a stored UEFI settings baseline |
| [`delete`](./uefi-settings-baseline-delete.md) | Remove the UEFI settings baseline for a hardware class |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
