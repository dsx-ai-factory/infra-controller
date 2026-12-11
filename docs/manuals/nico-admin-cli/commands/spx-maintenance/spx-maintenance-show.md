# `nico-admin-cli spx-maintenance show`

*[Network commands](../../network.md) › [spx-maintenance](./spx-maintenance.md) › **show***

## NAME

nico-admin-cli-spx-maintenance-show - Show host maintenance
configuration and the status of each DPU

## SYNOPSIS

```text
nico-admin-cli spx-maintenance --machine-id <MACHINE_ID> show
```

## DESCRIPTION

Show host maintenance configuration and the status of each DPU. The
Config updated at (UTC) column shows the last configuration change
timestamp encoded in the desired revision. Unset maintenance modes show
a dash because their revision only records initialization.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli spx-maintenance --machine-id fm100psbtmb15tgh6q5duqb8ke5grng7ksd96hetbeie9nc5pvcca6eol80 show
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
