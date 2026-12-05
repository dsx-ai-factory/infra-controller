# `nico-admin-cli uefi-settings baseline fixed`

*[Hardware commands](../../hardware.md) › [uefi-settings](./uefi-settings.md) › [baseline](./uefi-settings-baseline.md) › **fixed***

## NAME

nico-admin-cli-uefi-settings-baseline-fixed - List the UEFI settings
NICo's drivers own on a hardware class

## SYNOPSIS

```text
nico-admin-cli uefi-settings baseline fixed [-h|--help]
<HARDWARE_CLASS>
```

## DESCRIPTION

List the UEFI settings NICo's drivers own on a hardware class

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<HARDWARE_CLASS>`

Hardware class to list. One of the classes exploration records

## Examples

```sh
nico-admin-cli uefi-settings baseline fixed lenovo_thinksystem-sr675-v3
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
