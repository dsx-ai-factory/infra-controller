# `nico-admin-cli switch metadata from-expected-switch`

*[Hardware commands](../../hardware.md) › [switch](./switch.md) › [metadata](./switch-metadata.md) › **from-expected-switch***

## NAME

nico-admin-cli-switch-metadata-from-expected-switch - Copy Switch
Metadata from Expected-Switch to Switch

## SYNOPSIS

```text
nico-admin-cli switch metadata from-expected-switch
[--replace-all] [-h|--help] <SWITCH>
```

## DESCRIPTION

Copy Switch Metadata from Expected-Switch to Switch

## OPTIONS

`--replace-all`

Whether to fully replace the Metadata that is currently stored on the
Switch. - If not set, existing Metadata on the Switch will not be
touched by executing the command: - The existing Name will not be
changed if the Name is not equivalent to the Switch ID or Empty. - The
existing Description will not be changed if it is not empty. - Existing
Labels and their values will not be changed. Only labels which do not
exist on the Switch will be added. - If set, the Switches Metadata will
be set to the same values as they would if the Switch would get freshly
ingested. Metadata that is currently set on the Switch will be
overridden.

`-h, --help`

Print help (see a summary with '-h')

`<SWITCH>`

The switch which should get updated metadata

## Examples

```sh
nico-admin-cli switch metadata from-expected-switch 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli switch metadata from-expected-switch 12345678-1234-5678-90ab-cdef01234567 --replace-all
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
