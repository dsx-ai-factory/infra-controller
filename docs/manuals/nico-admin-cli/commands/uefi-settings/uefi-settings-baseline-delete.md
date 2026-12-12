# `nico-admin-cli uefi-settings baseline delete`

*[Hardware commands](../../hardware.md) › [uefi-settings](./uefi-settings.md) › [baseline](./uefi-settings-baseline.md) › **delete***

## NAME

nico-admin-cli-uefi-settings-baseline-delete - Remove the UEFI settings
baseline for a hardware class

## SYNOPSIS

```text
nico-admin-cli uefi-settings baseline delete
[--if-version-match] [-h|--help] <HARDWARE_CLASS>
```

## DESCRIPTION

Remove the UEFI settings baseline for a hardware class

## OPTIONS

`--if-version-match <IF_VERSION_MATCH>`

Apply only if the stored version still matches this. Omitted applies to
whatever is stored now

`-h, --help`

Print help (see a summary with '-h')

`<HARDWARE_CLASS>`

Hardware class the baseline is keyed to

## Examples

```sh
nico-admin-cli uefi-settings baseline delete lenovo_thinksystem-sr675-v3
nico-admin-cli uefi-settings baseline delete lenovo_thinksystem-sr675-v3 --if-version-match V7-T1789080000000000
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
