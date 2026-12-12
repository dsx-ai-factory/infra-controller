# `nico-admin-cli attestation measured-boot bundle find-closest-match`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [bundle](./attestation-measured-boot-bundle.md) › **find-closest-match***

## NAME

nico-admin-cli-attestation-measured-boot-bundle-find-closest-match - Get
closest bundle to a report.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot bundle find-closest-match
[-h|--help] <subcommands>
```

## DESCRIPTION

Get closest bundle to a report.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli attestation measured-boot bundle find-closest-match report 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`report`](./attestation-measured-boot-bundle-find-closest-match-report.md) | The existing report ID. |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
