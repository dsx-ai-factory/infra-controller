# `nico-admin-cli host clear-uefi-password`

*[Hardware commands](../../hardware.md) › [host](./host.md) › **clear-uefi-password***

## NAME

nico-admin-cli-host-clear-uefi-password - Clear Host UEFI password

## SYNOPSIS

```text
nico-admin-cli host clear-uefi-password <-q|--query>
[-h|--help]
```

## DESCRIPTION

Clear Host UEFI password

## OPTIONS

`-q, --query <QUERY>`

ID, IPv4, MAC or hostname of the machine to query

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli host clear-uefi-password --query 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli host clear-uefi-password --query 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
