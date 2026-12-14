# `nico-admin-cli uefi-settings baseline create`

*[Hardware commands](../../hardware.md) › [uefi-settings](./uefi-settings.md) › [baseline](./uefi-settings-baseline.md) › **create***

## NAME

nico-admin-cli-uefi-settings-baseline-create - Store a UEFI settings
baseline for a hardware class

## SYNOPSIS

```text
nico-admin-cli uefi-settings baseline create [--set]
[--file] [-h|--help] <HARDWARE_CLASS>
```

## DESCRIPTION

Store a UEFI settings baseline for a hardware class

## OPTIONS

`--set <NAME=VALUE>`

One setting of the baseline. Repeatable. true and false are sent as
booleans, an integer as a number, anything else as a string. Exactly one
of --set and --file is required

`--file <PATH>`

JSON file holding one object of setting name to value, each a string, a
boolean or an integer. Exactly one of --set and --file is required

`-h, --help`

Print help (see a summary with '-h')

`<HARDWARE_CLASS>`

Hardware class the baseline is keyed to. One of the classes exploration
records

## Examples

```sh
nico-admin-cli uefi-settings baseline create lenovo_thinksystem-sr675-v3 --set Memory_NUMANodesPerSocket=NPS4 --set Processors_SMT=false
nico-admin-cli uefi-settings baseline create lenovo_thinksystem-sr675-v3 --file ./baseline.json
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
