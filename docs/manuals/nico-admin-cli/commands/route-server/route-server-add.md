# `nico-admin-cli route-server add`

*[Network commands](../../network.md) › [route-server](./route-server.md) › **add***

## NAME

nico-admin-cli-route-server-add - Add route server addresses

## SYNOPSIS

```text
nico-admin-cli route-server add [--source-type]
[-h|--help] [IP]
```

## DESCRIPTION

Add route server addresses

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
nico-admin-cli route-server add 10.0.0.1,10.0.0.2
nico-admin-cli route-server add 10.0.0.1 --source-type config_file
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
