# `nico-admin-cli rack delete`

*[Hardware commands](../../hardware.md) › [rack](./rack.md) › **delete***

## NAME

nico-admin-cli-rack-delete - Delete the rack

## SYNOPSIS

```text
nico-admin-cli rack delete [-h|--help] <IDENTIFIER>
```

## DESCRIPTION

Delete the rack

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<IDENTIFIER>`

Rack ID or name to delete (should not have any associated compute trays,
nvlink switches or power shelves)

## Examples

```sh
nico-admin-cli rack delete 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli rack delete rack-01
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
