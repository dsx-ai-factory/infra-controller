# `nico-admin-cli resource-pool grow`

*[Network commands](../../network.md) › [resource-pool](./resource-pool.md) › **grow***

## NAME

nico-admin-cli-resource-pool-grow - Add values to Integrated pools or
let a provider allocate from more of its inventory

## SYNOPSIS

```text
nico-admin-cli resource-pool grow <--filename <FILENAME>>
```

## DESCRIPTION

Add values to Integrated pools or let a provider allocate from more of
its inventory.

A new pool name creates an Integrated pool. A file that grows an
existing provider-backed pool must contain only that pool. Postgres
accepts declarations that extend beyond its inventory. A provider can
allocate only eligible values it holds.

Growing `lo-ip-v6` saves the pool change before assigning missing IPv6
loopbacks to DPUs. If assignment fails, some DPUs may already have their
addresses. Check the pool and remaining assignments before retrying the
same file.

## OPTIONS

`-f, --filename <FILENAME>`

TOML file with a top-level table for each pool, such as `[vpc-vni]`.

For example, set `type = "integer"` and `ranges = [{ start =
"11000", end = "12000" }]` for VNIs 11000 through 11999. For `ipv4`,
`ipv6`, and `ipv6prefix`, use ranges or a `prefix` containing a
quoted CIDR of the matching family. An `ipv6prefix` table using
`prefix` also needs `delegate_prefix_len`, the length of each
delegated prefix.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli resource-pool grow --filename ./grow-pools.toml
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
