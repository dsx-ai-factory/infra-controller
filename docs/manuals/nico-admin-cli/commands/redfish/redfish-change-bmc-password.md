# `nico-admin-cli redfish change-bmc-password`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **change-bmc-password***

## NAME

nico-admin-cli-redfish-change-bmc-password - Change password for a BMC
user

## SYNOPSIS

```text
nico-admin-cli redfish change-bmc-password <--new-password>
<--user> [-h|--help]
```

## DESCRIPTION

Change password for a BMC user

## OPTIONS

`--new-password <NEW_PASSWORD>`

New BMC password

`--user <USER>`

BMC user

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword change-bmc-password --user svc-ops --new-password 'mynewpassword'
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
