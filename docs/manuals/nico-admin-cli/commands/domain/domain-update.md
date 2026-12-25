# `nico-admin-cli domain update`

*[Network commands](../../network.md) › [domain](./domain.md) › **update***

## NAME

nico-admin-cli-domain-update - Update domain default TTL

## SYNOPSIS

```text
nico-admin-cli domain update <--default-ttl>
[-h|--help] <DomainId>
```

## DESCRIPTION

Update domain default TTL

## OPTIONS

`--default-ttl <SECONDS>`

Default TTL for the zone's records, 30 to 86400 seconds. Once set it
cannot be cleared back to the site default

`-h, --help`

Print help (see a summary with '-h')

`<DomainId>`

ID of the domain to update

## Examples

```sh
nico-admin-cli domain update 12345678-1234-5678-90ab-cdef01234567 --default-ttl 600
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
