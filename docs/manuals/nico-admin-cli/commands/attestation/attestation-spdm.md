# `nico-admin-cli attestation spdm`

*[Hardware commands](../../hardware.md) › [attestation](./attestation.md) › **spdm***

## NAME

nico-admin-cli-attestation-spdm - Perform SPDM attestation

## SYNOPSIS

```text
nico-admin-cli attestation spdm [-h|--help]
<subcommands>
```

## DESCRIPTION

Perform SPDM attestation

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`coverage`](./attestation-spdm-coverage.md) | Show which hardware classes the site has and what would attest each |
| [`job`](./attestation-spdm-job.md) | Manage SPDM attestation jobs |
| [`machines`](./attestation-spdm-machines.md) | Inspect predicted fleet statuses or assess one machine using current attesters |
| [`profile`](./attestation-spdm-profile.md) | Manage the attestation policy stored for each hardware class |
| [`trigger`](./attestation-spdm-trigger.md) | Trigger attestation for a given machine with id |
| [`waiver`](./attestation-spdm-waiver.md) | Manage the standing waiver of a machine's attestation failures |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
