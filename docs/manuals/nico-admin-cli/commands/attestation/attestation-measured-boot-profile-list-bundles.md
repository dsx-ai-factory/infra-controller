# `nico-admin-cli attestation measured-boot profile list bundles`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [profile](./attestation-measured-boot-profile.md) › [list](./attestation-measured-boot-profile-list.md) › **bundles***

## NAME

nico-admin-cli-attestation-measured-boot-profile-list-bundles - List all
bundles for a given profile ID or name.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot profile list bundles
[--is-id] [--is-name] [-h|--help]
<IDENTIFIER>
```

## DESCRIPTION

List all bundles for a given profile ID or name.

## OPTIONS

`--is-id`

Explicitly say the identifier is profile ID.

`--is-name`

Explicitly say the identifier is a profile name.

`-h, --help`

Print help (see a summary with '-h')

`<IDENTIFIER>`

The profile ID or name.

## Examples

```sh
nico-admin-cli attestation measured-boot profile list bundles my-profile
nico-admin-cli attestation measured-boot profile list bundles 12345678-1234-5678-90ab-cdef01234567 --is-id
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
