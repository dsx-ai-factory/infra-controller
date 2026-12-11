# `nico-admin-cli domain create`

*[Network commands](../../network.md) › [domain](./domain.md) › **create***

## NAME

nico-admin-cli-domain-create - Create a Domain

## SYNOPSIS

```text
nico-admin-cli domain create [--default-ttl]
[-h|--help] <NAME>
```

## DESCRIPTION

Create a Domain.

On success, JSON mode prints the created domain as pretty JSON. Other
output modes print labelled fields: ID, NAME, DEFAULT TTL, CREATED,
UPDATED, and DELETED.

## OPTIONS

`--default-ttl <SECONDS>`

Default TTL for the zone's records, 30 to 86400 seconds. Omit for the
site default

`-h, --help`

Print help (see a summary with '-h')

`<NAME>`

Lowercase domain name. Reverse zones (in-addr.arpa, ip6.arpa) are
rejected

## Examples

```sh
nico-admin-cli domain create mysite.example.com
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
