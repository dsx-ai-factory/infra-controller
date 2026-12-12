# `nico-admin-cli redfish dpu`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **dpu***

## NAME

nico-admin-cli-redfish-dpu - DPU specific operations

## SYNOPSIS

```text
nico-admin-cli redfish dpu [-h|--help] <subcommands>
```

## DESCRIPTION

DPU specific operations

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword dpu firmware show --all
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword dpu ports
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`firmware`](./redfish-dpu-firmware.md) | BMC's FW Commands |
| [`ports`](./redfish-dpu-ports.md) | Show ports information |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
