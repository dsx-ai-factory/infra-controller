# `nico-admin-cli network-security-group delete`

*[Network commands](../../network.md) › [network-security-group](./network-security-group.md) › **delete***

## NAME

nico-admin-cli-network-security-group-delete - Delete a network security
group

## SYNOPSIS

```text
nico-admin-cli network-security-group delete <-i|--id>
<-t|--tenant-organization-id> [-h|--help]
```

## DESCRIPTION

Delete a network security group

## OPTIONS

`-i, --id <ID>`

Network security group ID to delete

`-t, --tenant-organization-id <TENANT_ORGANIZATION_ID>`

Tenant organization ID of the network security group

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli network-security-group delete --id 12345678-1234-5678-90ab-cdef01234567 --tenant-organization-id fds34511233a
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
