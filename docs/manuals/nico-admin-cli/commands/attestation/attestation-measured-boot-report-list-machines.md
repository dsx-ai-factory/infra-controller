# `nico-admin-cli attestation measured-boot report list machines`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [report](./attestation-measured-boot-report.md) › [list](./attestation-measured-boot-report-list.md) › **machines***

## NAME

nico-admin-cli-attestation-measured-boot-report-list-machines - List all
reports for a given machine ID.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot report list machines
[-h|--help] <MACHINE_ID>
```

## DESCRIPTION

List all reports for a given machine ID.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<MACHINE_ID>`

The machine ID.

## Examples

```sh
nico-admin-cli attestation measured-boot report list machines 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
