# `nico-admin-cli switch health-report remove`

*[Hardware commands](../../hardware.md) › [switch](./switch.md) › [health-report](./switch-health-report.md) › **remove***

## NAME

nico-admin-cli-switch-health-report-remove - Remove a health report
source from a switch

## SYNOPSIS

```text
nico-admin-cli switch health-report remove [-h|--help]
<SWITCH_ID> <REPORT_SOURCE>
```

## DESCRIPTION

Remove a health report source from a switch

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<SWITCH_ID>`

`<REPORT_SOURCE>`

## Examples

```sh
nico-admin-cli switch health-report remove 12345678-1234-5678-90ab-cdef01234567 internal-maintenance
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
