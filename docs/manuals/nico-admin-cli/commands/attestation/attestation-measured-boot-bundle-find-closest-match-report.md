# `nico-admin-cli attestation measured-boot bundle find-closest-match report`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [bundle](./attestation-measured-boot-bundle.md) › [find-closest-match](./attestation-measured-boot-bundle-find-closest-match.md) › **report***

## NAME

nico-admin-cli-attestation-measured-boot-bundle-find-closest-match-report -
The existing report ID.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot bundle find-closest-match
report [--extended] [-h|--help] <ID>
```

## DESCRIPTION

Find the closest matching bundle for a report. In JSON and YAML,
--extended adds value_id, bundle_id, and the creation timestamp (ts) to
each bundle value.

## OPTIONS

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<ID>`

Report ID.

## Examples

```sh
nico-admin-cli attestation measured-boot bundle find-closest-match report 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
