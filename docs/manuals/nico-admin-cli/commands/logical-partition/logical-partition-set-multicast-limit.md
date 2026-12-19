# `nico-admin-cli logical-partition set-multicast-limit`

*[Network commands](../../network.md) › [logical-partition](./logical-partition.md) › **set-multicast-limit***

## NAME

nico-admin-cli-logical-partition-set-multicast-limit - Set or clear the
multicast groups limit override for new physical partitions

## SYNOPSIS

```text
nico-admin-cli logical-partition set-multicast-limit --id <ID> <--rack <RACK>|--chassis-serial <CHASSIS_SERIAL>> <--limit <LIMIT>|--clear>
```

## DESCRIPTION

Set or clear a logical partition's multicast groups limit override for
new physical partitions. A host contributes its rack ID when it has one
or its GPU chassis serial otherwise. The monitor considers eligible
hosts assigned to the partition whose NVLink domain it knows at
creation. It uses the first participating rack ID with an override in
ascending string order. If no participating rack has an override, it
checks participating chassis serials in ascending string order. With no
applicable override, the monitor requests 56 multicast groups and
retries with 0 if the domain lacks resources. The physical partition
keeps its limit as hosts join and overrides change. To apply a new
limit, use `nvl-partition recreate`. Requires administrator
credentials.

## OPTIONS

`--id <ID>`

ID of the logical partition

`--rack <RACK>`

Rack the override applies to. Use it for hosts that have a rack ID.
Setting an override fails with `NotFound` unless the rack has an
active rack record or a machine with that rack ID

`--chassis-serial <CHASSIS_SERIAL>`

GPU chassis serial the override applies to. Use it for hosts without a
rack ID; hosts with one use their rack's override. Setting an override
fails with `NotFound` unless the chassis has an NMX-C endpoint

`--limit <LIMIT>`

Override for physical partitions created from now on: a multiple of 4,
at most 1024. 0 is an explicit override. Running partitions keep their
limit until recreated with `nvl-partition recreate`

`--clear`

Remove this rack's or chassis's override. A new physical partition can
still get another participating rack's or chassis's override; with none,
it requests the default of 56 multicast groups and retries with 0 if the
NVLink domain lacks resources. Works whether or not NICo still knows the
rack or chassis

`-h, --help`

Print help (see a summary with '-h')

## Examples

Give a logical partition's new physical partitions on one rack 1020 multicast groups:

```sh
nico-admin-cli logical-partition set-multicast-limit \
               --id 12345678-1234-5678-90ab-cdef01234567 \
               --rack rack-01 \
               --limit 1020
```

Do the same where hosts have no rack ID, by GPU chassis serial:

```sh
nico-admin-cli logical-partition set-multicast-limit \
               --id 12345678-1234-5678-90ab-cdef01234567 \
               --chassis-serial 1821220000001 \
               --limit 1020
```

Clear a rack's override:

```sh
nico-admin-cli logical-partition set-multicast-limit \
               --id 12345678-1234-5678-90ab-cdef01234567 \
               --rack rack-01 \
               --clear
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
