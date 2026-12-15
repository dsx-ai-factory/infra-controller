# `nico-admin-cli managed-host`

*[Hardware commands](../../hardware.md) › **managed-host***

## NAME

nico-admin-cli-managed-host - Managed host related handling

## SYNOPSIS

```text
nico-admin-cli managed-host [-h|--help] <subcommands>
```

## DESCRIPTION

Managed host related handling

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./managed-host-show.md) | Display managed host information |
| [`maintenance`](./managed-host-maintenance.md) | Switch a machine in/out of maintenance mode |
| [`quarantine`](./managed-host-quarantine.md) | Quarantine a host (disabling network access on host) |
| [`reset-host-reprovisioning`](./managed-host-reset-host-reprovisioning.md) | Reset host reprovisioning back to CheckingFirmware |
| [`power-options`](./managed-host-power-options.md) | Power Manager related settings. |
| [`start-updates`](./managed-host-start-updates.md) | Start updates for machines with delayed updates, such as GB200 |
| [`set-primary-interface`](./managed-host-set-primary-interface.md) | Set the primary interface (boot device) for the managed host |
| [`set-primary-dpu`](./managed-host-set-primary-dpu.md) | Deprecated: use set-primary-interface with a machine-interface ID, not a DPU machine ID |
| [`debug-bundle`](./managed-host-debug-bundle.md) | Download debug bundle with logs for a specific host |
| [`decommission`](./managed-host-decommission.md) | Start decommissioning a managed host |
| [`reset`](./managed-host-reset.md) | Reset a managed host: tear down its instance and DPF resources, then re-ingest |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
