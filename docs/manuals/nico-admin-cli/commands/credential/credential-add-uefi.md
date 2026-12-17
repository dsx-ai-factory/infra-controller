# `nico-admin-cli credential add-uefi`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › **add-uefi***

## NAME

nico-admin-cli-credential-add-uefi - Add site-wide DPU UEFI default
credential (NOTE: this parameter can be set only once)

## SYNOPSIS

```text
nico-admin-cli credential add-uefi <--kind> <--password>
[-h|--help]
```

## DESCRIPTION

Add site-wide DPU UEFI default credential (NOTE: this parameter can be
set only once)

## OPTIONS

`--kind=<KIND>`

The UEFI kind

*Possible values:*

> - dpu
>
> - host

`--password=<PASSWORD>`

The UEFI password

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential add-uefi --kind=dpu --password=mynewpassword
nico-admin-cli credential add-uefi --kind=host --password=mynewpassword
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
