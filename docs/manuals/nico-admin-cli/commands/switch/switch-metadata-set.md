# `nico-admin-cli switch metadata set`

*[Hardware commands](../../hardware.md) › [switch](./switch.md) › [metadata](./switch-metadata.md) › **set***

## NAME

nico-admin-cli-switch-metadata-set - Set the Name or Description of the
Switch

## SYNOPSIS

```text
nico-admin-cli switch metadata set [--name]
[--description] [-h|--help] <SWITCH>
```

## DESCRIPTION

Set the Name or Description of the Switch

## OPTIONS

`--name <NAME>`

The updated name of the Switch

`--description <DESCRIPTION>`

The updated description of the Switch

`-h, --help`

Print help (see a summary with '-h')

`<SWITCH>`

The switch which should get updated metadata

## Examples

```sh
nico-admin-cli switch metadata set 12345678-1234-5678-90ab-cdef01234567 --name spine-01 --description "Rack 4 spine"
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
