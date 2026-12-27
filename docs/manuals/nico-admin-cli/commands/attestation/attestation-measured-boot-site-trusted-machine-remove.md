# `nico-admin-cli attestation measured-boot site trusted-machine remove`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [site](./attestation-measured-boot-site.md) › [trusted-machine](./attestation-measured-boot-site-trusted-machine.md) › **remove***

## NAME

nico-admin-cli-attestation-measured-boot-site-trusted-machine-remove -
Remove a trusted machine approval.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot site trusted-machine remove
[-h|--help] <subcommands>
```

## DESCRIPTION

Remove a trusted machine approval.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli attestation measured-boot site trusted-machine remove by-approval-id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli attestation measured-boot site trusted-machine remove by-machine-id 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`by-approval-id`](./attestation-measured-boot-site-trusted-machine-remove-by-approval-id.md) | Remove by approval ID. |
| [`by-machine-id`](./attestation-measured-boot-site-trusted-machine-remove-by-machine-id.md) | Remove by machine ID. |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
