# `nico-admin-cli attestation spdm waiver`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [spdm](./attestation-spdm.md) › **waiver***

## NAME

nico-admin-cli-attestation-spdm-waiver - Manage the standing waiver of a
machine's attestation failures

## SYNOPSIS

```text
nico-admin-cli attestation spdm waiver [--sort-by]
[-h|--help] <subcommands>
```

## DESCRIPTION

Manage the standing waiver of a machine's attestation failures

## OPTIONS

`--sort-by <SORT_BY> [default: primary-id]`

Sort output by specified field

*Possible values:*

> - primary-id: Sort by the primary ID
>
> - state: Sort by state

`-h, --help`

Print help (see a summary with '-h')

## Subcommands

| Subcommand | Description |
|---|---|
| [`set`](./attestation-spdm-waiver-set.md) | Set a machine's standing waiver, replacing any earlier one |
| [`clear`](./attestation-spdm-waiver-clear.md) | Clear a machine's standing waiver |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
