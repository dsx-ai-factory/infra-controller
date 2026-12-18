# `nico-admin-cli dpf snapshot`

*[Hardware commands](../../hardware.md) › [dpf](./dpf.md) › **snapshot***

## NAME

nico-admin-cli-dpf-snapshot - Snapshot DPF CRs (DPUNode, DPUDevices,
DPUs) for a host

## SYNOPSIS

```text
nico-admin-cli dpf snapshot [-h|--help]
<HOST_MACHINE_ID>
```

## DESCRIPTION

Snapshot DPF CRs (DPUNode, DPUDevices, DPUs) for a host

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<HOST_MACHINE_ID>`

Host machine id to snapshot. Must be a host (not a DPU) machine id

## Examples

```sh
nico-admin-cli dpf snapshot 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
