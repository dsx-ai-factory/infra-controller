# `nico-admin-cli power-shelf health-report remove`

*[Hardware commands](../../hardware.md) › [power-shelf](./power-shelf.md) › [health-report](./power-shelf-health-report.md) › **remove***

## NAME

nico-admin-cli-power-shelf-health-report-remove - Remove a health report
source from a power shelf

## SYNOPSIS

```text
nico-admin-cli power-shelf health-report remove
[-h|--help] <POWER_SHELF_ID> <REPORT_SOURCE>
```

## DESCRIPTION

Remove a health report source from a power shelf

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<POWER_SHELF_ID>`

`<REPORT_SOURCE>`

## Examples

```sh
nico-admin-cli power-shelf health-report remove 12345678-1234-5678-90ab-cdef01234567 internal-maintenance
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
