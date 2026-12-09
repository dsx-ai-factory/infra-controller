# `nico-admin-cli public-ip create`

*[Network commands](../../network.md) › [public-ip](./public-ip.md) › **create***

## NAME

nico-admin-cli-public-ip-create - Reserve a PublicIp on a VPC

## SYNOPSIS

```text
nico-admin-cli public-ip create <--vpc-id> <--address>
<--name> [--description] [--target-instance-id]
[--target-private-address] [--label] [--public-ip-id]
[-h|--help]
```

## DESCRIPTION

Reserve a PublicIp on a VPC

## OPTIONS

`--vpc-id <VPC_ID>`

VPC that will own the reservation

`--address <CIDR>`

Externally routable host address (/32 or /128)

`--name <NAME>`

PublicIp name

`--description <DESCRIPTION>`

PublicIp description

`--target-instance-id <INSTANCE_ID>`

Instance that holds the private address; omit to reserve only

`--target-private-address <IP>`

Private address of the instance, in this VPC, that receives the 1:1
translation

`--label <KEY[:VALUE]>`

Metadata label; repeat this option to add more than one

`--public-ip-id <PUBLIC_IP_ID>`

Use this PublicIp ID instead of generating one locally

`-h, --help`

Print help

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
