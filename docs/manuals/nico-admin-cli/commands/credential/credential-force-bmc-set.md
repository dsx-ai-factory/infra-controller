# `nico-admin-cli credential force-bmc set`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › [force-bmc](./credential-force-bmc.md) › **set***

## NAME

nico-admin-cli-credential-force-bmc-set - Request an immediate BMC
credential rotation of a machine, DPU, switch, or power shelf.

## SYNOPSIS

```text
nico-admin-cli credential force-bmc set [-i|--id]
[--bmc-mac] [-h|--help]
```

## DESCRIPTION

Request an immediate BMC credential rotation of a machine, DPU, switch,
or power shelf.

## OPTIONS

`-i, --id <ID>`

ID of the machine, DPU, switch, or power shelf that owns the BMC.
Provide this or --bmc-mac.

`--bmc-mac <BMC_MAC>`

MAC of the BMC to target (machine, DPU, switch, or power shelf). Provide
this or --id; if an id is also given they must identify the same device.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential force-bmc set --id fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli credential force-bmc set --id sw100nt038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli credential force-bmc set --id ps100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli credential force-bmc set --bmc-mac 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
