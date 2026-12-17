# `nico-admin-cli dpf service-sync list`

*[Hardware commands](../../hardware.md) › [dpf](./dpf.md) › [service-sync](./dpf-service-sync.md) › **list***

## NAME

nico-admin-cli-dpf-service-sync-list - List machines DPF is waiting on
before a DPUService rollout

## SYNOPSIS

```text
nico-admin-cli dpf service-sync list [--machine-id]
[-h|--help]
```

## DESCRIPTION

List machines DPF is waiting on before a DPUService rollout

## OPTIONS

`--machine-id <MACHINE_ID>`

Show recorded history for this host instead of the outstanding worklist

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli dpf service-sync list
nico-admin-cli dpf service-sync list --machine-id fm100psbtmb15tgh6q5duqb8ke5grng7ksd96hetbeie9nc5pvcca6eol80
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
