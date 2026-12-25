# `nico-admin-cli redfish clear-uefi-password`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **clear-uefi-password***

## NAME

nico-admin-cli-redfish-clear-uefi-password - Clear UEFI password

## SYNOPSIS

```text
nico-admin-cli redfish clear-uefi-password
<--current-password> <--new-password> [-h|--help]
```

## DESCRIPTION

Clear UEFI password

## OPTIONS

`--current-password <CURRENT_PASSWORD>`

Current UEFI password

`--new-password <NEW_PASSWORD>`

New UEFI password

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword clear-uefi-password --current-password mycurrentpassword --new-password ''
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
