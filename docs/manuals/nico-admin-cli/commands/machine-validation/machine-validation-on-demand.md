# `nico-admin-cli machine-validation on-demand`

*[Hardware commands](../../hardware.md) › [machine-validation](./machine-validation.md) › **on-demand***

## NAME

nico-admin-cli-machine-validation-on-demand - Ondemand Validation

## SYNOPSIS

```text
nico-admin-cli machine-validation on-demand [-h|--help]
<subcommands>
```

## DESCRIPTION

Ondemand Validation

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli machine-validation on-demand start --machine 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli machine-validation on-demand start --machine 12345678-1234-5678-90ab-cdef01234567 --allowed-tests gpu_bandwidth --run-unverified-tests
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`start`](./machine-validation-on-demand-start.md) | Start on demand machine validation |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
