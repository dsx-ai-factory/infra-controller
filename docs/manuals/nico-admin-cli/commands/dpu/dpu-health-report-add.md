# `nico-admin-cli dpu health-report add`

*[Hardware commands](../../hardware.md) › [dpu](./dpu.md) › [health-report](./dpu-health-report.md) › **add***

## NAME

nico-admin-cli-dpu-health-report-add - Insert a health report source for
a DPU

## SYNOPSIS

```text
nico-admin-cli dpu health-report add [--health-report]
[--template] [--message] [--replace]
[--print-only] [-h|--help] <DPU_ID>
```

## DESCRIPTION

Insert a health report source for a DPU

## OPTIONS

`--health-report <HEALTH_REPORT>`

New health report as json

`--template <TEMPLATE>`

Predefined Template name

*Possible values:*

> - host-update
>
> - internal-maintenance
>
> - out-for-repair
>
> - compute-tray-due-for-swap
>
> - degraded
>
> - validation
>
> - suppress-external-alerting
>
> - mark-healthy
>
> - stop-reboot-for-automatic-recovery-from-state-machine
>
> - tenant-reported-issue
>
> - request-online-repair
>
> - request-repair

`--message <MESSAGE>`

Message to be filled in template.

`--replace`

Replace the DPU health contribution with this source

`--print-only`

Print the template that is going to be sent to carbide

`-h, --help`

Print help (see a summary with '-h')

`<DPU_ID>`

## Examples

```sh
nico-admin-cli dpu health-report add 12345678-1234-5678-90ab-cdef01234567 --template internal-maintenance
nico-admin-cli dpu health-report add 12345678-1234-5678-90ab-cdef01234567 --template out-for-repair --message "awaiting replacement part"
nico-admin-cli dpu health-report add 12345678-1234-5678-90ab-cdef01234567 --health-report '{"status":"Degraded"}'
nico-admin-cli dpu health-report add 12345678-1234-5678-90ab-cdef01234567 --template internal-maintenance --replace
nico-admin-cli dpu health-report add 12345678-1234-5678-90ab-cdef01234567 --template internal-maintenance --print-only
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
