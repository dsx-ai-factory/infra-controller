# `nico-admin-cli redfish machine-setup-status`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **machine-setup-status***

## NAME

nico-admin-cli-redfish-machine-setup-status - Is everything MachineSetup
does already done? What's missing?

## SYNOPSIS

```text
nico-admin-cli redfish machine-setup-status
[--boot-interface-mac] [-h|--help]
```

## DESCRIPTION

Is everything MachineSetup does already done? What's missing?

## OPTIONS

`--boot-interface-mac <BOOT_INTERFACE_MAC>`

boot_interface_mac

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword machine-setup-status --boot-interface-mac 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
