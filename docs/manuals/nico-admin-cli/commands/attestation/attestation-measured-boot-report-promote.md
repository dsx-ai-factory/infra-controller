# `nico-admin-cli attestation measured-boot report promote`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [report](./attestation-measured-boot-report.md) › **promote***

## NAME

nico-admin-cli-attestation-measured-boot-report-promote - Promote a
specific journal entry to an active bundle

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot report promote
[--pcr-registers] [--extended] [-h|--help]
<REPORT_ID>
```

## DESCRIPTION

Promote a report to an active bundle. In JSON and YAML, --extended adds
value_id, bundle_id, and the creation timestamp (ts) to each bundle
value.

## OPTIONS

`--pcr-registers <PCR_REGISTERS>`

Select a specific PCR range to use for the promoted bundle.

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<REPORT_ID>`

The report ID to promote.

## Examples

```sh
nico-admin-cli attestation measured-boot report promote 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli attestation measured-boot report promote 12345678-1234-5678-90ab-cdef01234567 --pcr-registers 0,7,11-14
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
