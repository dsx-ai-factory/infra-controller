# `nico-admin-cli attestation measured-boot journal show`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [journal](./attestation-measured-boot-journal.md) › **show***

## NAME

nico-admin-cli-attestation-measured-boot-journal-show - Show a journal
entry by ID, or all.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot journal show
[--extended] [-h|--help] [JOURNAL_ID]
```

## DESCRIPTION

Show one or all journal entries. In JSON, YAML, and table output,
--extended adds profile_id and bundle_id to each journal entry. When
showing one entry by ID, --extended also adds report_id to its table.

## OPTIONS

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

[*JOURNAL_ID*]

The optional journal entry ID.

## Examples

```sh
nico-admin-cli attestation measured-boot journal show
nico-admin-cli attestation measured-boot journal show 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
