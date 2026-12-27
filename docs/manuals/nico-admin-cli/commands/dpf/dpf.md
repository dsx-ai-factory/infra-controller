# `nico-admin-cli dpf`

*[Hardware commands](../../hardware.md) › **dpf***

## NAME

nico-admin-cli-dpf - DPF-related commands. Note: These commands update
the DPF state of the machine, which determines DPF-based DPU
re-provisioning. The state is saved in the machine's metadata and will
be deleted if the machine is force-deleted. To make the state
persistent, add the DPF state for a machine (host) to the expected
machines table.

## SYNOPSIS

```text
nico-admin-cli dpf [-h|--help] <subcommands>
```

## DESCRIPTION

DPF-related commands. Note: These commands update the DPF state of the
machine, which determines DPF-based DPU re-provisioning. The state is
saved in the machine's metadata and will be deleted if the machine is
force-deleted. To make the state persistent, add the DPF state for a
machine (host) to the expected machines table.

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`enable`](./dpf-enable.md) | Enable DPF |
| [`disable`](./dpf-disable.md) | Disable DPF |
| [`show`](./dpf-show.md) | Check Status of DPF |
| [`snapshot`](./dpf-snapshot.md) | Snapshot DPF CRs (DPUNode, DPUDevices, DPUs) for a host |
| [`service-version`](./dpf-service-version.md) | Compare configured vs deployed DPF service versions |
| [`service-sync`](./dpf-service-sync.md) | Release DPF maintenance holds blocking a DPUService rollout |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
