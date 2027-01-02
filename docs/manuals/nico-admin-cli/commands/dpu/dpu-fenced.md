# `nico-admin-cli dpu fenced`

*[Hardware commands](../../hardware.md) › [dpu](./dpu.md) › **fenced***

## NAME

nico-admin-cli-dpu-fenced - Record a DPU as fenced: powered off or cut
off from its uplinks

## SYNOPSIS

```text
nico-admin-cli dpu fenced [-h|--help]
<DPU_MACHINE_ID>
```

## DESCRIPTION

Record a DPU as fenced: powered off or cut off from its uplinks.

Run this only once the DPU is powered off or its uplinks are shut. Core
then stops waiting for the DPU to drop released public addresses,
internet links and GW slots. Core refuses a DPU listed in gw_dpus and
one that reported recently.

A fenced DPU that is powered on again can bring back the configuration
it last applied, with addresses and slots Core has since given to
others. Reprovision it before it returns, or keep its uplinks shut until
it has reported a config from Core.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<DPU_MACHINE_ID>`

The DPU that is powered off or cut off

## Examples

```sh
nico-admin-cli dpu fenced fm100ds038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
