# `nico-admin-cli expected-switch delete`

*[Tenant commands](../../tenant.md) › [expected-switch](./expected-switch.md) › **delete***

## NAME

nico-admin-cli-expected-switch-delete - Delete expected switch

## SYNOPSIS

```text
nico-admin-cli expected-switch delete [--id]
[-h|--help] [BMC_MAC_ADDRESS]
```

## DESCRIPTION

Delete expected switch

## OPTIONS

`--id <ID>`

ID (UUID) of the expected switch to delete. Provide exactly one of this
ID or the BMC MAC address.

`-h, --help`

Print help (see a summary with '-h')

[*BMC_MAC_ADDRESS*]

BMC MAC address of the expected switch to delete. Provide exactly one of
this address or --id.

## Examples

```sh
nico-admin-cli expected-switch delete 00:11:22:33:44:55
nico-admin-cli expected-switch delete --id 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
