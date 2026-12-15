# `nico-admin-cli component-manager configure-switch-certificate`

*[Hardware commands](../../hardware.md) › [component-manager](./component-manager.md) › **configure-switch-certificate***

## NAME

nico-admin-cli-component-manager-configure-switch-certificate - Rotate
or reinstall switch NVOS mTLS certificates via the switch Maintenance
phase

## SYNOPSIS

```text
nico-admin-cli component-manager configure-switch-certificate
<--switch-id> [--domain-name]
[--bypass-state-controller] [-h|--help]
```

## DESCRIPTION

Rotate or reinstall switch NVOS mTLS certificates via the switch
Maintenance phase

## OPTIONS

`--switch-id <SWITCH_IDS>...`

Switch IDs to target

`--domain-name <DOMAIN_NAME>`

Optional certificate domain passed through to RMS; omit to use the RMS
default

`--bypass-state-controller`

Bypass the switch state controller and dispatch directly to the
component backend

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli component-manager configure-switch-certificate --switch-id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli component-manager configure-switch-certificate --switch-id 12345678-1234-5678-90ab-cdef01234567,abcdef01-2345-6789-abcd-ef0123456789
nico-admin-cli component-manager configure-switch-certificate --switch-id 12345678-1234-5678-90ab-cdef01234567 --bypass-state-controller
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
