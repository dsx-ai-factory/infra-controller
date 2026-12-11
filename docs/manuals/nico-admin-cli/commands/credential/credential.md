# `nico-admin-cli credential`

*[Hardware commands](../../hardware.md) › **credential***

## NAME

nico-admin-cli-credential - Credential related handling

## SYNOPSIS

```text
nico-admin-cli credential [-h|--help] <subcommands>
```

## DESCRIPTION

Credential related handling

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`add-ufm`](./credential-add-ufm.md) | Add UFM credential |
| [`delete-ufm`](./credential-delete-ufm.md) | Delete UFM credential |
| [`generate-ufm-cert`](./credential-generate-ufm-cert.md) | Generate UFM credential |
| [`add-bmc`](./credential-add-bmc.md) | Add BMC credentials |
| [`delete-bmc`](./credential-delete-bmc.md) | Delete BMC credentials |
| [`add-nic-lockdown-ikm`](./credential-add-nic-lockdown-ikm.md) | Set the site-wide SuperNIC lockdown IKM (input key material) |
| [`add-uefi`](./credential-add-uefi.md) | Add site-wide DPU UEFI default credential (NOTE: this parameter can be set only once) |
| [`add-host-factory-default`](./credential-add-host-factory-default.md) | Add manufacturer factory default BMC user/pass for a given vendor |
| [`add-dpu-factory-default`](./credential-add-dpu-factory-default.md) | Add manufacturer factory default BMC user/pass for the DPUs |
| [`add-nmx-m`](./credential-add-nmx-m.md) | Deprecated compatibility command; NMX-M is no longer supported |
| [`delete-nmx-m`](./credential-delete-nmx-m.md) | Deprecated compatibility command; NMX-M is no longer supported |
| [`bgp`](./credential-bgp.md) | Manage leaf BGP passwords |
| [`registry`](./credential-registry.md) | Manage container registry credentials |
| [`firmware-access-token`](./credential-firmware-access-token.md) | Manage firmware artifact access tokens |
| [`rotate`](./credential-rotate.md) | Stage a site-wide credential rotation (auto-generate or explicit password) |
| [`rotation-status`](./credential-rotation-status.md) | Show convergence status of a site-wide credential rotation |
| [`force-bmc`](./credential-force-bmc.md) | Force-converge credentials for a single BMC now (operator escape hatch) |
| [`force-uefi`](./credential-force-uefi.md) | Force-converge the UEFI credential for a single machine now (operator escape hatch) |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
