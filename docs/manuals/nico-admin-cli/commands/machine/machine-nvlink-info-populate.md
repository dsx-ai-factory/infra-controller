# `nico-admin-cli machine nvlink-info populate`

*[Hardware commands](../../hardware.md) › [machine](./machine.md) › [nvlink-info](./machine-nvlink-info.md) › **populate***

## NAME

nico-admin-cli-machine-nvlink-info-populate - Deprecated compatibility
command; NVLink info is populated automatically by NICo

## SYNOPSIS

```text
nico-admin-cli machine nvlink-info populate [--update-db]
[-h|--help] <MACHINE_ID>
```

## DESCRIPTION

Deprecated compatibility command. The NICo NVLink partition manager
populates and repairs the NVLink info of a managed machine
automatically, so manual population is no longer required. This command
always returns an unsupported-operation error and does not contact
Redfish, NMX-C, or the database. MACHINE_ID and --update-db are ignored
and retained only for command-line compatibility. Use `nico-admin-cli
machine nvlink-info show` to inspect the current NVLink info.

## OPTIONS

`--update-db`

Ignored; retained for command-line compatibility

`-h, --help`

Print help (see a summary with '-h')

`<MACHINE_ID>`

Machine ID (ignored)

## Examples

```sh
nico-admin-cli machine nvlink-info populate fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
