# `nico-admin-cli attestation measured-boot profile rename`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [profile](./attestation-measured-boot-profile.md) › **rename***

## NAME

nico-admin-cli-attestation-measured-boot-profile-rename - Rename a
profile.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot profile rename
[--is-id] [--is-name] [--extended]
[-h|--help] <IDENTIFIER> <NEW_PROFILE_NAME>
```

## DESCRIPTION

Rename a profile. In JSON and YAML, --extended adds attribute_id,
profile_id, and the creation timestamp (ts) to each profile attribute.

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

The existing profile ID or name.

`<NEW_PROFILE_NAME>`

The new profile name.

## Examples

```sh
nico-admin-cli attestation measured-boot profile rename old-name new-name
nico-admin-cli attestation measured-boot profile rename 12345678-1234-5678-90ab-cdef01234567 new-name --is-id
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
