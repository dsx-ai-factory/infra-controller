# `nico-admin-cli attestation spdm waiver clear`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [spdm](./attestation-spdm.md) › [waiver](./attestation-spdm-waiver.md) › **clear***

## NAME

nico-admin-cli-attestation-spdm-waiver-clear - Clear a machine's
standing waiver

## SYNOPSIS

```text
nico-admin-cli attestation spdm waiver clear [--sort-by]
[-h|--help] <MACHINE_ID>
```

## DESCRIPTION

Clear a machine's standing waiver. Its attestation failures block
allocation again. A machine without a waiver is left unchanged. Refused
while SPDM is disabled.

## OPTIONS

`--sort-by <SORT_BY> [default: primary-id]`

Sort output by specified field

*Possible values:*

> - primary-id: Sort by the primary ID
>
> - state: Sort by state

`-h, --help`

Print help (see a summary with '-h')

`<MACHINE_ID>`

Machine ID

## Examples

```sh
nico-admin-cli attestation spdm waiver clear fm100hsag07peffp850l14kvmhrqjf9h6jslilfahaknhvb6sq786c0g3jg
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
