# `nico-admin-cli machine-interfaces delete`

*[Hardware commands](../../hardware.md) › [machine-interfaces](./machine-interfaces.md) › **delete***

## NAME

nico-admin-cli-machine-interfaces-delete - Delete Machine interface.

## SYNOPSIS

```text
nico-admin-cli machine-interfaces delete [--mac-address]
[-h|--help] [INTERFACE_ID]
```

## DESCRIPTION

Delete a machine interface.

Exactly one deletion selector must be specified: INTERFACE_ID or
--mac-address. Providing both selectors is rejected.

## OPTIONS

`--mac-address <MAC_ADDRESS>`

Delete every interface carrying this MAC address instead of selecting by
ID.

`-h, --help`

Print help (see a summary with '-h')

[*INTERFACE_ID*]

The interface ID to delete.

## Examples

```sh
nico-admin-cli machine-interfaces delete 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli machine-interfaces delete --mac-address 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
