# `nico-admin-cli attestation measured-boot report match`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [report](./attestation-measured-boot-report.md) › **match***

## NAME

nico-admin-cli-attestation-measured-boot-report-match - Match reports
with the provided PCR register values.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot report match
[-h|--help] <VALUES>
```

## DESCRIPTION

Match reports with the provided PCR register values.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<VALUES>`

Comma-separated list of {pcr_register:value,...} to match on.

## Examples

```sh
nico-admin-cli attestation measured-boot report match 0:abc123,7:def456
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
