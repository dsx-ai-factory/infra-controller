# `nico-admin-cli firmware baseline`

*[Hardware commands](../../hardware.md) › [firmware](./firmware.md) › **baseline***

## NAME

nico-admin-cli-firmware-baseline - Manage firmware baselines

## SYNOPSIS

```text
nico-admin-cli firmware baseline <COMMAND>
```

## DESCRIPTION

Manage firmware baselines. A baseline is the manifest of one
source-of-truth (SOT) milestone. It is assigned to a scope: a rack
profile, a rack, one device, or host machines outside racks with a given
vendor and model. When determining which baseline applies to a device,
the narrowest assignment wins. Assigning a baseline does not install
firmware.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json --rack-profile-id NVL72
nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json --vendor dell --model "PowerEdge R760"
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`set`](./firmware-baseline-set.md) | Store a firmware manifest as a baseline and assign it to a scope |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
