# `nico-admin-cli redfish delete-bmc-user`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **delete-bmc-user***

## NAME

nico-admin-cli-redfish-delete-bmc-user - Create new BMC user

## SYNOPSIS

```text
nico-admin-cli redfish delete-bmc-user <--user>
[-h|--help]
```

## DESCRIPTION

Create new BMC user

## OPTIONS

`--user <USER>`

BMC user

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword delete-bmc-user --user svc-ops
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
