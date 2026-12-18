# `nico-admin-cli managed-host power-options allow-ingestion-and-power-on`

*[Hardware commands](../../hardware.md) › [managed-host](./managed-host.md) › [power-options](./managed-host-power-options.md) › **allow-ingestion-and-power-on***

## NAME

nico-admin-cli-managed-host-power-options-allow-ingestion-and-power-on -
Allow a machine to power on

## SYNOPSIS

```text
nico-admin-cli managed-host power-options
allow-ingestion-and-power-on <-m|--mac-address>
[-h|--help]
```

## DESCRIPTION

Allow a machine to power on

## OPTIONS

`-m, --mac-address <MAC_ADDRESS>`

MAC Address of host BMC endpoint

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli managed-host power-options allow-ingestion-and-power-on --mac-address 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
