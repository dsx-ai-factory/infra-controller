# `nico-admin-cli dpu health-report remove`

*[Hardware commands](../../hardware.md) › [dpu](./dpu.md) › [health-report](./dpu-health-report.md) › **remove***

## NAME

nico-admin-cli-dpu-health-report-remove - Remove a health report source
from a DPU

## SYNOPSIS

```text
nico-admin-cli dpu health-report remove [-h|--help]
<DPU_ID> <REPORT_SOURCE>
```

## DESCRIPTION

Remove a health report source from a DPU

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<DPU_ID>`

`<REPORT_SOURCE>`

## Examples

```sh
nico-admin-cli dpu health-report remove 12345678-1234-5678-90ab-cdef01234567 internal-maintenance
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
