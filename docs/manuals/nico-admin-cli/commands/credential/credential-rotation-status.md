# `nico-admin-cli credential rotation-status`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › **rotation-status***

## NAME

nico-admin-cli-credential-rotation-status - Show convergence status of a
site-wide credential rotation

## SYNOPSIS

```text
nico-admin-cli credential rotation-status <--type>
[--mac-address] [-h|--help]
```

## DESCRIPTION

Show convergence status of a site-wide credential rotation

## OPTIONS

`--type=<CREDENTIAL_TYPE>`

Credential family to report on

*Possible values:*

> - bmc
>
> - host-uefi
>
> - dpu-uefi
>
> - nvos
>
> - lockdown-ikm
>
> - dpu-bmc-service

`--mac-address <MAC_ADDRESS>`

Report on a single device by MAC instead of the whole site

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential rotation-status --type=bmc
nico-admin-cli credential rotation-status --type=lockdown-ikm
nico-admin-cli credential rotation-status --type=bmc --mac-address 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
