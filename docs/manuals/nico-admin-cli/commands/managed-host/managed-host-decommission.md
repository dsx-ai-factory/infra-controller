# `nico-admin-cli managed-host decommission`

*[Hardware commands](../../hardware.md) › [managed-host](./managed-host.md) › **decommission***

## NAME

nico-admin-cli-managed-host-decommission - Start decommissioning a
managed host

## SYNOPSIS

```text
nico-admin-cli managed-host decommission [-h|--help]
<MACHINE_ID>
```

## DESCRIPTION

Start decommissioning a managed host

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<MACHINE_ID>`

ID of the managed host to decommission. It must have no attached
instance

## Examples

```sh
nico-admin-cli managed-host decommission fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
