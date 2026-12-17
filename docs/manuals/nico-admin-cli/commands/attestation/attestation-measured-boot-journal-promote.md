# `nico-admin-cli attestation measured-boot journal promote`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [journal](./attestation-measured-boot-journal.md) › **promote***

## NAME

nico-admin-cli-attestation-measured-boot-journal-promote - Promote a
journal entry report to a bundle.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot journal promote
[--pcr-registers] [--extended] [-h|--help]
<JOURNAL_ID>
```

## DESCRIPTION

Promote a journal entry's report to a bundle. In JSON and YAML,
--extended adds value_id, bundle_id, and the creation timestamp (ts) to
each bundle value.

## OPTIONS

`--pcr-registers <PCR_REGISTERS>`

Select specific PCR range(s) to use for the promoted bundle.

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<JOURNAL_ID>`

The journal entry ID to promote a report from.

## Examples

```sh
nico-admin-cli attestation measured-boot journal promote 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli attestation measured-boot journal promote 12345678-1234-5678-90ab-cdef01234567 --pcr-registers 0,7,11-14
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
