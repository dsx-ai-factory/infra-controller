# `nico-admin-cli nvlink-nmxc-endpoints create`

*[Hardware commands](../../hardware.md) › [nvlink-nmxc-endpoints](./nvlink-nmxc-endpoints.md) › **create***

## NAME

nico-admin-cli-nvlink-nmxc-endpoints-create - Insert a mapping for a
chassis serial

## SYNOPSIS

```text
nico-admin-cli nvlink-nmxc-endpoints create <--chassis-serial>
<--endpoint> [-h|--help]
```

## DESCRIPTION

Insert a mapping for a chassis serial

## OPTIONS

`--chassis-serial <SERIAL>`

`--endpoint <ENDPOINT>`

NMX-C gRPC base URL (e.g. [https://host:50051](https://host:50051))

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli nvlink-nmxc-endpoints create --chassis-serial 1234567890123 --endpoint https://192.0.2.10:50051
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
