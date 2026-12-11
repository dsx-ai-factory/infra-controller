# `nico-admin-cli site-explorer re-explore`

*[Tenant commands](../../tenant.md) › [site-explorer](./site-explorer.md) › **re-explore***

## NAME

nico-admin-cli-site-explorer-re-explore - Asks carbide-api to explore a
single host in the next exploration cycle. The results will be stored.

## SYNOPSIS

```text
nico-admin-cli site-explorer re-explore [-h|--help]
<ADDRESS>
```

## DESCRIPTION

Asks carbide-api to explore a single host in the next exploration cycle.
The results will be stored.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<ADDRESS>`

BMC IP address

## Examples

```sh
nico-admin-cli site-explorer re-explore 192.0.2.10
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
