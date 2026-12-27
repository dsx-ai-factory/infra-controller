# `nico-admin-cli credential force-uefi set`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › [force-uefi](./credential-force-uefi.md) › **set***

## NAME

nico-admin-cli-credential-force-uefi-set - Request an immediate UEFI
credential rotation of a machine (host).

## SYNOPSIS

```text
nico-admin-cli credential force-uefi set [-i|--id]
[--bmc-mac] [-h|--help]
```

## DESCRIPTION

Request an immediate UEFI credential rotation of a machine (host).

## OPTIONS

`-i, --id <ID>`

Machine ID that owns the UEFI credential (a host machine). Provide this
or --bmc-mac.

`--bmc-mac <BMC_MAC>`

MAC of the BMC for the machine. Provide this or --id; if both are given
they must identify the same machine.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential force-uefi set --id fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli credential force-uefi set --bmc-mac 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
