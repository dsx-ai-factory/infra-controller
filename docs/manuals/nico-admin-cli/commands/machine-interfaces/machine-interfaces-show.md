# `nico-admin-cli machine-interfaces show`

*[Hardware commands](../../hardware.md) › [machine-interfaces](./machine-interfaces.md) › **show***

## NAME

nico-admin-cli-machine-interfaces-show - List of all Machine interfaces

## SYNOPSIS

```text
nico-admin-cli machine-interfaces show [-a|--all]
[--more] [-h|--help] [INTERFACE_ID]
```

## DESCRIPTION

List of all Machine interfaces

## OPTIONS

`-a, --all`

Show all machine interfaces (DEPRECATED)

`--more`

`-h, --help`

Print help (see a summary with '-h')

[*INTERFACE_ID*]

The interface ID to query, leave empty for all (default)

## Examples

```sh
nico-admin-cli machine-interfaces show
nico-admin-cli machine-interfaces show 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
