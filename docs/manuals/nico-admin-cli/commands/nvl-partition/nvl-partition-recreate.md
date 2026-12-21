# `nico-admin-cli nvl-partition recreate`

*[Hardware commands](../../hardware.md) › [nvl-partition](./nvl-partition.md) › **recreate***

## NAME

nico-admin-cli-nvl-partition-recreate - Recreate a partition so it gets
its logical partition's current multicast groups limit (disruptive)

## SYNOPSIS

```text
nico-admin-cli nvl-partition recreate --id <ID> --confirm
```

## DESCRIPTION

Recreate a partition so it gets its logical partition's current
multicast groups limit (disruptive). The partition's GPUs lose NVLink
connectivity until the partition monitor creates the replacement, which
gets a new ID. The monitor removes the partition's GPUs from it and
attempts to create a replacement using the scope precedence described in
`logical-partition set-multicast-limit`. With no applicable override,
the monitor requests 56 multicast groups and retries with 0 if the
domain lacks resources. To check the result, find the replacement's ID
with `nvl-partition show`, then its limit with `nvl-partition show
<ID>`. Requires administrator credentials.

## OPTIONS

`--id <ID>`

ID of the physical NVLink partition

`--confirm`

Confirm that the partition's GPUs lose NVLink connectivity until the
monitor creates the replacement. If the domain lacks capacity for an
explicit limit, the monitor retries on later passes and can succeed at
the same limit when capacity becomes available

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli nvl-partition recreate --id 12345678-1234-5678-90ab-cdef01234567 --confirm
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
