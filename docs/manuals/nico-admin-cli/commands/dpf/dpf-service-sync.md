# `nico-admin-cli dpf service-sync`

*[Hardware commands](../../hardware.md) › [dpf](./dpf.md) › **service-sync***

## NAME

nico-admin-cli-dpf-service-sync - Release DPF maintenance holds blocking
a DPUService rollout

## SYNOPSIS

```text
nico-admin-cli dpf service-sync [-h|--help]
<subcommands>
```

## DESCRIPTION

Release DPF maintenance holds blocking a DPUService rollout

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli dpf service-sync list
nico-admin-cli dpf service-sync list --machine-id fm100psbtmb15tgh6q5duqb8ke5grng7ksd96hetbeie9nc5pvcca6eol80
nico-admin-cli dpf service-sync release --machine-id fm100psbtmb15tgh6q5duqb8ke5grng7ksd96hetbeie9nc5pvcca6eol80
nico-admin-cli dpf service-sync release --instance-id 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`list`](./dpf-service-sync-list.md) | List machines DPF is waiting on before a DPUService rollout |
| [`release`](./dpf-service-sync-release.md) | Release the DPF maintenance hold blocking a DPUService rollout |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
