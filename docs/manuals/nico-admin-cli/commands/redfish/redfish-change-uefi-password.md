# `nico-admin-cli redfish change-uefi-password`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **change-uefi-password***

## NAME

nico-admin-cli-redfish-change-uefi-password - Change UEFI password

## SYNOPSIS

```text
nico-admin-cli redfish change-uefi-password
<--current-password> <--new-password> [-h|--help]
```

## DESCRIPTION

Change UEFI password

## OPTIONS

`--current-password <CURRENT_PASSWORD>`

Current UEFI password

`--new-password <NEW_PASSWORD>`

New UEFI password

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword change-uefi-password --current-password mycurrentpassword --new-password mynewpassword
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
