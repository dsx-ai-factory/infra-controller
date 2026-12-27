# `nico-admin-cli attestation measured-boot bundle list machines`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [bundle](./attestation-measured-boot-bundle.md) › [list](./attestation-measured-boot-bundle-list.md) › **machines***

## NAME

nico-admin-cli-attestation-measured-boot-bundle-list-machines - List all
machines for a given bundle ID.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot bundle list machines
[--is-id] [--is-name] [-h|--help]
<IDENTIFIER>
```

## DESCRIPTION

List all machines for a given bundle ID.

## OPTIONS

`--is-id`

Explicitly say the identifier is bundle ID.

`--is-name`

Explicitly say the identifier is a bundle name.

`-h, --help`

Print help (see a summary with '-h')

`<IDENTIFIER>`

The existing bundle ID or name.

## Examples

```sh
nico-admin-cli attestation measured-boot bundle list machines my-bundle
nico-admin-cli attestation measured-boot bundle list machines 12345678-1234-5678-90ab-cdef01234567 --is-id
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
