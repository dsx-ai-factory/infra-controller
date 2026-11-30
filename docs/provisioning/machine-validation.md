# Machine Validation <Badge intent="info">v2.0</Badge>

Machine Validation is NVIDIA Infra Controller's in-band validation framework for
checking a machine before it is made available to tenants. NICo uses Scout to run
validation tests on the host, collect the results, and report them back to the
site controller.

Machine Validation supports two approaches:

1. [Inbuilt tests](#inbuilt-tests): the existing catalog of host-command and
   container-command tests. This approach is no longer recommended for new
   validation configuration.
2. [Plugin based machine validation](#plugin-based-machine-validation): the
   recommended option. Use NICo's basic/default plugin, write a plugin against
   the standard contract, or configure the supported HealthValidation adapter.

## Summary

Machine Validation helps operators answer a simple question: is this machine
healthy enough to enter or return to the tenant-ready pool?

NICo can run validation during lifecycle workflows such as discovery and release,
and administrators can also start validation on demand for a specific machine.
Each validation run selects tests based on context, platform support, test
enablement, verification state, tags, and any allow list supplied by the
operator.

In normal lifecycle validation, NICo runs only tests that are both enabled and
verified. Unverified tests can be exercised through on-demand validation before
they are promoted into the standard workflow.

## Audience

This guide is written for site administrators, SREs, platform administrators, and
developers who manage or extend NICo machine validation. The examples assume the
operator has access to the target site through `nico-admin-cli` and has the
permissions required to view or modify machine validation configuration.

## Prerequisites

Before using Machine Validation, confirm the following:

- Machine Validation is enabled for the site.
- The operator has privileges to view validation runs and manage validation
  tests.
- The target machine is under platform control and is not allocated to a tenant.
- Required validation images and tools are available for the selected tests.

### Find the Values Used in This Guide

Connect the admin CLI to your site using the
[CLI connection and TLS setup](../manuals/nico-admin-cli.md). From that workstation,
list host machines and inspect the target:

```sh
nico-admin-cli machine show --hosts
nico-admin-cli machine show <machine_id>
nico-admin-cli --format json machine hardware-info show --machine <machine_id>
```

Copy the host's NICo machine ID, not its IP address, hostname, or a DPU ID.
Confirm that it is under platform control and suitable for validation. Inspection
shows the hardware inventory; the plugin's `--platform` must match Scout's
platform selection string, rather than an arbitrary display name.

On-demand validation requires the machine to be in `Ready` or `Failed` state
with no on-demand validation already scheduled. Other lifecycle states cannot
accept a new on-demand request.

On the Scout host, derive that string from the system SKU as Scout does:

```bash
set -o pipefail
sudo dmidecode -s system-sku-number | python3 -c \
  'import re, sys; value = sys.stdin.read().replace("\n", ""); print(re.sub(r"[ =;:@#!?\-]", "_", value).lower() if value else "default")'
```

Use the printed value as `<platform>`. If the command fails, correct access to
hardware inventory before proceeding. Inbuilt tests must list a compatible
platform in `tests show`.

For container images, obtain the released image reference and digest from your
site's release artifacts or authenticated registry. NICo's Core CI summary
lists the basic-plugin image under **Docker Images Built** for the architecture's
`build-release-machine-validation-basic-plugin` job. HealthValidation images
come from that project's published artifacts or your site's build. Register an
immutable `registry/path@sha256:digest`, not a mutable tag. Use an image for the
machine's CPU architecture and hardware. A private registry login on a workstation
or Scout does not replace the NICo registry credential configured below.

If the release provides a tag, resolve its digest with Docker Buildx on your
workstation, authenticating Docker to the registry first for a private image:

```sh
docker buildx imagetools inspect \
  'nvcr.io/<registry-path>/<plugin-image>:<release-tag>' \
  --format '{{.Manifest.Digest}}'
```

Use that `sha256:...` value after `@` in place of the tag when registering the
plugin. A local image ID is not a replacement for the registry manifest digest.

Registration prints `Created plugin revision: <test_id> <version>`.
For example, `--name dsx-health` returns test ID `forge_dsx-health`. The name and
test ID are different: use the returned ID for `--test-id` and `--allowed-tests`,
and keep the returned version for promotion commands. `runs show --machine <machine_id>` supplies
the validation ID, and `logs attempts` supplies plugin attempt IDs. Replace
all angle-bracket placeholders before running examples.

## How Machine Validation Fits Into NICo

Machine Validation runs while a machine is under platform control and before it
is allocated to a tenant. Typical entry points include:

- Initial discovery, before a newly discovered machine reaches `Ready`.
- Cleanup or release workflows, before a returned machine is made available
  again.
- On-demand validation, when an administrator explicitly starts validation for a
  machine that needs additional checks.

Machine Validation complements SKU validation. SKU validation checks that the
machine inventory matches the expected hardware model. Machine Validation runs
tests on the machine to prove that the hardware and relevant host-side software
paths behave correctly.

## Framework Concepts

| Concept | Description |
| --- | --- |
| Validation run | One execution of Machine Validation for a machine. A run contains the selected tests and their results. |
| Test definition | The stored definition of a validation test, including command, arguments, image, contexts, supported platforms, timeout, tags, and version. |
| Context | The lifecycle situation in which a test is eligible to run. Common contexts are `Discovery`, `Cleanup`, and `OnDemand`. |
| Platform mapping | The list of machine platforms on which a test is supported. Scout uses the discovered machine platform to select compatible tests. |
| Enabled flag | Controls whether the test is eligible for selection. Disabled tests are not selected for normal validation. |
| Verified flag | Indicates that an administrator has validated the test itself. Normal lifecycle runs skip unverified tests. |
| Tags | Optional selectors that allow administrators to group tests and run targeted suites. |
| External config | A legacy named configuration file referenced by an existing catalog test. New OCI plugins use NICo registry credentials instead. |
| Result | The recorded output for one test execution, including status, timing, exit code, and captured output. |

## Test Selection

When a validation run starts, NICo and Scout select tests using the following
criteria:

1. The Machine Validation feature must be enabled for the site.
2. The test must be enabled, unless the site configuration explicitly overrides
   the catalog selection mode.
3. The test must be verified for normal lifecycle runs.
4. The test context must match the run context, such as `Discovery`, `Cleanup`,
   or `OnDemand`.
5. The test must support the machine platform.
6. If tags are supplied, the test must match the requested tags.
7. If an allow list is supplied, the test must be included in the allow list.

On-demand validation can intentionally include unverified tests with
`--run-unverified-tests`.

## Site Configuration

Machine Validation is controlled by the site configuration. A minimal
configuration enables the feature:

```toml
[machine_validation_config]
enabled = true
```

A site can also control the catalog selection behavior:

```toml
[machine_validation_config]
enabled = true
test_selection_mode = "Default"
run_interval = "60s"
stale_run_timeout = "24h"
tests = [
  { id = "forge_CudaSample", enable = true },
]
```

| Setting | Description |
| --- | --- |
| `enabled` | Enables or disables Machine Validation for the site. |
| `test_selection_mode` | Controls how configured tests are selected. `Default` uses the catalog and per-test settings, `EnableAll` enables all configured tests, and `DisableAll` disables all configured tests. |
| `run_interval` | Controls how often the controller processes pending validation work. |
| `stale_run_timeout` | Grace period before an active validation run is considered stale. The default is `24h`; configured values below `90s` are raised to `90s` so healthy runs are not failed between Scout heartbeats. |
| `tests` | Optional per-test overrides. Use the test identifiers reported by `tests show` for the running site. |

Attempt logs default to enabled, with a 16 KiB chunk limit, a 1 MiB per-attempt
limit, and 30-day retention. Setting `enabled = false` makes NICo discard log
chunks. When enabled, both size limits must be greater than zero,
`max_chunk_bytes` must not exceed `max_attempt_bytes`, and the largest allowed
values are 16 KiB and 1 MiB respectively. `retention` accepts a non-negative
duration and controls when terminal-attempt logs are removed.

```toml
[machine_validation_config.attempt_logs]
enabled = true
max_chunk_bytes = 16384
max_attempt_bytes = 1048576
retention = "30d"
```

## Choose the Right Workflow

| Need | Recommended approach |
| --- | --- |
| Start with NICo's baseline checks | Configure the [basic/default plugin](#official-basic-machine-validation-plugin). |
| Add site-specific checks | [Write a container plugin](#writing-a-container-plugin) using the standard contract. |
| Use HealthValidation | Configure the [HealthValidation adapter](#nvidia-healthvalidation-adapter) for the chosen container image. |
| Manage existing inbuilt tests | See [Inbuilt Tests](#inbuilt-tests). This approach is no longer recommended for new configuration. |

## Inbuilt Tests

**This approach is no longer recommended for new validation configuration.**
Use [plugin based machine validation](#plugin-based-machine-validation) instead.

Inbuilt tests use NICo's existing catalog of host-command and container-command
validation definitions. Existing definitions continue to run and can be
inspected, verified, enabled, or disabled using the commands below.

The `tests add`, `tests update`, and `external-config add-update` mutation APIs
return `FAILED_PRECONDITION`. Add new checks through the plugin workflow.

### Inbuilt Test Coverage

The exact test IDs, versions, enabled state, and supported platforms are
deployment and release specific. Use `nico-admin-cli machine-validation tests
show` as the source of truth for the running site.

The built-in catalog commonly includes the following test groups. The table
shows display names; use the test IDs returned by `tests show` in commands:

| Area | Common test names | What they validate |
| --- | --- | --- |
| GPU health | `CudaSample`, `DcgmFullShort`, `DcgmFullLong` | CUDA execution, DCGM diagnostics, and basic GPU health. |
| GPU performance | `Nvbandwidth`, `RaytracingVk` | GPU memory bandwidth and graphics or compute paths used by supported platforms. |
| CPU | `CPUTestShort`, `CPUTestLong`, `CpuBenchmarkingFp`, `CpuBenchmarkingInt` | CPU stress and benchmark coverage for short and long validation windows. |
| Memory | `MemoryTestShort`, `MemoryTestLong`, `MmMemBandwidth`, `MmMemLatency`, `MmMemPeakBandwidth`, `MqStresserShort`, `MqStresserLong` | Memory stress, latency, bandwidth, and queue pressure. |
| Storage | `FioFile`, `FioPath`, `FioSSD` | File, path, and device-level I/O validation with fio-based tests. |
| Operational extensions | `DefaultTestCase`, runbook-style tests | Site or release-specific checks used to extend the validation workflow. |

Built-in tests delivered through NICo migrations are normally read-only. Legacy
test-definition mutation APIs are currently disabled. New site-specific
container validation is added through the plugin workflow.

### Run an Inbuilt Test

Use an existing test supported by the machine. For example, the catalog test
named `CudaSample` has test ID `forge_CudaSample`. List the catalog first, then
inspect that ID if present to read its version and contexts:

```sh
nico-admin-cli machine-validation tests show
nico-admin-cli machine-validation tests show --test-id forge_CudaSample
```

Use the returned version below. Confirm that the tool and dependencies for that
catalog test are present on Scout. Enable the test if disabled, then qualify
it on a representative machine in one of its listed contexts:

```sh
nico-admin-cli machine-validation tests enable \
  --test-id forge_CudaSample --version <version>

nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> \
  --contexts <test_context> \
  --allowed-tests forge_CudaSample \
  --run-unverified-tests

nico-admin-cli machine-validation runs show --machine <machine_id>
nico-admin-cli machine-validation results show --validation-id <validation_id>
```

The start request schedules validation; it does not mean the test has finished.
Repeat `runs show` until the run finishes. Confirm that `CudaSample` actually
ran, inspect its exit code and output, and investigate failures before promotion.
After successful qualification, verify the version:

```sh
nico-admin-cli machine-validation tests verify \
  --test-id forge_CudaSample --version <version>
```

Rerun without `--run-unverified-tests` to exercise normal verification filtering.
To stop selecting the test, use `tests disable` with the same test ID and
version. If `CudaSample` is unavailable, use a listed test that supports the
machine and substitute its ID, version, and context throughout.

### Legacy External Configuration

Existing catalog tests can reference named external configuration, including
the legacy `container_auth` configuration for legacy container commands. New
OCI plugins do not use this mechanism: use `credential registry set` in
[Configuring Container Plugins](#configuring-container-plugins) for a private
plugin registry.

The legacy `external-config add-update` API is currently disabled, so it cannot
be used to create or change external configuration. Existing configuration can
still be viewed or removed:

```sh
nico-admin-cli machine-validation external-config show --name container_auth
nico-admin-cli machine-validation external-config remove --name container_auth
```

### Viewing and Managing Existing Test Definitions

`machine-validation tests show` lists both legacy test definitions and plugin
revisions. The verify, enable, and disable commands in this section apply to
existing legacy definitions. For a plugin revision, use the
`machine-validation plugins` commands in
[Configuring Container Plugins](#configuring-container-plugins).

#### List Tests

Use the test catalog to see the tests available in the site:

```sh
nico-admin-cli machine-validation tests show
```

Show a specific test:

```sh
nico-admin-cli machine-validation tests show --test-id <test_id>
```

Filter by platform or context:

```sh
nico-admin-cli machine-validation tests show --platforms <platform>
nico-admin-cli machine-validation tests show --contexts Discovery
```

Show unverified tests:

```sh
nico-admin-cli machine-validation tests show --show-un-verfied
```

The CLI flag is spelled `--show-un-verfied`; use the spelling shown above.

#### Enable or Disable Existing Tests

Enable a test when it should be eligible for selection:

```sh
nico-admin-cli machine-validation tests enable \
  --test-id <test_id> \
  --version <version>
```

Disable a test when it should not be selected:

```sh
nico-admin-cli machine-validation tests disable \
  --test-id <test_id> \
  --version <version>
```

Use the `test_id` and `version` values returned by `tests show`. For a plugin
revision, use `machine-validation plugins enable` or
`machine-validation plugins disable` as shown above.

#### Verify Existing Tests

Verify a test after it has been proven safe and correct for the target site:

```sh
nico-admin-cli machine-validation tests verify \
  --test-id <test_id> \
  --version <version>
```

Verification is a promotion step. For a new plugin revision, first qualify it
on demand, then use `machine-validation plugins verify` before enabling it for
normal lifecycle validation.

### Legacy Test Definitions

Existing host-command and legacy container-command definitions continue to run
unchanged. Their definition mutation APIs, including `machine-validation tests
add` and `machine-validation tests update`, are currently disabled and return
`FAILED_PRECONDITION`. Do not use them to add site-specific tests.

To add a new site-specific container validation, use the plugin lifecycle in
[Configuring Container Plugins](#configuring-container-plugins). It stores an
immutable, digest-pinned plugin revision and provides the required input/output
contract, registry credentials, verification, and enablement controls.

### Legacy Execution Models

Existing Machine Validation tests can be implemented as host commands or
legacy container-based commands. New container definitions use the plugin
workflow instead.

| Model | When to use it | Common fields |
| --- | --- | --- |
| Host command | Existing tests whose tool is present in the discovery environment or host filesystem. | `--command`, `--args`, `--timeout` |
| Legacy container command | Used by existing catalog tests with a packaged dependency set or validation image. New definitions use `machine-validation plugins create`. | `--img-name`, `--container-arg`, `--external-config-file` |
| Host filesystem execution | Existing containerized tests that execute against the host filesystem. | `--execute-in-host true` |

Tests can also declare output file locations with `--extra-output-file` and
`--extra-err-file` when a command writes important diagnostics outside stdout or
stderr. Keep those outputs concise. Scout records command output for result
review, but Machine Validation is not a replacement for long-term log storage.

## Plugin Based Machine Validation

**Recommended option for new validation configuration.**

A plugin is a container image registered as an immutable validation revision.
NICo selects it using the same contexts, platforms, verification, and enablement
controls as other validation tests. Multiple plugins can be configured at one site.

### Overall Architecture

| Component | Responsibility |
| --- | --- |
| NICo controller | Stores plugin revisions and site policy, schedules validation, and records results. |
| Scout | Pulls the approved image and runs its container on the machine, enforcing the timeout and requested access. |
| Plugin | Performs validation and reports the assessment through the agreed input/output contract. |
| Optional adapter | Connects a supported container's own interface to Machine Validation. `DSXHealthValidation` is selected per plugin revision. |

For a standard plugin, Scout writes the input file, starts the container, reads
its result file, and reports the result to NICo. Stdout and stderr provide
diagnostics. NICo manages the run, timeout, cleanup, and result reporting.

Most custom plugins should implement the standard contract and omit
`container_plugin_adapter`. An adapter is only needed for a supported container
with a different interface. The basic plugin and custom standard plugins can
coexist with HealthValidation revisions.

### Supported Plugins

| Plugin | Selection | Use |
| --- | --- | --- |
| Basic/default plugin | Standard contract; adapter omitted | NICo's baseline checks and a starting point for further enhancements. |
| Site-owned plugin | Standard contract; adapter omitted | Checks implemented and packaged for a site's requirements. |
| HealthValidation | `container_plugin_adapter = "DSXHealthValidation"` | Optional integration with a HealthValidation container. |

Plugins are not registered, verified, or enabled automatically. "Default"
describes NICo's provided baseline implementation.

### Configuring Container Plugins

Container plugins are site-scoped Machine Validation test definitions. They use
the plugin catalog with the standard NICo input/output contract or an explicitly
selected container adapter. New plugins use `plugins create`; legacy container
tests use a separate execution path.

#### 1. Allow the plugin runtime profile in site configuration

Add the policy to the site's existing Machine Validation configuration, then
roll out the normal site configuration deployment. This is the TOML in
`nico-api.siteConfig.nicoApiSiteConfig`. Keep the rest of the site
configuration intact.

```toml
[machine_validation_config]
enabled = true
allowed_plugin_types = ["container"]
approved_plugin_registries = ["registry.example.com"]
allow_privileged_plugins = false
allow_full_host_plugins = false
```

`approved_plugin_registries` contains registry hostnames, not complete image
paths. A plugin image must use one of these registries and an immutable digest.
Set `allow_privileged_plugins` or `allow_full_host_plugins` to `true` only when
the site has approved that runtime profile. Full-host access also requires a
separate per-revision approval.

Named adapters require additional site approval. See the
[HealthValidation configuration](#nvidia-healthvalidation-adapter) when selecting
that adapter. Standard plugins require no adapter allowlist entry.

#### 2. Store a private-registry credential when needed

Public registries do not need a credential. For a private approved registry,
store the credential in NICo's credential manager. It is used only for the
image pull and is not placed in the plugin definition, input file, container,
or logs.

```sh
read -r -s -p 'Registry token: ' registry_token; printf '\n'
printf '%s' "$registry_token" | nico-admin-cli credential registry set \
  --registry registry.example.com \
  --username registry-user \
  --password-stdin
unset registry_token
```

The token is read from standard input, so it does not appear in the command
arguments or shell history. The registry hostname must exactly match the image
registry and an entry in `approved_plugin_registries`.

#### 3. Create the plugin revision

Create a digest-pinned image definition. `--parameters` is optional non-secret
JSON that NICo supplies to the plugin through its standard input contract.
The command prints the new test ID and version; use those values in the
following steps.

```sh
nico-admin-cli machine-validation plugins create \
  --name gpu-health \
  --image registry.example.com/plugins/gpu-health@sha256:<image_digest> \
  --entrypoint /plugin/entrypoint \
  --arg check-gpus \
  --context OnDemand \
  --context Discovery \
  --platform <platform> \
  --parameters '{"expectedGpuCount":8}'
```

Plugins run unprivileged by default. A privileged plugin requires
`--privileged` and `allow_privileged_plugins = true` in the site policy.
A plugin that also needs a writable host-root mount requires
`--host-access-full`, `allow_full_host_plugins = true`, and the approval in the
next step. The full-host profile also shares the host PID namespace.

`--type` is optional and defaults to `container`. Repeatable `--entrypoint`
values form a command vector, and repeatable `--arg` values append arguments.
Use `--arg=--flag` for arguments beginning with a hyphen. The existing repeated
`--entrypoint` syntax remains supported; any `--arg` values are appended after
that vector. NICo executes the vector without a shell.

For standard plugins, the command vector is appended to the image's
`ENTRYPOINT`. Package the image without an `ENTRYPOINT` if the first configured
value should be the executable. A named adapter can define its own command
handling; see the HealthValidation example below.

Omitting `--container-plugin-adapter` selects the standard contract.
`--parameters` must be a non-secret JSON object. Image, command, parameters, and
adapter selection belong to the immutable revision; changing them requires a
new revision and qualification.

#### 4. Qualify, verify, approve, and enable

New plugin revisions are disabled and unverified. For qualification, explicitly
name the test with `--allowed-tests` and use `--run-unverified-tests` in an
on-demand run. This selects the newest matching revision of that plugin without
enabling it for lifecycle validation. Platform and context filters still apply.
Include `OnDemand` in the revision's contexts.

A full-host plugin also needs explicit revision approval **before its first
run**. Access approval authorizes the requested host access; verification records
the operator's assessment after qualification. Neither action enables the revision.

The full-host qualification sequence requires API and Scout versions containing
the qualification fix: API must allow approval before verification, and Scout
must support explicitly selecting a disabled plugin for qualification. Older
versions cannot follow this sequence; upgrade before using it.

The examples below use `forge_gpu-health`, the test ID returned for
`--name gpu-health`. Use the exact test ID and version returned by your
registration. For a full-host revision only, approve access first:

```sh
nico-admin-cli machine-validation plugins approve-full-host \
  --test-id forge_gpu-health --version <version>
```

For all plugins, run qualification and inspect the completed assessment:

```sh
nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> \
  --allowed-tests forge_gpu-health \
  --run-unverified-tests

nico-admin-cli machine-validation runs show --machine <machine_id>
nico-admin-cli machine-validation results show --validation-id <validation_id>
nico-admin-cli machine-validation logs attempts \
  --validation-id <validation_id> --test-id forge_gpu-health
```

Repeat `runs show` until the run finishes. Confirm the intended test revision
ran, review the outcome and diagnostics, and use the returned attempt ID with
`logs show --attempt-id <attempt_id>` if needed. A run with no selected tests is
not qualification. Correct context, platform, policy, or runtime errors before
continuing.

After successful qualification, verify and enable the exact revision:

```sh
nico-admin-cli machine-validation plugins verify \
  --test-id forge_gpu-health --version <version>
nico-admin-cli machine-validation plugins enable \
  --test-id forge_gpu-health --version <version>
nico-admin-cli machine-validation tests show --test-id forge_gpu-health
```

Enablement requires verification and, for full-host revisions, approval.
Confirm the expected version, adapter, verified/enabled state, and access approval
in `tests show`. Rerun on demand without `--run-unverified-tests` to check normal
selection. Add `Discovery` or `Cleanup` contexts when the qualified plugin should
participate in those workflows; on-demand testing does not itself trigger either
lifecycle workflow.

Disable the revision when it should no longer be selected:

```sh
nico-admin-cli machine-validation plugins disable \
  --test-id forge_gpu-health --version <version>
```

### Official Basic Machine Validation Plugin

NICo provides an optional official basic Machine Validation plugin. It is a
small baseline plugin that uses the same container-plugin contract and
configuration workflow as a site-owned plugin. It is not registered or enabled
automatically.

The release pipeline publishes multi-architecture images named
`machine-validation-basic-plugin`. The provided check is the host DCGM diagnostic.
The basic plugin can be enhanced with additional checks while retaining the
standard contract. Use the
[basic plugin source](https://github.com/dsx-ai-factory/infra-controller/tree/main/crates/machine-validation-default-plugin)
as a starting point, or package a separate plugin for site-specific validation.

The basic plugin uses the DCGM installation on the target host. It requires the
privileged full-host profile, and the host must provide `dcgmi` at
`/usr/bin/dcgmi` by default. Set `dcgmiPath` when the host uses another absolute
path.

First allow the release registry and full-host profile in the site's plugin
policy. Add the published registry hostname while retaining any other approved
registries required by the site:

```toml
[machine_validation_config]
allowed_plugin_types = ["container"]
approved_plugin_registries = ["nvcr.io"]
allow_privileged_plugins = true
allow_full_host_plugins = true
```

Store a NICo registry credential if the image is private, as described in
[the registry credential workflow](#2-store-a-private-registry-credential-when-needed).
Then register the exact released image digest. Replace the registry path, digest,
and platform with the values for your deployment. This example selects DCGM
level 3; level 1 is also supported. Omit `--parameters` to use the default level 3
check.

```sh
nico-admin-cli machine-validation plugins create \
  --name basic-machine-validation \
  --image 'nvcr.io/<registry-path>/machine-validation-basic-plugin@sha256:<digest>' \
  --entrypoint /nico-machine-validation-default-plugin \
  --context OnDemand \
  --context Discovery \
  --platform <platform> \
  --parameters '{"checks":[{"name":"dcgm-diagnostic","parameters":{"runLevel":3,"dcgmiPath":"/usr/bin/dcgmi"}}]}' \
  --privileged \
  --host-access-full
```

After registration, approve the requested access before qualification. Use the
returned test ID (`forge_basic-machine-validation` for this example) and
version in the following sequence:

```sh
nico-admin-cli machine-validation plugins approve-full-host \
  --test-id forge_basic-machine-validation --version <version>
nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> \
  --allowed-tests forge_basic-machine-validation \
  --run-unverified-tests
nico-admin-cli machine-validation runs show --machine <machine_id>
nico-admin-cli machine-validation results show --validation-id <validation_id>
nico-admin-cli machine-validation logs attempts \
  --validation-id <validation_id> --test-id forge_basic-machine-validation
```

Wait for completion and confirm the basic plugin ran with the requested DCGM
level. A healthy machine should report a passing assessment. A completed
unsuccessful diagnostic is a health failure; a missing DCGM dependency is an
execution error. Resolve unexpected failures before promotion:

```sh
nico-admin-cli machine-validation plugins verify \
  --test-id forge_basic-machine-validation --version <version>
nico-admin-cli machine-validation plugins enable \
  --test-id forge_basic-machine-validation --version <version>
nico-admin-cli machine-validation tests show --test-id forge_basic-machine-validation
nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> --allowed-tests forge_basic-machine-validation
```

Inspect the second run's results as above. The enabled, verified revision is
also eligible for its configured lifecycle contexts. This workflow requires
[the qualification support described above](#4-qualify-verify-approve-and-enable).

Image digests are immutable. When NICo publishes an updated basic plugin, it
does not replace an enabled revision automatically. Register the new digest as
a new revision, qualify and approve it, then enable it. This preserves the
exact version used by every validation run.

### Writing a Container Plugin

Implement the standard contract to add validation without a dedicated adapter.
Your plugin owns its checks; NICo supplies execution context and collects the
assessment. The [basic plugin source](https://github.com/dsx-ai-factory/infra-controller/tree/main/crates/machine-validation-default-plugin)
provides a working implementation to extend or use as a reference.

#### Read the Input

Scout sets `NICO_MV_CONTRACT_DIR` to the container-visible contract directory.
Read `$NICO_MV_CONTRACT_DIR/input/input.json`; do not hard-code its location.
The input directory is read-only. Scout supplies:

| Field | Meaning |
| --- | --- |
| `contractVersion` | `"v1"`. |
| `kind` | `"MachineValidationPluginInput"`. |
| `runId`, `runItemId`, `attempt` | Run, selected test, and attempt identifiers. |
| `machineId` | NICo machine identity. |
| `context` | The validation context, such as `Discovery` or `OnDemand`. |
| `plugin` | An object containing the revision's `testId`, `version`, and `image`. |
| `deadline` | Execution deadline as an RFC 3339 timestamp. |
| `parameters` | The JSON object supplied when registering the revision; defaults to `{}`. |

Validate the contract version and kind before running checks. Define and validate
your own parameter schema. Keep parameters free of credentials and secrets.

#### Write the Result

Write a regular JSON file to
`$NICO_MV_CONTRACT_DIR/output/result.json`. The output directory is writable.
For example:

```json
{
  "contractVersion": "v1",
  "kind": "MachineValidationPluginResult",
  "outcome": "fail",
  "summary": "A GPU health check failed",
  "severity": "critical",
  "findings": [
    {
      "name": "gpu-health",
      "message": "The diagnostic completed and reported an unhealthy GPU"
    }
  ]
}
```

| Field | Requirement |
| --- | --- |
| `contractVersion` | Required; must be `"v1"`. |
| `kind` | Required; must be `"MachineValidationPluginResult"`. |
| `outcome` | Required; `"pass"` for a healthy assessment, `"fail"` for an unhealthy assessment, or `"error"` when assessment could not complete. |
| `summary` | Required string, at most 4 KiB in UTF-8 bytes. |
| `severity` | Optional; `"info"`, `"warning"`, `"critical"`, or `"unknown"`. |
| `findings` | Optional array, at most 100 entries. Each entry requires a nonempty `name` and a `message` of at most 4 KiB in UTF-8 bytes. |

Keep the complete file within 64 KiB. Unknown result or finding fields are
rejected. Write the complete result before exiting; writing a temporary file
and renaming it to `result.json` avoids a partially written result.

Exit with code **0** after writing a valid assessment, including `outcome: fail`
or `outcome: error`. For the standard contract, a nonzero exit is an execution
error and NICo ignores `result.json`. Missing, invalid, oversized, or symlinked
result files and timeouts are also execution errors. Stdout and stderr are
diagnostics and do not replace the result file.

#### Minimal Runnable Example

This example tests the plugin contract with a controlled `healthy` parameter;
replace that assessment with real checks for a hardware plugin. On a development
machine with Docker, Python 3, and a shell, create an empty directory and save
this as `check.py`:

```python
import json
import os
from pathlib import Path

contract = Path(os.environ["NICO_MV_CONTRACT_DIR"])
try:
    request = json.loads((contract / "input/input.json").read_text())
    if (request["contractVersion"], request["kind"]) != (
        "v1", "MachineValidationPluginInput"
    ):
        raise ValueError("unsupported input contract")
    healthy = request["parameters"].get("healthy", True)
    if not isinstance(healthy, bool):
        raise ValueError("healthy must be a boolean")
    outcome = "pass" if healthy else "fail"
    severity = "info" if healthy else "critical"
    summary = "Example check passed" if healthy else "Example check failed"
except (OSError, ValueError, KeyError, TypeError, AttributeError) as error:
    outcome, severity, summary = "error", "unknown", str(error)

result = {
    "contractVersion": "v1",
    "kind": "MachineValidationPluginResult",
    "outcome": outcome,
    "severity": severity,
    "summary": summary,
}
temporary = contract / "output/result.tmp"
temporary.write_text(json.dumps(result))
temporary.replace(contract / "output/result.json")
print(summary)
```

Save this as `Dockerfile`. It supplies a default command without an image
`ENTRYPOINT`, so the configured NICo command can select the executable:

```dockerfile
FROM python:3.13-slim@sha256:168d3a5d10f2152f8e8d77b6843ac82c22a846cfefeef7afdf9aa630404e82a7
COPY check.py /plugin/check.py
USER 65532:65532
CMD ["python3", "/plugin/check.py"]
```

Build and run a local contract check. These directories are disposable; the
output permissions let the container's unprivileged user write its result.
Scout creates the input and output mounts for real validation attempts.

```sh
docker build -t mv-contract-example:local .
mkdir -p contract/input contract/output
chmod 0777 contract/output
cat > contract/input/input.json <<'JSON'
{
  "contractVersion": "v1",
  "kind": "MachineValidationPluginInput",
  "parameters": {"healthy": true}
}
JSON
docker run --rm --network none --user 65532:65532 \
  --cap-drop ALL --security-opt no-new-privileges \
  --env NICO_MV_CONTRACT_DIR=/contract \
  --mount "type=bind,src=$PWD/contract/input,dst=/contract/input,readonly" \
  --mount "type=bind,src=$PWD/contract/output,dst=/contract/output" \
  mv-contract-example:local
cat contract/output/result.json
```

Expect exit code 0 and `outcome: pass`. Repeat with `healthy: false` to produce
`outcome: fail`, then with `healthy: "invalid"` to produce `outcome: error`.
All three return exit code 0 because they publish a valid result. This local
test checks the contract and container profile; qualification through NICo is
still required.

Publish the image to your approved registry:

```sh
docker login registry.example.com
docker tag mv-contract-example:local registry.example.com/plugins/mv-contract-example:1
docker push registry.example.com/plugins/mv-contract-example:1
```

Record the pushed digest and register the immutable image, omitting the adapter:

```sh
nico-admin-cli machine-validation plugins create \
  --name contract-example \
  --image 'registry.example.com/plugins/mv-contract-example@sha256:<digest>' \
  --entrypoint python3 --arg /plugin/check.py \
  --parameters '{"healthy":true}' \
  --context OnDemand --platform <platform>
nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> --allowed-tests forge_contract-example --run-unverified-tests
nico-admin-cli machine-validation runs show --machine <machine_id>
nico-admin-cli machine-validation results show --validation-id <validation_id>
nico-admin-cli machine-validation logs attempts \
  --validation-id <validation_id> --test-id forge_contract-example
```

Use your registry instead of `registry.example.com`. Configure the site registry
policy and NICo credential as described earlier. Wait for the run to finish and
confirm that `contract-example` ran with a passing result. Verify and enable a
real plugin only after its checks have been qualified:

```sh
nico-admin-cli machine-validation plugins verify \
  --test-id forge_contract-example --version <version>
nico-admin-cli machine-validation plugins enable \
  --test-id forge_contract-example --version <version>
nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> --allowed-tests forge_contract-example
```

Inspect the normal run's results as above. Registering different parameters
creates a new immutable revision; a failed or erroneous assessment must be
investigated before promotion. This demonstration's synthetic result does not
establish machine health.

#### Package and Register the Plugin

1. Package the executable and its dependencies in an OCI image for the target
   architecture. Standard plugins have no network access by default and run as
   UID/GID `65532:65532` with Linux capabilities dropped. Ensure the executable
   can run under that profile, or request the approved access it requires.
2. Use the command-vector behavior described in
   [Create the plugin revision](#3-create-the-plugin-revision) when choosing the
   image `ENTRYPOINT` and configured command.
3. Publish the image to a site-approved registry and register it by digest with
   `plugins create`. Omit `--container-plugin-adapter` for the standard contract.
4. Qualify healthy, unhealthy, and execution-error behavior on representative
   machines. Inspect results and logs, then verify and enable that exact revision.

Use a new revision for changed checks, dependencies, configuration, or access
requirements. Enhancing the basic plugin follows the same publication and
qualification workflow.

### NVIDIA HealthValidation Adapter

NICo supports [NVIDIA HealthValidation](https://github.com/dsx-ai-factory/health-validation)
through the optional `DSXHealthValidation` container adapter. Select it when you
want to use a HealthValidation image as a Machine Validation plugin. The adapter
handles the container-specific input and output contract; operators use the
same registration, qualification, verification, and enablement workflow as other
plugins.

#### Approve the Adapter

Use NICo API, Scout, and admin CLI versions that support this adapter. The Scout
must have the NVIDIA drivers, NVIDIA Container Toolkit, DCGM 4 with a running
`nv-hostengine`, and host journal tools/data required by this runtime profile.
Choose a HealthValidation image compatible with that environment and your hardware.
Refer to the HealthValidation project's documentation for its checks and image
usage.

Add the adapter and its required host-access approvals to the existing site
policy, retaining any other registry and plugin settings:

```toml
[machine_validation_config]
enabled = true
allowed_plugin_types = ["container"]
approved_plugin_registries = ["nvcr.io"]
allowed_container_plugin_adapters = ["DSXHealthValidation"]
allow_plugin_host_network = true
allow_plugin_host_pid = true
allow_plugin_host_sockets = true
```

The adapter shares host network and PID namespaces and can access the host
journal service. All three host-access approvals are required, including when
no optional parameters are set; they default to `false`. Adapter approval
defaults to an empty list. `--privileged` and `--host-access-full` are not
required for this adapter.

#### Register and Enable HealthValidation

Store a NICo registry credential for a private image using
[the registry credential workflow](#2-store-a-private-registry-credential-when-needed).
For NGC, use registry `nvcr.io` and literal username `$oauthtoken`.
Register the chosen digest, executable, and arguments:

```sh
nico-admin-cli machine-validation plugins create \
  --name dsx-health \
  --type container \
  --container-plugin-adapter DSXHealthValidation \
  --image 'nvcr.io/<registry-path>/health-validation@sha256:<digest>' \
  --entrypoint /health-validation \
  --arg run \
  --arg=--execution-context \
  --arg OPERATOR_INFRA \
  --context OnDemand \
  --context Discovery \
  --platform <platform>
```

Replace the image and platform with your deployment's values. The executable
must be an absolute container path. For this adapter, the first `--entrypoint`
value overrides the image's executable; `--arg` supplies its arguments.
Choose arguments supported by your image; the example selects `OPERATOR_INFRA`
for images that provide `--execution-context`.

`--parameters` is optional and defaults to `{}`. To set an expected GPU count,
add, for example, `--parameters '{"gpu_count":8}'` using the intended count for
that machine platform. `gpu_count` must be an unsigned 32-bit integer; other
parameter names are rejected. Leave `--node-id` and `--config` to NICo and do not
include an argument separator `--` in the container arguments.

Qualify this revision without enabling it. The example name returns test ID
`forge_dsx-health`; use that ID and the returned version when promoting it after
successful qualification:

```sh
nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> --allowed-tests forge_dsx-health --run-unverified-tests
nico-admin-cli machine-validation runs show --machine <machine_id>
nico-admin-cli machine-validation results show --validation-id <validation_id>
nico-admin-cli machine-validation logs attempts \
  --validation-id <validation_id> --test-id forge_dsx-health
```

Wait for completion, confirm `dsx-health` ran with the expected revision and
adapter, and inspect its result and attempt logs. Full-host approval is not
needed for the adapter profile shown here. After qualification:

```sh
nico-admin-cli machine-validation plugins verify \
  --test-id forge_dsx-health --version <version>
nico-admin-cli machine-validation plugins enable \
  --test-id forge_dsx-health --version <version>
nico-admin-cli machine-validation tests show --test-id forge_dsx-health
nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> --allowed-tests forge_dsx-health
```

Review the second run's result. This qualification path needs the Scout support
[described above](#4-qualify-verify-approve-and-enable). Review results before
enabling a revision for discovery or cleanup.
NICo records the container's aggregate assessment: `PASS`, `INFO`, and `WARNING`
pass; `CRITICAL` and `UNKNOWN` fail. A container that cannot complete or return a
valid assessment produces an execution error.

To stop selecting a revision, disable it with `plugins disable`. To revoke
adapter permission site-wide, remove `DSXHealthValidation` from the adapter
allowlist before disabling its required host-access settings. Revocation blocks
new launches and does not terminate containers already running.

### Updating Plugin Revisions

Plugin revisions are immutable:
to change an image, entrypoint, parameters, timeout, or execution profile,
create a new plugin revision, qualify it on demand, verify it, and then enable
it. Disable the prior revision when it should no longer be selected.

### Extension Design Guidelines

Use the following guidelines when designing a new validation test:

| Area | Recommendation |
| --- | --- |
| Naming | Use a stable, descriptive PascalCase name such as `GpuFabricSmoke` or `StorageFioPath`. Avoid embedding temporary incident names or one-off ticket IDs. |
| Scope | Keep each test focused on one hardware or software concern. Prefer separate tests over a large script that hides multiple failure modes. |
| Contexts | Use `Discovery` for pre-allocation checks, `Cleanup` for checks after release, and `OnDemand` for operator-triggered validation or test qualification. |
| Platform support | Map tests only to platforms where the command, devices, firmware, and drivers are expected to exist. |
| Verification | Treat verification as a release gate for the test definition. Do not verify a test until it has passed on representative hardware. |
| Timeouts | Set an explicit timeout that matches the expected runtime. Long tests should be intentional and documented. |
| Secrets | Use NICo registry credentials for private plugin registries. Do not place secrets in plugin parameters, command arguments, input files, or output. |
| Output | Write the standard result file for the assessment and concise stdout/stderr for diagnostics. |
| Applicability | Use supported platforms and contexts to select applicable plugins; define how your checks handle inapplicable hardware. |
| Tags | Add tags when operators need to run a targeted suite such as `gpu-smoke`, `storage`, or `burn-in`. |

## Running On-Demand Validation

Start validation for a specific machine:

```sh
nico-admin-cli machine-validation on-demand start --machine <machine_id>
```

Run only selected contexts:

```sh
nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> \
  --contexts OnDemand
```

Run selected tests:

```sh
nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> \
  --allowed-tests <test_id_1> \
  --allowed-tests <test_id_2>
```

Run a tagged suite:

```sh
nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> \
  --tags gpu-smoke
```

Run unverified tests during qualification:

```sh
nico-admin-cli machine-validation on-demand start \
  --machine <machine_id> \
  --allowed-tests <test_id> \
  --run-unverified-tests
```

The `--run-unverified-tests` flag is intended for qualification only. Do not
use it for normal lifecycle validation.

## Viewing Runs and Results

Show validation runs:

```sh
nico-admin-cli machine-validation runs show
```

Show runs for one machine:

```sh
nico-admin-cli machine-validation runs show --machine <machine_id>
```

Include historical runs:

```sh
nico-admin-cli machine-validation runs show --machine <machine_id> --history
```

Show validation results for a machine:

```sh
nico-admin-cli machine-validation results show --machine <machine_id>
```

Show results for a specific validation run:

```sh
nico-admin-cli machine-validation results show --validation-id <validation_id>
```

Show a specific test result from a run:

```sh
nico-admin-cli machine-validation results show \
  --validation-id <validation_id> \
  --test-name <test_name>
```

## Viewing Plugin Attempt Logs

Container plugins can stream stdout and stderr to NICo while an attempt is
running. NICo stores this output only when attempt-log storage is enabled in the
site configuration. Built-in validation tests continue to expose their final
captured output through the existing results commands.

First, find the validation run for the machine, then list the attempts for the
plugin test:

```sh
nico-admin-cli machine-validation runs show --machine <machine_id>

nico-admin-cli machine-validation logs attempts \
  --validation-id <validation_id> \
  --test-id <test_id>
```

The attempt list includes an ID, attempt number, and state. Use an attempt ID to
inspect a completed or earlier retried attempt:

```sh
nico-admin-cli machine-validation logs show --attempt-id <attempt_id>
```

To view already stored output and continue polling while an active attempt
runs, use `follow`:

```sh
nico-admin-cli machine-validation logs follow --attempt-id <attempt_id>
```

The run-and-test selector resolves the current attempt, which is useful when an
operator does not yet have its ID:

```sh
nico-admin-cli machine-validation logs follow \
  --validation-id <validation_id> \
  --test-id <test_id>
```

By default, `show` and `follow` include a timestamp, stream, and sequence for
each output line. Use `--raw` for content only, or `--stdout-only` and
`--stderr-only` to select one stream:

```sh
nico-admin-cli machine-validation logs show \
  --attempt-id <attempt_id> \
  --stderr-only \
  --raw
```

Attempt logs are diagnostic data only. They do not determine the plugin result,
and a full buffer or the configured per-attempt limit can omit output. Plugin
authors must not write credentials, tokens, passwords, or private configuration
values to stdout or stderr because NICo stores emitted content without
redaction.

## Interpreting Results

Each test result records the assessment, timing, exit code, and captured output.
For standard plugins, distinguish a completed unhealthy assessment (`outcome:
fail` with exit code 0) from an execution error. Named adapters interpret their
container's result contract. Legacy tests use their command's exit behavior.

Scout captures bounded stdout and stderr after a test exits. Container plugins
also stream bounded diagnostic output while running when attempt-log storage is
enabled. Tests should print useful progress and final diagnostic information
without producing unbounded logs.

When a validation run fails, review:

- Whether the selected test is supported on the machine platform.
- Whether the test was verified and enabled intentionally.
- The command exit code and captured output.
- Any referenced external configuration.
- Whether the test timed out.
- Whether a pre-condition skipped or changed the intended execution path.

## Operational Guidance

Use Machine Validation as a controlled pre-allocation gate. Do not enable or
verify a new test in the standard lifecycle until it has been qualified with
on-demand runs on representative hardware.

For production sites:

- Keep the built-in catalog enabled according to the site's hardware and release
  policy.
- Use short tests for routine lifecycle validation and long tests for burn-in,
  repair validation, or targeted on-demand workflows.
- Prefer tags and allow lists for targeted validation instead of modifying the
  global catalog for temporary needs.
- Keep site-specific test names stable across releases so operators can compare
  historical results.
- Store private plugin-registry credentials with `credential registry set`.
- Review the output format of extension tests so failures are actionable from
  the CLI and admin UI.

## Troubleshooting

| Symptom | Common causes | Next step |
| --- | --- | --- |
| No tests are selected | Feature disabled, tests disabled, tests unverified, context mismatch, platform mismatch, tags do not match, or allow list excludes all tests. | Run `tests show` with the relevant platform and context, and confirm enabled and verified state. |
| A new plugin does not run in lifecycle validation | The plugin revision is unverified or disabled, or its context or platform does not match. | Run it on demand with `--run-unverified-tests`, review the result and logs, then verify and enable the revision. |
| I need to change a test definition | Legacy definition mutation is disabled; plugin revisions are immutable. | Create, qualify, verify, and enable a new plugin revision. |
| A test fails only on one platform | Platform mapping is too broad, platform-specific dependency is missing, or the test command assumes hardware that is not present. | Restrict `supported-platforms` or add a pre-condition. |
| A container plugin cannot start | The image, registry policy, or registry credential is incorrect. | Confirm the digest-pinned image, `approved_plugin_registries`, and NICo registry credential. |
| HealthValidation cannot start | Adapter or host-access approval is missing, or Scout lacks a runtime dependency. | Check `allowed_container_plugin_adapters`, all three required host-access settings, Scout prerequisites, and the preparation error in the attempt output. |
| A test times out | Timeout is too short, the test is hung, or the machine is unhealthy. | Review captured output and set a deliberate timeout for the test's expected runtime. |
| Result output is incomplete | The test wrote too much output or logs outside captured stdout and stderr. | Keep CLI output concise and write important diagnostics before exit. |

## Run Tracking and Stale Recovery

Machine Validation tracks active work at two levels:

- Run items show which tests were selected for a validation run.
- Attempts show each execution of a selected test, including state, timing, exit
  code, and output summaries.

Scout sends heartbeats while tests are running. The controller uses the latest
heartbeat to find work that stopped making progress. If a record has no
heartbeat, the controller falls back to the run start time, expected duration,
and `stale_run_timeout`.

When stale work is found, the controller fails the validation and records the
normal failed-validation health alert. This keeps a machine from staying stuck
in an active validation state after Scout stops reporting.

Operators can monitor this behavior with:

| Metric | Meaning |
| --- | --- |
| `carbide_machine_validation_oldest_active_age_seconds` | Age of the oldest active validation run. |
| `carbide_machine_validation_stale_runs_count` | Number of active validation runs considered stale in the latest reconciliation pass. |
