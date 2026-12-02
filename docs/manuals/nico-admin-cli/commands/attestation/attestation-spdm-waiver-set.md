# `nico-admin-cli attestation spdm waiver set`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [spdm](./attestation-spdm.md) › [waiver](./attestation-spdm-waiver.md) › **set***

## NAME

nico-admin-cli-attestation-spdm-waiver-set - Set a machine's standing
waiver, replacing any earlier one

## SYNOPSIS

```text
nico-admin-cli attestation spdm waiver set <--reason>
[--sort-by] [-h|--help] <MACHINE_ID>
```

## DESCRIPTION

Set a machine's standing waiver, replacing any earlier one. While set,
the machine's attestation failures do not block allocation, and failure
alerts name the waiver. Refused while SPDM is disabled.

## OPTIONS

`--reason <REASON>`

Why the failures are waived. Must not be empty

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
nico-admin-cli attestation spdm waiver set fm100hsag07peffp850l14kvmhrqjf9h6jslilfahaknhvb6sq786c0g3jg --reason 'Known GPU firmware issue'
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
