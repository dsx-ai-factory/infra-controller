# `nico-admin-cli redfish update-firmware-multipart`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **update-firmware-multipart***

## NAME

nico-admin-cli-redfish-update-firmware-multipart - Update host firmware

## SYNOPSIS

```text
nico-admin-cli redfish update-firmware-multipart <--filename>
[--component-type] [-h|--help]
```

## DESCRIPTION

Update host firmware

## OPTIONS

`--filename <FILENAME>`

Local filename for the firmware to be installed

`--component-type <COMPONENT_TYPE>`

Firmware type, ignored by some platforms and optional on others

*Possible values:*

> - bmc
>
> - uefi
>
> - erotbmc
>
> - erotbios
>
> - cpldmid
>
> - cpldmb
>
> - cpldpdb
>
> - hgxbmc

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword update-firmware-multipart --filename ./host-fw.bin
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword update-firmware-multipart --filename ./uefi.bin --component-type uefi
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
