# `nico-admin-cli redfish dpu ports`

*[Hardware commands](../../hardware.md) › [redfish](./redfish.md) › [dpu](./redfish-dpu.md) › **ports***

## NAME

nico-admin-cli-redfish-dpu-ports - Show ports information

## SYNOPSIS

```text
nico-admin-cli redfish dpu ports [-a|--all]
[-h|--help] [PORT]
```

## DESCRIPTION

Show ports information

## OPTIONS

`-a, --all`

Show all ports (DEPRECATED)

`-h, --help`

Print help (see a summary with '-h')

[*PORT*] [default: ]

The port to query (e.g. eth0, eth1), leave empty for all (default)

## Examples

```sh
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword dpu ports
nico-admin-cli redfish --address 192.0.2.10 --username admin --password mypassword dpu ports eth0
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
