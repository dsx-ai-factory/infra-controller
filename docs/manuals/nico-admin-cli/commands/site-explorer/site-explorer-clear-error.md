# `nico-admin-cli site-explorer clear-error`

*[Tenant commands](../../tenant.md) › [site-explorer](./site-explorer.md) › **clear-error***

## NAME

nico-admin-cli-site-explorer-clear-error - Clear the last known error
for the BMC in the latest site exploration report.

## SYNOPSIS

```text
nico-admin-cli site-explorer clear-error [--mac]
[-h|--help] <ADDRESS>
```

## DESCRIPTION

Clear the last known error for the BMC in the latest site exploration
report.

## OPTIONS

`--mac <MAC>`

The MAC address the BMC sent DHCP from

`-h, --help`

Print help (see a summary with '-h')

`<ADDRESS>`

BMC IP address or hostname with optional port

## Examples

```sh
nico-admin-cli site-explorer clear-error 192.0.2.10
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
