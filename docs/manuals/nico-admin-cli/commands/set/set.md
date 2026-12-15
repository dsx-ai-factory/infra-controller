# `nico-admin-cli set`

*[Hardware commands](../../hardware.md) › **set***

## NAME

nico-admin-cli-set - Set carbide-api dynamic features

## SYNOPSIS

```text
nico-admin-cli set [-h|--help] <subcommands>
```

## DESCRIPTION

Set carbide-api dynamic features

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`log-filter`](./set-log-filter.md) | Set RUST_LOG |
| [`create-machines`](./set-create-machines.md) | Set create_machines |
| [`site-explorer`](./set-site-explorer.md) | Enable or disable site-explorer |
| [`bmc-proxy`](./set-bmc-proxy.md) | Set bmc_proxy |
| [`tracing-enabled`](./set-tracing-enabled.md) | Configure whether trace/span information is sent to an OTLP endpoint like Tempo |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
