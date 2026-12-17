# `nico-admin-cli site-explorer drivers`

*[Tenant commands](../../tenant.md) › [site-explorer](./site-explorer.md) › **drivers***

## NAME

nico-admin-cli-site-explorer-drivers - Show the drivers a BMC uses, the
rule that chose each, and the identity they were selected from.

## SYNOPSIS

```text
nico-admin-cli site-explorer drivers [-h|--help]
<ADDRESS>
```

## DESCRIPTION

Show the drivers a BMC uses, the rule that chose each, and the identity
they were selected from.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<ADDRESS>`

BMC IP address

## Examples

```sh
nico-admin-cli site-explorer drivers 192.0.2.10
nico-admin-cli --format json site-explorer drivers 192.0.2.10
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
