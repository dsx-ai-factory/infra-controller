# `nico-admin-cli uefi-settings baseline update`

*[Hardware commands](../../hardware.md) › [uefi-settings](./uefi-settings.md) › [baseline](./uefi-settings-baseline.md) › **update***

## NAME

nico-admin-cli-uefi-settings-baseline-update - Replace the settings of a
stored UEFI settings baseline

## SYNOPSIS

```text
nico-admin-cli uefi-settings baseline update [--set]
[--file] [--if-version-match] [-h|--help]
<HARDWARE_CLASS>
```

## DESCRIPTION

Replace the settings of a stored UEFI settings baseline

## OPTIONS

`--set <NAME=VALUE>`

One setting of the baseline. Repeatable. true and false are sent as
booleans, an integer as a number, anything else as a string. Exactly one
of --set and --file is required

`--file <PATH>`

JSON file holding one object of setting name to value, each a string, a
boolean or an integer. Exactly one of --set and --file is required

`--if-version-match <IF_VERSION_MATCH>`

Apply only if the stored version still matches this. Omitted applies to
whatever is stored now

`-h, --help`

Print help (see a summary with '-h')

`<HARDWARE_CLASS>`

Hardware class the baseline is keyed to

## Examples

```sh
nico-admin-cli uefi-settings baseline update lenovo_thinksystem-sr675-v3 --set Memory_NUMANodesPerSocket=NPS4 --set Processors_SMT=false
nico-admin-cli uefi-settings baseline update lenovo_thinksystem-sr675-v3 --file ./baseline.json --if-version-match V7-T1789080000000000
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
