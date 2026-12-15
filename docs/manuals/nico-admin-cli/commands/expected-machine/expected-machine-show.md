# `nico-admin-cli expected-machine show`

*[Tenant commands](../../tenant.md) › [expected-machine](./expected-machine.md) › **show***

## NAME

nico-admin-cli-expected-machine-show - Show expected machine data

## SYNOPSIS

```text
nico-admin-cli expected-machine show [--id]
[-h|--help] [BMC_MAC_ADDRESS]
```

## DESCRIPTION

Show expected machine data

## OPTIONS

`--id <ID>`

ID (UUID) of the expected machine to show. Cannot be combined with a BMC
MAC address.

`-h, --help`

Print help (see a summary with '-h')

[*BMC_MAC_ADDRESS*]

BMC MAC address of the expected machine to show. Omit both this address
and --id to list all expected machines.

## Examples

```sh
nico-admin-cli expected-machine show
nico-admin-cli expected-machine show 00:11:22:33:44:55
nico-admin-cli expected-machine show --id 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
