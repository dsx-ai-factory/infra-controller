# `nico-admin-cli public-ip show`

*[Network commands](../../network.md) › [public-ip](./public-ip.md) › **show***

## NAME

nico-admin-cli-public-ip-show - List PublicIps or show one by ID

## SYNOPSIS

```text
nico-admin-cli public-ip show [--vpc-id]
[--target-instance-id] [--state] [-h|--help]
[PUBLIC_IP_ID]
```

## DESCRIPTION

List PublicIps or show one by ID

## OPTIONS

`--vpc-id <VPC_ID>`

Filter by owning VPC

`--target-instance-id <INSTANCE_ID>`

Filter by attached instance

`--state <STATE>`

Filter by state

*Possible values:*

> - pending
>
> - ready
>
> - error
>
> - deleting

`-h, --help`

Print help

[*PUBLIC_IP_ID*]

PublicIp ID to show; omit to search

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
