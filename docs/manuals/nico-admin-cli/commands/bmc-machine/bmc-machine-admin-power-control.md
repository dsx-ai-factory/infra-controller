# `nico-admin-cli bmc-machine admin-power-control`

*[Hardware commands](../../hardware.md) › [bmc-machine](./bmc-machine.md) › **admin-power-control***

## NAME

nico-admin-cli-bmc-machine-admin-power-control - Redfish Power Control

## SYNOPSIS

```text
nico-admin-cli bmc-machine admin-power-control <--machine>
<--action> [-h|--help]
```

## DESCRIPTION

Redfish Power Control

## OPTIONS

`--machine <MACHINE>`

ID of the machine to reboot

`--action <ACTION>`

Power control action

*Possible values:*

> - on
>
> - graceful-shutdown
>
> - force-off
>
> - graceful-restart
>
> - force-restart
>
> - ac-powercycle

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli bmc-machine admin-power-control --machine 12345678-1234-5678-90ab-cdef01234567 --action on
nico-admin-cli bmc-machine admin-power-control --machine 12345678-1234-5678-90ab-cdef01234567 --action graceful-shutdown
nico-admin-cli bmc-machine admin-power-control --machine 12345678-1234-5678-90ab-cdef01234567 --action force-off
nico-admin-cli bmc-machine admin-power-control --machine 12345678-1234-5678-90ab-cdef01234567 --action graceful-restart
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
