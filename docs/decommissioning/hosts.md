# Decommission Managed Hosts and DPUs

Use this workflow to return a managed host to a pre-ingestion baseline.
After the host reaches `Decommissioning/Decommissioned`, complete the
[post-decommissioning verification](#after-decommissioning) before
force-deleting its control-plane records.

This procedure uses `nico-admin-cli` against the Core gRPC API.

## Prerequisites

- NICo needs the host and DPU BMC MAC addresses to suppress Site Explorer
  discovery and DHCP responses. NICo must be able to reach the BMCs for cleanup.
- If you need to verify settings after early takeover, confirm that you will
  have console or BMC access after the BMC factory reset.
- Make sure to save relevant credentials and know their factory default values before performing decommissioning in case of an error:
  - Host and DPU UEFI passwords
  - Host and DPU BMC credentials
  - Site-wide credentials
- Release any attached instance. After a normal release, wait for the host to
  return to `Ready` so NICo can finish
  [tenant cleanup](../operations/tenant-lifecycle-cleanup.md). If a stuck host
  needs earlier decommissioning, tenant data can remain on disk even after the
  host reaches `Decommissioning/Decommissioned`. Follow the
  [post-decommissioning verification](#after-decommissioning).
- Every attached DPU BMC must support BFB installation through Redfish. Core
  requires a recorded DPU BMC firmware version of `24.10` or later.

## Start decommissioning

In v2.5.0, release any attached Instance and wait for the host to return to
`Ready`. Core returns `FailedPrecondition` if an Instance is still attached or
the host is in any other state, including `Decommissioning`.

With [early takeover support](https://github.com/dsx-ai-factory/infra-controller/pull/9730),
you can also request decommissioning for an unassigned host stuck outside
`Ready` if it meets the prerequisites. A host in `ForceDeletion` is ineligible.

Check `nico-admin-cli -a <api-url> managed-host reset list` before starting.
A reset with `Started At` shown as `Not Started` can still interrupt
decommissioning. To give decommissioning precedence, clear the queued request
with `nico-admin-cli -a <api-url> managed-host reset clear --machine <host-machine-id>`.

<Warning>
Decommissioning from a non-`Ready` state runs on a best-effort basis.
NICo does not reconcile or finish in-flight lifecycle work before taking over.
Known risks include:

- **Incomplete tenant cleanup:** Taking over before a released host returns to
  `Ready` can leave tenant data on disk even after NICo reports `Decommissioned`.
- **In-flight hardware and UEFI password jobs:** Earlier hardware operations can
  continue or retry after takeover and interfere with cleanup. If NICo has no
  record of setting the host UEFI password, it skips password clearing. If a
  password job was in progress, wait for it to settle and verify directly on
  the host that the password is clear.
- **Cleared diagnostics:** Takeover clears recorded host and DPU failure details.
  Record failure details and any relevant hardware job IDs before starting.

Before force-deleting the host or releasing the hardware, complete the
[post-decommissioning verification](#after-decommissioning).
</Warning>

Start the workflow with the stable host machine ID:

```bash
nico-admin-cli -a <api-url> managed-host decommission <host-machine-id>
```

**Expected result**: The command returns after Core accepts the request. Monitor the host until it
enters `Decommissioning`.

On builds with early takeover support, repeating the command during
`Decommissioning`, including `Decommissioned`, preserves the current step.
On those builds, a new request from `Failed` starts again at `SuppressingSiteExplorer`.

## Monitor decommissioning

```bash
nico-admin-cli -a <api-url> managed-host show <host-machine-id>
```

Check `State` for the current cleanup step. Successful decommissioning ends in
`Decommissioning/Decommissioned`. If progress stops or errors persist, check
`Reason` and `Failure Details` when present, then refer to
[Troubleshooting](index.md#troubleshooting).

### Missing BFB Installation Task

If the host remains in `Decommissioning/DeconfiguringDpus`, check the
per-DPU `WaitForInstallComplete` state and the recorded Redfish task ID.
Repeated HTTP 404 responses for that task match
[issue #8340](https://github.com/dsx-ai-factory/infra-controller/issues/8340).
A missing task is not proof that the BFB installation succeeded. NICo cannot
advance that step without confirming completion.

Preserve the task ID, DPU BMC logs, reset history, and NICo state. Have the
lifecycle owner verify the installed image and agree a recovery or reinstall
before changing state. Do not force-delete the host or manually mark it
decommissioned to bypass an unverified DPU reset.

### Unsupported Power Cycle

On older builds without the [Supermicro power-action check](https://github.com/dsx-ai-factory/infra-controller/pull/8501)
or [unsupported-action fallback](https://github.com/dsx-ai-factory/infra-controller/pull/8336),
decommissioning can remain in `PowerCyclingHost` when the BMC lacks an
AC power-cycle action. Builds containing both fixes check advertised support
and continue with `ForceOff` followed by `On` when AC power cycle is unsupported.
[Issue #7928](https://github.com/dsx-ai-factory/infra-controller/issues/7928)
tracks the remaining real-hardware confirmation; the
[simulated verification passed](https://github.com/dsx-ai-factory/infra-controller/issues/7928#issuecomment-6612952286).

If the symptom persists on a build containing both fixes, record the model,
BMC firmware, NICo revision, advertised actions, and failed request for the
hardware and lifecycle owners. A successful manual power action alone does
not establish that the remaining decommission steps have completed.

## What the workflow changes

NICo performs these operations in order:

1. Suppresses Site Explorer for the host BMC and every DPU BMC. Site Explorer will skip these endpoints during periodic exploration to avoid instability and authentication lockout.
1. Disables host BMC lockdown. NICo restarts Supermicro hosts after disabling
   lockdown; other supported vendors continue without that restart.
1. Unlocks managed SuperNICs and waits for them to report an unlocked state.
1. Resets the host BIOS/UEFI settings to factory defaults.
1. Clears the host UEFI administrator password when NICo has recorded setting
   it. If the platform schedules a Redfish job, NICo restarts the host and waits
   for the job to complete. For an earlier password change that was still in
   progress, follow the [post-decommissioning verification](#after-decommissioning)
   steps.
1. Deletes DPF resources when DPF provisioned the host.
1. Installs the vanilla `preingestion.bfb` on every DPU through Redfish and
   waits for each DPU to boot.
1. Suppresses DHCP for host and DPU OOB
   interfaces, then power cycles the machine. DHCP Request packets coming from these interface MACs are dropped.
1. Suppresses DHCP for the host and DPU BMC interfaces.
1. Factory-resets the host BMC and every DPU BMC.
1. Deletes the managed host's per-device secrets and convergence records.
1. Stops in `Decommissioning/Decommissioned`.

## Resulting state

The workflow aims for the following state:

| Component | Intended state |
| --- | --- |
| Host BIOS/UEFI settings | Factory defaults |
| Host UEFI administrator password | Empty |
| Host and DPU BMCs | Factory defaults |
| SuperNIC lockdown | Unlocked |
| DPU operating system | Vanilla `preingestion.bfb` |

NICo suppresses discovery and responses from its own DHCP service for the
device's associated interfaces until you remove the suppressions with force-delete.
Endpoints can remain reachable if they use static IP addresses or receive an
address from an external DHCP server. Complete any required network changes or
physical hardware removal before force-deleting the device records.

### DPU UEFI limitation

Decommissioning does not explicitly clear a DPU UEFI password. Installing the
vanilla BFB and factory-resetting the DPU BMC are the implemented reset
boundaries, but DPU UEFI password behavior can be platform-specific. Make sure the DPU UEFI password is known before running decommissioning.

## After decommissioning

If you cannot confirm that tenant cleanup finished before decommissioning,
complete and verify the required sanitization through your site's approved
process. Use the [sanitization steps](../operations/tenant-lifecycle-cleanup.md#sanitization-steps)
to identify the applicable checks.

Confirm that earlier BMC and other hardware jobs have finished, then verify
the settings they could change. If a host UEFI password change was in progress,
verify directly on the host that the password is clear. If it remains set,
have the lifecycle owner clear it and verify the result.

Keep the host out of service and retain its records if you cannot verify
sanitization, job completion, or affected settings. For a completed
decommission, confirm the host has reached `Decommissioning/Decommissioned`
and all applicable checks have passed. Then follow
[Force-delete after decommissioning](index.md#force-delete-after-decommissioning)
to remove its control-plane records.

If the hardware is still physically present, Site Explorer ingests it from the
reset state. If the hardware is not present, it does not come back and those
records are gone.
