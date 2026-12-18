# `nico-admin-cli attestation measured-boot journal delete`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [journal](./attestation-measured-boot-journal.md) › **delete***

## NAME

nico-admin-cli-attestation-measured-boot-journal-delete - Delete a
journal entry.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot journal delete
[--extended] [-h|--help] <JOURNAL_ID>
```

## DESCRIPTION

Delete a journal entry. In JSON, YAML, and table output, --extended adds
profile_id and bundle_id to each journal entry. The table also includes
report_id with --extended.

## OPTIONS

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<JOURNAL_ID>`

The journal ID to delete.

## Examples

```sh
nico-admin-cli attestation measured-boot journal delete 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
