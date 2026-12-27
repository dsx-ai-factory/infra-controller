# `nico-admin-cli attestation measured-boot site trusted-machine approve`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [site](./attestation-measured-boot-site.md) › [trusted-machine](./attestation-measured-boot-site-trusted-machine.md) › **approve***

## NAME

nico-admin-cli-attestation-measured-boot-site-trusted-machine-approve -
Approve a trusted machine for auto-promoting its measurements.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot site trusted-machine
approve [--pcr-registers] [--comments]
[-h|--help] <MACHINE_ID> <APPROVAL_TYPE>
```

## DESCRIPTION

Approve a trusted machine for auto-promoting its measurements.

## OPTIONS

`--pcr-registers <PCR_REGISTERS>`

Specific PCR register selector. All if unset.

`--comments <COMMENTS>`

Optional comments about this approval.

`-h, --help`

Print help (see a summary with '-h')

`<MACHINE_ID>`

The machine-id to approve (or '`*`' for all).

`<APPROVAL_TYPE>`

Whether to set `oneshot` or `persist`.

*Possible values:*

> - oneshot
>
> - persist

## Examples

```sh
nico-admin-cli attestation measured-boot site trusted-machine approve 12345678-1234-5678-90ab-cdef01234567 oneshot
nico-admin-cli attestation measured-boot site trusted-machine approve '*' persist --pcr-registers 0,7 --comments "trusted fleet"
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
