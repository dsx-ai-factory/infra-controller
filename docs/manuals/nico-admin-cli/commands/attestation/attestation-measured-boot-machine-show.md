# `nico-admin-cli attestation measured-boot machine show`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [machine](./attestation-measured-boot-machine.md) › **show***

## NAME

nico-admin-cli-attestation-measured-boot-machine-show - Get all info
about a machine.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot machine show
[--extended] [-h|--help] [MACHINE_ID]
```

## DESCRIPTION

Show one or all measured-boot machines. In JSON and YAML, --extended
adds profile_id and bundle_id to the machine's journal entry when one
exists.

## OPTIONS

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

[*MACHINE_ID*]

The machine ID to show.

## Examples

```sh
nico-admin-cli attestation measured-boot machine show
nico-admin-cli attestation measured-boot machine show 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
