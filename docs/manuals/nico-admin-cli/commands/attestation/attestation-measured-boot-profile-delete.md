# `nico-admin-cli attestation measured-boot profile delete`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [profile](./attestation-measured-boot-profile.md) › **delete***

## NAME

nico-admin-cli-attestation-measured-boot-profile-delete - Delete a
profile by ID or name.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot profile delete
[--is-id] [--is-name] [--extended]
[-h|--help] <IDENTIFIER>
```

## DESCRIPTION

Delete a profile by ID or name. In JSON and YAML, --extended adds
attribute_id, profile_id, and the creation timestamp (ts) to each
profile attribute.

## OPTIONS

`--is-id`

Explicitly say the identifier is profile ID.

`--is-name`

Explicitly say the identifier is a profile name.

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<IDENTIFIER>`

The profile ID or name.

## Examples

```sh
nico-admin-cli attestation measured-boot profile delete my-profile
nico-admin-cli attestation measured-boot profile delete 12345678-1234-5678-90ab-cdef01234567 --is-id
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
