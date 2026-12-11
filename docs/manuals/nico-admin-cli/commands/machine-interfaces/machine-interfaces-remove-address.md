# `nico-admin-cli machine-interfaces remove-address`

*[Hardware commands](../../hardware.md) › [machine-interfaces](./machine-interfaces.md) › **remove-address***

## NAME

nico-admin-cli-machine-interfaces-remove-address - Remove a static
address from a machine interface

## SYNOPSIS

```text
nico-admin-cli machine-interfaces remove-address
[-h|--help] <INTERFACE_ID> <IP_ADDRESS>
```

## DESCRIPTION

Remove a static address from a machine interface

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<INTERFACE_ID>`

The machine interface ID to remove the address from

`<IP_ADDRESS>`

The IP address to remove

## Examples

```sh
nico-admin-cli machine-interfaces remove-address 12345678-1234-5678-90ab-cdef01234567 10.0.0.5
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
