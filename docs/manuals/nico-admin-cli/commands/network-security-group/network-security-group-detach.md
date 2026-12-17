# `nico-admin-cli network-security-group detach`

*[Network commands](../../network.md) › [network-security-group](./network-security-group.md) › **detach***

## NAME

nico-admin-cli-network-security-group-detach - Remove a network security
group from a VPC or instance

## SYNOPSIS

```text
nico-admin-cli network-security-group detach
[-v|--vpc-id] [-i|--instance-id]
[-h|--help]
```

## DESCRIPTION

Remove a network security group from a VPC or instance

## OPTIONS

`-v, --vpc-id <VPC_ID>`

Optional, VPC ID that should have the network security group removed

`-i, --instance-id <INSTANCE_ID>`

Optional, Instance ID that should have the network security group
removed

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli network-security-group detach --vpc-id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli network-security-group detach --instance-id 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
