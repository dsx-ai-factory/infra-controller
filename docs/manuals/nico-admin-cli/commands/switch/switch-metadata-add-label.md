# `nico-admin-cli switch metadata add-label`

*[Hardware commands](../../hardware.md) › [switch](./switch.md) › [metadata](./switch-metadata.md) › **add-label***

## NAME

nico-admin-cli-switch-metadata-add-label - Adds a label to the Metadata
of a Switch

## SYNOPSIS

```text
nico-admin-cli switch metadata add-label <--key>
[--value] [-h|--help] <SWITCH>
```

## DESCRIPTION

Adds a label to the Metadata of a Switch

## OPTIONS

`--key <KEY>`

The key to add

`--value <VALUE>`

The optional value to add

`-h, --help`

Print help (see a summary with '-h')

`<SWITCH>`

The switch which should get updated metadata

## Examples

```sh
nico-admin-cli switch metadata add-label 12345678-1234-5678-90ab-cdef01234567 --key edge
nico-admin-cli switch metadata add-label 12345678-1234-5678-90ab-cdef01234567 --key env --value prod
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
