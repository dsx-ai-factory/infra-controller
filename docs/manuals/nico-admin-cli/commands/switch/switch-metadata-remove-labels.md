# `nico-admin-cli switch metadata remove-labels`

*[Hardware commands](../../hardware.md) › [switch](./switch.md) › [metadata](./switch-metadata.md) › **remove-labels***

## NAME

nico-admin-cli-switch-metadata-remove-labels - Removes labels from the
Metadata of a Switch

## SYNOPSIS

```text
nico-admin-cli switch metadata remove-labels [--keys]
[-h|--help] <SWITCH>
```

## DESCRIPTION

Removes labels from the Metadata of a Switch

## OPTIONS

`--keys <KEYS>`

The keys to remove

`-h, --help`

Print help (see a summary with '-h')

`<SWITCH>`

The switch which should get updated metadata

## Examples

```sh
nico-admin-cli switch metadata remove-labels 12345678-1234-5678-90ab-cdef01234567 --keys env --keys edge
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
