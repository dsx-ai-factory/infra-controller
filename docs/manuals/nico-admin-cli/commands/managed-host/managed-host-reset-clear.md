# `nico-admin-cli managed-host reset clear`

*[Hardware commands](../../hardware.md) › [managed-host](./managed-host.md) › [reset](./managed-host-reset.md) › **clear***

## NAME

nico-admin-cli-managed-host-reset-clear - Clear a reset request that has
not started yet.

## SYNOPSIS

```text
nico-admin-cli managed-host reset clear <--machine>
[-h|--help]
```

## DESCRIPTION

Clear a reset request that has not started yet.

A started Reset cannot be canceled, including while it waits for DPUs to
acknowledge Admin networking. The API rejects attempts to clear a
started Reset.

## OPTIONS

`--machine <MACHINE>`

Managed host machine ID whose reset request should be cleared.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli managed-host reset clear --machine fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
