# `nico-admin-cli expected-machine delete`

*[Tenant commands](../../tenant.md) › [expected-machine](./expected-machine.md) › **delete***

## NAME

nico-admin-cli-expected-machine-delete - Delete expected machine

## SYNOPSIS

```text
nico-admin-cli expected-machine delete [--id]
[--allow-delete-with-actual-inventory] [--extended]
[--sort-by] [-h|--help] [BMC_MAC_ADDRESS]
```

## DESCRIPTION

Delete expected machine

## OPTIONS

`--id <ID>`

ID (UUID) of the expected machine to delete. Provide exactly one of this
ID or the BMC MAC address.

`--allow-delete-with-actual-inventory`

Allow removal even if a machine or explored endpoint still exists for
the BMC MAC.

`--extended`

Extended result output.

This is used by measured boot, where basic output contains just what you
probably care about, and "extended" output also dumps out all the
internal UUIDs that are used to associate instances.

`--sort-by <SORT_BY> [default: primary-id]`

Sort output by specified field

*Possible values:*

> - primary-id: Sort by the primary ID
>
> - state: Sort by state

`-h, --help`

Print help (see a summary with '-h')

[*BMC_MAC_ADDRESS*]

BMC MAC address of the expected machine to delete. Provide exactly one
of this address or --id.

## Examples

```sh
nico-admin-cli expected-machine delete 00:11:22:33:44:55
nico-admin-cli expected-machine delete --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli expected-machine delete 00:11:22:33:44:55 --allow-delete-with-actual-inventory
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
