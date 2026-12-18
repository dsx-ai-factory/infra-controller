# `nico-admin-cli managed-switch show`

*[Hardware commands](../../hardware.md) › [managed-switch](./managed-switch.md) › **show***

## NAME

nico-admin-cli-managed-switch-show - Display managed switch information

## SYNOPSIS

```text
nico-admin-cli managed-switch show [-i|--ips]
[-m|--more] [-h|--help] [IDENTIFIER]
```

## DESCRIPTION

Display managed switch information

## OPTIONS

`-i, --ips`

Show BMC/NVOS MAC details in summary

`-m, --more`

Show serial, power, and health details in summary

`-h, --help`

Print help (see a summary with '-h')

[*IDENTIFIER*]

Switch ID or name to show details for (leave empty for all)

## Examples

```sh
nico-admin-cli managed-switch show
nico-admin-cli managed-switch show 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
