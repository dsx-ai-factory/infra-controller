# `nico-admin-cli machine-validation plugins disable`

*[Hardware commands](../../hardware.md) › [machine-validation](./machine-validation.md) › [plugins](./machine-validation-plugins.md) › **disable***

## NAME

nico-admin-cli-machine-validation-plugins-disable - Disable a plugin
revision

## SYNOPSIS

```text
nico-admin-cli machine-validation plugins disable <--test-id>
<--version> [-h|--help]
```

## DESCRIPTION

Disable a plugin revision

## OPTIONS

`--test-id <TEST_ID>`

`--version <VERSION>`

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
