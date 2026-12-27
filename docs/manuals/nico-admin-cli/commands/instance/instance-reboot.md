# `nico-admin-cli instance reboot`

*[Tenant commands](../../tenant.md) › [instance](./instance.md) › **reboot***

## NAME

nico-admin-cli-instance-reboot - Reboot instance, potentially applying
firmware updates

## SYNOPSIS

```text
nico-admin-cli instance reboot <-i|--instance>
[-c|--custom-pxe] [-a|--apply-updates-on-reboot]
[-h|--help]
```

## DESCRIPTION

Reboot instance, potentially applying firmware updates

## OPTIONS

`-i, --instance <INSTANCE>`

`-c, --custom-pxe`

`-a, --apply-updates-on-reboot`

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli instance reboot --instance 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli instance reboot --instance 12345678-1234-5678-90ab-cdef01234567 --apply-updates-on-reboot
nico-admin-cli instance reboot --instance 12345678-1234-5678-90ab-cdef01234567 --custom-pxe
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
