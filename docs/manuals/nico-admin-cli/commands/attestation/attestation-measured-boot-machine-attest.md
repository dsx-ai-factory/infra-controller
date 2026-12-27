# `nico-admin-cli attestation measured-boot machine attest`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › [measured-boot](./attestation-measured-boot.md) › [machine](./attestation-measured-boot-machine.md) › **attest***

## NAME

nico-admin-cli-attestation-measured-boot-machine-attest - Send
measurements for a machine.

## SYNOPSIS

```text
nico-admin-cli attestation measured-boot machine attest
[--extended] [-h|--help] <MACHINE_ID> <VALUES>
```

## DESCRIPTION

Submit measurements for a machine. In JSON and YAML, --extended adds
value_id, report_id, and the creation timestamp (ts) to each report
value.

## OPTIONS

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<MACHINE_ID>`

The machine ID of the machine to associate this report with.

`<VALUES>`

Comma-separated list of {pcr_register:value,...} to associate with this
report.

## Examples

```sh
nico-admin-cli attestation measured-boot machine attest 12345678-1234-5678-90ab-cdef01234567 0:abc123,7:def456
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
