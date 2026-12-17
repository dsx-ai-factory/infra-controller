# `nico-admin-cli route-server replace`

*[Network commands](../../network.md) › [route-server](./route-server.md) › **replace***

## NAME

nico-admin-cli-route-server-replace - Replace all route server addresses

## SYNOPSIS

```text
nico-admin-cli route-server replace [--source-type]
[-h|--help] [IP]
```

## DESCRIPTION

Replace all route server addresses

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
nico-admin-cli route-server replace 10.0.0.1,10.0.0.2,10.0.0.3
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
