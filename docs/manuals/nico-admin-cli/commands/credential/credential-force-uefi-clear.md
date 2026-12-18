# `nico-admin-cli credential force-uefi clear`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › [force-uefi](./credential-force-uefi.md) › **clear***

## NAME

nico-admin-cli-credential-force-uefi-clear - Clear a pending UEFI
force-converge request for a machine (host).

## SYNOPSIS

```text
nico-admin-cli credential force-uefi clear [-i|--id]
[--bmc-mac] [-h|--help]
```

## DESCRIPTION

Clear a pending UEFI force-converge request for a machine (host).

## OPTIONS

`-i, --id <ID>`

Machine ID whose pending UEFI force-converge request should be cleared.
Provide this or --bmc-mac.

`--bmc-mac <BMC_MAC>`

MAC of the BMC for the machine whose pending request should be cleared.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential force-uefi clear --id fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli credential force-uefi clear --bmc-mac 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
