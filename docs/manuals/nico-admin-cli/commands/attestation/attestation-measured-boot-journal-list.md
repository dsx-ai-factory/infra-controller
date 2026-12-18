# `nico-admin-cli attestation measured-boot journal list`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [journal](./attestation-measured-boot-journal.md) › **list***

## NAME

nico-admin-cli-attestation-measured-boot-journal-list - List all journal
IDs and machines.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot journal list
[--extended] [-h|--help] [MACHINE_ID]
```

## DESCRIPTION

List journal entries. In JSON, YAML, and table output, --extended adds
profile_id and bundle_id to each journal entry.

## OPTIONS

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

[*MACHINE_ID*]

List journal entries for a machine ID.

## Examples

```sh
nico-admin-cli attestation measured-boot journal list
nico-admin-cli attestation measured-boot journal list 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
