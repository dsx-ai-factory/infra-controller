# `nico-admin-cli power-shelf metadata add-label`

*[Hardware commands](../../hardware.md) › [power-shelf](./power-shelf.md) › [metadata](./power-shelf-metadata.md) › **add-label***

## NAME

nico-admin-cli-power-shelf-metadata-add-label - Adds a label to the
Metadata of a Power Shelf

## SYNOPSIS

```text
nico-admin-cli power-shelf metadata add-label <--key>
[--value] [-h|--help] <POWER_SHELF>
```

## DESCRIPTION

Adds a label to the Metadata of a Power Shelf

## OPTIONS

`--key <KEY>`

The key to add

`--value <VALUE>`

The optional value to add

`-h, --help`

Print help (see a summary with '-h')

`<POWER_SHELF>`

The power shelf which should get updated metadata

## Examples

```sh
nico-admin-cli power-shelf metadata add-label 12345678-1234-5678-90ab-cdef01234567 --key edge
nico-admin-cli power-shelf metadata add-label 12345678-1234-5678-90ab-cdef01234567 --key row --value C
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
