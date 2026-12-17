# `nico-admin-cli bmc-machine is-infinite-boot-enabled`

*[Hardware commands](../../hardware.md) › [bmc-machine](./bmc-machine.md) › **is-infinite-boot-enabled***

## NAME

nico-admin-cli-bmc-machine-is-infinite-boot-enabled - Check if infinite
boot is enabled

## SYNOPSIS

```text
nico-admin-cli bmc-machine is-infinite-boot-enabled
<--machine> [-r|--reboot] [-h|--help]
```

## DESCRIPTION

Check if infinite boot is enabled

## OPTIONS

`--machine <MACHINE>`

ID of the machine to enable/query infinite boot

`-r, --reboot`

Issue reboot to apply BIOS change

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli bmc-machine is-infinite-boot-enabled --machine 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
