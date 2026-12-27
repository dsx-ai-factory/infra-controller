# `nico-admin-cli redfish get-task`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › **get-task***

## NAME

nico-admin-cli-redfish-get-task - Get detailed info on a Redfish task

## SYNOPSIS

```text
nico-admin-cli redfish get-task <--taskid>
[-h|--help]
```

## DESCRIPTION

Get detailed info on a Redfish task

## OPTIONS

`--taskid <TASKID>`

Task ID

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword get-task --taskid JID_123456789012
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
