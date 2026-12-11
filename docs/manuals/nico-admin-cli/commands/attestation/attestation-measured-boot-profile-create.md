# `nico-admin-cli attestation measured-boot profile create`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [profile](./attestation-measured-boot-profile.md) › **create***

## NAME

nico-admin-cli-attestation-measured-boot-profile-create - Create a new
profile with a given config.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot profile create
[--extra-attrs] [--extended] [-h|--help]
<NAME> <VENDOR> <PRODUCT>
```

## DESCRIPTION

Create a measurement system profile. In JSON and YAML, --extended adds
attribute_id, profile_id, and the creation timestamp (ts) to each
profile attribute.

## OPTIONS

`--extra-attrs <EXTRA_ATTRS>`

A comma-separated list of additional k:v,k:v,... attributes to set.

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<NAME>`

Every profile gets a name.

`<VENDOR>`

The hardware vendor (e.g. dell).

`<PRODUCT>`

The hardware product (e.g. poweredge_r750).

## Examples

```sh
nico-admin-cli attestation measured-boot profile create my-profile dell poweredge_r750
nico-admin-cli attestation measured-boot profile create my-profile dell poweredge_r750 --extra-attrs region:us-west,rack:r1
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
