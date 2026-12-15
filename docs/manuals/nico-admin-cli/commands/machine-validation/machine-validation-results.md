# `nico-admin-cli machine-validation results`

*[Hardware commands](../../hardware.md) › [machine-validation](./machine-validation.md) › **results***

## NAME

nico-admin-cli-machine-validation-results - Display machine validation
results of individual runs

## SYNOPSIS

```text
nico-admin-cli machine-validation results [-h|--help]
<subcommands>
```

## DESCRIPTION

Display machine validation results of individual runs

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli machine-validation results show --machine 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli machine-validation results show --validation-id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli machine-validation results show --validation-id 12345678-1234-5678-90ab-cdef01234567 --test-name gpu_bandwidth --history
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./machine-validation-results-show.md) | Show results |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
