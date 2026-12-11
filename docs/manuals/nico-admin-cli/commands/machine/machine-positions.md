# `nico-admin-cli machine positions`

*[Hardware commands](../../hardware.md) › [machine](./machine.md) › **positions***

## NAME

nico-admin-cli-machine-positions - Show physical location info for
machines in rack-based systems

## SYNOPSIS

```text
nico-admin-cli machine positions [-m|--machine]
[-h|--help]
```

## DESCRIPTION

Show physical location info for machines in rack-based systems.

Returns rack topology information including: - Physical slot number: The
slot position in the rack - Compute tray index: The compute tray
containing this machine - Topology ID: Identifier for the rack topology
configuration - Revision ID: Hardware revision identifier - Switch ID:
Associated network switch - Power shelf ID: Associated power shelf

## OPTIONS

`-m, --machine [<MACHINE>...]`

The machine(s) to query, leave empty for all (default)

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli machine positions
nico-admin-cli machine positions --machine 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
