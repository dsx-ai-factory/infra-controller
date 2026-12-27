# `nico-admin-cli dpu-remediation show`

*[Hardware commands](../../hardware.md) › [dpu-remediation](./dpu-remediation.md) › **show***

## NAME

nico-admin-cli-dpu-remediation-show - Display remediation information

## SYNOPSIS

```text
nico-admin-cli dpu-remediation show [--display-script]
[-h|--help] [ID]
```

## DESCRIPTION

Display remediation information

## OPTIONS

`--display-script`

`-h, --help`

Print help (see a summary with '-h')

[*ID*]

The remediation id to query, if not provided defaults to all

## Examples

```sh
nico-admin-cli dpu-remediation show
nico-admin-cli dpu-remediation show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli dpu-remediation show 12345678-1234-5678-90ab-cdef01234567 --display-script
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
