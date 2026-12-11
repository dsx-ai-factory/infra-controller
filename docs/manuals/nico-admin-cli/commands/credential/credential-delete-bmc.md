# `nico-admin-cli credential delete-bmc`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › **delete-bmc***

## NAME

nico-admin-cli-credential-delete-bmc - Delete BMC credentials

## SYNOPSIS

```text
nico-admin-cli credential delete-bmc <--kind>
[--mac-address] [-h|--help]
```

## DESCRIPTION

Delete BMC credentials

## OPTIONS

`--kind=<KIND>`

The BMC Credential kind

*Possible values:*

> - site-wide-root
>
> - bmc-root
>
> - bmc-forge-admin

`--mac-address <MAC_ADDRESS>`

The MAC address of the BMC

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential delete-bmc --kind=site-wide-root
nico-admin-cli credential delete-bmc --kind=bmc-root --mac-address 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
