# `nico-admin-cli network-device show`

*[Network commands](../../network.md) › [network-device](./network-device.md) › **show***

## NAME

nico-admin-cli-network-device-show - Display network device information

## SYNOPSIS

```text
nico-admin-cli network-device show [-a|--all]
[-h|--help] [ID]
```

## DESCRIPTION

Display network device information

## OPTIONS

`-a, --all`

Show all network devices (DEPRECATED)

`-h, --help`

Print help (see a summary with '-h')

[*ID*] [default: ]

Show data for the given network device (e.g. `mac=<mac>`), leave
empty for all (default)

## Examples

```sh
nico-admin-cli network-device show
nico-admin-cli network-device show mac=00:11:22:33:44:55
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
