# `nico-admin-cli dpu set-uefi-password`

*[Hardware commands](../../hardware.md) › [dpu](./dpu.md) › **set-uefi-password***

## NAME

nico-admin-cli-dpu-set-uefi-password - Set DPU UEFI password directly on
the device (via Redfish)

## SYNOPSIS

```text
nico-admin-cli dpu set-uefi-password <-q|--query>
[-h|--help]
```

## DESCRIPTION

Set DPU UEFI password directly on the device (via Redfish)

## OPTIONS

`-q, --query <QUERY>`

ID, IPv4, MAC or hostname of the machine to query

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli dpu set-uefi-password --query fm100ds038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli dpu set-uefi-password --query 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
