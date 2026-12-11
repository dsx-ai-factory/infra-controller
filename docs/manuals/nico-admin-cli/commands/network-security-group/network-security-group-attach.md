# `nico-admin-cli network-security-group attach`

*[Network commands](../../network.md) › [network-security-group](./network-security-group.md) › **attach***

## NAME

nico-admin-cli-network-security-group-attach - Attach a network security
group to a VPC or instance

## SYNOPSIS

```text
nico-admin-cli network-security-group attach <-n|--id>
[-v|--vpc-id] [-i|--instance-id]
[-h|--help]
```

## DESCRIPTION

Attach a network security group to a VPC or instance

## OPTIONS

`-n, --id <ID>`

Network security group ID to attach

`-v, --vpc-id <VPC_ID>`

Optional, VPC ID that should have the network security group applied

`-i, --instance-id <INSTANCE_ID>`

Optional, Instance ID that should have the network security group
applied

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli network-security-group attach --id 12345678-1234-5678-90ab-cdef01234567 --vpc-id abcdef01-2345-6789-abcd-ef0123456789
nico-admin-cli network-security-group attach --id 12345678-1234-5678-90ab-cdef01234567 --instance-id abcdef01-2345-6789-abcd-ef0123456789
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
