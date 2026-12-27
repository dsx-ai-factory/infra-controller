# `nico-admin-cli site-explorer get-report managed-host`

*[Tenant commands](../../tenant.md) › [site-explorer](./site-explorer.md) › [get-report](./site-explorer-get-report.md) › **managed-host***

## NAME

nico-admin-cli-site-explorer-get-report-managed-host - Get discovered
host details.

## SYNOPSIS

```text
nico-admin-cli site-explorer get-report managed-host
[-v|--vendor] [-h|--help] [ADDRESS]
```

## DESCRIPTION

Get discovered host details.

## OPTIONS

`-v, --vendor <VENDOR>`

Filter based on vendor. Valid only for table view.

`-h, --help`

Print help (see a summary with '-h')

[*ADDRESS*]

BMC IP address of host or DPU

## Examples

```sh
nico-admin-cli site-explorer get-report managed-host
nico-admin-cli site-explorer get-report managed-host 192.0.2.10
nico-admin-cli site-explorer get-report managed-host --vendor nvidia
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
