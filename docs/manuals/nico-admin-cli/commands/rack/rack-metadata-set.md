# `nico-admin-cli rack metadata set`

*[Hardware commands](../../hardware.md) › [rack](./rack.md) › [metadata](./rack-metadata.md) › **set***

## NAME

nico-admin-cli-rack-metadata-set - Set the Name or Description of the
Rack

## SYNOPSIS

```text
nico-admin-cli rack metadata set [--name]
[--description] [-h|--help] <RACK>
```

## DESCRIPTION

Set the Name or Description of the Rack

## OPTIONS

`--name <NAME>`

The updated name of the Rack

`--description <DESCRIPTION>`

The updated description of the Rack

`-h, --help`

Print help (see a summary with '-h')

`<RACK>`

The rack which should get updated metadata

## Examples

```sh
nico-admin-cli rack metadata set 12345678-1234-5678-90ab-cdef01234567 --name rack-01 --description "Row C, position 1"
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
