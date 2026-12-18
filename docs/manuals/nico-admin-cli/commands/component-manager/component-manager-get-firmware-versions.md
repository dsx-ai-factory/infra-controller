# `nico-admin-cli component-manager get-firmware-versions`

*[Hardware commands](../../hardware.md) › [component-manager](./component-manager.md) › **get-firmware-versions***

## NAME

nico-admin-cli-component-manager-get-firmware-versions - List available
component firmware versions

## SYNOPSIS

```text
nico-admin-cli component-manager get-firmware-versions
[-h|--help] <subcommands>
```

## DESCRIPTION

List available component firmware versions

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli component-manager get-firmware-versions switch --switch-id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli component-manager get-firmware-versions switch --mac-address 00:11:22:33:44:55
nico-admin-cli component-manager get-firmware-versions compute-tray --mac-address 00:11:22:33:44:55
nico-admin-cli component-manager get-firmware-versions power-shelf --power-shelf-id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli component-manager get-firmware-versions power-shelf --mac-address 00:11:22:33:44:55
nico-admin-cli component-manager get-firmware-versions rack --rack-id 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`switch`](./component-manager-get-firmware-versions-switch.md) | Target NVLink switches |
| [`power-shelf`](./component-manager-get-firmware-versions-power-shelf.md) | Target power shelves |
| [`compute-tray`](./component-manager-get-firmware-versions-compute-tray.md) | Target compute trays |
| [`rack`](./component-manager-get-firmware-versions-rack.md) | Target racks |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
