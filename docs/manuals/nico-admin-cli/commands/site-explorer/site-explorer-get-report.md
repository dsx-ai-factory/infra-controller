# `nico-admin-cli site-explorer get-report`

*[Tenant commands](../../tenant.md) › [site-explorer](./site-explorer.md) › **get-report***

## NAME

nico-admin-cli-site-explorer-get-report - Retrieves the latest site
exploration report

## SYNOPSIS

```text
nico-admin-cli site-explorer get-report [-h|--help]
<subcommands>
```

## DESCRIPTION

Retrieves the latest site exploration report

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli site-explorer get-report all
nico-admin-cli site-explorer get-report managed-host
nico-admin-cli site-explorer get-report endpoint
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`all`](./site-explorer-get-report-all.md) | Get everything in Json |
| [`managed-host`](./site-explorer-get-report-managed-host.md) | Get discovered host details. |
| [`endpoint`](./site-explorer-get-report-endpoint.md) | Get Endpoint details. |

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
