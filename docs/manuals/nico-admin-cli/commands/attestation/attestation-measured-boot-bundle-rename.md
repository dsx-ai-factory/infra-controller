# `nico-admin-cli attestation measured-boot bundle rename`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [bundle](./attestation-measured-boot-bundle.md) › **rename***

## NAME

nico-admin-cli-attestation-measured-boot-bundle-rename - Rename a
bundle.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot bundle rename
[--is-id] [--is-name] [--extended]
[-h|--help] <IDENTIFIER> <NEW_BUNDLE_NAME>
```

## DESCRIPTION

Rename a bundle. In JSON and YAML, --extended adds value_id, bundle_id,
and the creation timestamp (ts) to each bundle value.

## OPTIONS

`--is-id`

Explicitly say the identifier is bundle ID.

`--is-name`

Explicitly say the identifier is a bundle name.

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<IDENTIFIER>`

The existing bundle ID or name.

`<NEW_BUNDLE_NAME>`

The new bundle name.

## Examples

```sh
nico-admin-cli attestation measured-boot bundle rename old-name new-name
nico-admin-cli attestation measured-boot bundle rename 12345678-1234-5678-90ab-cdef01234567 new-name --is-id
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
