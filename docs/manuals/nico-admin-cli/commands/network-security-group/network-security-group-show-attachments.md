# `nico-admin-cli network-security-group show-attachments`

*[Network commands](../../network.md) › [network-security-group](./network-security-group.md) › **show-attachments***

## NAME

nico-admin-cli-network-security-group-show-attachments - Show info about
the objects referencing a network security group

## SYNOPSIS

```text
nico-admin-cli network-security-group show-attachments
<-i|--id> [-a|--include-indirect]
[-h|--help]
```

## DESCRIPTION

Show info about the objects referencing a network security group

## OPTIONS

`-i, --id <ID>`

network security group ID to query

`-a, --include-indirect`

include indirect relationships (objects that are inheriting the NSG from
a parent object)

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli network-security-group show-attachments --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli network-security-group show-attachments --id 12345678-1234-5678-90ab-cdef01234567 --include-indirect
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
