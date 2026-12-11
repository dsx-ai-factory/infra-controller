# `nico-admin-cli nvlink-nmxc-endpoints update`

*[Hardware commands](../../hardware.md) › [nvlink-nmxc-endpoints](./nvlink-nmxc-endpoints.md) › **update***

## NAME

nico-admin-cli-nvlink-nmxc-endpoints-update - Change the endpoint URL
for a chassis serial

## SYNOPSIS

```text
nico-admin-cli nvlink-nmxc-endpoints update <--chassis-serial>
<--endpoint> [-h|--help]
```

## DESCRIPTION

Change the endpoint URL for a chassis serial

## OPTIONS

`--chassis-serial <SERIAL>`

`--endpoint <ENDPOINT>`

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli nvlink-nmxc-endpoints update --chassis-serial 1234567890123 --endpoint https://192.0.2.20:50051
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
