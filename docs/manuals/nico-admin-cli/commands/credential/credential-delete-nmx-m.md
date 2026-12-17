# `nico-admin-cli credential delete-nmx-m`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › **delete-nmx-m***

## NAME

nico-admin-cli-credential-delete-nmx-m - Deprecated compatibility
command; NMX-M is no longer supported

## SYNOPSIS

```text
nico-admin-cli credential delete-nmx-m [--username]
[-h|--help]
```

## DESCRIPTION

Deprecated compatibility command. NMX-M is no longer supported. This
command always returns an error and does not modify credentials. Use
NMX-C for NVLink partition management.

## OPTIONS

`--username <USERNAME>`

Legacy NMX-M credential username

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential delete-nmx-m --username admin
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
