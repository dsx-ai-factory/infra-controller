# `nico-admin-cli rack metadata remove-labels`

*[Hardware commands](../../hardware.md) › [rack](./rack.md) › [metadata](./rack-metadata.md) › **remove-labels***

## NAME

nico-admin-cli-rack-metadata-remove-labels - Removes labels from the
Metadata of a Rack

## SYNOPSIS

```text
nico-admin-cli rack metadata remove-labels [--keys]
[-h|--help] <RACK>
```

## DESCRIPTION

Removes labels from the Metadata of a Rack

## OPTIONS

`--keys <KEYS>`

The keys to remove

`-h, --help`

Print help (see a summary with '-h')

`<RACK>`

The rack which should get updated metadata

## Examples

```sh
nico-admin-cli rack metadata remove-labels 12345678-1234-5678-90ab-cdef01234567 --keys row --keys edge
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
