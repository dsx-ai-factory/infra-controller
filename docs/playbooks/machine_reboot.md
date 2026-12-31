# Rebooting a machine

An infrastructure provider administrator can request a restart of a managed host through the NVIDIA Infra Controller (NICo) REST API. To restart a data processing unit (DPU), see [Restart an attached DPU](#restart-an-attached-dpu).

Restarting an occupied host can interrupt the tenant's workload. For a tenant-requested reboot, follow [Rebooting an Instance](../configuration/tenant_management.md#rebooting-an-instance).

## Restart a managed host

<Steps toc={true}>

### Configure access

Configure `nicocli` for the target REST API. Your organization's infrastructure provider must own the host's Site, and you must have the `PROVIDER_ADMIN` role. The Site must be registered and the host must be present in its Machine inventory.

### Request a restart

Request `GracefulRestart` when the operating system can shut down cleanly.

```bash
MACHINE_ID='machine-id'
nicocli machine power \
  --action GracefulRestart \
  "$MACHINE_ID"
```

Request `ForceRestart` if a graceful restart is not possible. The actual reset depends on the platform. Some devices use the same reset for both requests.

```bash
nicocli machine power \
  --action ForceRestart \
  "$MACHINE_ID"
```

If the host has an attached instance, acknowledge the workload disruption in the request.

```bash
nicocli machine power \
  --action GracefulRestart \
  --acknowledge-attached-instance true \
  "$MACHINE_ID"
```

HTTP 202 means the device-facing power operation returned success to Core. The REST API does not expose a reboot task or completion status. Look for a new host boot event or a reset in host uptime, then verify that the host returns to its expected health. A host restart can leave the baseboard management controller (BMC) online. If a request times out, check the host’s boot history before sending another restart.

</Steps>

## Restart an attached DPU

The REST Machine inventory contains hosts. A DPU ID normally returns HTTP 404 from the Machine power endpoint. Substituting the host ID targets the host.

<Warning>
In v2.5.0, the DPU Machine REST API lacks both power control and health
reports. A Site operator with direct Core access can use
[`bmc-machine admin-power-control`](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/bmc-machine/bmc-machine-admin-power-control.md)
with the DPU's own Core machine ID for a graceful or forced restart.
Check [DPU health through Core](../dpu-management/dpu-lifecycle-management.md#investigating-unhealthy-dpus).
</Warning>

The REST examples below require [DPU power and health support](https://github.com/dsx-ai-factory/infra-controller/pull/9496).

To restart a DPU through REST, use the DPU Machine power operation with the DPU's Machine ID and the ID of its Site. The action applies to the DPU only, but it can interrupt the host Machine's network through this DPU while the DPU restarts.

```bash
DPU_MACHINE_ID='dpu-machine-id'
SITE_ID='site-id'
nicocli dpu-machine power \
  --site-id "$SITE_ID" \
  --action GracefulRestart \
  "$DPU_MACHINE_ID"
```

If an Instance is attached to the DPU's host Machine, or that host Machine is not in the Site's Machine inventory, add `--acknowledge-attached-instance true`. Without it, the request is rejected.

HTTP 202 means the device-facing power operation returned success to Core. The REST API does not expose a reboot task or completion status for it. To follow the restart, watch the DPU's health reports:

```bash
nicocli dpu-machine health-report list \
  --site-id "$SITE_ID" \
  "$DPU_MACHINE_ID"
```

Watch the `forge-dpu-agent` entry. Core updates its `observedAt` each time it receives a report from the DPU, so `observedAt` stops advancing while the DPU is down and advances again once the DPU is back and reporting. If the DPU stays silent past Core's threshold (5 minutes by default) and its last report had no alerts, Core may replace the entry once with a `HeartbeatTimeout` alert stamped with the time Core wrote it. The DPU is healthy when its `forge-dpu-agent` `observedAt` is advancing and no entry has alerts.

An advancing `observedAt` shows that the DPU is reporting, not that it restarted. If a request times out, Core may already have sent the command. Before sending another request, check whether `observedAt` stopped advancing after your request.

## Handle a refused restart

Sites running a Core build that includes [the administrator power checks](https://github.com/dsx-ai-factory/infra-controller/pull/9511) can refuse a restart before invoking the power backend. These refusals return HTTP 412 through the REST Machine and DPU Machine power operations or `FAILED_PRECONDITION` through the direct Core API. Check the reason in the error.

- **Target changed during preparation.** Verify the machine ID and BMC against Site inventory before requesting another restart. For a host, `nicocli machine get --include-metadata "$MACHINE_ID"` shows the last reported BMC details. For a DPU, also verify its host attachment. If Core reports multiple hosts for the same DPU, have the Site operator resolve the conflicting attachments.
- **NIC firmware work already owns the host.** `nicocli machine get "$MACHINE_ID"` can show “Machine NIC firmware is being updated” or “Machine NIC firmware update failed” in the host's status history. If the update failed or stopped progressing, give the host ID to the Site operator. Before retrying the restart, have the operator confirm that firmware work on the host has finished and that Core has cleared the update.
- **The host has an unfinished instance reboot.** Give the Site operator the host ID and reboot token from the error if the request is stuck. After the queued request settles, check whether the host already restarted before issuing another restart.

For an attached DPU, Core checks the owning host. The check runs just before Core sends the restart. New firmware work can start while the target is restarting, and standalone firmware tools run outside Core’s checks. Wait for the target to come back before starting firmware work.
