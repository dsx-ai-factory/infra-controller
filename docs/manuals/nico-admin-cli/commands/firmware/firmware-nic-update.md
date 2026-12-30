# `nico-admin-cli firmware nic update`

*[Hardware commands](../../hardware.md) › [firmware](./firmware.md) › [nic](./firmware-nic.md) › **update***

## NAME

nico-admin-cli-firmware-nic-update - Request or inspect an idle NIC
firmware update

## SYNOPSIS

```text
nico-admin-cli firmware nic update <COMMAND>
```

## DESCRIPTION

Request or inspect a host's idle NIC firmware update.
FORGE_CLIENT_REQUEST_TIMEOUT_SECS limits how long the CLI waits for the
complete RPC response. Set it to a positive whole number of seconds. The
CLI uses 300 seconds if the variable is unset, zero, or invalid. Core
separately allows five seconds for database checkout, lock waits, and
transaction completion together.

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli firmware nic update request fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli firmware nic update status fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`request`](./firmware-nic-update-request.md) | Queue an idle host for its configured NIC firmware |
| [`status`](./firmware-nic-update-status.md) | Show the saved idle request, host state and firmware operation |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
