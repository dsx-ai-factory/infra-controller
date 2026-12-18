# `nico-admin-cli machine metadata remove-labels`

*[Hardware commands](../../hardware.md) › [machine](./machine.md) › [metadata](./machine-metadata.md) › **remove-labels***

## NAME

nico-admin-cli-machine-metadata-remove-labels - Removes labels from the
Metadata of a Machine

## SYNOPSIS

```text
nico-admin-cli machine metadata remove-labels [--keys]
[-h|--help] <MACHINE>
```

## DESCRIPTION

Removes labels from the Metadata of a Machine

## OPTIONS

`--keys <KEYS>`

The keys to remove

`-h, --help`

Print help (see a summary with '-h')

`<MACHINE>`

The machine which should get updated metadata

## Examples

```sh
nico-admin-cli machine metadata remove-labels 12345678-1234-5678-90ab-cdef01234567 --keys rack --keys edge
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
