# `nico-admin-cli attestation measured-boot profile list`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [profile](./attestation-measured-boot-profile.md) › **list***

## NAME

nico-admin-cli-attestation-measured-boot-profile-list - List profiles by
various ways.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot profile list
[-h|--help] <subcommands>
```

## DESCRIPTION

List profiles by various ways.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli attestation measured-boot profile list all
nico-admin-cli attestation measured-boot profile list bundles my-profile
nico-admin-cli attestation measured-boot profile list machines my-profile
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`all`](./attestation-measured-boot-profile-list-all.md) | List all profiles |
| [`bundles`](./attestation-measured-boot-profile-list-bundles.md) | List all bundles for a given profile ID or name. |
| [`machines`](./attestation-measured-boot-profile-list-machines.md) | List all machines for a given profile ID or name. |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
