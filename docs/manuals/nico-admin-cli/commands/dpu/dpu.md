# `nico-admin-cli dpu`

*[Hardware commands](../../hardware.md) › **dpu***

## NAME

nico-admin-cli-dpu - DPU specific handling

## SYNOPSIS

```text
nico-admin-cli dpu [-h|--help] <subcommands>
```

## DESCRIPTION

DPU specific handling

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`reprovision`](./dpu-reprovision.md) | DPU Reprovisioning handling |
| [`agent-upgrade-policy`](./dpu-agent-upgrade-policy.md) | Get or set forge-dpu-agent upgrade policy |
| [`versions`](./dpu-versions.md) | View DPU firmware status |
| [`status`](./dpu-status.md) | View DPU Status |
| [`network`](./dpu-network.md) | Networking information |
| [`health-report`](./dpu-health-report.md) | Manage DPU health report sources |
| [`set-uefi-password`](./dpu-set-uefi-password.md) | Set DPU UEFI password directly on the device (via Redfish) |
| [`fenced`](./dpu-fenced.md) | Record a DPU as fenced: powered off or cut off from its uplinks |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
