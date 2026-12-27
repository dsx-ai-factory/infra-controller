# `nico-admin-cli vpc`

*[Network commands](../../network.md) › **vpc***

## NAME

nico-admin-cli-vpc - VPC related handling

## SYNOPSIS

```text
nico-admin-cli vpc [-h|--help] <subcommands>
```

## DESCRIPTION

VPC related handling

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`create`](./vpc-create.md) | Create VPC |
| [`show`](./vpc-show.md) | Display VPC information |
| [`routing-state`](./vpc-routing-state.md) | Inspect the VPC's persisted routing profile and VNI allocations |
| [`change-routing-profile`](./vpc-change-routing-profile.md) | Change the routing profile while retaining the previous VNI |
| [`release-inactive-vni`](./vpc-release-inactive-vni.md) | Release the inactive VNI after independently verifying convergence |
| [`set-virtualizer`](./vpc-set-virtualizer.md) |  |

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
