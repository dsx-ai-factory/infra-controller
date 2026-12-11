# `nico-admin-cli expected-machine delete`

*[Tenant commands](../../tenant.md) › [expected-machine](./expected-machine.md) › **delete***

## NAME

nico-admin-cli-expected-machine-delete - Delete expected machine

## SYNOPSIS

```text
nico-admin-cli expected-machine delete [--id]
[-h|--help] [BMC_MAC_ADDRESS]
```

## DESCRIPTION

Delete expected machine

## OPTIONS

`--id <ID>`

ID (UUID) of the expected machine to delete. Provide exactly one of this
ID or the BMC MAC address.

`-h, --help`

Print help (see a summary with '-h')

[*BMC_MAC_ADDRESS*]

BMC MAC address of the expected machine to delete. Provide exactly one
of this address or --id.

## Examples

```sh
nico-admin-cli expected-machine delete 00:11:22:33:44:55
nico-admin-cli expected-machine delete --id 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
