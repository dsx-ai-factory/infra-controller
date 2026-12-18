# `nico-admin-cli redfish decommission-controller`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **decommission-controller***

## NAME

nico-admin-cli-redfish-decommission-controller - Decommission a storage
controller

## SYNOPSIS

```text
nico-admin-cli redfish decommission-controller
<--controller-id> [-h|--help]
```

## DESCRIPTION

Decommission a storage controller

## OPTIONS

`--controller-id <CONTROLLER_ID>`

controller_id

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword decommission-controller --controller-id RAID.Slot.1-1
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
