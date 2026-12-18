# `nico-admin-cli attestation measured-boot bundle create`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [bundle](./attestation-measured-boot-bundle.md) › **create***

## NAME

nico-admin-cli-attestation-measured-boot-bundle-create - Create a new
bundle with a given values, for a given profile ID.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot bundle create
[--state] [--extended] [-h|--help] <NAME>
<PROFILE_ID> <VALUES>
```

## DESCRIPTION

Create a measurement bundle for a profile. In JSON and YAML, --extended
adds value_id, bundle_id, and the creation timestamp (ts) to each bundle
value.

## OPTIONS

`--state <STATE>`

The state for this bundle (default: active).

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

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<NAME>`

A human-readable name to give this bundle.

`<PROFILE_ID>`

The profile ID of the profile to associate this bundle with.

`<VALUES>`

Comma-separated list of {pcr_register:value,...} to associate with this
bundle.

## Examples

```sh
nico-admin-cli attestation measured-boot bundle create my-bundle 12345678-1234-5678-90ab-cdef01234567 0:abc123,7:def456
nico-admin-cli attestation measured-boot bundle create my-bundle 12345678-1234-5678-90ab-cdef01234567 0:abc123 --state pending
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
