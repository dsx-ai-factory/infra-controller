# `nico-admin-cli attestation measured-boot report show machine`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [report](./attestation-measured-boot-report.md) › [show](./attestation-measured-boot-report-show.md) › **machine***

## NAME

nico-admin-cli-attestation-measured-boot-report-show-machine - Show
reports for a machine.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot report show machine
[--extended] [-h|--help] <MACHINE_ID>
```

## DESCRIPTION

Show reports for a machine. In JSON and YAML, --extended adds value_id,
report_id, and the creation timestamp (ts) to each report value.

## OPTIONS

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<MACHINE_ID>`

The profile name.

## Examples

```sh
nico-admin-cli attestation measured-boot report show machine 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
