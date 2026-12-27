# `nico-admin-cli vpc show`

*[Network commands](../../network.md) › [vpc](./vpc.md) › **show***

## NAME

nico-admin-cli-vpc-show - Display VPC information

## SYNOPSIS

```text
nico-admin-cli vpc show [-t|--tenant-org-id]
[-n|--name] [--label-key] [--label-value]
[-h|--help] [ID]
```

## DESCRIPTION

Display VPC information

## OPTIONS

`-t, --tenant-org-id <TENANT_ORG_ID>`

The Tenant Org ID to query

`-n, --name <NAME>`

The VPC name to query

`--label-key <LABEL_KEY>`

The key of VPC label to query

`--label-value <LABEL_VALUE>`

The value of VPC label to query

`-h, --help`

Print help (see a summary with '-h')

[*ID*]

The VPC ID to query, leave empty for all (default)

## Examples

```sh
nico-admin-cli vpc show
nico-admin-cli vpc show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli vpc show --tenant-org-id fds34511233a
nico-admin-cli vpc show --label-key env --label-value prod
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
