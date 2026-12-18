# `nico-admin-cli redfish is-boot-order-setup`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **is-boot-order-setup***

## NAME

nico-admin-cli-redfish-is-boot-order-setup - Check if boot order is set
correctly Check whether the DPU-first boot order is already configured

## SYNOPSIS

```text
nico-admin-cli redfish is-boot-order-setup
<--boot-interface-mac> [-h|--help]
```

## DESCRIPTION

Check if boot order is set correctly Check whether the DPU-first boot
order is already configured

## OPTIONS

`--boot-interface-mac <BOOT_INTERFACE_MAC>`

boot_interface_mac

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword is-boot-order-setup --boot-interface-mac 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
