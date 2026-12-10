# `nico-admin-cli machine-validation plugins approve-full-host`

*[Hardware commands](../../hardware.md) › [machine-validation](./machine-validation.md) › [plugins](./machine-validation-plugins.md) › **approve-full-host***

## NAME

nico-admin-cli-machine-validation-plugins-approve-full-host - Approve
full host access for a plugin revision before qualification

## SYNOPSIS

```text
nico-admin-cli machine-validation plugins approve-full-host
<--test-id> <--version> [--extended] [--sort-by]
[-h|--help]
```

## DESCRIPTION

Approve full host access for a plugin revision before qualification

## OPTIONS

`--test-id <TEST_ID>`

`--version <VERSION>`

`--extended`

Extended result output.

This is used by measured boot, where basic output contains just what you
probably care about, and "extended" output also dumps out all the
internal UUIDs that are used to associate instances.

`--sort-by <SORT_BY> [default: primary-id]`

Sort output by specified field

*Possible values:*

> - primary-id: Sort by the primary ID
>
> - state: Sort by state

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli machine-validation plugins approve-full-host --test-id forge_host-gpu-health --version V1-T1720000000000000
# The host forcibly restarts before validation and after success.
# Replace <machine_id> with the NICo ID of the target host.
nico-admin-cli machine-validation on-demand start --machine <machine_id> --allowed-tests forge_host-gpu-health --run-unverified-tests
# Wait for completion and inspect results and logs. Use the Core run-item RPCs to confirm test_version and plugin.container_plugin_adapter before verifying.
nico-admin-cli machine-validation plugins verify --test-id forge_host-gpu-health --version V1-T1720000000000000
nico-admin-cli machine-validation plugins enable --test-id forge_host-gpu-health --version V1-T1720000000000000
nico-admin-cli machine-validation plugins disable --test-id forge_host-gpu-health --version V1-T1720000000000000
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
