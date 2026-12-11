# `nico-admin-cli boot-override set`

*[Hardware commands](../../hardware.md) › [boot-override](./boot-override.md) › **set***

## NAME

nico-admin-cli-boot-override-set

## SYNOPSIS

```text
nico-admin-cli boot-override set [-p|--custom-pxe]
[-u|--custom-user-data] [-h|--help]
<INTERFACE_ID>
```

## DESCRIPTION

## OPTIONS

`-p, --custom-pxe <CUSTOM_PXE>`

`-u, --custom-user-data <CUSTOM_USER_DATA>`

`-h, --help`

Print help (see a summary with '-h')

`<INTERFACE_ID>`

## Examples

```sh
nico-admin-cli boot-override set 12345678-1234-5678-90ab-cdef01234567 --custom-pxe ./boot.ipxe
nico-admin-cli boot-override set 12345678-1234-5678-90ab-cdef01234567 --custom-user-data ./user-data.yaml
nico-admin-cli boot-override set 12345678-1234-5678-90ab-cdef01234567 --custom-pxe ./boot.ipxe --custom-user-data ./user-data.yaml
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
