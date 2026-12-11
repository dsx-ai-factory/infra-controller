# `nico-admin-cli credential add-bmc`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › **add-bmc***

## NAME

nico-admin-cli-credential-add-bmc - Add BMC credentials

## SYNOPSIS

```text
nico-admin-cli credential add-bmc <--kind> <--password>
[--username] [--mac-address] [-h|--help]
```

## DESCRIPTION

Add BMC credentials

## OPTIONS

`--kind=<KIND>`

The BMC Credential kind

*Possible values:*

> - site-wide-root
>
> - bmc-root
>
> - bmc-forge-admin

`--password <PASSWORD>`

The password of BMC

`--username <USERNAME>`

The username of BMC

`--mac-address <MAC_ADDRESS>`

The MAC address of the BMC

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential add-bmc --kind=site-wide-root --username admin --password mypassword
nico-admin-cli credential add-bmc --kind=bmc-root --username admin --password mypassword --mac-address 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
