# `nico-admin-cli attestation measured-boot report delete`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [report](./attestation-measured-boot-report.md) › **delete***

## NAME

nico-admin-cli-attestation-measured-boot-report-delete - Delete a report
by ID.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot report delete
[--extended] [-h|--help] <REPORT_ID>
```

## DESCRIPTION

Delete a report by ID. In JSON and YAML, --extended adds value_id,
report_id, and the creation timestamp (ts) to each report value.

## OPTIONS

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<REPORT_ID>`

The report ID.

## Examples

```sh
nico-admin-cli attestation measured-boot report delete 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
