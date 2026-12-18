# `nico-admin-cli nvl-domain health-report`

*[Network commands](../../network.md) › [nvl-domain](./nvl-domain.md) › **health-report***

## NAME

nico-admin-cli-nvl-domain-health-report - Manage NVLink domain health
report sources

## SYNOPSIS

```text
nico-admin-cli nvl-domain health-report [-h|--help]
<subcommands>
```

## DESCRIPTION

Manage NVLink domain health report sources

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli nvl-domain health-report show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli nvl-domain health-report remove 12345678-1234-5678-90ab-cdef01234567 internal-maintenance
nico-admin-cli nvl-domain health-report print-empty-template
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./nvl-domain-health-report-show.md) | List health report sources for an NVLink domain |
| [`print-empty-template`](./nvl-domain-health-report-print-empty-template.md) | Print an empty health report template |
| [`remove`](./nvl-domain-health-report-remove.md) | Remove a health report source from an NVLink domain |

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
