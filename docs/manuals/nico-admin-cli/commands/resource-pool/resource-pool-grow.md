# `nico-admin-cli resource-pool grow`

*[Network commands](../../network.md) › [resource-pool](./resource-pool.md) › **grow***

## NAME

nico-admin-cli-resource-pool-grow - Add capacity to one or more resource
pools from a TOML file. See carbide-api admin_grow_resource_pool docs
for example TOML.

## SYNOPSIS

```text
nico-admin-cli resource-pool grow <-f|--filename>
[-h|--help]
```

## DESCRIPTION

Add capacity to one or more resource pools from a TOML file. See
carbide-api admin_grow_resource_pool docs for example TOML.

## OPTIONS

`-f, --filename <FILENAME>`

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli resource-pool grow --filename ./grow-pools.toml
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
