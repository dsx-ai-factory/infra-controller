# `nico-admin-cli bmc-machine`

*[Hardware commands](../../hardware.md) › **bmc-machine***

## NAME

nico-admin-cli-bmc-machine - BMC Machine related handling

## SYNOPSIS

```text
nico-admin-cli bmc-machine [-h|--help] <subcommands>
```

## DESCRIPTION

BMC Machine related handling

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`bmc-reset`](./bmc-machine-bmc-reset.md) | Reset BMC |
| [`admin-power-control`](./bmc-machine-admin-power-control.md) | Redfish Power Control |
| [`create-bmc-user`](./bmc-machine-create-bmc-user.md) |  |
| [`delete-bmc-user`](./bmc-machine-delete-bmc-user.md) |  |
| [`enable-infinite-boot`](./bmc-machine-enable-infinite-boot.md) | Enable infinite boot |
| [`is-infinite-boot-enabled`](./bmc-machine-is-infinite-boot-enabled.md) | Check if infinite boot is enabled |
| [`lockdown`](./bmc-machine-lockdown.md) | Enable or disable lockdown |
| [`lockdown-status`](./bmc-machine-lockdown-status.md) | Check lockdown status |
| [`set-root-password`](./bmc-machine-set-root-password.md) | Set the root password of a BMC out-of-band (for fleet rotation use `credential rotate`) |
| [`probe-vendor`](./bmc-machine-probe-vendor.md) | Resolve the Redfish vendor for a BMC |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
