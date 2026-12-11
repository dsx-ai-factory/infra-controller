# SPDM Attestation Events and Failure Handling

**Implements:** [dsx-ai-factory/infra-controller#7706](https://github.com/dsx-ai-factory/infra-controller/issues/7706)

**Status:** Implemented, except the retry limits (§3.3) and the remaining work in §9.1

## Revision History

| Version | Date              | Modified By       | Description     |
| ------- | ----------------- | ----------------- | --------------- |
| 0.1     | November 23, 2026 | Binu Ramakrishnan | Initial version |
| 0.2     | November 25, 2026 | Binu Ramakrishnan | Review feedback: reuse `SpdmAttestationStatus`, typed failures for old results, and clear the standing waiver when SPDM is disabled |
| 0.3     | December 1, 2026  | Binu Ramakrishnan | No standing waiver or SPDM disabled alert, and a startup with SPDM off deletes the attestation results |
| 0.4     | December 7, 2026  | Binu Ramakrishnan | Implementation: published messages, text truncation, `JobStarted` and `NotScheduled`, and a simpler §5 |

## 1 Purpose

A consumer (for example, Maestro) needs to act on attestation results: quarantine a host whose evidence is rejected, update firmware, wait out a verifier outage, and release a host once it passes. Before this design, the results stayed inside NICo. Health alerts list problems as text, but never say that a machine passed.

This design:

- gives every failure a typed category and reason, and makes sure every attempt ends with a result (§3)
- defines when a failure blocks allocation, with a standing waiver, and what happens when SPDM is disabled (§4)
- publishes a message for each machine when its attestation changes, with a typed status, and returns the same message from an API (§5 to §7)

NICo reports results and blocks allocation of a machine with a failure. The consumer decides everything else ([attestation health alerts](attestation-health-alerts.md) §1.1). NICo never evicts a tenant because of attestation.

### 1.1 Terms

| Term | Meaning |
| --- | --- |
| Attester | A device component that NICo attests through the BMC, such as `HGX_IRoT_GPU_0` |
| Evidence | The signed measurements an attester gives through the BMC |
| Verifier | The service that checks evidence and returns a signed result. NICo uses NRAS |
| Job | One attestation attempt on a machine, with a job ID. It covers the selected attesters |
| Result | How a job ended for one attester: `Passed`, `Failed`, or `Waived` |
| Attestation profile | Which attesters to attest, for one hardware class. The `any` profile covers classes with no profile of their own |
| Scheduling decision | What scheduling decided for the machine's latest attempt, and its outcome. A machine has at most one |
| Attester-override | The attesters an operator names on one `TriggerMachineAttestation` call, in place of the profile's selection |
| Selected attesters | The attesters the attester-override in the latest scheduling decision picked. Without an attester-override, the attesters the machine's current profile selects |
| Failure category, failure reason | What kind of failure an attester had, and why (§3.1) |
| Health alert | An entry in the machine's `attestation` health source. An alert with `PreventAllocations` blocks allocation |
| Job waiver | `WaiveAttestation`: an operator waives one job's results |
| Standing waiver | An operator waives a machine's failures until the waiver is cleared (§4.2) |
| Status | The machine's overall attestation state (§5.2) |
| Revision | A counter on a machine's messages: 1 for its first message, and one more for each change. A consumer ignores a message with a lower revision than the one it holds (§7) |
| Quarantine | A consumer's own decision to keep a host from work. NICo does not store it |

## 2 Before this design

- **Health alerts.** The `attestation` health source is rebuilt when scheduling records a decision, when an attester finishes, and when `FailAttestation` or `WaiveAttestation` changes a finished result ([attestation health alerts](attestation-health-alerts.md) §5.1).
- **Managed-host events.** NICo publishes `ManagedHostState` to `{prefix}/{machineId}/state`, at most once, with a periodic republish. Nothing publishes attestation.
- **Read APIs.** `ListMachineAttestationStatuses` contacts the BMC. `GetAttestation` returns one job. No API returns a machine's stored attestation state.
- **Failures are text.** A failed attester stores only text, such as `NRAS verification failed for ...`. Software cannot tell rejected evidence from a broken BMC.
- **Some errors retry forever.** Most Redfish errors, an unreachable verifier, and a verifier result that fails its checks are retried with no limit. The attester stays in progress, and nothing reports a failure.
- **The verifier result is only partly checked** (§3.2).
- **An unsupported firmware version passes.** When the Redfish driver answers `NotSupported` for an attester's firmware version, NICo records `Passed` without attesting.
- **A waiver covers one job.** The next attestation of a failing attester fails again.
- **Turning SPDM off leaves failure alerts**, and they keep blocking allocation.

## 3 Failures

### 3.1 Category and reason

A failure carries a category, a reason, and the existing text. `SpdmAttestationState::Failed(String)` becomes `Failed(SpdmFailure { reason, text })`, and the category comes from the reason. The stored state keeps the text alone, so older NICo versions still read it. The reason is stored in a new `failure_reason` column. The category list is short and fixed, so a consumer can handle every value. The reason list can grow.

| Category | Meaning |
| --- | --- |
| `Attester` | The BMC or device gave nothing usable to attest |
| `Verifier` | The verifier could not be reached, or refused the request. The machine is not in doubt |
| `Evidence` | The verifier rejected the evidence, or the evidence does not match the request |
| `AttestationResult` | NICo cannot trust the verifier's answer |
| `Operator` | An operator failed the job |
| `Unknown` | No reason is known, only the text: the failure was stored before this change or by an older NICo version, or its reason is one this version does not know |

| Reason | Category | Comes from | Before this design | Typical consumer action |
| --- | --- | --- | --- | --- |
| `CertificateLinkMissing` | `Attester` | The BMC gave no certificate link | Fails: `BMC does not provide a CA certificate for this component` | Update the BMC firmware, then attest again |
| `EvidenceLinkMissing` | `Attester` | The BMC gave no evidence link | Fails: `BMC does not support SPDM evidence collection for this component` | Update the BMC firmware, then attest again |
| `FirmwareVersionUnavailable` | `Attester` | NICo's Redfish driver answers `NotSupported` for the firmware version (§3.4) | Records `Passed` | Check NICo's support for this BMC, or update the BMC firmware, then attest again |
| `EvidenceCollectionFailed` | `Attester` | The BMC's evidence collection task failed too many times, or did not stop in time when cancelled | Fails: `Too many retries triggering evidence collection`, or `Timed out waiting for BMC evidence collection to stop` | Reset or repair the BMC, then attest again |
| `RedfishRetriesExhausted` | `Attester` | Redfish errors passed the retry limit (§3.3) | Fails only when starting evidence collection; other steps retry forever | Reset or repair the BMC, then attest again |
| `VerifierRetriesExhausted` | `Verifier` | A timeout, connection error, or HTTP 5xx or 429 passed the retry limit (§3.3) | Retries forever | Do not quarantine. Attest again once the verifier is back |
| `VerifierRequestRejected` | `Verifier` | The verifier rejected the request with an HTTP 4xx other than 429 (§3.3) | Retries forever | Do not quarantine. Fix NICo's verifier settings, then attest again |
| `VerifierRejectedEvidence` | `Evidence` | The verifier said attestation did not pass | Fails: `NRAS verification failed for ...` | Quarantine the host and investigate |
| `NonceMismatch` | `Evidence` | The device result's nonce is not the one NICo sent (§3.2) | Fails: `NRAS response nonce does not match the attestation request` | Quarantine the host and investigate |
| `ResultSignatureInvalid` | `AttestationResult` | The signature, signing key, or algorithm check failed (§3.2) | Retries forever | Check the verifier and NICo's verifier settings. Do not blame the machine alone |
| `ResultExpired` | `AttestationResult` | The result has expired or is not valid yet (§3.2) | Retries forever, and only when `validate_jwt_expiry` is on | Same |
| `ResultIssuerMismatch` | `AttestationResult` | The result's issuer is not the configured verifier (§3.2) | Not checked | Same |
| `ResultMalformed` | `AttestationResult` | The result cannot be read, has no expiry, or lacks the requested device's result (§3.2) | Fails when the device's result is missing: `NRAS response is missing the requested device ...`. Otherwise retries forever | Same |
| `FailedByOperator` | `Operator` | `FailAttestation` on an attester that passed or was waived. An attester that already failed keeps its own category and reason | Fails: `Failed by operator` | Follow the admin's reason |

A pass has no reason. It shows as status `Passed` (§5.2).

For `VerifierRejectedEvidence`, the text has the overall and device results, the details NRAS reports, and the result ID.

The category and reason also appear in `GetAttestation` and in the health alert message.

### 3.2 Checking the verifier result

The verifier (NRAS) returns one signed token (JWT) with the overall result and a result for each device. NICo checks:

| Check | Reason on failure (§3.1) |
| --- | --- |
| The signature and signing key, with the ES384 algorithm, whatever the token header names | `ResultSignatureInvalid` |
| The expiry and not-before time. The expiry is checked only when `validate_jwt_expiry` is on, its default | `ResultExpired` |
| The issuer, when `nras_issuer` is set in `nras::Config` | `ResultIssuerMismatch` |
| The response is a JWT whose claims can be read, including the expiry, and it has the requested device's result | `ResultMalformed` |
| When the overall and device results pass, the device result's nonce is the one NICo sent | `NonceMismatch` |

Each fails the attester at once. An error reaching the verifier or reading its signing keys is retried (§3.3).

### 3.3 Retry limits

Every step that calls the BMC or the verifier retries errors up to a limit, then fails the attester with `RedfishRetriesExhausted` or `VerifierRetriesExhausted`. Only verifier errors that may clear are retried: a timeout, a connection error, or an HTTP 5xx or 429. Any other HTTP 4xx fails at once with `VerifierRequestRejected`. For this, the NRAS client reports the HTTP status, which today it folds into text.

### 3.4 Unsupported firmware version

A `NotSupported` firmware version fails the attester with `FirmwareVersionUnavailable`. This lands after the standing waiver (§4.2), so an admin can waive machines whose BMC has no supported driver. Older versions recorded such an attester as `Passed`, with no evidence. Messages and `GetMachineAttestationState` show that pass as no result (`NoResult`), so the consumer attests again. Health alerts do not change.

## 4 Enforcement

### 4.1 Overview

Two things change how a failure is enforced: a standing waiver (§4.2), and SPDM being disabled (§4.3). Both change only the `attestation` health source. Alerts from other health sources still block allocation.

| Standing waiver | SPDM disabled (§4.3) | A failure blocks allocation | Alerts |
| --- | --- | --- | --- |
| None | No | Yes | `SpdmAttestationFailed` |
| Set | No | No | `SpdmAttestationFailed` without `PreventAllocations`, naming the waiver |
| None | Yes | No | None |

Every failure blocks allocation the same way, whatever its category. Stored results are never changed, except that a startup with SPDM off deletes them (§4.3).

### 4.2 Standing waiver

A standing waiver differs from `WaiveAttestation`, which waives the results of one job; the next job can fail again.

An admin sets a standing waiver on a machine, with a reason, and clears it later. It is not part of attestation profiles, because a profile covers a whole hardware class and a waiver covers one machine. It has no expiry, and it stays through profile changes. Disabling SPDM clears it (§4.3).

While it is set:

- attestation keeps running, and failure alerts stay, without `PreventAllocations`. Each failure alert message says who set the waiver, when, and why
- a failure does not stop the host in `ManagedHostState::Failed`, and a host already stopped there continues, once NICo can read the BMC inventory the profile needs

Clearing it restores `PreventAllocations` on current failures. It does not evict a tenant.

### 4.3 When SPDM is disabled

With SPDM off, the SPDM controller does not run. `TriggerMachineAttestation`, `WaiveAttestation`, `FailAttestation`, and standing waiver changes are refused.

At startup with SPDM off, NICo stores each machine's final event message (`SpdmDisabled`, §5.3), then deletes those machines' attestation results, finished or not, and all attestation history, and clears their standing waivers, scheduling decisions, and `attestation` health alerts. The final message carries each attester's last result and the scheduling decision, with no health alerts and no standing waiver.

A machine gets a final message if it has something to clear, or its last message is not `SpdmDisabled`. A later startup with SPDM off sends nothing.

At startup with SPDM on, each machine whose last message is `SpdmDisabled` gets an `SpdmEnabled` message, with status `NotAttested` and `not_attested_reason` `NoDecision`.

Both checks hold a database lock, so API replicas that start together do not both run them.

The checks run only at startup. During a rolling change of the SPDM setting, a replica still on the old setting can undo them. After every replica has the new setting, restart the API once more.

## 5 The event message

This section describes the current attestation event contract. Once [DSX Exchange PR #138](https://github.com/dsx-ai-factory/dsx-exchange/pull/138) merges, the versioned AsyncAPI contract (§8) is its authoritative form.

Each message carries the machine's full attestation state, with a typed status, what changed, and a revision. A consumer acts on the typed fields only. The failure text and alert messages are for people. `GetMachineAttestationState` returns the same fields (§7).

| Section | Covers | Fields |
| --- | --- | --- |
| §5.1 | What a message looks like | All fields |
| §5.2 | The machine's state | `status`, `not_attested_reason` |
| §5.3 | Why the message was sent | `what_changed` |
| §5.4 | One example for each status | |

### 5.1 The message

A machine's job finished: `HGX_IRoT_GPU_0` failed and `HGX_IRoT_GPU_1` passed. Revision numbers in the examples are arbitrary:

```json
{
  "machine_id": "fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag0l0",
  "machine_created_at": "2026-09-02T14:20:11Z",
  "revision": 42,
  "updated_at": "2026-11-23T18:05:10Z",
  "what_changed": { "kind": "JobFinished", "job_id": "0b7c6a52-3f4e-4c1e-9d2a-7a1f5e8c9b10" },
  "status": "Failed",
  "not_attested_reason": null,
  "standing_waiver": null,
  "scheduling_decision": {
    "outcome": "Scheduled",
    "hardware_class": "nvidia_dgx-h100",
    "used_any_fallback": false,
    "profile_version": "V7-T1760631000000000",
    "unsatisfied": null,
    "attester_override": null,
    "job_id": "0b7c6a52-3f4e-4c1e-9d2a-7a1f5e8c9b10"
  },
  "health_alerts": [
    {
      "id": "SpdmAttestationFailed",
      "target": "HGX_IRoT_GPU_0",
      "in_alert_since": "2026-11-23T18:03:52Z",
      "message": "NRAS verification failed for HGX_IRoT_GPU_0: ... (job 0b7c6a52-3f4e-4c1e-9d2a-7a1f5e8c9b10, category Evidence, reason VerifierRejectedEvidence)",
      "classifications": ["PreventAllocations"]
    }
  ],
  "attesters": [
    {
      "attester_id": "HGX_IRoT_GPU_0",
      "firmware_version": "96.00.5E.00.01",
      "result": {
        "job_id": "0b7c6a52-3f4e-4c1e-9d2a-7a1f5e8c9b10",
        "started_at": "2026-11-23T18:01:07Z",
        "completed_at": "2026-11-23T18:03:52Z",
        "outcome": {
          "Failed": {
            "category": "Evidence",
            "reason": "VerifierRejectedEvidence",
            "text": "NRAS verification failed for HGX_IRoT_GPU_0: ...",
            "text_truncated": false
          }
        },
        "operator_request": null
      },
      "unfinished_job": null
    },
    {
      "attester_id": "HGX_IRoT_GPU_1",
      "firmware_version": "96.00.5E.00.01",
      "result": {
        "job_id": "0b7c6a52-3f4e-4c1e-9d2a-7a1f5e8c9b10",
        "started_at": "2026-11-23T18:01:07Z",
        "completed_at": "2026-11-23T18:05:10Z",
        "outcome": "Passed",
        "operator_request": null
      },
      "unfinished_job": null
    }
  ]
}
```

| Field | Meaning |
| --- | --- |
| `machine_id` | A host or a DPU |
| `machine_created_at` | When NICo created the machine's record. A machine that is removed and found again gets a new value, and its revision starts over |
| `revision` | Goes up by one with each change for the machine (§7) |
| `updated_at` | When NICo built the message |
| `what_changed` | The change behind the message, with its job ID when it is about a job (§5.3) |
| `status`, `not_attested_reason` | §5.2 |
| `standing_waiver` | Who set it, when, and why. `null` if none |
| `scheduling_decision` | The stored decision ([attestation health alerts](attestation-health-alerts.md) §5.4). `null` if none |
| `health_alerts` | The machine's `attestation` health alerts |
| `attesters` | One entry for each selected attester. An attester that leaves the selection is left out of the next message |
| `attesters[].result` | The attester's newest result that counts: its job, start and finish times, `outcome`, and the operator's waive or fail request on that job. `null` if none |
| `attesters[].result.outcome` | `"Passed"`, `"Waived"`, or `{"Failed": {...}}` with the failure's `category`, `reason` (`null` when unknown), `text`, and `text_truncated` (§7) |
| `attesters[].unfinished_job` | A newer job that has not finished this attester, and its start time. `null` if none |

**Left out:** the BMC address and credentials, the nonce, certificates, evidence, and the raw verifier response.

### 5.2 Status

The status covers the selected attesters. The first rule that matches wins:

| # | Status | When |
| --- | --- | --- |
| 1 | `SpdmDisabled` | SPDM is off (§4.3), and the machine was not removed |
| 2 | `InProgress` | A selected attester has an unfinished job |
| 3 | `Failed` | A selected attester failed, and no standing waiver is set. Each failure's category and reason are in its attester entry |
| 4 | `Waived` | A selected attester failed and a standing waiver is set, or a selected attester's result is waived by a job waiver |
| 5 | `NotAttested` | One of the cases below |
| 6 | `Passed` | The verifier passed every selected attester |

For `NotAttested`, `not_attested_reason` names the first case that matches. For every other status, it is `null`:

| `not_attested_reason` | When |
| --- | --- |
| `MachineRemoved` | The machine was removed |
| `NoDecision` | The machine has no scheduling decision |
| `NoProfile` | The latest decision found no profile for the machine's hardware class, and no `any` profile |
| `ClassNotRecorded` | The latest decision found no hardware class for the machine's BMC, and no `any` profile |
| `AttestationDisabled` | The profile's mode is `NONE` |
| `NoAttestersFound` | The BMC reported no attesters to attest |
| `PolicyMatchedNothing` | The profile's requirements matched no attester, so nothing was attested |
| `PartiallySatisfied` | Some attesters were attested, but a profile requirement matched no attester |
| `NoResult` | A selected attester has no result, or only a pass without evidence (§3.4) |

`NoProfile` to `PartiallySatisfied` are the outcome of the latest scheduling decision. If the machine's current profile now selects no attester, for example because the profile was deleted, `NoProfile` to `PolicyMatchedNothing` say why instead. A profile change records no message. After one, attest again (§6.4) before relying on `Passed`. `not_attested_reason` can gain values. Treat an unknown value like `NoResult`: the machine is not attested, so keep any quarantine.

`NotAttested` and `SpdmDisabled` are new status values. Existing APIs never return them. Allocation follows the health alerts (§4), not the status.

### 5.3 What changed

Each message is sent because something changed for the machine. `what_changed` (§5.1) names that change. `status` (§5.2) is the machine's state after it. NICo sends a message when a job starts and when it finishes, not each time an attester finishes.

| What changed | When |
| --- | --- |
| `JobStarted` | Scheduling creates a job, from the machine's lifecycle or `TriggerMachineAttestation` |
| `NotScheduled` | Scheduling creates no job. `scheduling_decision.outcome` says why, such as `NoProfile`. Not sent for an attester-override that matches nothing |
| `JobFinished` | Every attester in the job has finished |
| `JobWaived` | `WaiveAttestation` waives a job. For an unfinished job, sent when the job ends, instead of `JobFinished` |
| `OperatorFailed` | `FailAttestation` fails a job. For an unfinished job, sent when the job ends, instead of `JobFinished` |
| `StandingWaiverSet`, `StandingWaiverCleared` | An admin sets or clears a standing waiver (§4.2). Clearing a machine without one sends nothing |
| `SpdmDisabled` | A startup with SPDM off clears the machine's results, standing waiver, scheduling decision, or `attestation` health alerts, or the machine's last message is not `SpdmDisabled` (§4.3). If this clears a standing waiver, no separate `StandingWaiverCleared` is sent |
| `SpdmEnabled` | A startup with SPDM on, for a machine whose last message is `SpdmDisabled` (§4.3) |
| `MachineRemoved` | `AdminForceDeleteMachine` removes the machine |

A `MachineRemoved` message is the machine's last: it has the next revision, no other state, and status `NotAttested` with `not_attested_reason` `MachineRemoved`.

### 5.4 Examples

One example for each status. `Failed` is in §5.1. The short examples show only the fields that differ from the §5.1 message.

**`InProgress`.** After the failure in §5.1, the consumer attests the machine again. The new job has not finished, so each attester keeps its last result and shows the new job as unfinished. The failure still blocks allocation:

```json
{
  "revision": 43,
  "what_changed": { "kind": "JobStarted", "job_id": "3e9d41c7-8a52-4b0f-a6c3-2f7e1d9b5a84" },
  "status": "InProgress",
  "scheduling_decision": {
    "outcome": "Scheduled",
    "hardware_class": "nvidia_dgx-h100",
    "used_any_fallback": false,
    "profile_version": "V7-T1760631000000000",
    "unsatisfied": null,
    "attester_override": null,
    "job_id": "3e9d41c7-8a52-4b0f-a6c3-2f7e1d9b5a84"
  },
  "attesters": [
    {
      "attester_id": "HGX_IRoT_GPU_0",
      "firmware_version": "96.00.5E.00.01",
      "result": {
        "job_id": "0b7c6a52-3f4e-4c1e-9d2a-7a1f5e8c9b10",
        "started_at": "2026-11-23T18:01:07Z",
        "completed_at": "2026-11-23T18:03:52Z",
        "outcome": {
          "Failed": {
            "category": "Evidence",
            "reason": "VerifierRejectedEvidence",
            "text": "NRAS verification failed for HGX_IRoT_GPU_0: ...",
            "text_truncated": false
          }
        },
        "operator_request": null
      },
      "unfinished_job": { "job_id": "3e9d41c7-8a52-4b0f-a6c3-2f7e1d9b5a84", "started_at": "2026-11-24T09:10:02Z" }
    },
    {
      "attester_id": "HGX_IRoT_GPU_1",
      "firmware_version": "96.00.5E.00.01",
      "result": {
        "job_id": "0b7c6a52-3f4e-4c1e-9d2a-7a1f5e8c9b10",
        "started_at": "2026-11-23T18:01:07Z",
        "completed_at": "2026-11-23T18:05:10Z",
        "outcome": "Passed",
        "operator_request": null
      },
      "unfinished_job": { "job_id": "3e9d41c7-8a52-4b0f-a6c3-2f7e1d9b5a84", "started_at": "2026-11-24T09:10:02Z" }
    }
  ]
}
```

**`Passed`.** The new job passed both attesters:

```json
{
  "machine_id": "fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag0l0",
  "machine_created_at": "2026-09-02T14:20:11Z",
  "revision": 44,
  "updated_at": "2026-11-24T09:12:40Z",
  "what_changed": { "kind": "JobFinished", "job_id": "3e9d41c7-8a52-4b0f-a6c3-2f7e1d9b5a84" },
  "status": "Passed",
  "not_attested_reason": null,
  "standing_waiver": null,
  "scheduling_decision": {
    "outcome": "Scheduled",
    "hardware_class": "nvidia_dgx-h100",
    "used_any_fallback": false,
    "profile_version": "V7-T1760631000000000",
    "unsatisfied": null,
    "attester_override": null,
    "job_id": "3e9d41c7-8a52-4b0f-a6c3-2f7e1d9b5a84"
  },
  "health_alerts": [],
  "attesters": [
    {
      "attester_id": "HGX_IRoT_GPU_0",
      "firmware_version": "96.00.61.00.01",
      "result": {
        "job_id": "3e9d41c7-8a52-4b0f-a6c3-2f7e1d9b5a84",
        "started_at": "2026-11-24T09:10:02Z",
        "completed_at": "2026-11-24T09:12:40Z",
        "outcome": "Passed",
        "operator_request": null
      },
      "unfinished_job": null
    },
    {
      "attester_id": "HGX_IRoT_GPU_1",
      "firmware_version": "96.00.61.00.01",
      "result": {
        "job_id": "3e9d41c7-8a52-4b0f-a6c3-2f7e1d9b5a84",
        "started_at": "2026-11-24T09:10:02Z",
        "completed_at": "2026-11-24T09:12:31Z",
        "outcome": "Passed",
        "operator_request": null
      },
      "unfinished_job": null
    }
  ]
}
```

**`Waived` by a standing waiver.** After the failure in §5.1, an admin sets a standing waiver instead of attesting again. The failure stays visible, but no longer blocks allocation:

```json
{
  "revision": 43,
  "what_changed": { "kind": "StandingWaiverSet" },
  "status": "Waived",
  "standing_waiver": {
    "set_by": "admin@example.com",
    "set_at": "2026-11-23T19:30:00Z",
    "reason": "Known GPU firmware issue, update scheduled"
  },
  "health_alerts": [
    {
      "id": "SpdmAttestationFailed",
      "target": "HGX_IRoT_GPU_0",
      "in_alert_since": "2026-11-23T18:03:52Z",
      "message": "NRAS verification failed for HGX_IRoT_GPU_0: ... (job 0b7c6a52-3f4e-4c1e-9d2a-7a1f5e8c9b10, category Evidence, reason VerifierRejectedEvidence). Waived by admin@example.com at 2026-11-23T19:30:00Z: Known GPU firmware issue, update scheduled",
      "classifications": []
    }
  ]
}
```

**`Waived` by a job waiver.** After the failure in §5.1, an admin calls `WaiveAttestation` on the job. The job's results become `Waived`, and its failure alert is cleared:

```json
{
  "revision": 43,
  "what_changed": { "kind": "JobWaived", "job_id": "0b7c6a52-3f4e-4c1e-9d2a-7a1f5e8c9b10" },
  "status": "Waived",
  "health_alerts": [],
  "attesters": [
    {
      "attester_id": "HGX_IRoT_GPU_0",
      "firmware_version": "96.00.5E.00.01",
      "result": {
        "job_id": "0b7c6a52-3f4e-4c1e-9d2a-7a1f5e8c9b10",
        "started_at": "2026-11-23T18:01:07Z",
        "completed_at": "2026-11-23T18:03:52Z",
        "outcome": "Waived",
        "operator_request": "waive"
      },
      "unfinished_job": null
    },
    {
      "attester_id": "HGX_IRoT_GPU_1",
      "firmware_version": "96.00.5E.00.01",
      "result": {
        "job_id": "0b7c6a52-3f4e-4c1e-9d2a-7a1f5e8c9b10",
        "started_at": "2026-11-23T18:01:07Z",
        "completed_at": "2026-11-23T18:05:10Z",
        "outcome": "Waived",
        "operator_request": "waive"
      },
      "unfinished_job": null
    }
  ]
}
```

**`NotAttested`.** The machine from [attestation health alerts](attestation-health-alerts.md) §5.4, whose profile requires `HGX_ERoT_GPU_7`, which the BMC did not report. The attesters that matched were scheduled and passed:

```json
{
  "machine_id": "fm100htq3o0sd5n2kbeh2le4ckfoqpvh94ajd0mlt2gbaskqv8kh7p6mjgg",
  "machine_created_at": "2026-11-10T17:52:30Z",
  "revision": 7,
  "updated_at": "2026-11-10T18:15:02Z",
  "what_changed": { "kind": "JobFinished", "job_id": "7c3f1f0e-1d2a-4f7b-9a21-0b5e3c8d41a6" },
  "status": "NotAttested",
  "not_attested_reason": "PartiallySatisfied",
  "standing_waiver": null,
  "scheduling_decision": {
    "outcome": "PartiallySatisfied",
    "hardware_class": "nvidia_dgx-h100",
    "used_any_fallback": false,
    "profile_version": "V7-T1760631000000000",
    "unsatisfied": { "allowlist_patterns": [{ "exact": "HGX_ERoT_GPU_7" }] },
    "attester_override": null,
    "job_id": "7c3f1f0e-1d2a-4f7b-9a21-0b5e3c8d41a6"
  },
  "health_alerts": [
    {
      "id": "AttestationPolicyUnsatisfied",
      "target": "nvidia_dgx-h100",
      "in_alert_since": "2026-11-10T18:08:46.715149530Z",
      "message": "Attesting less than requested: attestation profile 'nvidia_dgx-h100' version V7-T1760631000000000 requires attesters matching 'HGX_ERoT_GPU_7', which the BMC did not report (job 7c3f1f0e-1d2a-4f7b-9a21-0b5e3c8d41a6).",
      "classifications": []
    }
  ],
  "attesters": [
    {
      "attester_id": "HGX_ERoT_GPU_6",
      "firmware_version": "96.00.61.00.01",
      "result": {
        "job_id": "7c3f1f0e-1d2a-4f7b-9a21-0b5e3c8d41a6",
        "started_at": "2026-11-10T18:08:46Z",
        "completed_at": "2026-11-10T18:15:02Z",
        "outcome": "Passed",
        "operator_request": null
      },
      "unfinished_job": null
    }
  ]
}
```

**`SpdmDisabled`.** After the failure in §5.1, NICo starts with SPDM off (§4.3). The message keeps the attesters' last results and the scheduling decision, with no health alerts:

```json
{
  "revision": 43,
  "what_changed": { "kind": "SpdmDisabled" },
  "status": "SpdmDisabled",
  "health_alerts": []
}
```

**`NotAttested` after a removal.** An admin removes the machine (§5.3):

```json
{
  "machine_id": "fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag0l0",
  "machine_created_at": "2026-09-02T14:20:11Z",
  "revision": 45,
  "updated_at": "2026-11-25T08:00:00Z",
  "what_changed": { "kind": "MachineRemoved" },
  "status": "NotAttested",
  "not_attested_reason": "MachineRemoved",
  "standing_waiver": null,
  "scheduling_decision": null,
  "health_alerts": [],
  "attesters": []
}
```

## 6 Acting on events

A consumer acts on the current state, not only on the change, so a repeated or merged message is safe.

### 6.1 Status and action

Only `Passed` releases a quarantine:

| Status | `not_attested_reason` | Typical consumer action |
| --- | --- | --- |
| `Failed` | `null` | For each failed attester, use the action for its reason in §3.1. For a reason the consumer does not know, act on the category. For category `Unknown`, read the failure text |
| `InProgress` | `null` | Wait for the job, and keep any quarantine. An earlier failure still blocks allocation |
| `Waived` | `null` | Keep it away from work that requires a pass. Record it for audit, with the standing waiver or the job's operator request |
| `SpdmDisabled` | `null` | Wait. Once SPDM is on, read `GetMachineAttestationState` and act on its status. A machine with no stored message gets no new message |
| `NotAttested` | `MachineRemoved` | Drop the machine |
| `NotAttested` | `NoResult` | Attest again (§6.4) |
| `NotAttested` | `NoAttestersFound` | Check the hardware and BMC, then attest again |
| `NotAttested` | `PolicyMatchedNothing`, `PartiallySatisfied` | Fix the profile or the hardware, then attest again |
| `NotAttested` | `NoProfile`, `ClassNotRecorded` | Add a profile if the machine must be attested |
| `NotAttested` | `NoDecision` | Attest it (§6.4) if the work requires a pass |
| `NotAttested` | `AttestationDisabled` | None, unless the work requires a pass |
| `Passed` | `null` | Release any quarantine, and allocate. When the scheduling decision has `attester_override` set, the pass covers only those attesters; if the work needs every attester the profile selects, attest again without an override before releasing |

### 6.2 Quarantine and release

A host about to be assigned to a tenant reaches `ManagedHostState::PreAssignedMeasuring`. Its profile selects `HGX_IRoT_GPU_0` and `HGX_IRoT_GPU_1`:

| Revision | What changed | Status |
| --- | --- | --- |
| 41 | `JobStarted` | `InProgress` |
| 42 | `JobFinished` | `Failed`, with `HGX_IRoT_GPU_0` failed in category `Evidence` |

At revision 42 the consumer quarantines the host in its records; NICo already blocked allocation when `HGX_IRoT_GPU_0` failed. The host stops in `ManagedHostState::Failed`. After the fix, the consumer attests again (§6.4):

| Revision | What changed | Status |
| --- | --- | --- |
| 43 | `JobStarted` | `InProgress` |
| 44 | `JobFinished` | `Passed` |

The consumer keeps the quarantine while the status is `InProgress`, and releases the host at revision 44.

### 6.3 Verifier outage

Many machines fail at once, with failures in category `Verifier`. The consumer does not quarantine them. It raises an alert for the verifier, and attests the machines again once the verifier is back (§6.4). Until the retry limits (§3.3) are in place, NICo retries verifier errors with no limit, so a verifier outage shows as `InProgress` instead (§6.5).

### 6.4 Attesting again, or periodically

A consumer can attest a machine at any time, in any machine state:

1. Call `TriggerMachineAttestation` and keep the job ID. A response without a job ID scheduled nothing; its outcome says why. With SPDM off, the call is refused.
2. Wait for the `JobFinished` message with that job ID, or `OperatorFailed` or `JobWaived` if an admin ended the job. Close changes can go out as one message (§7), so also accept any message whose scheduling decision names that job and whose status is not `InProgress`. Stop waiting on `SpdmDisabled` or `MachineRemoved`.
3. If a later message shows a different job in the scheduling decision, a newer job replaced yours, from another trigger or the machine's lifecycle. Follow the newer job. A newer decision with no job, `NotScheduled`, also ends the wait. `GetAttestation` returns the old job's result by its ID.
4. Act on the status.

### 6.5 `InProgress` for too long

A job with many attesters can still take minutes. If no `JobFinished`, `JobWaived`, or `OperatorFailed` arrives well past the normal time, measured from the job's start time:

1. Read `GetMachineAttestationState`, in case a message was lost.
2. If it is still `InProgress`, tell the team that runs NICo: the SPDM controller may be down or stuck. The machine is not at fault, so do not quarantine it.
3. If the SPDM controller is running, an admin can end the job with `FailAttestation` or `WaiveAttestation`.

## 7 Delivery

**Topic.** `{prefix}/{machineId}/attestation`, next to the managed-host topic `{prefix}/{machineId}/state`. `{prefix}` defaults to `NICO/v1/machine`.

**Publishing.** At each change in §5.3, NICo builds the message and stores it as the machine's last message, in the same transaction as the health alerts. Last messages live in their own table, keyed by machine ID and machine created at, so a removed machine's `MachineRemoved` message outlives its `machines` row. A publisher loop runs every few seconds on one API replica, under a work lock. It sends each last message newer than the one it last published, then records the published revision. While a job runs, the health alerts update after each attester, so they can be newer than the last message.

**Loss and repeats.** A message can be lost or sent twice, and close changes can go out as one message, so revisions can skip. On the managed-host republish interval, NICo sends each machine's last message again. `MachineRemoved` is not republished; its row is deleted once it is published.

**Size.** When publishing, failure texts, alert messages, and the standing waiver reason are cut to a fixed length. Cut text ends with `[truncated]`. `text_truncated` is set on a cut failure text. The full texts are in `GetMachineAttestationState`; failure texts are also in `GetAttestation`. If a message is still larger than the MQTT client's packet limit, NICo drops it with a log.

**Reading it back.** `GetMachineAttestationState` returns the machine's last message, from the database only. A machine with no message yet returns its state built from what is stored, with revision 0 and no `updated_at` or `what_changed`. An unknown machine returns `NotFound`. A consumer reads it at startup, and from time to time to catch up on lost messages.

**Order.** A consumer keeps the state with the newest machine created at, then the highest revision, and ignores older messages:

| Case | What the consumer does |
| --- | --- |
| Starts | Subscribes first, then reads the API for each machine it tracks, then applies only messages newer than what the API returned |
| Missed a message, or sees a revision gap | Applies the next message; it holds the full state |
| Older or repeated message | Ignores it |
| `MachineRemoved`, or `NotFound` from the API | Drops the machine. After `MachineRemoved`, keeps its machine created at and revision, to ignore older messages for it |
| Newer machine created at, with the revision starting over | Replaces what it held |

## 8 Contract and publishing

The topic and payload are added to the AsyncAPI contract (`schemas/asyncapi/nico/nico.yaml` in DSX Exchange) by [DSX Exchange PR #138](https://github.com/dsx-ai-factory/dsx-exchange/pull/138), with a version, updated together with the code. Until it merges, §5 to §7 describe the payload. NICo publishes whenever the event bus (`DsxExchangeEventBusConfig`) is on, with SPDM on or off.

## 9 Implementation

Failure handling comes first. Events build on it.

| # | Change | Crate | Depends on |
| --- | --- | --- | --- |
| 1 | Failure category and reason, and the verifier result checks (§3.2) | `api-model`, `nras`, `spdm-controller`, `api-db` migration, `rpc`, `api-core` | |
| 2 | Retry limits, and the HTTP status from the NRAS client. Covered by the planned NRAS client and retry rules work | `nras`, `spdm-controller` | 1 |
| 3 | Standing waiver: column on `machines`, set and clear RPCs, CLI, the waiver in failure alert messages, state machine effects, and a gauge | `api-db` migration, `api-db`, `api-model`, `rpc`, `api-core`, `admin-cli`, `machine-controller`, REST proto copy | |
| 4 | SPDM disabled: the startup check, which deletes the results and clears the standing waivers, scheduling decisions, and `attestation` health alerts | `api-db`, `api-core` | 3 |
| 5 | Fail an unsupported firmware version | `spdm-controller` | 1, 3 |
| 6 | Message model and status rules: add `NotAttested` and `SpdmDisabled` to `SpdmAttestationStatus`, and reuse `SpdmSchedulingOutcome` | `api-model`, `rpc`, REST proto copy | 1 |
| 7 | The table of last messages, and build and store the message at each change in §5.3 | `api-db` migration, `api-db`, `machine-controller`, `spdm-controller`, `api-core` | 6 |
| 8 | `GetMachineAttestationState` RPC | `api-db`, `rpc`, `api-core`, REST proto copy | 7 |
| 9 | Topic and payload in the AsyncAPI contract | External AsyncAPI repository | |
| 10 | Publisher loop: published revision, republish, and size limits | `api-db` migration, `api-db`, `api-core`, `mqtt-common`, `mqttea`, `utils` | 7, 9 |
| 11 | Public guide for consumers, from §5 to §7, registered in `docs/index.yml` | `docs` | 10 |

- In step 3, the lifecycle's SPDM poll and failed-recovery handlers treat a failure under a standing waiver as `Waived`.
- Step 4 also refuses `WaiveAttestation` and `FailAttestation` while SPDM is off, which they allowed before, and updates [attestation health alerts](attestation-health-alerts.md) to match.
- Step 7 covers the points steps 3 and 4 add: setting or clearing a standing waiver, the startup check with SPDM off, which builds the final message before deleting the results, and the `SpdmEnabled` message at startup with SPDM on.
- Step 10 needs no hooks at the change points: they only store the message. It reuses the event bus MQTT client, the work lock, the managed-host republish settings, and the publish counter with two new `PublishComponent` values. It adds no settings.

### 9.1 Remaining work

Steps 1 to 10 are in [PR #10145](https://github.com/dsx-ai-factory/infra-controller/pull/10145), and step 9 in [DSX Exchange PR #138](https://github.com/dsx-ai-factory/dsx-exchange/pull/138), except:

- **Step 2, retry limits.** Not started. BMC and verifier errors are retried with no limit, except in `TriggerEvidenceCollection`, a `PollEvidenceCollection` task that runs too long, and `WaitForTaskCancellation`. No code sets `VerifierRetriesExhausted` or `VerifierRequestRejected`. A retry count for `NrasVerification` changes its stored form, so stored rows need a compatibility path.
- **Expiry check always on, from step 1.** `validate_jwt_expiry` stays. Removing it needs the NRAS client owner's agreement. Existing configs must keep loading: accept the field, ignore it, and log a warning when it is `false`.
- **Step 11, the consumer guide.** Not started.
- **The default `nras_issuer`** (§11).
- **`FirmwareVersionUnavailable`.** Confirm with the owners of [#9964](https://github.com/dsx-ai-factory/infra-controller/pull/9964) that failing the attester, rather than recording `Passed`, is intended.

## 10 Not in this design

- Overriding a verifier verdict through appraisal policy
- More than one scheduling decision per machine
- Replacing `Failed` with a Wait substate
- Keeping attestation results across a startup with SPDM off, for audit

## 11 Open questions

- **NRAS issuer.** Which value sites set in `nras_issuer`. Unset, the issuer is not checked.
- **NRAS errors.** Which NRAS errors mean rejected evidence rather than a bad request. The NRAS client work (§9 step 2) maps them to reasons. Until it lands, every NRAS HTTP error is retried.
