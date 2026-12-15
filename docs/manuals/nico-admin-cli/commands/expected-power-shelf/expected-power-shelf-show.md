# `nico-admin-cli expected-power-shelf show`

*[Tenant commands](../../tenant.md) › [expected-power-shelf](./expected-power-shelf.md) › **show***

## NAME

nico-admin-cli-expected-power-shelf-show - Show expected power shelf

## SYNOPSIS

```text
nico-admin-cli expected-power-shelf show [--id]
[-h|--help] [BMC_MAC_ADDRESS]
```

## DESCRIPTION

Show expected power shelf

## OPTIONS

`--id <ID>`

ID (UUID) of the expected power shelf to show. Cannot be combined with a
BMC MAC address.

`-h, --help`

Print help (see a summary with '-h')

[*BMC_MAC_ADDRESS*]

BMC MAC address of the expected power shelf to show. Omit both this
address and --id to list all expected power shelves.

## Examples

```sh
nico-admin-cli expected-power-shelf show
nico-admin-cli expected-power-shelf show 00:11:22:33:44:55
nico-admin-cli expected-power-shelf show --id 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
