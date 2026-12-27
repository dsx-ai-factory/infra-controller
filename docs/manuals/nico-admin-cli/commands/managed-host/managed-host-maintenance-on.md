# `nico-admin-cli managed-host maintenance on`

*[Hardware commands](../../hardware.md) › [managed-host](./managed-host.md) › [maintenance](./managed-host-maintenance.md) › **on***

## NAME

nico-admin-cli-managed-host-maintenance-on - Put this machine into
maintenance mode. Prevents an instance being assigned to it

## SYNOPSIS

```text
nico-admin-cli managed-host maintenance on <--host>
<--reference> [-h|--help]
```

## DESCRIPTION

Put this machine into maintenance mode. Prevents an instance being
assigned to it

## OPTIONS

`--host <HOST>`

Managed Host ID

`--reference <REFERENCE>`

URL of reference (ticket, issue, etc) for this machine's maintenance

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli managed-host maintenance on --host 12345678-1234-5678-90ab-cdef01234567 --reference https://tickets.example.com/MH-42
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
