# `nico-admin-cli machine hardware-info`

*[Hardware commands](../../hardware.md) › [machine](./machine.md) › **hardware-info***

## NAME

nico-admin-cli-machine-hardware-info - Update/show machine hardware info

## SYNOPSIS

```text
nico-admin-cli machine hardware-info [-h|--help]
<subcommands>
```

## DESCRIPTION

Update/show machine hardware info

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli machine hardware-info show --machine 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli machine hardware-info update gpus --machine 12345678-1234-5678-90ab-cdef01234567 --gpu-json-file ./gpus.json
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./machine-hardware-info-show.md) | Show the hardware info of the machine |
| [`update`](./machine-hardware-info-update.md) | Update the hardware info of the machine |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
