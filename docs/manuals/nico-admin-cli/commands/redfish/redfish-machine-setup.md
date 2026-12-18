# `nico-admin-cli redfish machine-setup`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **machine-setup***

## NAME

nico-admin-cli-redfish-machine-setup - Setup host for use

## SYNOPSIS

```text
nico-admin-cli redfish machine-setup [--boot-interface-mac]
[--bios-profiles] [--selected-profile]
[-h|--help]
```

## DESCRIPTION

Setup host for use

## OPTIONS

`--boot-interface-mac <BOOT_INTERFACE_MAC>`

boot_interface_mac

`--bios-profiles <BIOS_PROFILES>`

BIOS profile config in JSON format

`--selected-profile <SELECTED_PROFILE>`

BIOS profile to use

*Possible values:*

> - performance
>
> - power-efficiency

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword machine-setup --boot-interface-mac 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
