# `nico-admin-cli public-ip create`

*[Network commands](../../network.md) › [public-ip](./public-ip.md) › **create***

## NAME

nico-admin-cli-public-ip-create - Reserve a PublicIp in a VPC

## SYNOPSIS

```text
nico-admin-cli public-ip create <--tenant-organization-id>
<--vpc-id> [--address] <--name> [--description]
[--target-instance-id] [--release-with-instance]
[--label] [--public-ip-id] [-h|--help]
```

## DESCRIPTION

Reserve a PublicIp in a VPC

## OPTIONS

`--tenant-organization-id <TENANT_ORGANIZATION_ID>`

Tenant organization that owns the VPC and the target instance

`--vpc-id <VPC_ID>`

VPC that will own the public IP

`--address <CIDR>`

Public host address (/32 or /128); omit to take one from the site's
public IP pool

`--name <NAME>`

PublicIp name

`--description <DESCRIPTION>`

PublicIp description

`--target-instance-id <INSTANCE_ID>`

Instance the address translates 1:1 to; omit to reserve the address only

`--release-with-instance`

Delete the PublicIp when its target instance is deleted

`--label <KEY[:VALUE]>`

Metadata label; repeat this option to add more than one

`--public-ip-id <PUBLIC_IP_ID>`

Use this PublicIp ID instead of generating one locally

`-h, --help`

Print help

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
