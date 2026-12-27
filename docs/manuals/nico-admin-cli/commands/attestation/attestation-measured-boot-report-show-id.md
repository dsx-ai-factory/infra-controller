# `nico-admin-cli attestation measured-boot report show id`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [report](./attestation-measured-boot-report.md) › [show](./attestation-measured-boot-report-show.md) › **id***

## NAME

nico-admin-cli-attestation-measured-boot-report-show-id - Show a report
ID.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot report show id
[--extended] [-h|--help] <REPORT_ID>
```

## DESCRIPTION

Show a report by ID. In JSON and YAML, --extended adds value_id,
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
nico-admin-cli attestation measured-boot report show id 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
