# `nico-admin-cli attestation measured-boot profile show`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [profile](./attestation-measured-boot-profile.md) › **show***

## NAME

nico-admin-cli-attestation-measured-boot-profile-show - Show profiles in
different ways.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot profile show
[--is-id] [--is-name] [--extended]
[-h|--help] [IDENTIFIER]
```

## DESCRIPTION

Show one or all profiles. In JSON and YAML, --extended adds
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

[*IDENTIFIER*]

The optional profile ID or name.

## Examples

```sh
nico-admin-cli attestation measured-boot profile show
nico-admin-cli attestation measured-boot profile show 12345678-1234-5678-90ab-cdef01234567 --is-id
nico-admin-cli attestation measured-boot profile show my-profile --is-name
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
