# `nico-admin-cli attestation measured-boot bundle show`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [bundle](./attestation-measured-boot-bundle.md) › **show***

## NAME

nico-admin-cli-attestation-measured-boot-bundle-show - Show a bundle (or
all).

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot bundle show [--is-id]
[--is-name] [--extended] [-h|--help]
[IDENTIFIER]
```

## DESCRIPTION

Show one or all bundles. In JSON and YAML, --extended adds value_id,
bundle_id, and the creation timestamp (ts) to each bundle value.

## OPTIONS

`--is-id`

Explicitly say the identifier is bundle ID.

`--is-name`

Explicitly say the identifier is a bundle name.

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

[*IDENTIFIER*]

The optional bundle ID or name.

## Examples

```sh
nico-admin-cli attestation measured-boot bundle show
nico-admin-cli attestation measured-boot bundle show 12345678-1234-5678-90ab-cdef01234567 --is-id
nico-admin-cli attestation measured-boot bundle show my-bundle --is-name
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
