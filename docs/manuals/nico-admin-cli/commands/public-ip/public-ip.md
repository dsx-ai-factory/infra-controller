# `nico-admin-cli public-ip`

*[Network commands](../../network.md) › **public-ip***

## NAME

nico-admin-cli-public-ip - PublicIp management

## SYNOPSIS

```text
nico-admin-cli public-ip [-h|--help] <subcommands>
```

## DESCRIPTION

PublicIp management

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli public-ip show
nico-admin-cli public-ip show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli public-ip create --tenant-organization-id <TENANT_ORGANIZATION_ID> --vpc-id <VPC_ID> --address 203.0.113.10/32 --name tenant-ingress
nico-admin-cli public-ip create --tenant-organization-id <TENANT_ORGANIZATION_ID> --vpc-id <VPC_ID> --name tenant-ingress --target-instance-id <INSTANCE_ID> --release-with-instance
nico-admin-cli public-ip show --state deleting
nico-admin-cli public-ip delete 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./public-ip-show.md) | List PublicIps or show one by ID |
| [`create`](./public-ip-create.md) | Reserve a PublicIp in a VPC |
| [`delete`](./public-ip-delete.md) | Delete a PublicIp |

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
