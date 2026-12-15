# `nico-admin-cli redfish set-bios`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **set-bios***

## NAME

nico-admin-cli-redfish-set-bios - Set BIOS options

## SYNOPSIS

```text
nico-admin-cli redfish set-bios <--attributes>
[-h|--help]
```

## DESCRIPTION

Set BIOS options

## OPTIONS

`--attributes <ATTRIBUTES>`

BIOS attributes to set in JSON, ex:
{"OperatingModes_ChooseOperatingMode": "MaximumPerformance"}

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword set-bios --attributes '{"OperatingModes_ChooseOperatingMode": "MaximumPerformance"}'
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
