# `nico-admin-cli credential add-dpu-factory-default`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › **add-dpu-factory-default***

## NAME

nico-admin-cli-credential-add-dpu-factory-default - Add manufacturer
factory default BMC user/pass for the DPUs

## SYNOPSIS

```text
nico-admin-cli credential add-dpu-factory-default <--username>
<--password> [--model] [-h|--help]
```

## DESCRIPTION

Add manufacturer factory default BMC user/pass for the DPUs

## OPTIONS

`--username <USERNAME>`

Default username: root, ADMIN, etc

`--password <PASSWORD>`

DPU manufacturer default password

`--model <MODEL> [default: unknown]`

DPU model: bf2, bf3, bf4, or unknown (catch-all / backward-compatible
default)

*Possible values:*

> - bf2
>
> - bf3
>
> - bf4
>
> - unknown

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential add-dpu-factory-default --username root --password mypassword
nico-admin-cli credential add-dpu-factory-default --model bf3 --username root --password mypassword
nico-admin-cli credential add-dpu-factory-default --model bf4 --username admin --password mynewpassword
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
