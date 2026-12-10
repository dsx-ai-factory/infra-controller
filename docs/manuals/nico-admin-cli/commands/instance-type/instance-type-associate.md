# `nico-admin-cli instance-type associate`

*[Tenant commands](../../tenant.md) › [instance-type](./instance-type.md) › **associate***

## NAME

nico-admin-cli-instance-type-associate - Associate an instance type with
machines

## SYNOPSIS

```text
nico-admin-cli instance-type associate [-h|--help]
<INSTANCE_TYPE_ID> [MACHINE_IDS]
```

## DESCRIPTION

Associate an instance type with machines

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<INSTANCE_TYPE_ID>`

InstanceTypeId

[*MACHINE_IDS*]

Machine Ids, separated by comma

## Examples

```sh
nico-admin-cli instance-type associate 12345678-1234-5678-90ab-cdef01234567 abcdef01-2345-6789-abcd-ef0123456789
nico-admin-cli instance-type associate 12345678-1234-5678-90ab-cdef01234567 abcdef01-2345-6789-abcd-ef0123456789,11111111-2222-3333-4444-555555555555
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
