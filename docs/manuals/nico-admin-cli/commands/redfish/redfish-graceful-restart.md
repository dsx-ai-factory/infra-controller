# `nico-admin-cli redfish graceful-restart`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **graceful-restart***

## NAME

nico-admin-cli-redfish-graceful-restart - Graceful restart. Asks the OS
to restart via ACPI - Might restart DPUs if no OS is running - Will not
apply pending BIOS/UEFI setting changes

## SYNOPSIS

```text
nico-admin-cli redfish graceful-restart [-h|--help]
```

## DESCRIPTION

Graceful restart. Asks the OS to restart via ACPI - Might restart DPUs
if no OS is running - Will not apply pending BIOS/UEFI setting changes

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword graceful-restart
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
