# `nico-admin-cli redfish reset-bios`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **reset-bios***

## NAME

nico-admin-cli-redfish-reset-bios - Reset BIOS settings to factory
defaults. Returns once the BMC accepts the reset request. A system
restart is required for the settings to take effect

## SYNOPSIS

```text
nico-admin-cli redfish reset-bios [-r|--reboot]
[-h|--help]
```

## DESCRIPTION

Reset BIOS settings to factory defaults. Returns once the BMC accepts
the reset request. A system restart is required for the settings to take
effect

## OPTIONS

`-r, --reboot`

Perform a forced restart after the BMC accepts the BIOS reset request

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword reset-bios
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword reset-bios --reboot
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
