# `nico-admin-cli machine hardware-info update gpus`

*[Hardware commands](../../hardware.md) › [machine](./machine.md) › [hardware-info](./machine-hardware-info.md) › [update](./machine-hardware-info-update.md) › **gpus***

## NAME

nico-admin-cli-machine-hardware-info-update-gpus - Update the GPUs of
this machine

## SYNOPSIS

```text
nico-admin-cli machine hardware-info update gpus <--machine>
<--gpu-json-file> [-h|--help]
```

## DESCRIPTION

Update the GPUs of this machine

## OPTIONS

`--machine <MACHINE>`

Machine ID of the server containing the GPUs

`--gpu-json-file <GPU_JSON_FILE>`

JSON file containing GPU info. It should contain an array of JSON
objects like this: { "name": "string", "serial": "string",
"driver_version": "string", "vbios_version": "string",
"inforom_version": "string", "total_memory": "string", "frequency":
"string", "pci_bus_id": "string", "pci_device_id": "string (optional)" }
Pass an empty array if you want to remove GPUs.

`-h, --help`

Print help

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
