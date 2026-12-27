# `nico-admin-cli managed-host quarantine on`

*[Hardware commands](../../hardware.md) › [managed-host](./managed-host.md) › [quarantine](./managed-host-quarantine.md) › **on***

## NAME

nico-admin-cli-managed-host-quarantine-on - Put this machine into
quarantine. Prevents any network access on the host machine

## SYNOPSIS

```text
nico-admin-cli managed-host quarantine on <--host>
<--reason> [-h|--help]
```

## DESCRIPTION

Put this machine into quarantine. Prevents any network access on the
host machine

## OPTIONS

`--host <HOST>`

Managed Host ID

`--reason <REASON>`

Reason for quarantining this host

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli managed-host quarantine on --host 12345678-1234-5678-90ab-cdef01234567 --reason "suspected compromise"
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
