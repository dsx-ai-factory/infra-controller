# `nico-admin-cli redfish change-bmc-username`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **change-bmc-username***

## NAME

nico-admin-cli-redfish-change-bmc-username - Rename an account

## SYNOPSIS

```text
nico-admin-cli redfish change-bmc-username <--old-user>
<--new-user> [-h|--help]
```

## DESCRIPTION

Rename an account

## OPTIONS

`--old-user <OLD_USER>`

Old username

`--new-user <NEW_USER>`

New username

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword change-bmc-username --old-user svc-ops --new-user svc-platform
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
