# `nico-admin-cli redfish dpu firmware update`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › [dpu](./redfish-dpu.md) › [firmware](./redfish-dpu-firmware.md) › **update***

## NAME

nico-admin-cli-redfish-dpu-firmware-update - Update BMC's FW to the
given FW package

## SYNOPSIS

```text
nico-admin-cli redfish dpu firmware update <-p|--package>
[-h|--help]
```

## DESCRIPTION

Update BMC's FW to the given FW package

## OPTIONS

`-p, --package <PACKAGE>`

FW package to install

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword dpu firmware update --package ./bmc-fw.fwpkg
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
