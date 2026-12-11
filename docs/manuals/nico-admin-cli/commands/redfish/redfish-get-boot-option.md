# `nico-admin-cli redfish get-boot-option`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **get-boot-option***

## NAME

nico-admin-cli-redfish-get-boot-option - List one or all BIOS boot
options

## SYNOPSIS

```text
nico-admin-cli redfish get-boot-option [--all] [--id]
[-h|--help]
```

## DESCRIPTION

List one or all BIOS boot options

## OPTIONS

`--all`

`--id <ID>`

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword get-boot-option --all
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword get-boot-option --id Boot0001
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
