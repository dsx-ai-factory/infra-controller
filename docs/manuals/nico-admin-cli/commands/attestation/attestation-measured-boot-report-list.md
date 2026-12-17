# `nico-admin-cli attestation measured-boot report list`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [report](./attestation-measured-boot-report.md) › **list***

## NAME

nico-admin-cli-attestation-measured-boot-report-list - List reports by
various ways.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot report list
[-h|--help] <subcommands>
```

## DESCRIPTION

List reports by various ways.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli attestation measured-boot report list all
nico-admin-cli attestation measured-boot report list machines 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`all`](./attestation-measured-boot-report-list-all.md) | List all reports |
| [`machines`](./attestation-measured-boot-report-list-machines.md) | List all reports for a given machine ID. |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
