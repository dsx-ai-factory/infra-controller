# `nico-admin-cli redfish dpu firmware`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › [dpu](./redfish-dpu.md) › **firmware***

## NAME

nico-admin-cli-redfish-dpu-firmware - BMC's FW Commands

## SYNOPSIS

```text
nico-admin-cli redfish dpu firmware [-h|--help]
<subcommands>
```

## DESCRIPTION

BMC's FW Commands

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword dpu firmware status
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword dpu firmware update --package ./bmc-fw.fwpkg
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword dpu firmware show --all
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`status`](./redfish-dpu-firmware-status.md) | Print FW update status |
| [`update`](./redfish-dpu-firmware-update.md) | Update BMC's FW to the given FW package |
| [`show`](./redfish-dpu-firmware-show.md) | Show FW versions of different components |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
