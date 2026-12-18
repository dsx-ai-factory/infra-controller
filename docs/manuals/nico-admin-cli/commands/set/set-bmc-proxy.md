# `nico-admin-cli set bmc-proxy`

*[Hardware commands](../../hardware.md) › [set](./set.md) › **bmc-proxy***

## NAME

nico-admin-cli-set-bmc-proxy - Set bmc_proxy

## SYNOPSIS

```text
nico-admin-cli set bmc-proxy <--enabled> [--proxy]
[-h|--help]
```

## DESCRIPTION

Set bmc_proxy

## OPTIONS

`--enabled <ENABLED>`

Enable the dynamic site_explorer.bmc_proxy redirect for development and
integration environments. This setting is independent of static
[bmc_proxy] routing through nico-bmc-proxy.

*Possible values:*

> - true
>
> - false

`--proxy <PROXY>`

host:port string use as a proxy for talking to BMC's

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli set bmc-proxy --enabled true --proxy 192.0.2.10:8080
nico-admin-cli set bmc-proxy --enabled false
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
