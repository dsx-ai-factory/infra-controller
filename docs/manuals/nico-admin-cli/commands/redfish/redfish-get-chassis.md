# `nico-admin-cli redfish get-chassis`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **get-chassis***

## NAME

nico-admin-cli-redfish-get-chassis - List Chassis Subsystem

## SYNOPSIS

```text
nico-admin-cli redfish get-chassis <--chassis-id>
[-h|--help]
```

## DESCRIPTION

List Chassis Subsystem

## OPTIONS

`--chassis-id <CHASSIS_ID>`

Chassis ID

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword get-chassis --chassis-id Chassis-1
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
