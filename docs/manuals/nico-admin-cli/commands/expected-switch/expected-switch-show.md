# `nico-admin-cli expected-switch show`

*[Tenant commands](../../tenant.md) › [expected-switch](./expected-switch.md) › **show***

## NAME

nico-admin-cli-expected-switch-show - Show expected switch

## SYNOPSIS

```text
nico-admin-cli expected-switch show [--id]
[-h|--help] [BMC_MAC_ADDRESS]
```

## DESCRIPTION

Show expected switch

## OPTIONS

`--id <ID>`

ID (UUID) of the expected switch to show. Cannot be combined with a BMC
MAC address.

`-h, --help`

Print help (see a summary with '-h')

[*BMC_MAC_ADDRESS*]

BMC MAC address of the expected switch to show. Omit both this address
and --id to list all expected switches.

## Examples

```sh
nico-admin-cli expected-switch show
nico-admin-cli expected-switch show 00:11:22:33:44:55
nico-admin-cli expected-switch show --id 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
