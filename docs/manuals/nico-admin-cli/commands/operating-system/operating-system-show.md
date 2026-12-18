# `nico-admin-cli operating-system show`

*[Tenant commands](../../tenant.md) › [operating-system](./operating-system.md) › **show***

## NAME

nico-admin-cli-operating-system-show - Show operating system definitions
(all, or one by ID).

## SYNOPSIS

```text
nico-admin-cli operating-system show [--org]
[-h|--help] [ID]
```

## DESCRIPTION

Show operating system definitions (all, or one by ID).

## OPTIONS

`--org <ORG>`

Filter by organization identifier (when listing).

`-h, --help`

Print help (see a summary with '-h')

[*ID*]

Operating system definition ID; omit to list all.

## Examples

```sh
nico-admin-cli operating-system show
nico-admin-cli operating-system show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli operating-system show --org fds34511233a
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
