# `nico-admin-cli attestation measured-boot report show`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [report](./attestation-measured-boot-report.md) › **show***

## NAME

nico-admin-cli-attestation-measured-boot-report-show - Show reports in
different ways.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot report show
[-h|--help] <subcommands>
```

## DESCRIPTION

Show reports in different ways.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli attestation measured-boot report show all
nico-admin-cli attestation measured-boot report show id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli attestation measured-boot report show machine 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`id`](./attestation-measured-boot-report-show-id.md) | Show a report ID. |
| [`machine`](./attestation-measured-boot-report-show-machine.md) | Show reports for a machine. |
| [`all`](./attestation-measured-boot-report-show-all.md) | Show all reports. |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
