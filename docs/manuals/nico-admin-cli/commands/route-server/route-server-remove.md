# `nico-admin-cli route-server remove`

*[Network commands](../../network.md) › [route-server](./route-server.md) › **remove***

## NAME

nico-admin-cli-route-server-remove - Remove route server addresses

## SYNOPSIS

```text
nico-admin-cli route-server remove [--source-type]
[-h|--help] [IP]
```

## DESCRIPTION

Remove route server addresses

## OPTIONS

`--source-type <SOURCE_TYPE> [default: admin_api]`

The source_type to use for the target addresses. Defaults to
admin_api.

*Possible values:*

> - admin_api
>
> - config_file

`-h, --help`

Print help (see a summary with '-h')

[*IP*]

Comma-separated list of IP addresses

## Examples

```sh
nico-admin-cli route-server remove 10.0.0.1,10.0.0.2
nico-admin-cli route-server remove 10.0.0.1 --source-type config_file
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
