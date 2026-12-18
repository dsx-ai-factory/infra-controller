# `nico-admin-cli power-shelf list`

*[Hardware commands](../../hardware.md) › [power-shelf](./power-shelf.md) › **list***

## NAME

nico-admin-cli-power-shelf-list - List all power shelves

## SYNOPSIS

```text
nico-admin-cli power-shelf list [--deleted]
[--controller-state] [--bmc-mac] [-h|--help]
```

## DESCRIPTION

List all power shelves

## OPTIONS

`--deleted <DELETED> [default: exclude]`

Include deleted power shelves

*Possible values:*

> - exclude: Exclude deleted resources (default behavior)
>
> - only: Return only deleted resources
>
> - include: Include both deleted and non-deleted resources

`--controller-state <CONTROLLER_STATE>`

Filter by controller state (e.g. "ready", "initializing", "error")

`--bmc-mac <BMC_MAC>`

Filter by BMC MAC address

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli power-shelf list
nico-admin-cli power-shelf list --deleted include
nico-admin-cli power-shelf list --controller-state ready
nico-admin-cli power-shelf list --bmc-mac 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
