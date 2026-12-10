# `nico-admin-cli redfish create-bmc-user`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **create-bmc-user***

## NAME

nico-admin-cli-redfish-create-bmc-user - Create new BMC user

## SYNOPSIS

```text
nico-admin-cli redfish create-bmc-user <--new-password>
<--user> [--role-id] [-h|--help]
```

## DESCRIPTION

Create new BMC user

## OPTIONS

`--new-password <NEW_PASSWORD>`

BMC password

`--user <USER>`

BMC user

`--role-id <ROLE_ID>`

BMC role for the new account (default: administrator)

*Possible values:*

> - administrator
>
> - operator
>
> - readonly
>
> - noaccess

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword create-bmc-user --user svc-ops --new-password 'mynewpassword'
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword create-bmc-user --user auditor --new-password 'mynewpassword' --role-id readonly
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
