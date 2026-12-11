# `nico-admin-cli rack maintenance terminate`

*[Hardware commands](../../hardware.md) › [rack](./rack.md) › [maintenance](./rack-maintenance.md) › **terminate***

## NAME

nico-admin-cli-rack-maintenance-terminate - Terminate active rack
maintenance and transition the rack to Error

## SYNOPSIS

```text
nico-admin-cli rack maintenance terminate <-r|--rack>
[-h|--help]
```

## DESCRIPTION

Request that the rack controller terminate active maintenance and
transition the rack to Error. The command is rejected unless the rack is
in Maintenance; repeating an accepted request before it is consumed is
safe. Device requests and current phase status are cleaned up. This
terminates NICo rack maintenance orchestration, but does not guarantee
that work already submitted to an external backend is stopped.

## OPTIONS

`-r, --rack <RACK>`

Rack ID whose active maintenance should be terminated

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli rack maintenance terminate --rack rack-42-us-west
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
