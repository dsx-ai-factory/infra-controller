# `nico-admin-cli bmc-machine enable-infinite-boot`

*[Hardware commands](../../hardware.md) › [bmc-machine](./bmc-machine.md) › **enable-infinite-boot***

## NAME

nico-admin-cli-bmc-machine-enable-infinite-boot - Enable infinite boot

## SYNOPSIS

```text
nico-admin-cli bmc-machine enable-infinite-boot <--machine>
[-r|--reboot] [-h|--help]
```

## DESCRIPTION

Enable infinite boot

## OPTIONS

`--machine <MACHINE>`

ID of the machine to enable/query infinite boot

`-r, --reboot`

Issue reboot to apply BIOS change

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli bmc-machine enable-infinite-boot --machine 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli bmc-machine enable-infinite-boot --machine 12345678-1234-5678-90ab-cdef01234567 --reboot
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
