# `nico-admin-cli nvlink-nmxc-endpoints show`

*[Hardware commands](../../hardware.md) › [nvlink-nmxc-endpoints](./nvlink-nmxc-endpoints.md) › **show***

## NAME

nico-admin-cli-nvlink-nmxc-endpoints-show - List chassis serial → NMX-C
endpoint mappings (optionally one serial)

## SYNOPSIS

```text
nico-admin-cli nvlink-nmxc-endpoints show [--chassis-serial]
[-h|--help]
```

## DESCRIPTION

List chassis serial → NMX-C endpoint mappings (optionally one serial)

## OPTIONS

`--chassis-serial <SERIAL>`

If set, show only this chassis serial

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli nvlink-nmxc-endpoints show
nico-admin-cli nvlink-nmxc-endpoints show --chassis-serial 1234567890123
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
