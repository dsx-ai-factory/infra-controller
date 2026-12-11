# `nico-admin-cli redfish force-restart`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **force-restart***

## NAME

nico-admin-cli-redfish-force-restart - Force restart. This is equivalent
to pressing the reset button on the front panel. - Will not restart
DPUs - Will apply pending BIOS/UEFI setting changes

## SYNOPSIS

```text
nico-admin-cli redfish force-restart [-h|--help]
```

## DESCRIPTION

Force restart. This is equivalent to pressing the reset button on the
front panel. - Will not restart DPUs - Will apply pending BIOS/UEFI
setting changes

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword force-restart
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
