# Basic Machine Validation plugin

This is NICo's small, official baseline container plugin. It consumes the
public Machine Validation input/output contract and provides an official
starting point for basic validation checks. Additional basic checks can be
added to this plugin over time without changing the plugin contract.

## Current checks

The first registered check is `dcgm-diagnostic`. When no check list is
configured, the plugin runs it with DCGM level 3. A site can select level 1:

```json
{
  "checks": [
    {
      "name": "dcgm-diagnostic",
      "parameters": {
        "runLevel": 1,
        "dcgmiPath": "/usr/bin/dcgmi"
      }
    }
  ]
}
```

Only DCGM levels 1 and 3 are supported. `dcgmiPath` is an optional absolute
path on the target host and defaults to `/usr/bin/dcgmi`. Future basic checks
use another entry in `checks`; they do not require a new plugin contract.

The plugin uses the host-installed DCGM through
`chroot /host /usr/bin/dcgmi`. It requires the privileged full-host plugin
profile, which shares the host PID namespace so host DCGM can resolve diagnostic
processes through `/proc`. A missing host DCGM binary or a failed host DCGM
invocation is a plugin execution error. A completed DCGM diagnostic with a
nonzero status is a validation finding.

Scout sets `NICO_MV_CONTRACT_DIR` to the container-visible contract directory
when it starts the plugin. The plugin reads `input/input.json` and writes
`output/result.json` below that directory. The default is `/opt/forge/mv` when
the variable is not set, which also supports direct local invocation.

Sites can build and configure dedicated plugins for more detailed,
long-running, hardware-specific, or workflow-specific tests.

Each check reports a validation failure when it completes unsuccessfully. A
missing dependency or another condition that prevents the plugin from running
is a plugin execution error.

## Registering the official plugin

After the release pipeline publishes the digest-pinned image, a site admin
creates its catalog revision with `--privileged --host-access-full`, approves
full-host access, qualifies it on demand, verifies that exact revision, and then
enables it. Pre-verification approval and qualification of a disabled revision
require the API and Scout qualification support described in the
[operator guide](../../docs/provisioning/machine-validation.md#4-qualify-verify-approve-and-enable). The plugin
requires DCGM on the target host. By default it uses `/usr/bin/dcgmi`; set the
`dcgmiPath` check parameter for a different absolute host path. The full-host
mount makes the selected host path available under `/host` in the container.

```sh
nico-admin-cli machine-validation plugins create \
  --name basic-machine-validation \
  --image 'nvcr.io/<registry-path>/machine-validation-basic-plugin@sha256:<digest>' \
  --entrypoint /nico-machine-validation-default-plugin \
  --context OnDemand \
  --context Discovery \
  --platform <platform> \
  --parameters '{}' \
  --privileged \
  --host-access-full
```

Registration returns test ID `forge_basic-machine-validation` and its version.
Use those returned values for qualification, approval, verification, and
enablement; the plugin name is not its test ID.
