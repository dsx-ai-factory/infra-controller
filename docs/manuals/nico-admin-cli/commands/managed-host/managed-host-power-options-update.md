# `nico-admin-cli managed-host power-options update`

*[Hardware commands](../../hardware.md) › [managed-host](./managed-host.md) › [power-options](./managed-host-power-options.md) › **update***

## NAME

nico-admin-cli-managed-host-power-options-update

## SYNOPSIS

```text
nico-admin-cli managed-host power-options update
<-d|--desired-power-state> [-h|--help]
<MACHINE>
```

## DESCRIPTION

## OPTIONS

`-d, --desired-power-state <DESIRED_POWER_STATE>`

Desired Power State

*Possible values:*

> - on
>
> - off
>
> - power-manager-disabled

`-h, --help`

Print help (see a summary with '-h')

`<MACHINE>`

ID of the host

## Examples

```sh
nico-admin-cli managed-host power-options update 12345678-1234-5678-90ab-cdef01234567 --desired-power-state off
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
