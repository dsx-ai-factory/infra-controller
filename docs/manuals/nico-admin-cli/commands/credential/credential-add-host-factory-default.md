# `nico-admin-cli credential add-host-factory-default`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › **add-host-factory-default***

## NAME

nico-admin-cli-credential-add-host-factory-default - Add manufacturer
factory default BMC user/pass for a given vendor

## SYNOPSIS

```text
nico-admin-cli credential add-host-factory-default
<--username> <--password> <--vendor>
[-h|--help]
```

## DESCRIPTION

Add manufacturer factory default BMC user/pass for a given vendor

## OPTIONS

`--username <USERNAME>`

Default username: root, ADMIN, etc

`--password <PASSWORD>`

Manufacturer default password

`--vendor <VENDOR>`

*Possible values:*

- lenovo

- lenovo-ami

- giga-computing

- dell

- supermicro

- hpe

- nvidia

- liteon

- delta

- sushy

- unknown

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential add-host-factory-default --vendor nvidia --username admin --password mypassword
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
