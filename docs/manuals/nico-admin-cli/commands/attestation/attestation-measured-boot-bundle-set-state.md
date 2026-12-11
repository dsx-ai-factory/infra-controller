# `nico-admin-cli attestation measured-boot bundle set-state`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [bundle](./attestation-measured-boot-bundle.md) › **set-state***

## NAME

nico-admin-cli-attestation-measured-boot-bundle-set-state - Set a new
state for a bundle.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot bundle set-state
[--is-id] [--is-name] [--extended]
[-h|--help] <IDENTIFIER> <STATE>
```

## DESCRIPTION

Change the state of a bundle. In JSON and YAML, --extended adds
value_id, bundle_id, and the creation timestamp (ts) to each bundle
value.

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

The bundle ID or name to update.

`<STATE>`

The state to set for this bundle.

*Possible values:*

> - pending
>
> - active
>
> - obsolete
>
> - retired
>
> - revoked

## Examples

```sh
nico-admin-cli attestation measured-boot bundle set-state my-bundle obsolete
nico-admin-cli attestation measured-boot bundle set-state 12345678-1234-5678-90ab-cdef01234567 revoked --is-id
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
