# `nico-admin-cli credential force-bmc`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › **force-bmc***

## NAME

nico-admin-cli-credential-force-bmc - Force-converge credentials for a
single BMC now (operator escape hatch)

## SYNOPSIS

```text
nico-admin-cli credential force-bmc [-h|--help]
<subcommands>
```

## DESCRIPTION

Force-converge credentials for a single BMC now (operator escape hatch)

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential force-bmc set --id fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli credential force-bmc set --id sw100nt038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli credential force-bmc set --id ps100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli credential force-bmc set --bmc-mac 00:11:22:33:44:55
nico-admin-cli credential force-bmc clear --id fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`set`](./credential-force-bmc-set.md) | Request an immediate BMC credential rotation of a machine, DPU, switch, or power shelf. |
| [`clear`](./credential-force-bmc-clear.md) | Clear a pending BMC force-converge request for a machine, DPU, switch, or power shelf. |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
