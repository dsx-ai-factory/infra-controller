# `nico-admin-cli site-explorer explore`

*[Tenant commands](../../tenant.md) › [site-explorer](./site-explorer.md) › **explore***

## NAME

nico-admin-cli-site-explorer-explore - Asks carbide-api to explore a
single host and prints the report. Does not store it.

## SYNOPSIS

```text
nico-admin-cli site-explorer explore [--mac]
[-h|--help] <ADDRESS>
```

## DESCRIPTION

Asks carbide-api to explore a single host and prints the report. Does
not store it.

## OPTIONS

`--mac <MAC>`

The MAC address the BMC sent DHCP from

`-h, --help`

Print help (see a summary with '-h')

`<ADDRESS>`

BMC IP address or hostname with optional port

## Examples

```sh
nico-admin-cli site-explorer explore 192.0.2.10
nico-admin-cli site-explorer explore 192.0.2.10 --mac 00:11:22:33:44:55
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
