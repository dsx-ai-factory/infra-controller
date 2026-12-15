# `nico-admin-cli component-manager`

*[Hardware commands](../../hardware.md) › **component-manager***

## NAME

nico-admin-cli-component-manager - Component manager actions

## SYNOPSIS

```text
nico-admin-cli component-manager [-h|--help]
<subcommands>
```

## DESCRIPTION

Component manager actions

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`update-firmware`](./component-manager-update-firmware.md) | Queue component firmware updates |
| [`get-firmware-update-status`](./component-manager-get-firmware-update-status.md) | Get component firmware update status |
| [`get-firmware-versions`](./component-manager-get-firmware-versions.md) | List available component firmware versions |
| [`component-power-control`](./component-manager-component-power-control.md) | Issue a power-control action against components (switches, power shelves, compute trays) |
| [`configure-switch-certificate`](./component-manager-configure-switch-certificate.md) | Rotate or reinstall switch NVOS mTLS certificates via the switch Maintenance phase |
| [`component-reset`](./component-manager-component-reset.md) | Dispatch a component reset directly (SDN reset disrupts fabric traffic) |
| [`get-reset-status`](./component-manager-get-reset-status.md) | Get reset status by component and action |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
