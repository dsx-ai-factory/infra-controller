# `nico-admin-cli dpu agent-upgrade-policy`

*[Hardware commands](../../hardware.md) › [dpu](./dpu.md) › **agent-upgrade-policy***

## NAME

nico-admin-cli-dpu-agent-upgrade-policy - Get or set forge-dpu-agent
upgrade policy

## SYNOPSIS

```text
nico-admin-cli dpu agent-upgrade-policy [--set]
[-h|--help]
```

## DESCRIPTION

Get or set forge-dpu-agent upgrade policy

## OPTIONS

`--set <SET>`

*Possible values:*

- off

- up-only

- up-down

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli dpu agent-upgrade-policy
nico-admin-cli dpu agent-upgrade-policy --set up-only
nico-admin-cli dpu agent-upgrade-policy --set up-down
nico-admin-cli dpu agent-upgrade-policy --set off
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
