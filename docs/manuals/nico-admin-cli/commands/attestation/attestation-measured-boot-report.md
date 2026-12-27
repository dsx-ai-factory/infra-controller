# `nico-admin-cli attestation measured-boot report`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › **report***

## NAME

nico-admin-cli-attestation-measured-boot-report - Work with machine
reports

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot report
[-h|--help] <subcommands>
```

## DESCRIPTION

Work with machine reports

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`create`](./attestation-measured-boot-report-create.md) | Create a new report with a given config. |
| [`delete`](./attestation-measured-boot-report-delete.md) | Delete a report by ID. |
| [`promote`](./attestation-measured-boot-report-promote.md) | Promote a specific journal entry to an active bundle |
| [`revoke`](./attestation-measured-boot-report-revoke.md) | Mark a specific journal entry as a revoked bundle. |
| [`show`](./attestation-measured-boot-report-show.md) | Show reports in different ways. |
| [`list`](./attestation-measured-boot-report-list.md) | List reports by various ways. |
| [`match`](./attestation-measured-boot-report-match.md) | Match reports with the provided PCR register values. |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
