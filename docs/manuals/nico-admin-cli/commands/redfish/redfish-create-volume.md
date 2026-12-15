# `nico-admin-cli redfish create-volume`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **create-volume***

## NAME

nico-admin-cli-redfish-create-volume - Create a storage volume

## SYNOPSIS

```text
nico-admin-cli redfish create-volume <--controller-id>
<--volume-name> [-h|--help]
```

## DESCRIPTION

Create a storage volume

## OPTIONS

`--controller-id <CONTROLLER_ID>`

controller_id

`--volume-name <VOLUME_NAME>`

volume_name

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword create-volume --controller-id RAID.Slot.1-1 --volume-name data0
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
