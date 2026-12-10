# `nico-admin-cli host reprovision mark-manual-upgrade-complete`

*[Hardware commands](../../hardware.md) › [host](./host.md) › [reprovision](./host-reprovision.md) › **mark-manual-upgrade-complete***

## NAME

nico-admin-cli-host-reprovision-mark-manual-upgrade-complete - Mark
manual firmware upgrade as complete for a host.

## SYNOPSIS

```text
nico-admin-cli host reprovision mark-manual-upgrade-complete
<-i|--id> [-h|--help]
```

## DESCRIPTION

Mark manual firmware upgrade as complete for a host.

## OPTIONS

`-i, --id <ID>`

Machine ID for which manual firmware upgrade should be set.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli host reprovision mark-manual-upgrade-complete --id 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
