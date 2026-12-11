# `nico-admin-cli attestation measured-boot bundle delete`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [bundle](./attestation-measured-boot-bundle.md) › **delete***

## NAME

nico-admin-cli-attestation-measured-boot-bundle-delete - Delete a bundle
based on ID

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot bundle delete
[--purge-journals] [--extended] [-h|--help]
<BUNDLE_ID>
```

## DESCRIPTION

Delete a bundle by ID. In JSON and YAML, --extended adds value_id,
bundle_id, and the creation timestamp (ts) to each bundle value.

## OPTIONS

`--purge-journals`

Also purge any journal records for this bundle.

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<BUNDLE_ID>`

The bundle ID.

## Examples

```sh
nico-admin-cli attestation measured-boot bundle delete 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli attestation measured-boot bundle delete 12345678-1234-5678-90ab-cdef01234567 --purge-journals
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
