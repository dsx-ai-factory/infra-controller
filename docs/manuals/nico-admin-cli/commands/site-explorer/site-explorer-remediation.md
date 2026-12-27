# `nico-admin-cli site-explorer remediation`

*[Tenant commands](../../tenant.md) › [site-explorer](./site-explorer.md) › **remediation***

## NAME

nico-admin-cli-site-explorer-remediation - Control remediation actions
for an explored endpoint.

## SYNOPSIS

```text
nico-admin-cli site-explorer remediation [--pause]
[--resume] [-h|--help] <ADDRESS>
```

## DESCRIPTION

Control remediation actions for an explored endpoint.

## OPTIONS

`--pause`

Pause remediation actions

`--resume`

Resume remediation actions

`-h, --help`

Print help (see a summary with '-h')

`<ADDRESS>`

BMC IP address of the endpoint

## Examples

```sh
nico-admin-cli site-explorer remediation 192.0.2.10 --pause
nico-admin-cli site-explorer remediation 192.0.2.10 --resume
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
