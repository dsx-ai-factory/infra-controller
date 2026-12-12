# `nico-admin-cli component-manager update-firmware rack`

*[Hardware commands](../../hardware.md) › [component-manager](./component-manager.md) › [update-firmware](./component-manager-update-firmware.md) › **rack***

## NAME

nico-admin-cli-component-manager-update-firmware-rack - Queue firmware
on all eligible devices in racks

## SYNOPSIS

```text
nico-admin-cli component-manager update-firmware rack
<--rack-id> [--target-version] [--sot-json-file]
[--access-token] [--force-update] [-h|--help]
```

## DESCRIPTION

Queue firmware on all eligible devices in racks

## OPTIONS

`--rack-id <RACK_IDS>...`

Rack IDs to target

`--target-version <TARGET_VERSION>`

Firmware target version for legacy direct-update paths; exactly one of
--target-version and --sot-json-file is required

`--sot-json-file <PATH>`

SOT JSON file for RMS ApplyFirmwareObject; exactly one of
--target-version and --sot-json-file is required

`--access-token <ACCESS_TOKEN>`

Artifact access token for RMS SOT JSON downloads; omit or pass empty for
NOAUTH; only valid with --sot-json-file

`--force-update`

Force firmware update when supported

`-h, --help`

Print help

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
