# Protocol Documentation

<a name="top"></a>

## Table of Contents

- [flow.proto](#flow-proto)
  - [ACPowerCycleRackRequest](#v1-ACPowerCycleRackRequest)
  - [AddComponentRequest](#v1-AddComponentRequest)
  - [AddComponentResponse](#v1-AddComponentResponse)
  - [AddTaskScheduleScopeRequest](#v1-AddTaskScheduleScopeRequest)
  - [AddTaskScheduleScopeResponse](#v1-AddTaskScheduleScopeResponse)
  - [AdvanceOperationRunPhaseRequest](#v1-AdvanceOperationRunPhaseRequest)
  - [AssociateRuleWithRackRequest](#v1-AssociateRuleWithRackRequest)
  - [AttachRacksToNVLDomainRequest](#v1-AttachRacksToNVLDomainRequest)
  - [BMCInfo](#v1-BMCInfo)
  - [BringUpRackRequest](#v1-BringUpRackRequest)
  - [BuildInfo](#v1-BuildInfo)
  - [CancelOperationRunRequest](#v1-CancelOperationRunRequest)
  - [CancelTaskRequest](#v1-CancelTaskRequest)
  - [CancelTaskResponse](#v1-CancelTaskResponse)
  - [CheckScheduleConflictsRequest](#v1-CheckScheduleConflictsRequest)
  - [CheckScheduleConflictsResponse](#v1-CheckScheduleConflictsResponse)
  - [Component](#v1-Component)
  - [ComponentDiff](#v1-ComponentDiff)
  - [ComponentFilter](#v1-ComponentFilter)
  - [ComponentOperationStatus](#v1-ComponentOperationStatus)
  - [ComponentTarget](#v1-ComponentTarget)
  - [ComponentTargets](#v1-ComponentTargets)
  - [ComponentTypes](#v1-ComponentTypes)
  - [ComponentsByType](#v1-ComponentsByType)
  - [ComponentsForType](#v1-ComponentsForType)
  - [CountOperationRunPhases](#v1-CountOperationRunPhases)
  - [CreateEventRuleBindingRequest](#v1-CreateEventRuleBindingRequest)
  - [CreateEventRuleRequest](#v1-CreateEventRuleRequest)
  - [CreateExpectedRackRequest](#v1-CreateExpectedRackRequest)
  - [CreateExpectedRackResponse](#v1-CreateExpectedRackResponse)
  - [CreateNVLDomainRequest](#v1-CreateNVLDomainRequest)
  - [CreateNVLDomainResponse](#v1-CreateNVLDomainResponse)
  - [CreateOperationRuleRequest](#v1-CreateOperationRuleRequest)
  - [CreateOperationRuleResponse](#v1-CreateOperationRuleResponse)
  - [CreateOperationRunRequest](#v1-CreateOperationRunRequest)
  - [CreateOperationRunResponse](#v1-CreateOperationRunResponse)
  - [CreateTaskScheduleRequest](#v1-CreateTaskScheduleRequest)
  - [DecommissionRackRequest](#v1-DecommissionRackRequest)
  - [DeleteComponentRequest](#v1-DeleteComponentRequest)
  - [DeleteComponentResponse](#v1-DeleteComponentResponse)
  - [DeleteEventRuleBindingRequest](#v1-DeleteEventRuleBindingRequest)
  - [DeleteEventRuleRequest](#v1-DeleteEventRuleRequest)
  - [DeleteNVLinkDomainRequest](#v1-DeleteNVLinkDomainRequest)
  - [DeleteOperationRuleRequest](#v1-DeleteOperationRuleRequest)
  - [DeleteRackRequest](#v1-DeleteRackRequest)
  - [DeleteRackResponse](#v1-DeleteRackResponse)
  - [DeleteTaskScheduleRequest](#v1-DeleteTaskScheduleRequest)
  - [DetachRacksFromNVLDomainRequest](#v1-DetachRacksFromNVLDomainRequest)
  - [DeviceCredentialOverrides](#v1-DeviceCredentialOverrides)
  - [DeviceInfo](#v1-DeviceInfo)
  - [DeviceLogin](#v1-DeviceLogin)
  - [DeviceSerialInfo](#v1-DeviceSerialInfo)
  - [DisableEventRuleRequest](#v1-DisableEventRuleRequest)
  - [DisassociateRuleFromRackRequest](#v1-DisassociateRuleFromRackRequest)
  - [EnableEventRuleRequest](#v1-EnableEventRuleRequest)
  - [EqualOperationRunPhases](#v1-EqualOperationRunPhases)
  - [EventHandling](#v1-EventHandling)
  - [EventHandlingFilter](#v1-EventHandlingFilter)
  - [EventHandlingSourceFilter](#v1-EventHandlingSourceFilter)
  - [EventHandlingTask](#v1-EventHandlingTask)
  - [EventRule](#v1-EventRule)
  - [EventRuleAction](#v1-EventRuleAction)
  - [EventRuleActionCondition](#v1-EventRuleActionCondition)
  - [EventRuleActionsUpdate](#v1-EventRuleActionsUpdate)
  - [EventRuleBinding](#v1-EventRuleBinding)
  - [EventRuleMetadataUpdate](#v1-EventRuleMetadataUpdate)
  - [EventRuleNoopAction](#v1-EventRuleNoopAction)
  - [EventRulePolicy](#v1-EventRulePolicy)
  - [EventRuleScope](#v1-EventRuleScope)
  - [EventRuleSendAlertAction](#v1-EventRuleSendAlertAction)
  - [EventRuleSubmitTaskAction](#v1-EventRuleSubmitTaskAction)
  - [EventTaskFilter](#v1-EventTaskFilter)
  - [ExternalRef](#v1-ExternalRef)
  - [FactoryResetSwitchesRequest](#v1-FactoryResetSwitchesRequest)
  - [FieldDiff](#v1-FieldDiff)
  - [Filter](#v1-Filter)
  - [FirmwareActionDetails](#v1-FirmwareActionDetails)
  - [FirmwareActualDetails](#v1-FirmwareActualDetails)
  - [FirmwareAuthenticationData](#v1-FirmwareAuthenticationData)
  - [FirmwareControlTaskOperation](#v1-FirmwareControlTaskOperation)
  - [FirmwareDesiredDetails](#v1-FirmwareDesiredDetails)
  - [FirmwareOperations](#v1-FirmwareOperations)
  - [FirmwareRequestedTargets](#v1-FirmwareRequestedTargets)
  - [FirmwareTargetForType](#v1-FirmwareTargetForType)
  - [FirmwareTargetMetadata](#v1-FirmwareTargetMetadata)
  - [FirmwareTargetsByType](#v1-FirmwareTargetsByType)
  - [FirmwareTaskDetails](#v1-FirmwareTaskDetails)
  - [FirmwareTaskDetailsList](#v1-FirmwareTaskDetailsList)
  - [FirmwareTaskExternalTargets](#v1-FirmwareTaskExternalTargets)
  - [FirmwareTaskReferenceList](#v1-FirmwareTaskReferenceList)
  - [FirmwareTaskWaitingContext](#v1-FirmwareTaskWaitingContext)
  - [GetComponentInfoByIDRequest](#v1-GetComponentInfoByIDRequest)
  - [GetComponentInfoBySerialRequest](#v1-GetComponentInfoBySerialRequest)
  - [GetComponentInfoResponse](#v1-GetComponentInfoResponse)
  - [GetComponentsRequest](#v1-GetComponentsRequest)
  - [GetComponentsResponse](#v1-GetComponentsResponse)
  - [GetEffectiveEventRuleRequest](#v1-GetEffectiveEventRuleRequest)
  - [GetEventRuleBindingRequest](#v1-GetEventRuleBindingRequest)
  - [GetEventRuleRequest](#v1-GetEventRuleRequest)
  - [GetListOfNVLDomainsRequest](#v1-GetListOfNVLDomainsRequest)
  - [GetListOfNVLDomainsResponse](#v1-GetListOfNVLDomainsResponse)
  - [GetListOfNVLinkDomainsRequest](#v1-GetListOfNVLinkDomainsRequest)
  - [GetListOfNVLinkDomainsResponse](#v1-GetListOfNVLinkDomainsResponse)
  - [GetListOfRacksRequest](#v1-GetListOfRacksRequest)
  - [GetListOfRacksResponse](#v1-GetListOfRacksResponse)
  - [GetNVLinkDomainRequest](#v1-GetNVLinkDomainRequest)
  - [GetNVLinkDomainResponse](#v1-GetNVLinkDomainResponse)
  - [GetOperationRuleRequest](#v1-GetOperationRuleRequest)
  - [GetOperationRunRequest](#v1-GetOperationRunRequest)
  - [GetOperationRunResponse](#v1-GetOperationRunResponse)
  - [GetRackFirmwareDetailsRequest](#v1-GetRackFirmwareDetailsRequest)
  - [GetRackFirmwareDetailsResponse](#v1-GetRackFirmwareDetailsResponse)
  - [GetRackInfoByIDRequest](#v1-GetRackInfoByIDRequest)
  - [GetRackInfoBySerialRequest](#v1-GetRackInfoBySerialRequest)
  - [GetRackInfoResponse](#v1-GetRackInfoResponse)
  - [GetRackPowerDetailsRequest](#v1-GetRackPowerDetailsRequest)
  - [GetRackPowerDetailsResponse](#v1-GetRackPowerDetailsResponse)
  - [GetRackRuleAssociationRequest](#v1-GetRackRuleAssociationRequest)
  - [GetRackRuleAssociationResponse](#v1-GetRackRuleAssociationResponse)
  - [GetRacksForNVLDomainRequest](#v1-GetRacksForNVLDomainRequest)
  - [GetRacksForNVLDomainResponse](#v1-GetRacksForNVLDomainResponse)
  - [GetTaskScheduleRequest](#v1-GetTaskScheduleRequest)
  - [GetTasksByIDsRequest](#v1-GetTasksByIDsRequest)
  - [GetTasksByIDsResponse](#v1-GetTasksByIDsResponse)
  - [GetTrayFirmwareDetailsRequest](#v1-GetTrayFirmwareDetailsRequest)
  - [GetTrayFirmwareDetailsResponse](#v1-GetTrayFirmwareDetailsResponse)
  - [GetTrayPowerDetailsRequest](#v1-GetTrayPowerDetailsRequest)
  - [GetTrayPowerDetailsResponse](#v1-GetTrayPowerDetailsResponse)
  - [HealthProbeAlert](#v1-HealthProbeAlert)
  - [HealthProbeSuccess](#v1-HealthProbeSuccess)
  - [HealthReport](#v1-HealthReport)
  - [Identifier](#v1-Identifier)
  - [IngestRackRequest](#v1-IngestRackRequest)
  - [ListEventHandlingsRequest](#v1-ListEventHandlingsRequest)
  - [ListEventHandlingsResponse](#v1-ListEventHandlingsResponse)
  - [ListEventRuleBindingsRequest](#v1-ListEventRuleBindingsRequest)
  - [ListEventRuleBindingsResponse](#v1-ListEventRuleBindingsResponse)
  - [ListEventRulesRequest](#v1-ListEventRulesRequest)
  - [ListEventRulesResponse](#v1-ListEventRulesResponse)
  - [ListOperationRulesRequest](#v1-ListOperationRulesRequest)
  - [ListOperationRulesResponse](#v1-ListOperationRulesResponse)
  - [ListOperationRunTargetsRequest](#v1-ListOperationRunTargetsRequest)
  - [ListOperationRunTargetsResponse](#v1-ListOperationRunTargetsResponse)
  - [ListOperationRunsRequest](#v1-ListOperationRunsRequest)
  - [ListOperationRunsResponse](#v1-ListOperationRunsResponse)
  - [ListRackRuleAssociationsRequest](#v1-ListRackRuleAssociationsRequest)
  - [ListRackRuleAssociationsResponse](#v1-ListRackRuleAssociationsResponse)
  - [ListTaskScheduleScopesRequest](#v1-ListTaskScheduleScopesRequest)
  - [ListTaskScheduleScopesResponse](#v1-ListTaskScheduleScopesResponse)
  - [ListTaskSchedulesRequest](#v1-ListTaskSchedulesRequest)
  - [ListTaskSchedulesResponse](#v1-ListTaskSchedulesResponse)
  - [ListTasksRequest](#v1-ListTasksRequest)
  - [ListTasksResponse](#v1-ListTasksResponse)
  - [Location](#v1-Location)
  - [NVLDomain](#v1-NVLDomain)
  - [NVLDomainTarget](#v1-NVLDomainTarget)
  - [NVLDomainTargets](#v1-NVLDomainTargets)
  - [NVLinkDomain](#v1-NVLinkDomain)
  - [NVLinkDomainMember](#v1-NVLinkDomainMember)
  - [OperationKind](#v1-OperationKind)
  - [OperationRule](#v1-OperationRule)
  - [OperationRun](#v1-OperationRun)
  - [OperationRunConfiguration](#v1-OperationRunConfiguration)
  - [OperationRunConflictPolicy](#v1-OperationRunConflictPolicy)
  - [OperationRunConflictRetryPolicy](#v1-OperationRunConflictRetryPolicy)
  - [OperationRunCountPhase](#v1-OperationRunCountPhase)
  - [OperationRunFailureCountGate](#v1-OperationRunFailureCountGate)
  - [OperationRunFailureRateGate](#v1-OperationRunFailureRateGate)
  - [OperationRunFilter](#v1-OperationRunFilter)
  - [OperationRunOperation](#v1-OperationRunOperation)
  - [OperationRunOptions](#v1-OperationRunOptions)
  - [OperationRunOrderingPolicy](#v1-OperationRunOrderingPolicy)
  - [OperationRunPercentagePhase](#v1-OperationRunPercentagePhase)
  - [OperationRunPhaseAdvancePolicy](#v1-OperationRunPhaseAdvancePolicy)
  - [OperationRunPhasePolicy](#v1-OperationRunPhasePolicy)
  - [OperationRunPhaseStats](#v1-OperationRunPhaseStats)
  - [OperationRunPhysicalLocationOrdering](#v1-OperationRunPhysicalLocationOrdering)
  - [OperationRunRandomOrdering](#v1-OperationRunRandomOrdering)
  - [OperationRunSafetyGate](#v1-OperationRunSafetyGate)
  - [OperationRunSafetyPolicy](#v1-OperationRunSafetyPolicy)
  - [OperationRunSelector](#v1-OperationRunSelector)
  - [OperationRunState](#v1-OperationRunState)
  - [OperationRunStateFilter](#v1-OperationRunStateFilter)
  - [OperationRunStats](#v1-OperationRunStats)
  - [OperationRunSummary](#v1-OperationRunSummary)
  - [OperationRunTarget](#v1-OperationRunTarget)
  - [OperationRunTargetOutcomeCounts](#v1-OperationRunTargetOutcomeCounts)
  - [OperationRunTargetScope](#v1-OperationRunTargetScope)
  - [OperationTargetSpec](#v1-OperationTargetSpec)
  - [OrderBy](#v1-OrderBy)
  - [Pagination](#v1-Pagination)
  - [PatchComponentRequest](#v1-PatchComponentRequest)
  - [PatchComponentResponse](#v1-PatchComponentResponse)
  - [PatchRackRequest](#v1-PatchRackRequest)
  - [PatchRackResponse](#v1-PatchRackResponse)
  - [PauseOperationRunRequest](#v1-PauseOperationRunRequest)
  - [PauseTaskScheduleRequest](#v1-PauseTaskScheduleRequest)
  - [PerComponentFirmwareAuthenticationData](#v1-PerComponentFirmwareAuthenticationData)
  - [PercentageOperationRunPhases](#v1-PercentageOperationRunPhases)
  - [PercentageSelector](#v1-PercentageSelector)
  - [PowerActionDetails](#v1-PowerActionDetails)
  - [PowerActualDetails](#v1-PowerActualDetails)
  - [PowerControlTaskOperation](#v1-PowerControlTaskOperation)
  - [PowerDesiredDetails](#v1-PowerDesiredDetails)
  - [PowerOffRackRequest](#v1-PowerOffRackRequest)
  - [PowerOnRackRequest](#v1-PowerOnRackRequest)
  - [PowerOperations](#v1-PowerOperations)
  - [PowerResetRackRequest](#v1-PowerResetRackRequest)
  - [PowerTaskDetails](#v1-PowerTaskDetails)
  - [PowerTaskDetailsList](#v1-PowerTaskDetailsList)
  - [PowerTaskExternalTargets](#v1-PowerTaskExternalTargets)
  - [PowerTaskReference](#v1-PowerTaskReference)
  - [PowerTaskReferenceList](#v1-PowerTaskReferenceList)
  - [PowerTaskWaitingContext](#v1-PowerTaskWaitingContext)
  - [PreviewTaskResponse](#v1-PreviewTaskResponse)
  - [PurgeComponentRequest](#v1-PurgeComponentRequest)
  - [PurgeComponentResponse](#v1-PurgeComponentResponse)
  - [PurgeRackRequest](#v1-PurgeRackRequest)
  - [PurgeRackResponse](#v1-PurgeRackResponse)
  - [QueueOptions](#v1-QueueOptions)
  - [Rack](#v1-Rack)
  - [RackComponentFirmwareDetails](#v1-RackComponentFirmwareDetails)
  - [RackComponentFirmwareOperations](#v1-RackComponentFirmwareOperations)
  - [RackFirmwareCoverage](#v1-RackFirmwareCoverage)
  - [RackFirmwareDetails](#v1-RackFirmwareDetails)
  - [RackFirmwareOperations](#v1-RackFirmwareOperations)
  - [RackMemberPowerActions](#v1-RackMemberPowerActions)
  - [RackOperationStatusDetails](#v1-RackOperationStatusDetails)
  - [RackPosition](#v1-RackPosition)
  - [RackPowerCoverage](#v1-RackPowerCoverage)
  - [RackPowerDetails](#v1-RackPowerDetails)
  - [RackPowerOperations](#v1-RackPowerOperations)
  - [RackPowerSummary](#v1-RackPowerSummary)
  - [RackRuleAssociation](#v1-RackRuleAssociation)
  - [RackTarget](#v1-RackTarget)
  - [RackTargets](#v1-RackTargets)
  - [RackTrayPowerDetails](#v1-RackTrayPowerDetails)
  - [RackTrayPowerOperations](#v1-RackTrayPowerOperations)
  - [RemoveTaskScheduleScopeRequest](#v1-RemoveTaskScheduleScopeRequest)
  - [ReplaceEventRuleBindingRequest](#v1-ReplaceEventRuleBindingRequest)
  - [ResumeOperationRunRequest](#v1-ResumeOperationRunRequest)
  - [ResumeTaskScheduleRequest](#v1-ResumeTaskScheduleRequest)
  - [ScheduleConfig](#v1-ScheduleConfig)
  - [ScheduleSpec](#v1-ScheduleSpec)
  - [ScheduledOperation](#v1-ScheduledOperation)
  - [SetRuleAsDefaultRequest](#v1-SetRuleAsDefaultRequest)
  - [StringQueryInfo](#v1-StringQueryInfo)
  - [SubmitTaskResponse](#v1-SubmitTaskResponse)
  - [Task](#v1-Task)
  - [TaskBrief](#v1-TaskBrief)
  - [TaskListAppliedFilters](#v1-TaskListAppliedFilters)
  - [TaskOperation](#v1-TaskOperation)
  - [TaskSchedule](#v1-TaskSchedule)
  - [TaskScheduleScope](#v1-TaskScheduleScope)
  - [TaskStats](#v1-TaskStats)
  - [TrayFirmwareDetails](#v1-TrayFirmwareDetails)
  - [TrayPowerDetails](#v1-TrayPowerDetails)
  - [TrayStatusCounts](#v1-TrayStatusCounts)
  - [TrayStatusCountsByType](#v1-TrayStatusCountsByType)
  - [TriggerTaskScheduleRequest](#v1-TriggerTaskScheduleRequest)
  - [UUID](#v1-UUID)
  - [UpdateEventRuleRequest](#v1-UpdateEventRuleRequest)
  - [UpdateOperationRuleRequest](#v1-UpdateOperationRuleRequest)
  - [UpdateTaskScheduleRequest](#v1-UpdateTaskScheduleRequest)
  - [UpdateTaskScheduleScopeRequest](#v1-UpdateTaskScheduleScopeRequest)
  - [UpdateTaskScheduleScopeResponse](#v1-UpdateTaskScheduleScopeResponse)
  - [UpgradeFirmwareRequest](#v1-UpgradeFirmwareRequest)
  - [ValidateComponentsRequest](#v1-ValidateComponentsRequest)
  - [ValidateComponentsResponse](#v1-ValidateComponentsResponse)
  - [VersionRequest](#v1-VersionRequest)
  - [WouldBeTask](#v1-WouldBeTask)
  - [WouldBeTaskComponent](#v1-WouldBeTaskComponent)
  - [BMCType](#v1-BMCType)
  - [ComponentFilterField](#v1-ComponentFilterField)
  - [ComponentOrderByField](#v1-ComponentOrderByField)
  - [ComponentType](#v1-ComponentType)
  - [ConflictStrategy](#v1-ConflictStrategy)
  - [DiffType](#v1-DiffType)
  - [EventHandlingReason](#v1-EventHandlingReason)
  - [EventHandlingStatus](#v1-EventHandlingStatus)
  - [EventResourceType](#v1-EventResourceType)
  - [EventRuleConflictStrategy](#v1-EventRuleConflictStrategy)
  - [EventRuleScopeType](#v1-EventRuleScopeType)
  - [EventRuleSeverity](#v1-EventRuleSeverity)
  - [EventRuleTargetStrategy](#v1-EventRuleTargetStrategy)
  - [ExecutionMode](#v1-ExecutionMode)
  - [FirmwareControlOperation](#v1-FirmwareControlOperation)
  - [FirmwareDetailsReadError](#v1-FirmwareDetailsReadError)
  - [FirmwareTargetKind](#v1-FirmwareTargetKind)
  - [LeakHandlingStatus](#v1-LeakHandlingStatus)
  - [LeakStatus](#v1-LeakStatus)
  - [OperationRunPhysicalLocationOrdering.Strategy](#v1-OperationRunPhysicalLocationOrdering-Strategy)
  - [OperationRunSafetyGateScope](#v1-OperationRunSafetyGateScope)
  - [OperationRunStatus](#v1-OperationRunStatus)
  - [OperationRunStatusReason](#v1-OperationRunStatusReason)
  - [OperationRunTargetPhaseScope](#v1-OperationRunTargetPhaseScope)
  - [OperationRunTargetStatus](#v1-OperationRunTargetStatus)
  - [OperationType](#v1-OperationType)
  - [OverlapPolicy](#v1-OverlapPolicy)
  - [Phase](#v1-Phase)
  - [PowerControlOp](#v1-PowerControlOp)
  - [PowerControlOperation](#v1-PowerControlOperation)
  - [PowerDetailsReadError](#v1-PowerDetailsReadError)
  - [PowerTaskRelevance](#v1-PowerTaskRelevance)
  - [RackFilterField](#v1-RackFilterField)
  - [RackOrderByField](#v1-RackOrderByField)
  - [RackPowerState](#v1-RackPowerState)
  - [ScheduleSpecType](#v1-ScheduleSpecType)
  - [TaskAdmission](#v1-TaskAdmission)
  - [TaskExecutorType](#v1-TaskExecutorType)
  - [TaskKind](#v1-TaskKind)
  - [TaskStatus](#v1-TaskStatus)
  - [Flow](#v1-Flow)
- [Scalar Value Types](#scalar-value-types)

<a name="flow-proto"></a>

<p align="right"><a href="#top">Top</a></p>

## flow.proto

<a name="v1-ACPowerCycleRackRequest"></a>

### ACPowerCycleRackRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) |  | Target racks or NVLink domains with an optional type filter, or specific components |
| description | [string](#string) |  | optional task description |
| queue_options | [QueueOptions](#v1-QueueOptions) | optional |  |
| rule_id | [UUID](#v1-UUID) | optional | optional: override rule resolution with a specific rule |
| override_readiness_check | [bool](#bool) |  | When true, proceed with the AC power cycle even if one or more target components (or, for rack-scoped components, any host on the owning rack) are reported as not ready for the operation by their persisted ComponentOperationStatus. Intended for operator-supervised maintenance where tenant impact has been acknowledged out-of-band; the bypass is recorded in the server log. |
| execution_mode | [ExecutionMode](#v1-ExecutionMode) |  | Strict (default) stops on failure. BestEffort excludes missing targets and failed/unknown targets from later steps while continuing other targets. Cross-type stage ordering remains a dependency barrier; failed predecessor types skip later dependent types. Group checks retain the complete group. All exclusions and failures remain in the task report. Tenant readiness and task conflict checks remain enforced. Omitted means Strict. |
| device_credential_overrides | [DeviceCredentialOverrides](#v1-DeviceCredentialOverrides) |  | Optional device logins for direct dispatch. Requires override_readiness_check. Omitted pairs retain configured credential lookup. |

<a name="v1-AddComponentRequest"></a>

### AddComponentRequest

AddComponent - ingest a single component into the inventory. The component
may optionally be attached to an existing rack via component.rack_id; when
rack_id is omitted the component is stored without a rack assignment and
can be moved into a rack later via PatchComponent.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| component | [Component](#v1-Component) |  | Required: the component to add. component.rack_id is optional. |

<a name="v1-AddComponentResponse"></a>

### AddComponentResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| component | [Component](#v1-Component) |  | The created component |

<a name="v1-AddTaskScheduleScopeRequest"></a>

### AddTaskScheduleScopeRequest

AddTaskScheduleScopeRequest adds one or more scope entries to a schedule.
Supports rack or NVLink domain targeting (with an optional component-type
filter) and component targeting (specific components by UUID or external reference).
NVLink domain membership is resolved to rack scopes when this request is handled.
For component-level targets the server resolves which rack each component
belongs to and groups them into per-rack scope entries automatically.
Racks already present in the scope have their component filter merged with the
incoming filter rather than erroring; racks not yet present are added.
Existing racks are never removed — use UpdateTaskScheduleScope for replace semantics.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| schedule_id | [UUID](#v1-UUID) |  |  |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) |  |  |

<a name="v1-AddTaskScheduleScopeResponse"></a>

### AddTaskScheduleScopeResponse

AddTaskScheduleScopeResponse returns the newly created scope entries.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| scopes | [TaskScheduleScope](#v1-TaskScheduleScope) | repeated |  |

<a name="v1-AdvanceOperationRunPhaseRequest"></a>

### AdvanceOperationRunPhaseRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| expected_phase_index | [int32](#int32) | optional | Optional guard. When set, the phase that would be opened must match. |

<a name="v1-AssociateRuleWithRackRequest"></a>

### AssociateRuleWithRackRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [UUID](#v1-UUID) |  |  |
| rule_id | [UUID](#v1-UUID) |  |  |

<a name="v1-AttachRacksToNVLDomainRequest"></a>

### AttachRacksToNVLDomainRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| nvl_domain_identifier | [Identifier](#v1-Identifier) |  |  |
| rack_identifiers | [Identifier](#v1-Identifier) | repeated |  |

<a name="v1-BMCInfo"></a>

### BMCInfo

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| type | [BMCType](#v1-BMCType) |  |  |
| mac_address | [string](#string) |  |  |
| ip_address | [string](#string) | optional |  |

<a name="v1-BringUpRackRequest"></a>

### BringUpRackRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) |  | Target racks, NVLink domains, or components for bring-up |
| description | [string](#string) |  | optional task description |
| rule_id | [UUID](#v1-UUID) | optional | optional: override rule resolution with a specific rule |
| override_readiness_check | [bool](#bool) |  | When true, allow the bring-up sequence (which may power-cycle hosts and reset rack-scoped components) to proceed even if any host in scope is reported as not ready for the operation by its persisted ComponentOperationStatus. Intended for operator-supervised maintenance where tenant impact has been acknowledged out-of-band; the bypass is recorded in the server log. |
| execution_mode | [ExecutionMode](#v1-ExecutionMode) |  | Strict (default) stops on failure. BestEffort excludes missing targets and failed/unknown targets from later steps while continuing other targets. Cross-type stage ordering remains a dependency barrier; failed predecessor types skip later dependent types. Group checks retain the complete group. All exclusions and failures remain in the task report. Tenant readiness and task conflict checks remain enforced. Omitted means Strict. |

<a name="v1-BuildInfo"></a>

### BuildInfo

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| version | [string](#string) |  | e.g., v2025.11.19 |
| build_time | [string](#string) |  | e.g., 2025-01-27T10:30:00Z |
| git_commit | [string](#string) |  | e.g., abc1234 |

<a name="v1-CancelOperationRunRequest"></a>

### CancelOperationRunRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| reason | [string](#string) |  |  |

<a name="v1-CancelTaskRequest"></a>

### CancelTaskRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| task_id | [UUID](#v1-UUID) |  |  |

<a name="v1-CancelTaskResponse"></a>

### CancelTaskResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| task | [Task](#v1-Task) |  |  |

<a name="v1-CheckScheduleConflictsRequest"></a>

### CheckScheduleConflictsRequest

CheckScheduleConflictsRequest checks whether a proposed scheduled operation
would conflict with any existing enabled schedules.
The operation oneof mirrors CreateTaskScheduleRequest: the target_spec
embedded in the operation message defines which racks are checked.

This call is advisory and intentionally coarse: it matches on operation
type and code only, without intersecting component-type filters or explicit
component UUID lists. As a result it may return false positives — two
schedules that target disjoint component sets on the same rack will appear
to conflict here even if their tasks would never collide at runtime.
Execution-time conflict detection (the task manager&#39;s conflict rules) remains
the authoritative backstop. The caller may proceed even when conflicts are
returned.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| operation | [ScheduledOperation](#v1-ScheduledOperation) |  |  |
| exclude_schedule_id | [UUID](#v1-UUID) | optional | exclude_schedule_id omits a schedule from the conflict check results. Pass the ID of the schedule being updated so its current definition is not returned as a conflict against the proposed replacement operation. |

<a name="v1-CheckScheduleConflictsResponse"></a>

### CheckScheduleConflictsResponse

CheckScheduleConflictsResponse lists the existing enabled schedules whose
operations may conflict with the proposed operation at execution time.
An empty list means no conflicts were detected.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| conflicts | [TaskSchedule](#v1-TaskSchedule) | repeated |  |

<a name="v1-Component"></a>

### Component

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| type | [ComponentType](#v1-ComponentType) |  |  |
| info | [DeviceInfo](#v1-DeviceInfo) |  |  |
| firmware_version | [string](#string) |  |  |
| position | [RackPosition](#v1-RackPosition) |  |  |
| bmcs | [BMCInfo](#v1-BMCInfo) | repeated |  |
| component_id | [string](#string) |  | Component&#39;s own ID from its source system (e.g., NICo machine_id for Compute) |
| rack_id | [UUID](#v1-UUID) |  |  |
| power_state | [string](#string) |  | Current power state (synced from external system by inventory loop) |
| status | [ComponentOperationStatus](#v1-ComponentOperationStatus) |  |  |
| leak_status | [LeakStatus](#v1-LeakStatus) |  | Coolant leak detection status (set by the leak-detection loop) |
| nvl_domain_id | [UUID](#v1-UUID) |  | Not set on responses: Core NVLink Domain IDs are strings, see nvl_domain_external_id |
| task_stats | [TaskStats](#v1-TaskStats) |  | Active Tasks that explicitly target this component. |
| rack_external_id | [string](#string) |  |  |
| leak_handling_status | [LeakHandlingStatus](#v1-LeakHandlingStatus) |  | Flow&#39;s leakage-handling status for this component. |
| health | [HealthReport](#v1-HealthReport) |  | Latest Core aggregate health snapshot mirrored by inventory sync. |
| nvl_domain_external_id | [string](#string) | optional | Core NVLink Domain whose discovered members include this component; omitted otherwise or when Domain membership is unavailable |

<a name="v1-ComponentDiff"></a>

### ComponentDiff

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| type | [DiffType](#v1-DiffType) |  |  |
| component_id | [string](#string) |  | Component ID assigned by the component manager service |
| expected | [Component](#v1-Component) |  | Populated when type is MISSING |
| actual | [Component](#v1-Component) |  |  |
| field_diffs | [FieldDiff](#v1-FieldDiff) | repeated | Populated when type is MISMATCH |
| id | [UUID](#v1-UUID) |  | Flow internal component UUID |
| component_mac_address | [string](#string) |  | BMC MAC address identifying a missing expected component |

<a name="v1-ComponentFilter"></a>

### ComponentFilter

ComponentFilter is a reusable unresolved component filter. It describes
selection criteria, not the concrete components selected after planning.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| types | [ComponentTypes](#v1-ComponentTypes) |  |  |
| components | [ComponentTargets](#v1-ComponentTargets) |  |  |

<a name="v1-ComponentOperationStatus"></a>

### ComponentOperationStatus

ComponentOperationStatus is Flow&#39;s view of a component&#39;s operability.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| phase | [Phase](#v1-Phase) |  |  |
| reason | [string](#string) |  | Human-readable source status detail. |
| blocked_operations | [OperationType](#v1-OperationType) | repeated | Operations Flow will reject while the component is in this status. Empty when phase is READY. |

<a name="v1-ComponentTarget"></a>

### ComponentTarget

ComponentTarget identifies a specific component

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  | Component UUID |
| external | [ExternalRef](#v1-ExternalRef) |  |  |

<a name="v1-ComponentTargets"></a>

### ComponentTargets

ComponentTargets contains one or more component targets

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| targets | [ComponentTarget](#v1-ComponentTarget) | repeated |  |

<a name="v1-ComponentTypes"></a>

### ComponentTypes

ComponentTypes contains one or more component type filters

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| types | [ComponentType](#v1-ComponentType) | repeated |  |

<a name="v1-ComponentsByType"></a>

### ComponentsByType

ComponentsByType is the resolved component set selected for execution.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| groups | [ComponentsForType](#v1-ComponentsForType) | repeated |  |

<a name="v1-ComponentsForType"></a>

### ComponentsForType

ComponentsForType contains resolved component UUIDs of one component type.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| type | [ComponentType](#v1-ComponentType) |  |  |
| component_ids | [UUID](#v1-UUID) | repeated |  |

<a name="v1-CountOperationRunPhases"></a>

### CountOperationRunPhases

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| phases | [OperationRunCountPhase](#v1-OperationRunCountPhase) | repeated | Counts for phases before the generated final phase. The generated final phase covers the remaining candidate scope after all targets assigned by these defined count phases. |

<a name="v1-CreateEventRuleBindingRequest"></a>

### CreateEventRuleBindingRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  | Required. Identifies an existing persisted policy; a missing policy returns InvalidArgument. Creation never modifies the policy or an occupied scope. |
| scope | [EventRuleScope](#v1-EventRuleScope) |  | Required. A Rack scope must resolve to an existing inventory Rack. |
| event_type | [string](#string) | optional | Optional verification of the intended resolution slot. When supplied, must be nonempty, valid, and match the destination policy&#39;s event type; otherwise creation returns InvalidArgument without mutation. Omission derives the type from the policy, preserving existing callers. Older servers ignore this field; upgrade Flow before relying on the check. |

<a name="v1-CreateEventRuleRequest"></a>

### CreateEventRuleRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| name | [string](#string) |  | Required name, unique among persisted policies in this Site, across event types and enabled states. Case-sensitive, at most 128 UTF-8 bytes, without NUL bytes or leading or trailing Unicode whitespace. After request and policy-definition validation succeeds, an existing name returns AlreadyExists even when the definition matches, without mutation. Deletion releases the name; a later POST can create a new policy. |
| description | [string](#string) |  | Optional. Nonempty text must not have leading or trailing Unicode whitespace. The v1 RPC does not impose a description-specific length limit. |
| event_type | [string](#string) |  | Required. Must be registered by Flow. Supported value: &#34;hardware.leak.detected&#34;. |
| actions | [EventRuleAction](#v1-EventRuleAction) | repeated |  |
| enabled | [bool](#bool) | optional | Optional initial state, persisted atomically. Omission defaults to disabled. Older servers can ignore this field; upgrade Flow before callers depend on it. |

<a name="v1-CreateExpectedRackRequest"></a>

### CreateExpectedRackRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack | [Rack](#v1-Rack) |  |  |

<a name="v1-CreateExpectedRackResponse"></a>

### CreateExpectedRackResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |

<a name="v1-CreateNVLDomainRequest"></a>

### CreateNVLDomainRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| nvl_domain | [NVLDomain](#v1-NVLDomain) |  |  |

<a name="v1-CreateNVLDomainResponse"></a>

### CreateNVLDomainResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |

<a name="v1-CreateOperationRuleRequest"></a>

### CreateOperationRuleRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| name | [string](#string) |  |  |
| description | [string](#string) |  |  |
| operation_type | [OperationType](#v1-OperationType) |  |  |
| operation_code | [string](#string) |  | Specific operation code (e.g., &#34;power_on&#34;, &#34;upgrade&#34;) |
| rule_definition_json | [string](#string) |  | JSON-encoded RuleDefinition |
| is_default | [bool](#bool) |  |  |

<a name="v1-CreateOperationRuleResponse"></a>

### CreateOperationRuleResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |

<a name="v1-CreateOperationRunRequest"></a>

### CreateOperationRunRequest

CreateOperationRunRequest creates a durable rollout over a selected set of
rack execution targets. The operation request&#39;s target_spec and target_scope,
when present, define the candidate scope that selector is applied to. When
omitted, the service builds the candidate scope from all qualified racks that
are applicable to the operation.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| name | [string](#string) |  |  |
| description | [string](#string) |  |  |
| configuration | [OperationRunConfiguration](#v1-OperationRunConfiguration) |  | Required. Reusable rollout configuration for target selection, execution policy, and operation template. |

<a name="v1-CreateOperationRunResponse"></a>

### CreateOperationRunResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |

<a name="v1-CreateTaskScheduleRequest"></a>

### CreateTaskScheduleRequest

CreateTaskScheduleRequest creates a new TaskSchedule.
The target_spec on the operation message defines the initial scope; it follows
the same targeting rules as AddTaskScheduleScope.
Use AddTaskScheduleScope / RemoveTaskScheduleScope to modify the scope after creation.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| schedule | [ScheduleConfig](#v1-ScheduleConfig) |  |  |
| operation | [ScheduledOperation](#v1-ScheduledOperation) |  |  |

<a name="v1-DecommissionRackRequest"></a>

### DecommissionRackRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) |  | Target racks for decommissioning |
| description | [string](#string) |  | optional task description |
| queue_options | [QueueOptions](#v1-QueueOptions) | optional | optional queue policy overrides |
| rule_id | [UUID](#v1-UUID) | optional | optional: override rule resolution with a specific rule |
| execution_mode | [ExecutionMode](#v1-ExecutionMode) |  | Strict (default) stops on failure. BestEffort excludes missing targets and failed/unknown targets from later steps while continuing other targets. Cross-type stage ordering remains a dependency barrier; failed predecessor types skip later dependent types. Group checks retain the complete group. All exclusions and failures remain in the task report. Tenant readiness and task conflict checks remain enforced. Omitted means Strict. |

<a name="v1-DeleteComponentRequest"></a>

### DeleteComponentRequest

DeleteComponent - soft-delete a single component by UUID

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  | Required: component UUID to delete |

<a name="v1-DeleteComponentResponse"></a>

### DeleteComponentResponse

<a name="v1-DeleteEventRuleBindingRequest"></a>

### DeleteEventRuleBindingRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| event_type | [string](#string) |  | Required. Identifies the event-family resolution slot to clear. Must be registered by Flow. Supported value: &#34;hardware.leak.detected&#34;. |
| scope | [EventRuleScope](#v1-EventRuleScope) |  | Required. Must exactly match the Site or Rack scope of the binding. |
| expected_rule_id | [UUID](#v1-UUID) |  | Optional additional policy precondition. When provided, must be a valid nonzero UUID; the matching binding revision must still reference that policy. A different policy returns AlreadyExists without mutation. Omission skips only this policy check; expected_revision remains required. |
| expected_revision | [int64](#int64) | optional | Required. Positive revision from GetEventRuleBinding or ListEventRuleBindings. Missing, zero, or negative values return InvalidArgument before deletion. A different stored revision returns AlreadyExists without mutation; an absent binding returns NotFound after request and scope validation succeeds. Older servers can ignore these preconditions. Upgrade every serving Flow instance before deploying callers that depend on revision-checked deletion. |

<a name="v1-DeleteEventRuleRequest"></a>

### DeleteEventRuleRequest

DeleteEventRuleRequest identifies a persisted rule to delete. All bindings
must first be removed or replaced, even for a disabled rule. A bound rule
returns AlreadyExists without mutation. The unbound check is atomic with deletion.
Older servers perform cascading deletion; upgrade Flow before deploying callers
that depend on the unbound-only contract.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  |  |

<a name="v1-DeleteNVLinkDomainRequest"></a>

### DeleteNVLinkDomainRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [string](#string) |  | Core domain ID. |

<a name="v1-DeleteOperationRuleRequest"></a>

### DeleteOperationRuleRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  |  |

<a name="v1-DeleteRackRequest"></a>

### DeleteRackRequest

DeleteRack - soft-delete a rack and cascade to its components

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  | Required: rack UUID to soft-delete |

<a name="v1-DeleteRackResponse"></a>

### DeleteRackResponse

<a name="v1-DeleteTaskScheduleRequest"></a>

### DeleteTaskScheduleRequest

DeleteTaskScheduleRequest permanently deletes a TaskSchedule and all its
scope entries. In-flight tasks are not cancelled.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |

<a name="v1-DetachRacksFromNVLDomainRequest"></a>

### DetachRacksFromNVLDomainRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_identifiers | [Identifier](#v1-Identifier) | repeated |  |

<a name="v1-DeviceCredentialOverrides"></a>

### DeviceCredentialOverrides

DeviceCredentialOverrides selects credentials for device access, independently
of firmware download authentication. At least one complete pair is required.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| bmc | [DeviceLogin](#v1-DeviceLogin) |  |  |
| nvos | [DeviceLogin](#v1-DeviceLogin) |  |  |

<a name="v1-DeviceInfo"></a>

### DeviceInfo

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| name | [string](#string) |  |  |
| manufacturer | [string](#string) |  |  |
| model | [string](#string) | optional |  |
| serial_number | [string](#string) |  |  |
| description | [string](#string) | optional |  |

<a name="v1-DeviceLogin"></a>

### DeviceLogin

DeviceLogin contains a nonempty username and password for device access.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| username | [string](#string) |  |  |
| password | [string](#string) |  |  |

<a name="v1-DeviceSerialInfo"></a>

### DeviceSerialInfo

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| manufacturer | [string](#string) |  |  |
| serial_number | [string](#string) |  |  |

<a name="v1-DisableEventRuleRequest"></a>

### DisableEventRuleRequest

Disables selection without changing bindings or already-triggered work.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  |  |

<a name="v1-DisassociateRuleFromRackRequest"></a>

### DisassociateRuleFromRackRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [UUID](#v1-UUID) |  |  |
| operation_type | [OperationType](#v1-OperationType) |  |  |
| operation_code | [string](#string) |  | Specific operation code |

<a name="v1-EnableEventRuleRequest"></a>

### EnableEventRuleRequest

Enables a persisted rule after runtime compatibility validation.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  |  |

<a name="v1-EqualOperationRunPhases"></a>

### EqualOperationRunPhases

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| phase_count | [int32](#int32) |  | Required. Example: 10 means ten roughly equal phases. |

<a name="v1-EventHandling"></a>

### EventHandling

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  | Stable UUID for the source event that caused this handling decision. |
| event_type | [string](#string) |  | Registered event type handled by the rule. |
| resource_id | [string](#string) |  | Current public identifier of the event source, resolved from inventory at read time. Empty when the public identifier is unavailable, for example after a Rack is purged, even if the event is retained. An empty ID cannot be used as source.id; omit EventHandlingFilter.source to include these records, subject to the other filters. |
| resource_type | [EventResourceType](#v1-EventResourceType) |  | Kind of inventory resource that emitted the event, retained even when resource_id is empty. |
| tasks | [EventHandlingTask](#v1-EventHandlingTask) | repeated | Tasks created by event-rule actions, ordered by creation time then UUID ascending. Empty when handling created no Tasks. |
| handled_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  | Time Flow first applied an event rule for this source event. |
| event_summary | [string](#string) |  | Summary captured when Flow first handled the source event. |
| applied_policy | [EventRulePolicy](#v1-EventRulePolicy) |  | Required. Immutable effective policy captured for this event, including only actions whose conditions matched. Never resolved from the current rule. |
| event_first_observed_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  | Source observation timestamp captured when the event was first accepted. Absent for older records or sources without an observation timestamp. Duplicate observations do not change this time. This is not the actual beginning of the underlying condition and can differ from handled_at. |
| handling_status | [EventHandlingStatus](#v1-EventHandlingStatus) |  | Authoritative aggregate of the captured actions, executions, and Tasks. Failed &gt; Retrying &gt; Starting &gt; Unspecified &gt; Running &gt; Skipped &gt; Completed &gt; NoAction. Missing execution/task information is Unspecified. |
| reason | [EventHandlingReason](#v1-EventHandlingReason) |  | Bounded diagnostic for the aggregate result; unspecified when unnecessary. |
| message | [string](#string) |  | Curated handling summary. Never contains raw backend error messages. |
| applied_rule_id | [UUID](#v1-UUID) |  | Original event-policy UUID; independent of Task operation-rule UUIDs. |

<a name="v1-EventHandlingFilter"></a>

### EventHandlingFilter

EventHandlingFilter fields combine with AND. Omitted fields impose no constraint.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| event_type | [string](#string) | optional |  |
| policy_id | [UUID](#v1-UUID) |  |  |
| rack_id | [string](#string) | optional | External inventory Rack ID; matches captured source Rack context. UUID-shaped values remain external IDs; NUL bytes are invalid. Resolves the ID in live inventory before querying retained handling rows. Missing or retired Racks cause a resolution error even when history remains. Records without captured Rack context, including events retained from before Rack context capture was introduced, cannot match this filter. Omit this filter to include those records or when the Rack no longer resolves. |
| source | [EventHandlingSourceFilter](#v1-EventHandlingSourceFilter) |  | Exact source selector. Omit to query retained history without resolving a source in inventory; other filters still apply. An empty selector is invalid. |

<a name="v1-EventHandlingSourceFilter"></a>

### EventHandlingSourceFilter

EventHandlingSourceFilter selects one source in live inventory.
When supplied, both a supported type and a nonempty ID are required.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| type | [EventResourceType](#v1-EventResourceType) |  | Exact source kind; must be COMPONENT or RACK. |
| id | [string](#string) |  | Exact source identifier. COMPONENT accepts an external component ID or BMC MAC that resolves uniquely across all component types in inventory; ambiguity returns FailedPrecondition. EventHandlingFilter.rack_id filters captured rows and does not narrow this lookup. RACK accepts an external Rack ID, including UUID-shaped external IDs. Resolves the source in live inventory before querying retained rows. A source absent from inventory returns NotFound even when history remains. Retired Racks cannot be selected even if retained rows still report their ID. IDs must be nonempty and must not contain NUL bytes. |

<a name="v1-EventHandlingTask"></a>

### EventHandlingTask

EventHandlingTask summarizes a Task created by one event-rule action.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  | Stable Flow Task UUID. |
| status | [TaskStatus](#v1-TaskStatus) |  | Current Task lifecycle status. |
| created_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  | Time Flow created the Task. |

<a name="v1-EventRule"></a>

### EventRule

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| read_only | [bool](#bool) |  |  |
| name | [string](#string) |  |  |
| description | [string](#string) |  |  |
| enabled | [bool](#bool) |  |  |
| event_type | [string](#string) |  |  |
| actions | [EventRuleAction](#v1-EventRuleAction) | repeated |  |
| created_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| updated_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |

<a name="v1-EventRuleAction"></a>

### EventRuleAction

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| name | [string](#string) |  |  |
| condition | [EventRuleActionCondition](#v1-EventRuleActionCondition) |  |  |
| submit_task | [EventRuleSubmitTaskAction](#v1-EventRuleSubmitTaskAction) |  |  |
| send_alert | [EventRuleSendAlertAction](#v1-EventRuleSendAlertAction) |  |  |
| noop | [EventRuleNoopAction](#v1-EventRuleNoopAction) |  |  |

<a name="v1-EventRuleActionCondition"></a>

### EventRuleActionCondition

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| resource_kinds | [EventResourceType](#v1-EventResourceType) | repeated | Optional source-resource kinds (OR), combined with the other fields using AND. Omission or an empty list imposes no resource-kind constraint. A Rack source never matches component_types; a Rack-only condition combined with component_types is invalid. Supported on creation through CreateEventRule. Older servers can silently ignore this field; upgrade every serving Flow instance before deploying callers that require it. New conditions are persisted using action schema v2. |
| severities | [EventRuleSeverity](#v1-EventRuleSeverity) | repeated | Optional. Matches when the event severity equals any listed value (OR). Omitted or empty imposes no severity constraint. When component_types is also non-empty, both field conditions must match (AND). |
| component_types | [ComponentType](#v1-ComponentType) | repeated | Optional. Matches a component resource whose type equals any listed value (OR). Omitted or empty imposes no component-type constraint. When severities is also non-empty, both field conditions must match (AND). |

<a name="v1-EventRuleActionsUpdate"></a>

### EventRuleActionsUpdate

Retained for decoding earlier v1 requests. All action updates are rejected;
create a replacement policy and update its bindings instead.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| actions | [EventRuleAction](#v1-EventRuleAction) | repeated |  |

<a name="v1-EventRuleBinding"></a>

### EventRuleBinding

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| revision | [int64](#int64) |  | Positive revision allocated from one Site-wide sequence. Changes on every policy replacement and recreation; a no-op assignment preserves it. |
| id | [UUID](#v1-UUID) |  |  |
| rule_id | [UUID](#v1-UUID) |  |  |
| event_type | [string](#string) |  |  |
| scope | [EventRuleScope](#v1-EventRuleScope) |  |  |
| rack_external_id | [string](#string) | optional | Public Rack ID when inventory is available; otherwise use scope.id. |

<a name="v1-EventRuleMetadataUpdate"></a>

### EventRuleMetadataUpdate

Description update. The earlier v1 metadata shape remains decodable, but
attempting to rename a rule is rejected.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| name | [string](#string) |  | Optional legacy field. Omit it or supply the existing name exactly. A different nonempty name returns InvalidArgument; names are immutable. |
| description | [string](#string) |  | Replaces the description. Omitted or empty text clears it. Must be valid UTF-8 without NUL bytes or leading/trailing whitespace. Empty text is valid. No description-specific length limit is imposed by Flow. |

<a name="v1-EventRuleNoopAction"></a>

### EventRuleNoopAction

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| reason | [string](#string) |  |  |

<a name="v1-EventRulePolicy"></a>

### EventRulePolicy

EventRulePolicy contains the actions selected when an event was handled.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| actions | [EventRuleAction](#v1-EventRuleAction) | repeated | Historical action snapshot, independent of subsequent rule edits or deletion. Empty when none of the selected rule&#39;s actions applied to the event. |

<a name="v1-EventRuleScope"></a>

### EventRuleScope

EventRuleScope identifies a Site or Rack scope.
Site scopes omit both identifiers; Rack scopes specify exactly one of id or rack_external_id.
Flow resolves external IDs before invoking the event-rule manager.
Responses use the canonical Rack UUID in id and omit rack_external_id.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| type | [EventRuleScopeType](#v1-EventRuleScopeType) |  | Required. SITE or RACK. |
| id | [UUID](#v1-UUID) |  | Canonical Flow Rack UUID. Mutually exclusive with rack_external_id. Omitted for Site scope. |
| rack_external_id | [string](#string) | optional | External inventory Rack ID. When provided, must be nonempty and the scope must be RACK. UUID-shaped values remain external IDs. Must be nonempty and contain no NUL bytes. Literal percent escapes are preserved. |

<a name="v1-EventRuleSendAlertAction"></a>

### EventRuleSendAlertAction

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| severity | [EventRuleSeverity](#v1-EventRuleSeverity) |  |  |
| message | [string](#string) |  |  |

<a name="v1-EventRuleSubmitTaskAction"></a>

### EventRuleSubmitTaskAction

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_strategy | [EventRuleTargetStrategy](#v1-EventRuleTargetStrategy) |  |  |
| conflict_strategy | [EventRuleConflictStrategy](#v1-EventRuleConflictStrategy) |  |  |
| description | [string](#string) |  |  |
| operation | [TaskOperation](#v1-TaskOperation) |  | Required. The action must specify exactly one typed operation. Targets are derived from the event and target_strategy rather than embedded in this operation. |

<a name="v1-EventTaskFilter"></a>

### EventTaskFilter

EventTaskFilter selects immutable event provenance, independently of current
policy existence, enabled state, or bindings. It does not select operation rules.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| event_type | [string](#string) | optional | Registered event type. When present, must be nonempty and supported. |
| policy_id | [UUID](#v1-UUID) |  | Nonzero event-policy UUID captured on the event. Unknown UUIDs match nothing. |

<a name="v1-ExternalRef"></a>

### ExternalRef

ExternalRef identifies a component by its external identifier and optional type.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| type | [ComponentType](#v1-ComponentType) |  | UNKNOWN requires an unambiguous ID. |
| id | [string](#string) |  |  |

<a name="v1-FactoryResetSwitchesRequest"></a>

### FactoryResetSwitchesRequest

Targets must resolve exclusively to ingested switches. Domain selectors must
include the NVSwitch component filter. Existing rack conflict handling applies.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) |  |  |
| description | [string](#string) |  |  |
| reset_target | [string](#string) |  | Required reset scope: &#34;nvos&#34; or &#34;sdn&#34;. Missing or empty values are rejected. |

<a name="v1-FieldDiff"></a>

### FieldDiff

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| field_name | [string](#string) |  | e.g., &#34;position.slot_id&#34;, &#34;firmware_version&#34; |
| expected_value | [string](#string) |  |  |
| actual_value | [string](#string) |  |  |

<a name="v1-Filter"></a>

### Filter

Filter represents a single filter condition

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_field | [RackFilterField](#v1-RackFilterField) |  | For rack queries |
| component_field | [ComponentFilterField](#v1-ComponentFilterField) |  | For component queries |
| query_info | [StringQueryInfo](#v1-StringQueryInfo) |  |  |

<a name="v1-FirmwareActionDetails"></a>

### FirmwareActionDetails

Core stored and backend work, preserving their separate availability.
Nested Core targets/results retain their recorded metadata, except unsafe or
malformed action object IDs are withheld for display. Their target kind and
other metadata remain available. Missing nested evidence is unsupported,
not completed or empty work.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| value | [forge.ComponentFirmwareActions](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/rpc/proto/forge.proto) |  |  |
| error | [FirmwareDetailsReadError](#v1-FirmwareDetailsReadError) |  |  |

<a name="v1-FirmwareActualDetails"></a>

### FirmwareActualDetails

A Core installed collection, including member failures, or Flow read failure.
Core payloads are forwarded unchanged. Consumers must treat absent nested
results as unsupported evidence, never as a successful empty observation.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| value | [forge.ComponentFirmwareInstalled](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/rpc/proto/forge.proto) |  |  |
| error | [FirmwareDetailsReadError](#v1-FirmwareDetailsReadError) |  |  |

<a name="v1-FirmwareAuthenticationData"></a>

### FirmwareAuthenticationData

FirmwareAuthenticationData selects either one value shared by every target
or values scoped to supported firmware tray types.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| shared | [string](#string) |  |  |
| per_component | [PerComponentFirmwareAuthenticationData](#v1-PerComponentFirmwareAuthenticationData) |  |  |

<a name="v1-FirmwareControlTaskOperation"></a>

### FirmwareControlTaskOperation

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| operation | [FirmwareControlOperation](#v1-FirmwareControlOperation) |  | Required. UNSPECIFIED and unknown values are rejected. |
| target_version | [string](#string) | optional | Optional target firmware version. Omission leaves version selection to the firmware operation implementation. |
| start_time | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional | Optional execution-window start. New policy requests must supply both start_time and end_time or omit both. Supplied values are converted to whole Unix seconds; values converting to zero are rejected because zero represents omission. end_time must follow start_time after conversion. Responses for stored policies and handling snapshots can retain a legacy partial window; reads and description or enabled-state changes do not rewrite that window. |
| end_time | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional | Optional execution-window end; required with start_time in new policies. |
| sub_targets | [string](#string) | repeated | Optional firmware sub-parts partitioned by tray type within the resolved rule, inventory and version scope. Unmatched types skip all their steps; each requested name must match in scope. Empty retains backend defaults. |
| override_readiness_check | [bool](#bool) |  | Bypasses the component readiness gate when the task executes. |
| override_version_check | [bool](#bool) |  | Overrides firmware version-based checks when the selected component backend applies the update. |

<a name="v1-FirmwareDesiredDetails"></a>

### FirmwareDesiredDetails

Existing effective defaults/comparison, independent of a task&#39;s requested input.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| value | [forge.ComponentFirmwareExpected](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/rpc/proto/forge.proto) |  |  |
| error | [FirmwareDetailsReadError](#v1-FirmwareDetailsReadError) |  |  |

<a name="v1-FirmwareOperations"></a>

### FirmwareOperations

Core requests/jobs and Flow tasks are distinct, without a correlation ID.
Running Flow work does not establish an active Core or hardware operation.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| actions | [FirmwareActionDetails](#v1-FirmwareActionDetails) |  |  |
| tasks | [FirmwareTaskDetailsList](#v1-FirmwareTaskDetailsList) |  |  |

<a name="v1-FirmwareRequestedTargets"></a>

### FirmwareRequestedTargets

Shared input or explicit type-specific sections, without interpreting membership.
Every returned task selects shared or by_type; an unset selection is not emitted.
Unavailable display metadata uses FIRMWARE_TARGET_KIND_UNAVAILABLE instead.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| shared | [FirmwareTargetMetadata](#v1-FirmwareTargetMetadata) |  |  |
| by_type | [FirmwareTargetsByType](#v1-FirmwareTargetsByType) |  |  |

<a name="v1-FirmwareTargetForType"></a>

### FirmwareTargetForType

A recorded type section, distinct from task target selection.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| component_type | [ComponentType](#v1-ComponentType) |  |  |
| target | [FirmwareTargetMetadata](#v1-FirmwareTargetMetadata) |  |  |

<a name="v1-FirmwareTargetMetadata"></a>

### FirmwareTargetMetadata

Display-only metadata; versions/manifest IDs retain exact stored spelling.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| kind | [FirmwareTargetKind](#v1-FirmwareTargetKind) |  |  |
| value | [string](#string) |  | Empty for unavailable/default metadata; no artifact URLs or manifest body. |

<a name="v1-FirmwareTargetsByType"></a>

### FirmwareTargetsByType

Only the explicitly supplied type sections, in component-type order.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| entries | [FirmwareTargetForType](#v1-FirmwareTargetForType) | repeated |  |

<a name="v1-FirmwareTaskDetails"></a>

### FirmwareTaskDetails

Sanitized stored firmware intent; not installed or effective expected firmware.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| rack_id | [UUID](#v1-UUID) |  |  |
| operation | [FirmwareControlOperation](#v1-FirmwareControlOperation) |  |  |
| targets | [ComponentsByType](#v1-ComponentsByType) |  | Full recorded Flow UUID/type selection, sorted by type then UUID. |
| status | [TaskStatus](#v1-TaskStatus) |  | Recorded Flow status; Running does not prove hardware dispatch. |
| created_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| updated_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| started_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  | Absent if no start was recorded; not proof of hardware dispatch. |
| requested_targets | [FirmwareRequestedTargets](#v1-FirmwareRequestedTargets) |  | Always set on returned tasks, with shared or by_type selected. |
| sub_targets | [string](#string) | repeated | Recorded component selectors; empty retains backend defaults. |
| override_readiness_check | [bool](#bool) |  | Recorded request flag to bypass the updater&#39;s readiness check. |
| override_version_check | [bool](#bool) |  | Recorded request flag to bypass the updater&#39;s version check. |
| start_time | [int64](#int64) | optional | Recorded Unix seconds; absent for stored zero/omitted bounds. |
| end_time | [int64](#int64) | optional |  |
| waiting_context | [FirmwareTaskWaitingContext](#v1-FirmwareTaskWaitingContext) |  | Set for every Waiting task, even with empty lists; absent for other statuses. |
| external_targets | [FirmwareTaskExternalTargets](#v1-FirmwareTaskExternalTargets) |  | Always set on returned tasks, with complete identities or a read error. |

<a name="v1-FirmwareTaskDetailsList"></a>

### FirmwareTaskDetailsList

Waiting/Pending/Running firmware tasks in creation-time then UUID order.
Rack results include all outstanding tasks for the selected rack. Tray results
select recorded UUID/type membership in their current rack only;
a power-shelf firmware task is listed only for the shelf it selects.
A tray without a rack reports NotLinked. A failed query or invalid stored row
makes the whole task section unavailable, before any tray filtering.
More than 256 outstanding rack firmware tasks makes the whole section
unavailable even when fewer select a requested tray. Error is absent on success,
including empty; entries is empty on failure. No execution reports are exposed.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| entries | [FirmwareTaskDetails](#v1-FirmwareTaskDetails) | repeated |  |
| error | [FirmwareDetailsReadError](#v1-FirmwareDetailsReadError) | optional |  |

<a name="v1-FirmwareTaskExternalTargets"></a>

### FirmwareTaskExternalTargets

Retained inventory identifiers for every recorded target, in recorded order.
Includes soft-deleted members without requiring current rack membership.
These identities are read-time facts, not historical identity copies.
Success includes a nonempty rack ID and every target (possibly empty). Failure
leaves rack_id/targets empty with a categorized error; never a UUID fallback.
Every returned task has this message, with a successful selection or an error.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [string](#string) |  |  |
| targets | [ExternalRef](#v1-ExternalRef) | repeated |  |
| error | [FirmwareDetailsReadError](#v1-FirmwareDetailsReadError) | optional |  |

<a name="v1-FirmwareTaskReferenceList"></a>

### FirmwareTaskReferenceList

Tasks selecting this member&#39;s recorded UUID and type, in root task order.
References are listed even for unlinked or unsupported members. A shelf
firmware task is referenced only by its recorded selection. Successful empty references
have no error; a failed task read has an error and no IDs.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| ids | [UUID](#v1-UUID) | repeated |  |
| error | [FirmwareDetailsReadError](#v1-FirmwareDetailsReadError) | optional |  |

<a name="v1-FirmwareTaskWaitingContext"></a>

### FirmwareTaskWaitingContext

Informational conflict evidence, not a saved waiting reason or readiness check.
Membership/order follow current conflict rules and creation-time/UUID order;
equal-time waiters are excluded. More than 256 nonterminal rack tasks makes
context unavailable without hiding firmware tasks. Error is absent on success;
both lists are empty on failure. Populated lists may be omitted as LimitExceeded.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| active_conflicts | [TaskBrief](#v1-TaskBrief) | repeated |  |
| earlier_waiting | [TaskBrief](#v1-TaskBrief) | repeated |  |
| error | [FirmwareDetailsReadError](#v1-FirmwareDetailsReadError) | optional |  |

<a name="v1-GetComponentInfoByIDRequest"></a>

### GetComponentInfoByIDRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| with_rack | [bool](#bool) |  |  |

<a name="v1-GetComponentInfoBySerialRequest"></a>

### GetComponentInfoBySerialRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| serial_info | [DeviceSerialInfo](#v1-DeviceSerialInfo) |  |  |
| with_rack | [bool](#bool) |  |  |

<a name="v1-GetComponentInfoResponse"></a>

### GetComponentInfoResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| component | [Component](#v1-Component) |  |  |
| rack | [Rack](#v1-Rack) |  |  |

<a name="v1-GetComponentsRequest"></a>

### GetComponentsRequest

GetComponents - retrieves components from local database

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) | optional | Optional: target racks or NVLink domains with an optional type filter, or specific components. If not provided, queries all components. |
| filters | [Filter](#v1-Filter) | repeated | Filter conditions for component queries |
| pagination | [Pagination](#v1-Pagination) | optional |  |
| order_by | [OrderBy](#v1-OrderBy) | optional | Defaults to name ascending. Component UUID ascending breaks equal-field ties. |

<a name="v1-GetComponentsResponse"></a>

### GetComponentsResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| components | [Component](#v1-Component) | repeated |  |
| total | [int32](#int32) |  |  |

<a name="v1-GetEffectiveEventRuleRequest"></a>

### GetEffectiveEventRuleRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| event_type | [string](#string) |  | Required. Must be registered by Flow. Supported value: &#34;hardware.leak.detected&#34;. |
| rack_id | [UUID](#v1-UUID) |  |  |
| component_id | [UUID](#v1-UUID) |  |  |

<a name="v1-GetEventRuleBindingRequest"></a>

### GetEventRuleBindingRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| event_type | [string](#string) |  | Required. Must be registered by Flow. Supported value: &#34;hardware.leak.detected&#34;. |
| scope | [EventRuleScope](#v1-EventRuleScope) |  | Required. Identifies the Site or Rack scope of the binding. |

<a name="v1-GetEventRuleRequest"></a>

### GetEventRuleRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  |  |

<a name="v1-GetListOfNVLDomainsRequest"></a>

### GetListOfNVLDomainsRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| info | [StringQueryInfo](#v1-StringQueryInfo) |  |  |
| pagination | [Pagination](#v1-Pagination) | optional | Results are ordered by name ascending, then UUID ascending. |

<a name="v1-GetListOfNVLDomainsResponse"></a>

### GetListOfNVLDomainsResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| nvl_domains | [NVLDomain](#v1-NVLDomain) | repeated |  |
| total | [int32](#int32) |  |  |

<a name="v1-GetListOfNVLinkDomainsRequest"></a>

### GetListOfNVLinkDomainsRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| info | [StringQueryInfo](#v1-StringQueryInfo) |  |  |
| with_components | [bool](#bool) |  |  |
| pagination | [Pagination](#v1-Pagination) | optional |  |
| order_by | [string](#string) |  | NAME_ASC (default) or NAME_DESC. Equal names are ordered by domain ID. |

<a name="v1-GetListOfNVLinkDomainsResponse"></a>

### GetListOfNVLinkDomainsResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| domains | [NVLinkDomain](#v1-NVLinkDomain) | repeated |  |
| total | [int32](#int32) |  |  |

<a name="v1-GetListOfRacksRequest"></a>

### GetListOfRacksRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| filters | [Filter](#v1-Filter) | repeated | Filter conditions for rack queries |
| with_components | [bool](#bool) |  |  |
| pagination | [Pagination](#v1-Pagination) | optional |  |
| order_by | [OrderBy](#v1-OrderBy) | optional | Defaults to name ascending. Rack UUID ascending breaks equal-field ties. |
| with_external_id_only | [bool](#bool) |  |  |

<a name="v1-GetListOfRacksResponse"></a>

### GetListOfRacksResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| racks | [Rack](#v1-Rack) | repeated |  |
| total | [int32](#int32) |  |  |

<a name="v1-GetNVLinkDomainRequest"></a>

### GetNVLinkDomainRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [string](#string) |  |  |
| with_components | [bool](#bool) |  |  |

<a name="v1-GetNVLinkDomainResponse"></a>

### GetNVLinkDomainResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| domain | [NVLinkDomain](#v1-NVLinkDomain) |  |  |

<a name="v1-GetOperationRuleRequest"></a>

### GetOperationRuleRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  |  |

<a name="v1-GetOperationRunRequest"></a>

### GetOperationRunRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| include_stats | [bool](#bool) |  | When true, Flow computes derived stats from operation_run_target rows and returns OperationRun.stats. |

<a name="v1-GetOperationRunResponse"></a>

### GetOperationRunResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| operation_run | [OperationRun](#v1-OperationRun) |  |  |

<a name="v1-GetRackFirmwareDetailsRequest"></a>

### GetRackFirmwareDetailsRequest

Selects an external rack ID, as GetRackInfoByID does. Empty IDs return
InvalidArgument; unknown or deleted racks return NotFound. Inventory failures
return sanitized Internal or Unavailable errors; a missing rack value is
Internal. Caller cancellation returns Canceled; expired inventory reads or
caller deadlines return DeadlineExceeded. Internal Flow UUIDs are not selectors.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [string](#string) |  | External rack ID, not a rack name or internal Flow UUID. |

<a name="v1-GetRackFirmwareDetailsResponse"></a>

### GetRackFirmwareDetailsResponse

Contains the whole rack within the 1,991,680-byte encoded proxy allowance.
Overflow replaces populated waiting-context lists with LimitExceeded first.
If the response still cannot fit, ResourceExhausted fails the RPC; components,
tasks, primary target selections, external identities and actions are not clipped.
Response encoding failures return Internal.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| details | [RackFirmwareDetails](#v1-RackFirmwareDetails) |  |  |

<a name="v1-GetRackInfoByIDRequest"></a>

### GetRackInfoByIDRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| with_components | [bool](#bool) |  |  |

<a name="v1-GetRackInfoBySerialRequest"></a>

### GetRackInfoBySerialRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| serial_info | [DeviceSerialInfo](#v1-DeviceSerialInfo) |  |  |
| with_components | [bool](#bool) |  |  |

<a name="v1-GetRackInfoResponse"></a>

### GetRackInfoResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack | [Rack](#v1-Rack) |  |  |

<a name="v1-GetRackPowerDetailsRequest"></a>

### GetRackPowerDetailsRequest

Uses the external rack ID, as GetRackInfoByID does. Empty IDs return
InvalidArgument and unknown or deleted IDs NotFound; internal Flow UUIDs are not selectors.
Inventory failures return Internal for internal errors and Unavailable for
other dependency failures. A missing rack value or response encoding failure
returns Internal. Caller cancellation returns Canceled; an expired inventory
read or caller deadline returns DeadlineExceeded.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [string](#string) |  | External rack ID, not a rack name or internal Flow UUID. |

<a name="v1-GetRackPowerDetailsResponse"></a>

### GetRackPowerDetailsResponse

Whole rack results within the 1,991,680-byte encoded proxy budget. Each
Waiting task lists every earlier one, so an oversized response first
replaces populated waiting-context lists with LimitExceeded. If it still
doesn&#39;t fit, the RPC fails with ResourceExhausted rather than omitting
members, tasks, recorded target selections or actions.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| details | [RackPowerDetails](#v1-RackPowerDetails) |  |  |

<a name="v1-GetRackRuleAssociationRequest"></a>

### GetRackRuleAssociationRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [UUID](#v1-UUID) |  |  |
| operation_type | [OperationType](#v1-OperationType) |  |  |
| operation_code | [string](#string) |  | Specific operation code |

<a name="v1-GetRackRuleAssociationResponse"></a>

### GetRackRuleAssociationResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  | Empty if no association exists |

<a name="v1-GetRacksForNVLDomainRequest"></a>

### GetRacksForNVLDomainRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| nvl_domain_identifier | [Identifier](#v1-Identifier) |  |  |

<a name="v1-GetRacksForNVLDomainResponse"></a>

### GetRacksForNVLDomainResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| racks | [Rack](#v1-Rack) | repeated |  |

<a name="v1-GetTaskScheduleRequest"></a>

### GetTaskScheduleRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |

<a name="v1-GetTasksByIDsRequest"></a>

### GetTasksByIDsRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| task_ids | [UUID](#v1-UUID) | repeated |  |

<a name="v1-GetTasksByIDsResponse"></a>

### GetTasksByIDsResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| tasks | [Task](#v1-Task) | repeated |  |

<a name="v1-GetTrayFirmwareDetailsRequest"></a>

### GetTrayFirmwareDetailsRequest

Uses the same inventory ID or BMC/PMC MAC selector as tray inventory.
Empty IDs return InvalidArgument, missing IDs NotFound, ambiguous IDs
FailedPrecondition. Only compute, NVLink switch and power shelf are supported.
Other component types return InvalidArgument. Inventory dependency failures
return sanitized Unavailable or Internal errors.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [string](#string) |  |  |

<a name="v1-GetTrayFirmwareDetailsResponse"></a>

### GetTrayFirmwareDetailsResponse

Contains independent installed firmware, configured expectations and work.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| details | [TrayFirmwareDetails](#v1-TrayFirmwareDetails) |  |  |

<a name="v1-GetTrayPowerDetailsRequest"></a>

### GetTrayPowerDetailsRequest

Uses the same external component ID or BMC/PMC MAC selector as tray inventory.
Empty identifiers return InvalidArgument, missing identifiers NotFound, and
ambiguous identifiers FailedPrecondition. Only compute, NVLink switch, and
power shelf components are supported; other types return InvalidArgument.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [string](#string) |  |  |

<a name="v1-GetTrayPowerDetailsResponse"></a>

### GetTrayPowerDetailsResponse

Contains independently available power facts for the resolved inventory member.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| details | [TrayPowerDetails](#v1-TrayPowerDetails) |  |  |

<a name="v1-HealthProbeAlert"></a>

### HealthProbeAlert

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [string](#string) |  |  |
| target | [string](#string) | optional |  |
| in_alert_since | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional |  |
| message | [string](#string) |  |  |
| tenant_message | [string](#string) | optional |  |
| classifications | [string](#string) | repeated |  |

<a name="v1-HealthProbeSuccess"></a>

### HealthProbeSuccess

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [string](#string) |  |  |
| target | [string](#string) | optional |  |

<a name="v1-HealthReport"></a>

### HealthReport

HealthReport is Flow&#39;s latest synchronized snapshot of Core aggregate health.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| source | [string](#string) |  |  |
| triggered_by | [string](#string) | optional |  |
| observed_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional |  |
| successes | [HealthProbeSuccess](#v1-HealthProbeSuccess) | repeated |  |
| alerts | [HealthProbeAlert](#v1-HealthProbeAlert) | repeated |  |

<a name="v1-Identifier"></a>

### Identifier

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| name | [string](#string) |  |  |

<a name="v1-IngestRackRequest"></a>

### IngestRackRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) |  | Target racks, NVLink domains, or components for ingestion |
| filters | [Filter](#v1-Filter) | repeated | Filter conditions for component queries (e.g. by type, name) |
| description | [string](#string) |  | optional task description |
| rule_id | [UUID](#v1-UUID) | optional | optional: override rule resolution with a specific rule |
| execution_mode | [ExecutionMode](#v1-ExecutionMode) |  | Strict (default) stops on failure. BestEffort excludes missing targets and failed/unknown targets from later steps while continuing other targets. Cross-type stage ordering remains a dependency barrier; failed predecessor types skip later dependent types. Group checks retain the complete group. All exclusions and failures remain in the task report. Tenant readiness and task conflict checks remain enforced. Omitted means Strict. |

<a name="v1-ListEventHandlingsRequest"></a>

### ListEventHandlingsRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| filter | [EventHandlingFilter](#v1-EventHandlingFilter) |  |  |
| pagination | [Pagination](#v1-Pagination) |  | Limits rows, not bytes. Large snapshots may exceed the client&#39;s receive limit; retry a size-related ResourceExhausted with a smaller limit and the same offset and filters. After success, advance by the returned count. |

<a name="v1-ListEventHandlingsResponse"></a>

### ListEventHandlingsResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| handlings | [EventHandling](#v1-EventHandling) | repeated | Handling records in descending handled_at and event UUID order. |
| total_count | [int64](#int64) |  | Number of matching records before pagination, including when the page is empty. |

<a name="v1-ListEventRuleBindingsRequest"></a>

### ListEventRuleBindingsRequest

ListEventRuleBindingsRequest filters combine with AND before pagination.
Omitted filters include all explicit assignments, including disabled policies.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  |  |
| pagination | [Pagination](#v1-Pagination) |  |  |
| event_type | [string](#string) | optional |  |
| scope_type | [EventRuleScopeType](#v1-EventRuleScopeType) |  |  |
| rack_id | [string](#string) | optional | External inventory Rack ID. UUID-shaped values remain external IDs. Cannot be combined with Site scope. NUL bytes are invalid. |

<a name="v1-ListEventRuleBindingsResponse"></a>

### ListEventRuleBindingsResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| bindings | [EventRuleBinding](#v1-EventRuleBinding) | repeated |  |
| total | [int64](#int64) |  |  |

<a name="v1-ListEventRulesRequest"></a>

### ListEventRulesRequest

Policy-list filters combine with AND before pagination. The original v1 fields
keep their numbers; older servers can ignore the added name and bound filters.
Upgrade Flow before deploying callers that depend on those filters.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| event_type | [string](#string) | optional | Optional. When set, must be registered by Flow. Supported value: &#34;hardware.leak.detected&#34;. Omit to return every supported event type. |
| enabled | [bool](#bool) | optional |  |
| pagination | [Pagination](#v1-Pagination) | optional | Optional. Omit for offset 0 and limit 100. When present, offset must be non-negative and limit must be greater than zero. Matching persisted rules precede built-ins, with each group ordered by ascending UUID. |
| bound | [bool](#bool) | optional | Explicit binding presence, independent of enabled state. Built-ins are unbound. |
| name | [string](#string) | optional | Optional exact, case-sensitive name filter, applied before pagination. When supplied, follows CreateEventRuleRequest.name validation. |

<a name="v1-ListEventRulesResponse"></a>

### ListEventRulesResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rules | [EventRule](#v1-EventRule) | repeated |  |
| total | [int64](#int64) |  | Number of rules matching the filters before pagination. |

<a name="v1-ListOperationRulesRequest"></a>

### ListOperationRulesRequest

Results are ordered by creation time descending, then UUID descending.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| operation_type | [OperationType](#v1-OperationType) | optional |  |
| is_default | [bool](#bool) | optional |  |
| offset | [int32](#int32) | optional |  |
| limit | [int32](#int32) | optional |  |

<a name="v1-ListOperationRulesResponse"></a>

### ListOperationRulesResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rules | [OperationRule](#v1-OperationRule) | repeated |  |
| total_count | [int32](#int32) |  |  |

<a name="v1-ListOperationRunTargetsRequest"></a>

### ListOperationRunTargetsRequest

ListOperationRunTargetsRequest lists materialized rack execution targets for
one operation run. status UNKNOWN means no target-status filter is applied.
phase_scope UNKNOWN defaults to CURRENT_PHASE.
Results are ordered by phase index, then the unique sequence index.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| operation_run_id | [UUID](#v1-UUID) |  |  |
| status | [OperationRunTargetStatus](#v1-OperationRunTargetStatus) |  |  |
| pagination | [Pagination](#v1-Pagination) | optional |  |
| phase_scope | [OperationRunTargetPhaseScope](#v1-OperationRunTargetPhaseScope) |  |  |

<a name="v1-ListOperationRunTargetsResponse"></a>

### ListOperationRunTargetsResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| targets | [OperationRunTarget](#v1-OperationRunTarget) | repeated |  |
| total | [int32](#int32) |  |  |

<a name="v1-ListOperationRunsRequest"></a>

### ListOperationRunsRequest

ListOperationRunsRequest lists operation runs by creation time descending,
then UUID descending.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| filter | [OperationRunFilter](#v1-OperationRunFilter) |  |  |
| pagination | [Pagination](#v1-Pagination) | optional |  |

<a name="v1-ListOperationRunsResponse"></a>

### ListOperationRunsResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| operation_runs | [OperationRunSummary](#v1-OperationRunSummary) | repeated |  |
| total | [int32](#int32) |  |  |

<a name="v1-ListRackRuleAssociationsRequest"></a>

### ListRackRuleAssociationsRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [UUID](#v1-UUID) |  |  |

<a name="v1-ListRackRuleAssociationsResponse"></a>

### ListRackRuleAssociationsResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| associations | [RackRuleAssociation](#v1-RackRuleAssociation) | repeated |  |

<a name="v1-ListTaskScheduleScopesRequest"></a>

### ListTaskScheduleScopesRequest

ListTaskScheduleScopesRequest returns all scope entries for a given schedule.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| schedule_id | [UUID](#v1-UUID) |  |  |

<a name="v1-ListTaskScheduleScopesResponse"></a>

### ListTaskScheduleScopesResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| scopes | [TaskScheduleScope](#v1-TaskScheduleScope) | repeated |  |

<a name="v1-ListTaskSchedulesRequest"></a>

### ListTaskSchedulesRequest

ListTaskSchedulesRequest lists TaskSchedules with optional filters.
Results are ordered by creation time ascending, then UUID ascending.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [UUID](#v1-UUID) | optional | if set, return only schedules with a scope on this rack |
| pagination | [Pagination](#v1-Pagination) | optional |  |
| enabled_only | [bool](#bool) | optional | if true, return only enabled (non-paused) schedules |

<a name="v1-ListTaskSchedulesResponse"></a>

### ListTaskSchedulesResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| task_schedules | [TaskSchedule](#v1-TaskSchedule) | repeated |  |
| total | [int32](#int32) |  | total matching count before pagination |

<a name="v1-ListTasksRequest"></a>

### ListTasksRequest

ListTasks - list Tasks with optional filters.

Filters compose with AND: a Task is returned only if it satisfies every
set filter. Unset optional fields are not applied; with no filter set
every Task is returned subject to pagination.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [UUID](#v1-UUID) | optional | External inventory ID of the Task target Rack, including UUID-shaped external IDs. The Rack must remain resolvable in live inventory. This selects the Task target, independently of the event source Rack. When present, must contain a nonempty ID. |
| active_only | [bool](#bool) |  | Restrict to non-terminal Tasks (Waiting, Pending, Running). |
| pagination | [Pagination](#v1-Pagination) | optional | Results are ordered by creation time descending, then UUID descending. |
| component_id | [UUID](#v1-UUID) | optional | Restrict to Tasks that target this component identifier, regardless of component type. A rack_id plus component_id combination that references a component not on the given rack is not an error; it yields an empty result. When present, must contain a nonempty ID. |
| with_report | [bool](#bool) |  | When true, populate Task.report on each returned task. Defaults to false because report bodies can be several KB and would otherwise be persisted in every Temporal activity / workflow result payload along the caller&#39;s path even when the caller never reads them. GetTasksByIDs and CancelTask always return the report and do not accept this flag. |
| event_filter | [EventTaskFilter](#v1-EventTaskFilter) |  | Omission includes ordinary and event-triggered Tasks. An empty filter restricts results to event-triggered Tasks; populated fields combine with AND. |

<a name="v1-ListTasksResponse"></a>

### ListTasksResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| tasks | [Task](#v1-Task) | repeated |  |
| total | [int32](#int32) |  |  |
| applied_filters | [TaskListAppliedFilters](#v1-TaskListAppliedFilters) |  | Present after all requested Rack, component, and event selectors have been applied. |

<a name="v1-Location"></a>

### Location

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| region | [string](#string) |  |  |
| datacenter | [string](#string) |  |  |
| room | [string](#string) |  |  |
| position | [string](#string) |  |  |

<a name="v1-NVLDomain"></a>

### NVLDomain

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| identifier | [Identifier](#v1-Identifier) |  |  |
| external_id | [string](#string) | optional |  |
| nmxc_cluster_id | [string](#string) | optional |  |

<a name="v1-NVLDomainTarget"></a>

### NVLDomainTarget

NVLDomainTarget identifies a Core NVLink domain and optionally filters the
components at its discovered members.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  | Names the Core NVLink domain whose ID is this UUID&#39;s text |
| name | [string](#string) |  | Unsupported: Core domain names are not unique |
| external_id | [string](#string) |  | Core NVLink domain ID |
| component_types | [ComponentType](#v1-ComponentType) | repeated | Optional: filter by component type. Omit (or send an empty list) to include all component types in the domain. |

<a name="v1-NVLDomainTargets"></a>

### NVLDomainTargets

NVLDomainTargets contains one or more NVLink domain targets.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| targets | [NVLDomainTarget](#v1-NVLDomainTarget) | repeated |  |

<a name="v1-NVLinkDomain"></a>

### NVLinkDomain

NVLinkDomain is a Core-owned NVLink domain, read from Core on each request.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [string](#string) |  | Core domain ID; a Core-managed domain uses its rack group ID. |
| name | [string](#string) |  |  |
| topology | [string](#string) | optional | Topology shared by the rack profiles of the racks holding the discovered members; absent when unknown or when the racks disagree. |
| operation_status | [Phase](#v1-Phase) |  | Aggregated from the member components&#39; phases. |
| components | [Component](#v1-Component) | repeated | Flow components at the discovered members; populated only when requested. |
| nmxc_cluster_id | [string](#string) | optional | NMX-C domain UUID Core observed on the member switches; absent when unobserved or when the observations disagree. |
| rack_group_id | [string](#string) |  |  |
| members | [NVLinkDomainMember](#v1-NVLinkDomainMember) | repeated | Declared tray positions, ordered by rack index, slot index and component type. |
| lifecycle_state | [string](#string) | optional | Core lifecycle state, such as &#34;ready&#34;; absent before Core initializes it. |
| lifecycle_error | [string](#string) | optional | Cause of Core&#39;s error state, or the latest controller run&#39;s error if it failed. Omitted when neither applies. |
| deletion_requested_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional | When Core accepted deletion; absent unless deletion is in progress. |

<a name="v1-NVLinkDomainMember"></a>

### NVLinkDomainMember

NVLinkDomainMember is a declared tray position in the domain&#39;s rack group.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_index | [uint32](#uint32) |  | Zero-based position in the rack group&#39;s racks. |
| slot_index | [uint32](#uint32) |  |  |
| component_type | [string](#string) |  | Core component type: Compute or Switch. |
| component_id | [string](#string) | optional | Core ID of the tray discovered at this position: a machine ID for Compute, a switch ID for Switch. Absent until Core discovers the tray. |

<a name="v1-OperationKind"></a>

### OperationKind

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| type | [OperationType](#v1-OperationType) |  |  |
| code | [string](#string) | optional |  |

<a name="v1-OperationRule"></a>

### OperationRule

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| name | [string](#string) |  |  |
| description | [string](#string) |  |  |
| operation_type | [OperationType](#v1-OperationType) |  |  |
| operation_code | [string](#string) |  | Specific operation code (e.g., &#34;power_on&#34;, &#34;upgrade&#34;) |
| rule_definition_json | [string](#string) |  | JSON-encoded RuleDefinition |
| is_default | [bool](#bool) |  |  |
| created_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| updated_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |

<a name="v1-OperationRun"></a>

### OperationRun

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| summary | [OperationRunSummary](#v1-OperationRunSummary) |  |  |
| configuration | [OperationRunConfiguration](#v1-OperationRunConfiguration) |  |  |
| stats | [OperationRunStats](#v1-OperationRunStats) |  | Present only when the request asks Flow to compute derived stats. |

<a name="v1-OperationRunConfiguration"></a>

### OperationRunConfiguration

OperationRunConfiguration is the create-time configuration that can be
returned on detailed OperationRun responses.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| selector | [OperationRunSelector](#v1-OperationRunSelector) |  |  |
| options | [OperationRunOptions](#v1-OperationRunOptions) |  |  |
| operation | [OperationRunOperation](#v1-OperationRunOperation) |  |  |

<a name="v1-OperationRunConflictPolicy"></a>

### OperationRunConflictPolicy

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| retry | [OperationRunConflictRetryPolicy](#v1-OperationRunConflictRetryPolicy) |  |  |

<a name="v1-OperationRunConflictRetryPolicy"></a>

### OperationRunConflictRetryPolicy

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| retry_timeout | [google.protobuf.Duration](https://protobuf.dev/reference/protobuf/google.protobuf/) |  | Optional. Missing values are filled from operation-specific defaults. |
| initial_retry_delay | [google.protobuf.Duration](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| max_retry_delay | [google.protobuf.Duration](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |

<a name="v1-OperationRunCountPhase"></a>

### OperationRunCountPhase

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| count | [int32](#int32) |  | Required. Must be greater than 0. |

<a name="v1-OperationRunFailureCountGate"></a>

### OperationRunFailureCountGate

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| scope | [OperationRunSafetyGateScope](#v1-OperationRunSafetyGateScope) |  | Optional. Default: CURRENT_PHASE. |
| failure_threshold_count | [int32](#int32) |  | Required. The dispatcher pauses when failed_targets reaches this count for the scope. |

<a name="v1-OperationRunFailureRateGate"></a>

### OperationRunFailureRateGate

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| scope | [OperationRunSafetyGateScope](#v1-OperationRunSafetyGateScope) |  | Optional. Default: CURRENT_PHASE. |
| failure_threshold_percent | [int32](#int32) |  | Required. Valid range: 1..100. The dispatcher pauses when failed_targets / planned_targets reaches this threshold for the scope. |

<a name="v1-OperationRunFilter"></a>

### OperationRunFilter

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| name | [StringQueryInfo](#v1-StringQueryInfo) |  | Optional name query. Name is a human label and is not unique. |
| states | [OperationRunStateFilter](#v1-OperationRunStateFilter) | repeated | Empty means all states. Each entry matches by AND-ing the fields set on that entry; the entries compose with OR. |
| operation_kinds | [OperationKind](#v1-OperationKind) | repeated | Empty means all operation kinds. A kind with no code matches all codes for the operation type. |

<a name="v1-OperationRunOperation"></a>

### OperationRunOperation

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| upgrade_firmware | [UpgradeFirmwareRequest](#v1-UpgradeFirmwareRequest) |  | In CreateOperationRun, target_spec is optional and defines candidate scope before selector is applied. In the existing UpgradeFirmware RPC, target_spec remains required and means &#34;run exactly on these targets&#34;. |
| target_scope | [OperationRunTargetScope](#v1-OperationRunTargetScope) |  | Optional exclusions applied after the embedded operation target_spec (or default qualified scope) is resolved. |

<a name="v1-OperationRunOptions"></a>

### OperationRunOptions

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| max_concurrent_targets | [int32](#int32) |  | Required. Maximum number of operation-run targets that may have active child tasks at the same time. |
| safety_policy | [OperationRunSafetyPolicy](#v1-OperationRunSafetyPolicy) |  | Required. Composable safety gates for the rollout. |
| conflict_policy | [OperationRunConflictPolicy](#v1-OperationRunConflictPolicy) |  | Optional. If omitted or partially specified, the service stores and returns the effective default policy for the operation type/code. |
| ordering_policy | [OperationRunOrderingPolicy](#v1-OperationRunOrderingPolicy) |  | Optional. If omitted, the service stores and returns the default random ordering policy with a generated seed. |
| phase_policy | [OperationRunPhasePolicy](#v1-OperationRunPhasePolicy) |  | Optional. If omitted, the run has one phase containing all selected rack execution targets. |

<a name="v1-OperationRunOrderingPolicy"></a>

### OperationRunOrderingPolicy

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| random | [OperationRunRandomOrdering](#v1-OperationRunRandomOrdering) |  |  |
| physical_location | [OperationRunPhysicalLocationOrdering](#v1-OperationRunPhysicalLocationOrdering) |  | Reserved for a later implementation. The first implementation keeps this API branch but rejects it as unsupported. |

<a name="v1-OperationRunPercentagePhase"></a>

### OperationRunPercentagePhase

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| percentage | [int32](#int32) |  | Required. Valid range: 1..100. Percentage phase values must sum to 100. |

<a name="v1-OperationRunPhaseAdvancePolicy"></a>

### OperationRunPhaseAdvancePolicy

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| auto_advance | [bool](#bool) |  | When false, a completed phase pauses with PHASE_GATE and waits for AdvanceOperationRunPhase. When true, the dispatcher advances to the next phase automatically as long as global safety gates are not tripped. |

<a name="v1-OperationRunPhasePolicy"></a>

### OperationRunPhasePolicy

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| equal | [EqualOperationRunPhases](#v1-EqualOperationRunPhases) |  |  |
| percentage | [PercentageOperationRunPhases](#v1-PercentageOperationRunPhases) |  |  |
| count | [CountOperationRunPhases](#v1-CountOperationRunPhases) |  |  |
| advance_policy | [OperationRunPhaseAdvancePolicy](#v1-OperationRunPhaseAdvancePolicy) |  | Optional. Default: manual phase advancement. |

<a name="v1-OperationRunPhaseStats"></a>

### OperationRunPhaseStats

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| phase_index | [int32](#int32) |  | For current_phase_stats, this is the current phase index. For cumulative_phase_stats, this is the latest included phase index. |
| selected_targets | [int32](#int32) |  |  |
| outcome_counts | [OperationRunTargetOutcomeCounts](#v1-OperationRunTargetOutcomeCounts) |  |  |

<a name="v1-OperationRunPhysicalLocationOrdering"></a>

### OperationRunPhysicalLocationOrdering

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| strategy | [OperationRunPhysicalLocationOrdering.Strategy](#v1-OperationRunPhysicalLocationOrdering-Strategy) |  |  |

<a name="v1-OperationRunRandomOrdering"></a>

### OperationRunRandomOrdering

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| seed | [string](#string) |  | Optional. If omitted, the service generates one and stores it. |

<a name="v1-OperationRunSafetyGate"></a>

### OperationRunSafetyGate

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| failure_rate | [OperationRunFailureRateGate](#v1-OperationRunFailureRateGate) |  |  |
| failure_count | [OperationRunFailureCountGate](#v1-OperationRunFailureCountGate) |  |  |

<a name="v1-OperationRunSafetyPolicy"></a>

### OperationRunSafetyPolicy

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| gates | [OperationRunSafetyGate](#v1-OperationRunSafetyGate) | repeated | Gates compose with OR: the dispatcher pauses the run when any gate crosses its configured threshold. |

<a name="v1-OperationRunSelector"></a>

### OperationRunSelector

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| percentage | [PercentageSelector](#v1-PercentageSelector) |  |  |

<a name="v1-OperationRunState"></a>

### OperationRunState

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| status | [OperationRunStatus](#v1-OperationRunStatus) |  |  |
| reason | [OperationRunStatusReason](#v1-OperationRunStatusReason) |  |  |

<a name="v1-OperationRunStateFilter"></a>

### OperationRunStateFilter

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| status | [OperationRunStatus](#v1-OperationRunStatus) | optional |  |
| reason | [OperationRunStatusReason](#v1-OperationRunStatusReason) | optional |  |

<a name="v1-OperationRunStats"></a>

### OperationRunStats

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| current_phase_stats | [OperationRunPhaseStats](#v1-OperationRunPhaseStats) |  |  |
| cumulative_phase_stats | [OperationRunPhaseStats](#v1-OperationRunPhaseStats) |  |  |

<a name="v1-OperationRunSummary"></a>

### OperationRunSummary

OperationRunSummary is the lightweight representation returned by
ListOperationRuns. It intentionally omits the full configuration and
target-derived phase stats; callers can use GetOperationRun for those details.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| name | [string](#string) |  |  |
| description | [string](#string) |  |  |
| operation_kind | [OperationKind](#v1-OperationKind) |  |  |
| state | [OperationRunState](#v1-OperationRunState) |  |  |
| status_message | [string](#string) |  |  |
| total_phases | [int32](#int32) |  |  |
| created_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| updated_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| started_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional |  |
| finished_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional |  |

<a name="v1-OperationRunTarget"></a>

### OperationRunTarget

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| operation_run_id | [UUID](#v1-UUID) |  |  |
| rack_id | [UUID](#v1-UUID) |  |  |
| sequence_index | [int32](#int32) |  |  |
| phase_index | [int32](#int32) |  |  |
| task_id | [UUID](#v1-UUID) |  | absent until a child task has been submitted |
| status | [OperationRunTargetStatus](#v1-OperationRunTargetStatus) |  |  |
| message | [string](#string) |  |  |
| components_by_type | [ComponentsByType](#v1-ComponentsByType) |  |  |
| created_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| updated_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| rack_external_id | [string](#string) |  |  |

<a name="v1-OperationRunTargetOutcomeCounts"></a>

### OperationRunTargetOutcomeCounts

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| completed | [int32](#int32) |  |  |
| failed | [int32](#int32) |  |  |
| terminated | [int32](#int32) |  |  |
| skipped | [int32](#int32) |  |  |

<a name="v1-OperationRunTargetScope"></a>

### OperationRunTargetScope

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| exclude_operation_run_ids | [UUID](#v1-UUID) | repeated | Prior operation runs whose materialized rack execution targets should be excluded from this run&#39;s candidate scope. The base scope is the embedded operation target_spec when present; otherwise it is the default qualified/applicable scope. |
| default_scope_component_filter | [ComponentFilter](#v1-ComponentFilter) |  | Restricts components when the embedded operation target_spec is omitted and the planner uses the default qualified/applicable rack scope. Omit to target all applicable components in the default scope. This must not be set together with an explicit operation target_spec. |

<a name="v1-OperationTargetSpec"></a>

### OperationTargetSpec

OperationTargetSpec contains targets for an operation.
Supports rack-level or NVLink-domain targeting (with optional type filtering),
or component-level targeting (by UUID or external reference), but not more
than one target kind at a time.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| racks | [RackTargets](#v1-RackTargets) |  |  |
| components | [ComponentTargets](#v1-ComponentTargets) |  |  |
| nvl_domains | [NVLDomainTargets](#v1-NVLDomainTargets) |  |  |

<a name="v1-OrderBy"></a>

### OrderBy

OrderBy represents ordering specification

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_field | [RackOrderByField](#v1-RackOrderByField) |  | For rack queries |
| component_field | [ComponentOrderByField](#v1-ComponentOrderByField) |  | For component queries |
| direction | [string](#string) |  | ASC or DESC |

<a name="v1-Pagination"></a>

### Pagination

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| offset | [int32](#int32) |  |  |
| limit | [int32](#int32) |  |  |

<a name="v1-PatchComponentRequest"></a>

### PatchComponentRequest

PatchComponent - update a single component&#39;s fields

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  | Required: component UUID |
| firmware_version | [string](#string) | optional | Update firmware version |
| position | [RackPosition](#v1-RackPosition) | optional | Update slot_id, tray_idx, host_id |
| description | [string](#string) | optional | Update description (JSON string) |
| rack_id | [UUID](#v1-UUID) | optional | Re-assign to a different rack |
| bmcs | [BMCInfo](#v1-BMCInfo) | repeated | Update BMCs (matched by MAC address; create if new) |
| update_mask | [google.protobuf.FieldMask](https://protobuf.dev/reference/protobuf/google.protobuf/) |  | Optional for backward compatibility. When omitted, position replaces all three coordinates. When set, supported paths are position.slot_id, position.tray_idx, and position.host_id; only those coordinates change. |

<a name="v1-PatchComponentResponse"></a>

### PatchComponentResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| component | [Component](#v1-Component) |  | The updated component |

<a name="v1-PatchRackRequest"></a>

### PatchRackRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack | [Rack](#v1-Rack) |  |  |

<a name="v1-PatchRackResponse"></a>

### PatchRackResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| report | [string](#string) |  |  |

<a name="v1-PauseOperationRunRequest"></a>

### PauseOperationRunRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |

<a name="v1-PauseTaskScheduleRequest"></a>

### PauseTaskScheduleRequest

PauseTaskScheduleRequest disables a TaskSchedule without deleting it.
The schedule will not fire until resumed. Has no effect if already paused.
Returns an error for a one-time schedule that has already fired.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |

<a name="v1-PerComponentFirmwareAuthenticationData"></a>

### PerComponentFirmwareAuthenticationData

PerComponentFirmwareAuthenticationData carries independent authentication
data for each supported firmware tray type. An omitted field means that tray
type receives no authentication data.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| compute | [string](#string) | optional |  |
| nvswitch | [string](#string) | optional |  |
| powershelf | [string](#string) | optional |  |

<a name="v1-PercentageOperationRunPhases"></a>

### PercentageOperationRunPhases

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| phases | [OperationRunPercentagePhase](#v1-OperationRunPercentagePhase) | repeated |  |

<a name="v1-PercentageSelector"></a>

### PercentageSelector

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| percentage | [int32](#int32) |  | Required. Valid range: 1..100. |
| seed | [string](#string) |  | Optional. If omitted, the service generates one and stores it so the selected cohort is deterministic and auditable. |

<a name="v1-PowerActionDetails"></a>

### PowerActionDetails

A present Core value with no actions and no nested error means no tracked
maintenance was found. A nested error still makes that Core value unavailable.
Unsupported means the Core server did not provide action details; it must not
be interpreted as a successful empty action list.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| value | [forge.ComponentPowerActionDetails](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/rpc/proto/forge.proto) |  |  |
| error | [PowerDetailsReadError](#v1-PowerDetailsReadError) |  |  |

<a name="v1-PowerActualDetails"></a>

### PowerActualDetails

A Core observation, including its per-device failure, or a Flow read failure.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| value | [forge.ComponentPowerObservation](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/rpc/proto/forge.proto) |  |  |
| error | [PowerDetailsReadError](#v1-PowerDetailsReadError) |  |  |

<a name="v1-PowerControlTaskOperation"></a>

### PowerControlTaskOperation

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| operation | [PowerControlOperation](#v1-PowerControlOperation) |  | Required. UNSPECIFIED and unknown values are rejected. |
| override_readiness_check | [bool](#bool) |  | Bypasses the component readiness gate when the task executes. |

<a name="v1-PowerDesiredDetails"></a>

### PowerDesiredDetails

Stored Core policy, including NotApplicable/Unavailable, or a Flow read failure.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| value | [forge.ComponentPowerPolicy](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/rpc/proto/forge.proto) |  |  |
| error | [PowerDetailsReadError](#v1-PowerDetailsReadError) |  |  |

<a name="v1-PowerOffRackRequest"></a>

### PowerOffRackRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) |  | Target racks or NVLink domains with an optional type filter, or specific components |
| forced | [bool](#bool) |  |  |
| description | [string](#string) |  | optional task description |
| queue_options | [QueueOptions](#v1-QueueOptions) | optional |  |
| rule_id | [UUID](#v1-UUID) | optional | optional: override rule resolution with a specific rule |
| override_readiness_check | [bool](#bool) |  | When true, proceed with the power-off even if one or more target components (or, for rack-scoped components, any host on the owning rack) are reported as not ready for the operation by their persisted ComponentOperationStatus. Intended for operator-supervised maintenance where tenant impact has been acknowledged out-of-band; the bypass is recorded in the server log. |
| execution_mode | [ExecutionMode](#v1-ExecutionMode) |  | Strict (default) stops on failure. BestEffort excludes missing targets and failed/unknown targets from later steps while continuing other targets. Cross-type stage ordering remains a dependency barrier; failed predecessor types skip later dependent types. Group checks retain the complete group. All exclusions and failures remain in the task report. Tenant readiness and task conflict checks remain enforced. Omitted means Strict. |
| device_credential_overrides | [DeviceCredentialOverrides](#v1-DeviceCredentialOverrides) |  | Optional device logins for direct dispatch. Requires override_readiness_check. Omitted pairs retain configured credential lookup. |

<a name="v1-PowerOnRackRequest"></a>

### PowerOnRackRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) |  | Target racks or NVLink domains with an optional type filter, or specific components |
| description | [string](#string) |  | optional task description |
| queue_options | [QueueOptions](#v1-QueueOptions) | optional |  |
| rule_id | [UUID](#v1-UUID) | optional | optional: override rule resolution with a specific rule |
| override_readiness_check | [bool](#bool) |  | When true, proceed with the power-on even if one or more target components (or, for rack-scoped components, any host on the owning rack) are reported as not ready for the operation by their persisted ComponentOperationStatus. Intended for operator-supervised maintenance where tenant impact has been acknowledged out-of-band; the bypass is recorded in the server log. |
| execution_mode | [ExecutionMode](#v1-ExecutionMode) |  | Strict (default) stops on failure. BestEffort excludes missing targets and failed/unknown targets from later steps while continuing other targets. Cross-type stage ordering remains a dependency barrier; failed predecessor types skip later dependent types. Group checks retain the complete group. All exclusions and failures remain in the task report. Tenant readiness and task conflict checks remain enforced. Omitted means Strict. |
| device_credential_overrides | [DeviceCredentialOverrides](#v1-DeviceCredentialOverrides) |  | Optional device logins for direct dispatch. Requires override_readiness_check. Omitted pairs retain configured credential lookup. |

<a name="v1-PowerOperations"></a>

### PowerOperations

Core maintenance and Flow tasks are separate records without a correlation ID.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| actions | [PowerActionDetails](#v1-PowerActionDetails) |  |  |
| tasks | [PowerTaskDetailsList](#v1-PowerTaskDetailsList) |  |  |

<a name="v1-PowerResetRackRequest"></a>

### PowerResetRackRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) |  | Target racks or NVLink domains with an optional type filter, or specific components |
| forced | [bool](#bool) |  |  |
| description | [string](#string) |  | optional task description |
| queue_options | [QueueOptions](#v1-QueueOptions) | optional |  |
| rule_id | [UUID](#v1-UUID) | optional | optional: override rule resolution with a specific rule |
| override_readiness_check | [bool](#bool) |  | When true, proceed with the reset even if one or more target components (or, for rack-scoped components, any host on the owning rack) are reported as not ready for the operation by their persisted ComponentOperationStatus. Intended for operator-supervised maintenance where tenant impact has been acknowledged out-of-band; the bypass is recorded in the server log. |
| execution_mode | [ExecutionMode](#v1-ExecutionMode) |  | Strict (default) stops on failure. BestEffort excludes missing targets and failed/unknown targets from later steps while continuing other targets. Cross-type stage ordering remains a dependency barrier; failed predecessor types skip later dependent types. Group checks retain the complete group. All exclusions and failures remain in the task report. Tenant readiness and task conflict checks remain enforced. Omitted means Strict. |
| device_credential_overrides | [DeviceCredentialOverrides](#v1-DeviceCredentialOverrides) |  | Optional device logins for direct dispatch. Requires override_readiness_check. Omitted pairs retain configured credential lookup. |

<a name="v1-PowerTaskDetails"></a>

### PowerTaskDetails

Informational task details with recorded identities, not inferred live targets.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| rack_id | [UUID](#v1-UUID) |  |  |
| operation | [TaskOperation](#v1-TaskOperation) |  |  |
| targets | [ComponentsByType](#v1-ComponentsByType) |  | Recorded Flow UUIDs grouped by type, including IDs no longer in inventory. Absent when no targets were recorded. |
| status | [TaskStatus](#v1-TaskStatus) |  | Waiting, Pending, or Running. Running does not prove hardware dispatch. |
| created_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| updated_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| started_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  | Present only if the task store recorded an execution start. |
| relevance | [PowerTaskRelevance](#v1-PowerTaskRelevance) |  |  |
| waiting_context | [PowerTaskWaitingContext](#v1-PowerTaskWaitingContext) |  | Populated for Waiting tasks; absent for Pending/Running (not applicable). On a Waiting task, absence means the service did not provide context. |
| external_targets | [PowerTaskExternalTargets](#v1-PowerTaskExternalTargets) |  | Inventory identifiers for REST consumers. Absent on older services/proxies; a present result has every member of targets or a categorized error. Failure here does not remove the task or change its recorded UUID targets. |

<a name="v1-PowerTaskDetailsList"></a>

### PowerTaskDetailsList

Outstanding power tasks, ordered by created_at then task ID, ascending.
Rack results include every outstanding task with full recorded targets.
Tray results include only recorded selections or power-shelf tasks affecting
the tray&#39;s current Flow rack. Tasks with no targets or from a former rack are
excluded from tray results; missing rack assignment returns NotLinked.
More than 256 outstanding rack power tasks makes this entire section unavailable,
even if fewer target a requested tray. Error is absent on success, including
empty; entries is empty on failure. Entries contain only power tasks; other
task kinds can appear as brief waiting-context references. Execution reports
are excluded.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| entries | [PowerTaskDetails](#v1-PowerTaskDetails) | repeated |  |
| error | [PowerDetailsReadError](#v1-PowerDetailsReadError) | optional |  |

<a name="v1-PowerTaskExternalTargets"></a>

### PowerTaskExternalTargets

External identities read from retained inventory, including soft-deleted rows.
These are the identities available at read time, not a historical copy saved
with the task. A component may have moved racks since the task was recorded.
Error is absent on success, including an empty recorded selection. On failure,
rack_id and targets are empty; no partial selection or Flow UUID fallback is
returned. Lookup shares the power-details request&#39;s existing read deadline.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [string](#string) |  | External identifier of the task&#39;s recorded rack; nonempty on success. |
| targets | [ExternalRef](#v1-ExternalRef) | repeated | Membership and order match the existing PowerTaskDetails.targets field, which is ordered by type and UUID, not by external ID. Each type is explicit and matches the selected type. |
| error | [PowerDetailsReadError](#v1-PowerDetailsReadError) | optional | NotLinked means a rack or component identity is missing, empty, or purged. InvalidResponse means a selected type is unknown or disagrees with the inventory type, a target UUID is malformed, or the retained rack reply has wrong identity or cardinality. DeadlineExceeded/ReadFailed mean lookup failed; Unsupported means the dependency does not implement the read. LimitExceeded means external identity lookup was skipped because the UUID text alone cannot fit, or the result was removed to fit the response limit. |

<a name="v1-PowerTaskReference"></a>

### PowerTaskReference

The full operation and recorded targets are stored once in the rack task list.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| relevance | [PowerTaskRelevance](#v1-PowerTaskRelevance) |  |  |

<a name="v1-PowerTaskReferenceList"></a>

### PowerTaskReferenceList

References follow rack task order. Error is absent on a successful empty list;
supported members mirror a failed rack task read, with no entries in that case.
Unsupported component types always return Unsupported with no entries.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| entries | [PowerTaskReference](#v1-PowerTaskReference) | repeated |  |
| error | [PowerDetailsReadError](#v1-PowerDetailsReadError) | optional |  |

<a name="v1-PowerTaskWaitingContext"></a>

### PowerTaskWaitingContext

Nearby work observed for a Waiting power task, not a saved reason for waiting.
Tasks can change between the power-task read and this metadata read. Both lists
are ordered by creation time, then ID, ascending. Error is absent on success,
including empty lists; lists are empty on failure. More than 256 nonterminal
tasks in the rack makes context unavailable without discarding power tasks.
If a tray or rack response exceeds its byte limit, populated context lists
are replaced with LimitExceeded first. Tray responses can then discard their
external identity metadata and then their complete task section. Rack
responses keep all tasks and references or fail
the RPC with ResourceExhausted.
A task can also wait for linked inventory; this context is not a readiness check.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| active_conflicts | [TaskBrief](#v1-TaskBrief) | repeated | Pending or Running tasks that match Flow&#39;s current conflict rules. |
| earlier_waiting | [TaskBrief](#v1-TaskBrief) | repeated | Waiting tasks of any kind in the same rack with strictly earlier creation times. Equal timestamps are excluded. These references do not establish exact blockers, queue position, historical causes, or execution order. |
| error | [PowerDetailsReadError](#v1-PowerDetailsReadError) | optional | Absent on success. LimitExceeded means the metadata row limit was exceeded or context references were removed to fit the response byte limit. DeadlineExceeded or ReadFailed means the metadata could not be read. |

<a name="v1-PreviewTaskResponse"></a>

### PreviewTaskResponse

PreviewTaskResponse describes what a real submission of the same request
would do. Nothing is persisted, locked, or dispatched.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| would_be_tasks | [WouldBeTask](#v1-WouldBeTask) | repeated | One entry per rack, ordered by rack ID. |

<a name="v1-PurgeComponentRequest"></a>

### PurgeComponentRequest

PurgeComponent - permanently remove a soft-deleted component

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  | Required: component UUID to purge (must already be soft-deleted) |

<a name="v1-PurgeComponentResponse"></a>

### PurgeComponentResponse

<a name="v1-PurgeRackRequest"></a>

### PurgeRackRequest

PurgeRack - permanently remove a soft-deleted rack and its components

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  | Required: rack UUID to purge (must already be soft-deleted) |

<a name="v1-PurgeRackResponse"></a>

### PurgeRackResponse

<a name="v1-QueueOptions"></a>

### QueueOptions

QueueOptions controls how a task behaves when a conflict is detected.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| conflict_strategy | [ConflictStrategy](#v1-ConflictStrategy) |  | How to handle the task when a conflict is detected. Defaults to CONFLICT_STRATEGY_REJECT (wire value 0). |
| queue_timeout_seconds | [int32](#int32) |  | How long (seconds) to wait in queue before expiring. 0 means use the server default (~1h). Only relevant when conflict_strategy is CONFLICT_STRATEGY_QUEUE. |

<a name="v1-Rack"></a>

### Rack

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| info | [DeviceInfo](#v1-DeviceInfo) |  |  |
| location | [Location](#v1-Location) |  |  |
| components | [Component](#v1-Component) | repeated |  |
| nvl_domain_ids | [UUID](#v1-UUID) | repeated | Not set on responses: Core NVLink Domain IDs are strings, see nvl_domain_external_ids |
| task_stats | [TaskStats](#v1-TaskStats) |  | All active Tasks on this rack, including component-scoped Tasks. |
| external_id | [string](#string) |  |  |
| operation_status | [Phase](#v1-Phase) |  | Operability phase aggregated from component phases. |
| health | [HealthReport](#v1-HealthReport) |  | Latest Core aggregate health snapshot mirrored by inventory sync. |
| rack_profile_id | [string](#string) | optional | Core rack profile mirrored by expected inventory sync. |
| nvl_domain_external_ids | [string](#string) | repeated | Core NVLink Domains with a discovered member in this rack, ascending; empty when Domain membership is unavailable |
| operation_status_details | [RackOperationStatusDetails](#v1-RackOperationStatusDetails) |  | Output only. Absent on older servers; ignored on inventory writes. |

<a name="v1-RackComponentFirmwareDetails"></a>

### RackComponentFirmwareDetails

One inventory member with the same Core section meanings as tray firmware.
Unsupported or unlinked members remain visible with explicit Core read errors.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| internal_component_id | [UUID](#v1-UUID) |  | Inventory UUID used to associate reads and saved selections; not a hardware ID. |
| component_id | [string](#string) | optional | Stored hardware link, absent when empty. A malformed link remains visible alongside ReadFailed errors; its presence does not prove a valid Core identity. |
| component_type | [ComponentType](#v1-ComponentType) |  |  |
| actual | [FirmwareActualDetails](#v1-FirmwareActualDetails) |  |  |
| desired | [FirmwareDesiredDetails](#v1-FirmwareDesiredDetails) |  |  |
| operations | [RackComponentFirmwareOperations](#v1-RackComponentFirmwareOperations) |  |  |

<a name="v1-RackComponentFirmwareOperations"></a>

### RackComponentFirmwareOperations

Core actions and references to shared tasks are independent observations.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| actions | [FirmwareActionDetails](#v1-FirmwareActionDetails) |  |  |
| tasks | [FirmwareTaskReferenceList](#v1-FirmwareTaskReferenceList) |  |  |

<a name="v1-RackFirmwareCoverage"></a>

### RackFirmwareCoverage

Independent installed/expected collection availability. The three categories
sum to total. All zero counts describe an empty rack; they do not prove an
update completed or that firmware versions match their expectations.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| total | [uint64](#uint64) |  |  |
| reporting | [uint64](#uint64) |  | A received collection, including empty collections or failed entries. |
| unsupported | [uint64](#uint64) |  | Unsupported inventory kinds or explicit Core backend Unsupported errors. |
| unavailable | [uint64](#uint64) |  | Other missing collections, including unlinked members, failed reads, missing RPCs and missing required sections. These are not empty collections. |

<a name="v1-RackFirmwareDetails"></a>

### RackFirmwareDetails

Firmware collections remain on their components; there is no rack-wide version
or compliance verdict. Inventory and dependency reads share at most 30 seconds,
ending one second before an earlier caller deadline. Core batches run in
compute, NVLink switch, power shelf order, with at most 64 unique targets each.
Later failed or expired batches retain earlier completed evidence. After the
budget expires, remaining batches report DeadlineExceeded without a Core call.
Caller cancellation fails the RPC after both readers have been joined.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [UUID](#v1-UUID) |  | Internal Flow rack UUID, also used by saved tasks. |
| rack_external_id | [string](#string) |  | External identifier accepted by this RPC; never a UUID fallback. |
| actual | [RackFirmwareCoverage](#v1-RackFirmwareCoverage) |  |  |
| desired | [RackFirmwareCoverage](#v1-RackFirmwareCoverage) |  |  |
| operations | [RackFirmwareOperations](#v1-RackFirmwareOperations) |  | Shared tasks only; actions remain with their component. |
| components | [RackComponentFirmwareDetails](#v1-RackComponentFirmwareDetails) | repeated | Every current inventory member, including unlinked and unsupported types, ordered by component_type then internal_component_id ascending. |

<a name="v1-RackFirmwareOperations"></a>

### RackFirmwareOperations

Outstanding firmware tasks appear once, including selections no longer in
current inventory. FirmwareTaskDetailsList supplies ordering and error meanings.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| tasks | [FirmwareTaskDetailsList](#v1-FirmwareTaskDetailsList) |  |  |

<a name="v1-RackMemberPowerActions"></a>

### RackMemberPowerActions

One member&#39;s action result; its absence or failure is never a successful empty
list. Individual Core actions retain their order: Active before Pending.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| internal_component_id | [UUID](#v1-UUID) |  | Internal Flow member ID, used to associate unlinked members with their compiled actions when component_id is absent. Not a REST hardware ID. |
| component_id | [string](#string) | optional | External inventory ID, matching Component.component_id. Absent until the inventory member has a managed Core identity. |
| component_type | [ComponentType](#v1-ComponentType) |  |  |
| details | [PowerActionDetails](#v1-PowerActionDetails) |  |  |

<a name="v1-RackOperationStatusDetails"></a>

### RackOperationStatusDetails

RackOperationStatusDetails explains operation_status, not operation admission.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| tray_counts_by_type | [TrayStatusCountsByType](#v1-TrayStatusCountsByType) |  | Counts of active Compute, NVSwitch and PowerShelf inventory records from the same snapshot used for operation_status, independent of expansion. Undiscovered records and other component types are excluded. No freshness or expected-inventory completeness guarantee is implied. |

<a name="v1-RackPosition"></a>

### RackPosition

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| slot_id | [int32](#int32) |  |  |
| tray_idx | [int32](#int32) |  |  |
| host_id | [int32](#int32) |  |  |

<a name="v1-RackPowerCoverage"></a>

### RackPowerCoverage

These mutually exclusive categories sum to total. Read a summary state
alongside complete and these counts, especially when desired policy is absent.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| total | [uint32](#uint32) |  |  |
| known | [uint32](#uint32) |  |  |
| unknown | [uint32](#uint32) |  | Explicit Unknown hardware observations; always zero for desired policy. |
| unavailable | [uint32](#uint32) |  | Failed, unlinked or malformed reads, not an Off observation. |
| not_applicable | [uint32](#uint32) |  | Core reports that stored desired policy does not apply to this member. |
| no_policy | [uint32](#uint32) |  | Core found no stored policy. A managed target reported NotFound counts as unavailable instead. |
| disabled_policy | [uint32](#uint32) |  | A stored PowerManagerDisabled policy; it does not vote as On or Off. |
| unsupported | [uint32](#uint32) |  | Inventory types without power reads, such as ToR switches, UMS and CDUs, plus explicit Unsupported observations from a Core backend without passive reads. These do not make the summary incomplete. A supported member whose Core RPC is unavailable or unimplemented counts as unavailable instead. |

<a name="v1-RackPowerDetails"></a>

### RackPowerDetails

Summaries are synthesized from member evidence, not a rack hardware reading or
a new desired rack policy. Inventory and all child reads share at most 30 seconds
from this RPC&#39;s entry, capped one second before an earlier caller deadline. Caller
cancellation fails the RPC; dependency failures remain visible in each member.
Core batches run sequentially by component type; if earlier reads consume the
budget, later members report DeadlineExceeded without another Core call.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [UUID](#v1-UUID) |  | Internal Flow rack ID, matching the rack_id stored on its tasks. Public REST hardware identity comes from rack_external_id. |
| rack_external_id | [string](#string) |  | External rack identifier accepted by this RPC and rack inventory APIs. |
| actual | [RackPowerSummary](#v1-RackPowerSummary) |  |  |
| desired | [RackPowerSummary](#v1-RackPowerSummary) |  |  |
| operations | [RackPowerOperations](#v1-RackPowerOperations) |  |  |
| trays | [RackTrayPowerDetails](#v1-RackTrayPowerDetails) | repeated | Every current, non-deleted inventory member, including unlinked and unsupported types, ordered by component_type enum value, then internal_component_id ascending. Unsupported types report Unsupported in Core and task-reference sections. |

<a name="v1-RackPowerOperations"></a>

### RackPowerOperations

Compiled actions preserve each member&#39;s identity and availability, including
successful empty action lists. Actions follow the same order as trays and
match each tray&#39;s action result. Core actions and Flow tasks are independent
observations; no correlation ID associates them.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| actions | [RackMemberPowerActions](#v1-RackMemberPowerActions) | repeated |  |
| tasks | [PowerTaskDetailsList](#v1-PowerTaskDetailsList) |  | Each outstanding task occurs once by ID, ordered by created_at then UUID. Full recorded targets remain, including moved, removed and empty selections. Relevance is unspecified here; it is recorded on each member&#39;s references. |

<a name="v1-RackPowerSummary"></a>

### RackPowerSummary

A shared known state requires complete applicable evidence.
Unknown or unavailable supported members make state Unknown, unless known members disagree, which reports Mixed.
Unsupported members do not make the summary incomplete.
Desired votes come only from enabled On or Off policies; NotApplicable, NoPolicy and DisabledPolicy are coverage, not votes.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| state | [RackPowerState](#v1-RackPowerState) |  |  |
| coverage | [RackPowerCoverage](#v1-RackPowerCoverage) |  |  |
| complete | [bool](#bool) |  | True when coverage has no unknown or unavailable members, meaning every member that supports power reads reported. Unsupported members never make a summary incomplete, so a rack with ToR switches can still be complete. |

<a name="v1-RackRuleAssociation"></a>

### RackRuleAssociation

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [UUID](#v1-UUID) |  |  |
| operation_type | [OperationType](#v1-OperationType) |  |  |
| operation_code | [string](#string) |  | Specific operation code (e.g., &#34;power_on&#34;, &#34;upgrade&#34;) |
| rule_id | [UUID](#v1-UUID) |  |  |
| created_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| updated_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |

<a name="v1-RackTarget"></a>

### RackTarget

RackTarget identifies a rack and optionally filters by component type.
To target specific components, use the component-level APIs instead.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  | Flow rack UUID |
| name | [string](#string) |  | Rack name |
| external_id | [string](#string) |  |  |
| component_types | [ComponentType](#v1-ComponentType) | repeated | Optional: filter by component type. Omit (or send empty list) to include all components in the rack. |

<a name="v1-RackTargets"></a>

### RackTargets

RackTargets contains one or more rack targets

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| targets | [RackTarget](#v1-RackTarget) | repeated |  |

<a name="v1-RackTrayPowerDetails"></a>

### RackTrayPowerDetails

Member observations, policies and actions use the GetTrayPowerDetails meanings.
The enclosing rack supplies rack identity; unsupported inventory types remain
visible with section errors, and locally invalid Core IDs fail only that member&#39;s
Core sections. Task references point to complete RackPowerOperations.tasks.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| internal_component_id | [UUID](#v1-UUID) |  | Internal Flow member ID, used to associate unlinked members with their compiled actions when component_id is absent. Not a REST hardware ID. |
| component_id | [string](#string) | optional | External inventory ID, matching Component.component_id. Absent until the inventory member has a managed Core identity. |
| component_type | [ComponentType](#v1-ComponentType) |  |  |
| actual | [PowerActualDetails](#v1-PowerActualDetails) |  |  |
| desired | [PowerDesiredDetails](#v1-PowerDesiredDetails) |  |  |
| operations | [RackTrayPowerOperations](#v1-RackTrayPowerOperations) |  |  |

<a name="v1-RackTrayPowerOperations"></a>

### RackTrayPowerOperations

One member&#39;s Core actions and references to the rack&#39;s full Flow task records.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| actions | [PowerActionDetails](#v1-PowerActionDetails) |  |  |
| tasks | [PowerTaskReferenceList](#v1-PowerTaskReferenceList) |  |  |

<a name="v1-RemoveTaskScheduleScopeRequest"></a>

### RemoveTaskScheduleScopeRequest

RemoveTaskScheduleScopeRequest removes a single rack scope entry by its scope ID.
In-flight tasks for that rack are not cancelled.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| scope_id | [UUID](#v1-UUID) |  |  |

<a name="v1-ReplaceEventRuleBindingRequest"></a>

### ReplaceEventRuleBindingRequest

ReplaceEventRuleBindingRequest replaces an existing assignment without changing
the destination policy&#39;s definition or enabled state. It cannot create a binding.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| expected_revision | [int64](#int64) | optional | Required positive revision from the binding being replaced. Omitted, zero, or negative values return InvalidArgument before mutation. After request, scope, and destination-policy validation succeeds, a changed revision or absent binding returns AlreadyExists without mutation. A matching same-policy assignment is a no-op and preserves its revision. A missing destination policy or policy event-type mismatch returns InvalidArgument before the binding precondition is checked. External Rack resolution can also fail before this check. |
| event_type | [string](#string) |  |  |
| rule_id | [UUID](#v1-UUID) |  |  |
| scope | [EventRuleScope](#v1-EventRuleScope) |  |  |

<a name="v1-ResumeOperationRunRequest"></a>

### ResumeOperationRunRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |

<a name="v1-ResumeTaskScheduleRequest"></a>

### ResumeTaskScheduleRequest

ResumeTaskScheduleRequest re-enables a paused TaskSchedule. For interval
and cron schedules, next_run_at is recomputed from the current time so the
schedule does not fire immediately. Has no effect if already enabled.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |

<a name="v1-ScheduleConfig"></a>

### ScheduleConfig

ScheduleConfig groups the scheduling fields shared by multiple request types.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| name | [string](#string) |  |  |
| spec | [ScheduleSpec](#v1-ScheduleSpec) |  |  |
| overlap_policy | [OverlapPolicy](#v1-OverlapPolicy) |  |  |

<a name="v1-ScheduleSpec"></a>

### ScheduleSpec

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| type | [ScheduleSpecType](#v1-ScheduleSpecType) |  |  |
| spec | [string](#string) |  |  |
| timezone | [string](#string) |  | IANA timezone for interpreting cron specs (e.g. &#34;America/New_York&#34;). Defaults to &#34;UTC&#34;. Ignored for interval and one-time specs. |

<a name="v1-ScheduledOperation"></a>

### ScheduledOperation

ScheduledOperation is the shared operation oneof used by
CreateTaskScheduleRequest and CheckScheduleConflictsRequest.
Centralising it here means a single proto change adds support for a new
operation type in both RPCs, and the Go conversion logic lives in one place.

Note: the embedded request messages (e.g. PowerOnRackRequest) may carry a
description field, but it is ignored when used inside a ScheduledOperation.
The dispatcher generates task descriptions automatically at fire time in the
form &#34;&lt;schedule name&gt; — &lt;RFC3339 timestamp&gt;&#34;.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| power_on | [PowerOnRackRequest](#v1-PowerOnRackRequest) |  |  |
| power_off | [PowerOffRackRequest](#v1-PowerOffRackRequest) |  |  |
| power_reset | [PowerResetRackRequest](#v1-PowerResetRackRequest) |  |  |
| bring_up | [BringUpRackRequest](#v1-BringUpRackRequest) |  |  |
| upgrade_firmware | [UpgradeFirmwareRequest](#v1-UpgradeFirmwareRequest) |  |  |
| ingest | [IngestRackRequest](#v1-IngestRackRequest) |  |  |

<a name="v1-SetRuleAsDefaultRequest"></a>

### SetRuleAsDefaultRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  |  |

<a name="v1-StringQueryInfo"></a>

### StringQueryInfo

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| patterns | [string](#string) | repeated |  |
| is_wildcard | [bool](#bool) |  |  |
| use_or | [bool](#bool) |  |  |

<a name="v1-SubmitTaskResponse"></a>

### SubmitTaskResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| task_ids | [UUID](#v1-UUID) | repeated | Multiple task IDs (1 task per rack) |

<a name="v1-Task"></a>

### Task

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| operation | [string](#string) |  |  |
| rack_id | [UUID](#v1-UUID) |  |  |
| component_uuids | [UUID](#v1-UUID) | repeated |  |
| description | [string](#string) |  | description is provided by the client when the task is created. |
| executor_type | [TaskExecutorType](#v1-TaskExecutorType) |  |  |
| execution_id | [string](#string) |  |  |
| status | [TaskStatus](#v1-TaskStatus) |  |  |
| message | [string](#string) |  | message is brief text tied to status (not execution progress). |
| queue_expires_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional | queue_expires_at is set only for waiting tasks; absent for all other statuses. |
| created_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| finished_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional |  |
| applied_rule_id | [UUID](#v1-UUID) | optional |  |
| updated_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| started_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional |  |
| report | [string](#string) |  | report is a versioned JSON document with structured execution progress. |

<a name="v1-TaskBrief"></a>

### TaskBrief

A task reference without its operation payload, report, or description.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  | The stored Flow task UUID, not a Core action or component identity. |
| kind | [TaskKind](#v1-TaskKind) |  | Unspecified when the stored task type has no known API kind. |
| status | [TaskStatus](#v1-TaskStatus) |  | Pending or Running in active_conflicts; Waiting in earlier_waiting. |

<a name="v1-TaskListAppliedFilters"></a>

### TaskListAppliedFilters

TaskListAppliedFilters acknowledges selectors supported and applied by Flow.
Proxy clients can reject a response from an older Agent or Flow that ignored
selectors. Identifiers retain the request representation, before normalization.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [UUID](#v1-UUID) |  |  |
| event_filter | [EventTaskFilter](#v1-EventTaskFilter) |  |  |
| component_id | [UUID](#v1-UUID) |  |  |

<a name="v1-TaskOperation"></a>

### TaskOperation

TaskOperation is the typed, target-independent operation definition used by
new APIs. Existing operation APIs retain their established request messages.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| power_control | [PowerControlTaskOperation](#v1-PowerControlTaskOperation) |  |  |
| firmware_control | [FirmwareControlTaskOperation](#v1-FirmwareControlTaskOperation) |  |  |
| rule_id | [UUID](#v1-UUID) |  | Optional Operation Rule override. Omission uses normal rule resolution. A supplied ID must be a valid non-zero UUID. The rule is checked when Tasks are submitted; an unavailable explicit rule never falls back. Before relying on this override in policies, follow the all-instances upgrade requirement on CreateEventRule; older servers can silently ignore it. |

<a name="v1-TaskSchedule"></a>

### TaskSchedule

TaskSchedule defines when (spec) and what (operation) should run automatically.
Which racks to target is tracked separately in TaskScheduleScope rows and
managed via AddTaskScheduleScope / RemoveTaskScheduleScope / ListTaskScheduleScopes.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| name | [string](#string) |  | unique, human-readable identifier |
| spec | [ScheduleSpec](#v1-ScheduleSpec) |  | when to fire (interval, cron, or one-time) |
| overlap_policy | [OverlapPolicy](#v1-OverlapPolicy) |  |  |
| enabled | [bool](#bool) |  | false = paused (will not fire) |
| next_run_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional | absent for disabled or fully-fired one-time schedules |
| last_run_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional | absent if the schedule has never fired |
| created_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| updated_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |
| operation_type | [string](#string) |  | operation_type identifies the kind of operation this schedule runs. Values: &#34;POWER_ON&#34;, &#34;POWER_OFF&#34;, &#34;POWER_RESET&#34;, &#34;BRING_UP&#34;, &#34;INGEST&#34;, &#34;UPGRADE_FIRMWARE&#34;, &#34;DOWNGRADE_FIRMWARE&#34;, &#34;ROLLBACK_FIRMWARE&#34;. |
| description | [string](#string) |  | description is a human-readable summary of the operation and its key parameters, e.g. &#34;Power Reset (forced)&#34; or &#34;Upgrade Firmware to v2.3.1&#34;. |

<a name="v1-TaskScheduleScope"></a>

### TaskScheduleScope

TaskScheduleScope represents one rack target in a schedule&#39;s scope.
Each scope entry causes one task to be submitted per schedule firing.
last_task_id tracks the task produced for this rack by the most recent firing;
the dispatcher uses it for the overlap check. Absent if no task has fired yet
for this scope (e.g. a newly added rack).

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| schedule_id | [UUID](#v1-UUID) |  |  |
| rack_id | [UUID](#v1-UUID) |  |  |
| types | [ComponentTypes](#v1-ComponentTypes) |  | types filters by component type (e.g. COMPUTE, POWERSHELF). |
| components | [ComponentTargets](#v1-ComponentTargets) |  | components targets specific components by UUID or external reference. |
| last_task_id | [UUID](#v1-UUID) |  | absent until the first firing for this scope |
| created_at | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |

<a name="v1-TaskStats"></a>

### TaskStats

TaskStats counts non-terminal Tasks currently associated with an inventory resource.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| waiting_task_count | [uint32](#uint32) |  |  |
| pending_task_count | [uint32](#uint32) |  |  |
| running_task_count | [uint32](#uint32) |  |  |

<a name="v1-TrayFirmwareDetails"></a>

### TrayFirmwareDetails

Live Core evidence and stored Flow intent describe separately collected facts.
Every section contains a value or an explicit read error; an empty collection
never substitutes for unavailable evidence. No field proves whole-update
completion, active/staged image choice or a universal compliance verdict.
Inventory and child reads share at most 30 seconds from entry, ending one
second before an earlier caller deadline. Caller cancellation fails the RPC
after children are joined; other child failures preserve completed sections.
A failed or timed-out Core RPC makes all three Core sections unavailable;
Flow cannot recover partial Core evidence from a failed transport response.
The encoded proxy response is bounded to 1,991,680 bytes. On overflow, remove
populated waiting references first, then successful external identities, then
the whole task section, each with LimitExceeded and a size recheck. If the
remaining response is too large, return ResourceExhausted. Never clip targets.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| component_id | [string](#string) | optional | Managed inventory ID, absent until linked to Core; never a Flow UUID. |
| component_type | [ComponentType](#v1-ComponentType) |  |  |
| rack_id | [UUID](#v1-UUID) |  | Internal rack assignment, absent for a rackless tray. |
| rack_external_id | [string](#string) | optional | Retained inventory rack identifier, including deleted racks; no UUID fallback. Absent for a rackless tray or when its rack identity cannot be read. |
| actual | [FirmwareActualDetails](#v1-FirmwareActualDetails) |  |  |
| desired | [FirmwareDesiredDetails](#v1-FirmwareDesiredDetails) |  |  |
| operations | [FirmwareOperations](#v1-FirmwareOperations) |  |  |

<a name="v1-TrayPowerDetails"></a>

### TrayPowerDetails

Power details remain readable by MAC before a managed Core ID exists.
Every section is populated with either its value or a categorized error.
Inventory and both child reads share at most 30 seconds from RPC entry, capped
at one second before a caller deadline. Completed sections survive another
section&#39;s failure. Core hardware, policy, and actions may describe different
instants from Flow tasks; Running tasks do not imply active Core actions.
The encoded proxy response is limited to 1,991,680 bytes (1945 KiB).
If the response is oversized, populated waiting-context lists are replaced
with context-level LimitExceeded first, then successful external target results
are replaced with LimitExceeded. If it still exceeds the limit, the entire
task section is replaced with LimitExceeded. If the rest still exceeds the
limit, the RPC returns ResourceExhausted. No task targets are truncated.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| component_id | [string](#string) | optional | External inventory ID, matching Component.component_id. Absent until the inventory member has a managed Core identity. |
| component_type | [ComponentType](#v1-ComponentType) |  |  |
| rack_id | [UUID](#v1-UUID) |  | Absent when this member has no Flow rack assignment. |
| actual | [PowerActualDetails](#v1-PowerActualDetails) |  |  |
| desired | [PowerDesiredDetails](#v1-PowerDesiredDetails) |  |  |
| operations | [PowerOperations](#v1-PowerOperations) |  |  |
| rack_external_id | [string](#string) | optional | The inventory rack identifier used by REST rack and tray resources. Includes retained soft-deleted racks. Absent when no rack identity can be read; older services or proxies also omit it. Never uses the Flow UUID. |

<a name="v1-TrayStatusCounts"></a>

### TrayStatusCounts

TrayStatusCounts partitions participating trays by their operation phase.
An empty rack has all zero counts and operation_status Unknown. A missing or
unrecognized status on an existing participating tray increments unknown.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| ready | [uint32](#uint32) |  | Trays in Ready. |
| in_use | [uint32](#uint32) |  | Trays in InUse. |
| initializing | [uint32](#uint32) |  | Trays in Initializing. |
| error | [uint32](#uint32) |  | Trays in Error. |
| deleting | [uint32](#uint32) |  | Trays in Deleting. |
| unknown | [uint32](#uint32) |  | Trays with unknown, missing or unrecognized status. |

<a name="v1-TrayStatusCountsByType"></a>

### TrayStatusCountsByType

TrayStatusCountsByType always includes all three types, with zero counts for
types without participating records. Empty types do not affect rack phase.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| compute | [TrayStatusCounts](#v1-TrayStatusCounts) |  |  |
| nv_switch | [TrayStatusCounts](#v1-TrayStatusCounts) |  |  |
| power_shelf | [TrayStatusCounts](#v1-TrayStatusCounts) |  |  |

<a name="v1-TriggerTaskScheduleRequest"></a>

### TriggerTaskScheduleRequest

TriggerTaskScheduleRequest fires a TaskSchedule immediately, regardless of
next_run_at or enabled state. The overlap policy is not consulted — all
scopes are submitted unconditionally. Returns an error for a one-time
schedule that has already fired.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |

<a name="v1-UUID"></a>

### UUID

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [string](#string) |  |  |

<a name="v1-UpdateEventRuleRequest"></a>

### UpdateEventRuleRequest

Updates a persisted rule&#39;s description. Exactly one metadata update is required.
Earlier v1 rename and action-replacement requests are intentionally rejected.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  | Required nonzero persisted policy UUID. Built-in policies cannot be updated. |
| metadata | [EventRuleMetadataUpdate](#v1-EventRuleMetadataUpdate) |  |  |
| actions | [EventRuleActionsUpdate](#v1-EventRuleActionsUpdate) |  | Unsupported legacy alternative; always returns InvalidArgument. |

<a name="v1-UpdateOperationRuleRequest"></a>

### UpdateOperationRuleRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rule_id | [UUID](#v1-UUID) |  |  |
| name | [string](#string) | optional |  |
| description | [string](#string) | optional |  |
| rule_definition_json | [string](#string) | optional | JSON-encoded RuleDefinition |

<a name="v1-UpdateTaskScheduleRequest"></a>

### UpdateTaskScheduleRequest

UpdateTaskScheduleRequest updates the scheduling config of an existing
TaskSchedule. To modify which racks are targeted, use
AddTaskScheduleScope / RemoveTaskScheduleScope instead.

update_mask is required and controls which fields are written. Supported paths:

- `schedule.name` – display name
- `schedule.overlap_policy` – overlap behaviour
- `schedule.spec` – full spec block (type &#43; spec string &#43; next_run_at recomputed)
- `schedule.spec.timezone` – timezone only (spec type/string unchanged)

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| id | [UUID](#v1-UUID) |  |  |
| schedule | [ScheduleConfig](#v1-ScheduleConfig) |  |  |
| update_mask | [google.protobuf.FieldMask](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |  |

<a name="v1-UpdateTaskScheduleScopeRequest"></a>

### UpdateTaskScheduleScopeRequest

UpdateTaskScheduleScopeRequest reconciles the schedule&#39;s scope against the
desired target_spec: racks present in desired_scope but not in the current scope
are added; racks present in the current scope but absent from desired_scope are
removed; racks present in both have their component_filter updated if changed.
For NVLink domain and component targets the server resolves rack membership automatically.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| schedule_id | [UUID](#v1-UUID) |  |  |
| desired_scope | [OperationTargetSpec](#v1-OperationTargetSpec) |  |  |

<a name="v1-UpdateTaskScheduleScopeResponse"></a>

### UpdateTaskScheduleScopeResponse

UpdateTaskScheduleScopeResponse returns the complete scope after reconciliation.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| scopes | [TaskScheduleScope](#v1-TaskScheduleScope) | repeated |  |
| added | [int32](#int32) |  | number of scope entries added |
| removed | [int32](#int32) |  | number of scope entries removed |
| updated | [int32](#int32) |  | number of scope entries with updated component_filter |

<a name="v1-UpgradeFirmwareRequest"></a>

### UpgradeFirmwareRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) |  | required: identifies components to upgrade |
| target_version | [string](#string) | optional | optional: target firmware version |
| start_time | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional | optional: scheduled start time |
| end_time | [google.protobuf.Timestamp](https://protobuf.dev/reference/protobuf/google.protobuf/) | optional | optional: scheduled end time |
| description | [string](#string) |  | optional: task description |
| queue_options | [QueueOptions](#v1-QueueOptions) | optional |  |
| rule_id | [UUID](#v1-UUID) | optional | optional: override rule resolution with a specific rule |
| sub_targets | [string](#string) | repeated | Optional firmware sub-parts within the rule, inventory and version scope. Each tray type receives its applicable subset; a type with no match skips all its rule steps. For example, bios selects Compute and Switch BIOS and skips PowerShelf; nvos selects Switch only; dpu selects Compute only. Every name must match a firmware action in scope before dispatch. Empty or omitted retains backend defaults (including PMC for nico PowerShelf); DPU reprovisioning always requires explicit dpu selection. |
| override_readiness_check | [bool](#bool) |  | When true, proceed with the firmware update even if one or more target components (or, for rack-scoped components, any host on the owning rack) are reported as not ready for the operation by their persisted ComponentOperationStatus. The flag is intended for operator-supervised maintenance windows where the tenant impact has been acknowledged out-of-band; setting it bypasses the readiness gate that would otherwise block disruptive operations against tenanted hardware. The bypass is recorded in the server log. |
| authentication_data | [FirmwareAuthenticationData](#v1-FirmwareAuthenticationData) |  | Optional, write-only authentication data for firmware downloads. It is not supported for DPU-only updates or by the legacy NICo compute firmware controller. |
| override_version_check | [bool](#bool) |  | Overrides firmware version-based checks when deciding whether to apply the update. This allows same-version reapplication and downgrade when the selected component backend supports those operations. It does not bypass readiness checks or state-controller routing. |
| device_credential_overrides | [DeviceCredentialOverrides](#v1-DeviceCredentialOverrides) |  | Write-only device login overrides for direct firmware dispatch. Requires override_readiness_check. Unsupported for DPU updates and legacy compute controllers. Omitted pairs retain configured lookup. |
| execution_mode | [ExecutionMode](#v1-ExecutionMode) |  | Strict (default) stops on failure. BestEffort excludes missing targets and failed/unknown targets from later steps while continuing other targets. Cross-type stage ordering remains a dependency barrier; failed predecessor types skip later dependent types. Group checks retain the complete group. All exclusions and failures remain in the task report. Tenant readiness and task conflict checks remain enforced. Omitted means Strict. |
| reuse_credentials_for_target_power | [bool](#bool) |  | Reuses supplied logins for later power actions on one explicit component. Requires device_credential_overrides and a single component selector. |

<a name="v1-ValidateComponentsRequest"></a>

### ValidateComponentsRequest

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| target_spec | [OperationTargetSpec](#v1-OperationTargetSpec) | optional | Optional: target racks or NVLink domains with an optional type filter, or specific components. If not provided, returns all diffs. |
| filters | [Filter](#v1-Filter) | repeated | Filter conditions for component queries |
| pagination | [Pagination](#v1-Pagination) | optional |  |
| order_by | [OrderBy](#v1-OrderBy) | optional | Defaults to name ascending for targeted components. Stable component and drift identities break equal-field ties before drift pagination. |

<a name="v1-ValidateComponentsResponse"></a>

### ValidateComponentsResponse

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| diffs | [ComponentDiff](#v1-ComponentDiff) | repeated |  |
| total_diffs | [int32](#int32) |  |  |
| missing_count | [int32](#int32) |  | Summary counts Expected by Flow but not found in the component manager service |
| unexpected_count | [int32](#int32) |  | Found in the component manager service but not expected by Flow |
| mismatch_count | [int32](#int32) |  | In both but with field differences |
| match_count | [int32](#int32) |  |  |

<a name="v1-VersionRequest"></a>

### VersionRequest

Version API messages

<a name="v1-WouldBeTask"></a>

### WouldBeTask

WouldBeTask describes the task a real submission would create for one rack.
It is a point-in-time snapshot: a later real submission can still be
rejected or queued if rack state changes in between. Checks that run at
execution time, such as component readiness, are not evaluated.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| rack_id | [UUID](#v1-UUID) |  |  |
| rack_name | [string](#string) |  |  |
| components | [WouldBeTaskComponent](#v1-WouldBeTaskComponent) | repeated | Components the operation rule would operate on. |
| skipped_components | [WouldBeTaskComponent](#v1-WouldBeTaskComponent) | repeated | Components selected by the request but not operated on: excluded before execution (EXECUTION_MODE_BEST_EFFORT), or of a type the operation rule has no step for. |
| rule_id | [UUID](#v1-UUID) | optional | The operation rule that would be applied. rule_id is unset when the built-in default rule applies. |
| rule_name | [string](#string) |  |  |
| admission | [TaskAdmission](#v1-TaskAdmission) |  |  |
| admission_reason | [string](#string) |  | Human-readable explanation when admission is REJECT or QUEUE. |

<a name="v1-WouldBeTaskComponent"></a>

### WouldBeTaskComponent

WouldBeTaskComponent identifies a component a would-be task targets or skips.

| Field | Type | Label | Description |
| ----- | ---- | ----- | ----------- |
| type | [ComponentType](#v1-ComponentType) |  |  |
| id | [UUID](#v1-UUID) |  |  |
| reason | [string](#string) |  | Why the component is excluded. Set only on skipped components. |

<a name="v1-BMCType"></a>

### BMCType

| Name | Number | Description |
| ---- | ------ | ----------- |
| BMC_TYPE_UNKNOWN | 0 |  |
| BMC_TYPE_HOST | 1 |  |
| BMC_TYPE_DPU | 2 |  |

<a name="v1-ComponentFilterField"></a>

### ComponentFilterField

ComponentFilterField represents the supported filter field types for component queries

| Name | Number | Description |
| ---- | ------ | ----------- |
| COMPONENT_FILTER_FIELD_UNSPECIFIED | 0 |  |
| COMPONENT_FILTER_FIELD_NAME | 1 | Filter by component name |
| COMPONENT_FILTER_FIELD_MANUFACTURER | 2 | Filter by manufacturer |
| COMPONENT_FILTER_FIELD_MODEL | 3 | Filter by model (stored in description JSONB) |
| COMPONENT_FILTER_FIELD_TYPE | 4 | Filter by component type (use ComponentType enum string values in StringQueryInfo) |

<a name="v1-ComponentOrderByField"></a>

### ComponentOrderByField

ComponentOrderByField represents the supported order by field types for component queries

| Name | Number | Description |
| ---- | ------ | ----------- |
| COMPONENT_ORDER_BY_FIELD_UNSPECIFIED | 0 |  |
| COMPONENT_ORDER_BY_FIELD_NAME | 1 | Order by component name |
| COMPONENT_ORDER_BY_FIELD_MANUFACTURER | 2 | Order by manufacturer |
| COMPONENT_ORDER_BY_FIELD_MODEL | 3 | Order by model |
| COMPONENT_ORDER_BY_FIELD_TYPE | 4 | Order by component type |

<a name="v1-ComponentType"></a>

### ComponentType

| Name | Number | Description |
| ---- | ------ | ----------- |
| COMPONENT_TYPE_UNKNOWN | 0 |  |
| COMPONENT_TYPE_COMPUTE | 1 |  |
| COMPONENT_TYPE_NVSWITCH | 2 |  |
| COMPONENT_TYPE_POWERSHELF | 3 |  |
| COMPONENT_TYPE_TORSWITCH | 4 |  |
| COMPONENT_TYPE_UMS | 5 |  |
| COMPONENT_TYPE_CDU | 6 |  |

<a name="v1-ConflictStrategy"></a>

### ConflictStrategy

ConflictStrategy controls how a task behaves when a conflict is detected.

| Name | Number | Description |
| ---- | ------ | ----------- |
| CONFLICT_STRATEGY_UNSPECIFIED | 0 | CONFLICT_STRATEGY_UNSPECIFIED defaults to REJECT. Wire value 0 preserves backward compatibility with the former bool false (reject). |
| CONFLICT_STRATEGY_QUEUE | 1 | CONFLICT_STRATEGY_QUEUE queues the task until the conflicting task completes. Wire value 1 preserves backward compatibility with the former bool true (queue). |
| CONFLICT_STRATEGY_REJECT | 2 | CONFLICT_STRATEGY_REJECT immediately rejects the task when a conflict is detected. |

<a name="v1-DiffType"></a>

### DiffType

| Name | Number | Description |
| ---- | ------ | ----------- |
| DIFF_TYPE_UNKNOWN | 0 |  |
| DIFF_TYPE_MISSING | 1 | Expected by Flow but not found in the component manager service |
| DIFF_TYPE_UNEXPECTED | 2 | Found in the component manager service but not expected by Flow |
| DIFF_TYPE_MISMATCH | 3 | In both but with field differences |

<a name="v1-EventHandlingReason"></a>

### EventHandlingReason

EventHandlingReason explains the aggregate handling result.

| Name | Number | Description |
| ---- | ------ | ----------- |
| EVENT_HANDLING_REASON_UNSPECIFIED | 0 |  |
| EVENT_HANDLING_REASON_NO_TARGETS | 1 |  |
| EVENT_HANDLING_REASON_ATTEMPT_FAILED | 2 |  |
| EVENT_HANDLING_REASON_ATTEMPT_INTERRUPTED | 3 |  |
| EVENT_HANDLING_REASON_RETRY_SCHEDULED | 4 |  |
| EVENT_HANDLING_REASON_ACTION_FAILED | 5 |  |
| EVENT_HANDLING_REASON_TASK_FAILED | 6 |  |
| EVENT_HANDLING_REASON_INCOMPLETE_STATE | 7 |  |

<a name="v1-EventHandlingStatus"></a>

### EventHandlingStatus

EventHandlingStatus reports progress across all applicable actions and Tasks.
Completed includes Task completion, not only successful dispatch. NoAction
means no actions applied or all applicable actions completed as no-ops.

| Name | Number | Description |
| ---- | ------ | ----------- |
| EVENT_HANDLING_STATUS_UNSPECIFIED | 0 |  |
| EVENT_HANDLING_STATUS_NO_ACTION | 1 |  |
| EVENT_HANDLING_STATUS_STARTING | 2 |  |
| EVENT_HANDLING_STATUS_RETRYING | 3 |  |
| EVENT_HANDLING_STATUS_RUNNING | 4 |  |
| EVENT_HANDLING_STATUS_COMPLETED | 5 |  |
| EVENT_HANDLING_STATUS_SKIPPED | 6 |  |
| EVENT_HANDLING_STATUS_FAILED | 7 |  |

<a name="v1-EventResourceType"></a>

### EventResourceType

EventResourceType identifies the inventory resource that emitted an event.

| Name | Number | Description |
| ---- | ------ | ----------- |
| EVENT_RESOURCE_TYPE_UNSPECIFIED | 0 |  |
| EVENT_RESOURCE_TYPE_COMPONENT | 1 |  |
| EVENT_RESOURCE_TYPE_RACK | 2 |  |

<a name="v1-EventRuleConflictStrategy"></a>

### EventRuleConflictStrategy

| Name | Number | Description |
| ---- | ------ | ----------- |
| EVENT_RULE_CONFLICT_STRATEGY_UNSPECIFIED | 0 |  |
| EVENT_RULE_CONFLICT_STRATEGY_QUEUE | 1 |  |
| EVENT_RULE_CONFLICT_STRATEGY_REJECT | 2 |  |

<a name="v1-EventRuleScopeType"></a>

### EventRuleScopeType

| Name | Number | Description |
| ---- | ------ | ----------- |
| EVENT_RULE_SCOPE_TYPE_UNSPECIFIED | 0 |  |
| EVENT_RULE_SCOPE_TYPE_SITE | 1 |  |
| EVENT_RULE_SCOPE_TYPE_RACK | 2 |  |

<a name="v1-EventRuleSeverity"></a>

### EventRuleSeverity

| Name | Number | Description |
| ---- | ------ | ----------- |
| EVENT_RULE_SEVERITY_UNSPECIFIED | 0 |  |
| EVENT_RULE_SEVERITY_INFO | 1 |  |
| EVENT_RULE_SEVERITY_WARNING | 2 |  |
| EVENT_RULE_SEVERITY_CRITICAL | 3 |  |

<a name="v1-EventRuleTargetStrategy"></a>

### EventRuleTargetStrategy

| Name | Number | Description |
| ---- | ------ | ----------- |
| EVENT_RULE_TARGET_STRATEGY_UNSPECIFIED | 0 |  |
| EVENT_RULE_TARGET_STRATEGY_COMPONENT | 1 | The component that produced the event. Rack sources fail target resolution; use a Component resource-kind condition to exclude them before resolution. Supported for both existing and new policies; retains its original value. |
| EVENT_RULE_TARGET_STRATEGY_RACK | 2 | All components in the event rack or the event component&#39;s owning rack. |
| EVENT_RULE_TARGET_STRATEGY_AFFECTED_COMPONENTS | 3 | Event-type-specific impact selection. |
| EVENT_RULE_TARGET_STRATEGY_SOURCE | 4 | The resource that produced the event: one component for a component event, or the event rack (expanded to its components) for a rack event. Distinct from COMPONENT in binary protobuf and ProtoJSON. Upgrade every serving Flow instance before creating policies that use SOURCE; older servers do not support this strategy. |

<a name="v1-ExecutionMode"></a>

### ExecutionMode

ExecutionMode controls admission and per-target failure handling.
Omission preserves Strict behavior.

| Name | Number | Description |
| ---- | ------ | ----------- |
| EXECUTION_MODE_UNSPECIFIED | 0 | Omitted mode uses Strict admission and execution. |
| EXECUTION_MODE_STRICT | 1 | Reject unusable targets and stop advancing after a stage fails. |
| EXECUTION_MODE_BEST_EFFORT | 2 | Continue eligible targets while retaining exclusions and failures. |

<a name="v1-FirmwareControlOperation"></a>

### FirmwareControlOperation

| Name | Number | Description |
| ---- | ------ | ----------- |
| FIRMWARE_CONTROL_OPERATION_UNSPECIFIED | 0 |  |
| FIRMWARE_CONTROL_OPERATION_UPGRADE | 1 |  |
| FIRMWARE_CONTROL_OPERATION_DOWNGRADE | 2 |  |
| FIRMWARE_CONTROL_OPERATION_ROLLBACK | 3 |  |

<a name="v1-FirmwareDetailsReadError"></a>

### FirmwareDetailsReadError

Flow failures are separate from safe typed failures inside Core evidence.
Dependency diagnostics, authentication, reports and raw manifests are excluded.

| Name | Number | Description |
| ---- | ------ | ----------- |
| FIRMWARE_DETAILS_READ_ERROR_UNSPECIFIED | 0 | Never emitted as a failure. |
| FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED | 1 | Required managed/rack/inventory identity is absent. |
| FIRMWARE_DETAILS_READ_ERROR_NOT_CONFIGURED | 2 | No NICo provider client is configured. |
| FIRMWARE_DETAILS_READ_ERROR_UNSUPPORTED | 3 | Missing RPC/capability or required Core section/result. |
| FIRMWARE_DETAILS_READ_ERROR_DEADLINE_EXCEEDED | 4 | Caller, provider or shared read deadline expired. |
| FIRMWARE_DETAILS_READ_ERROR_READ_FAILED | 5 | Other dependency failures, including actual authorization denial. PermissionDenied alone cannot identify an older Core server. Unreadable or invalid stored task data also reports ReadFailed. |
| FIRMWARE_DETAILS_READ_ERROR_INVALID_RESPONSE | 6 | Wrong Core response identity/cardinality or inconsistent inventory identities. |
| FIRMWARE_DETAILS_READ_ERROR_LIMIT_EXCEEDED | 7 | Rack task/context count or encoded response exceeded its bound. |

<a name="v1-FirmwareTargetKind"></a>

### FirmwareTargetKind

What safe target metadata was retained; no kind establishes update success.

| Name | Number | Description |
| ---- | ------ | ----------- |
| FIRMWARE_TARGET_KIND_UNSPECIFIED | 0 | Never emitted by this service. |
| FIRMWARE_TARGET_KIND_UNAVAILABLE | 1 | Stored input has no safe display metadata; value is empty. |
| FIRMWARE_TARGET_KIND_CONFIGURED_DEFAULT | 2 | No explicit target was requested; the updater resolves its configured default. |
| FIRMWARE_TARGET_KIND_VERSION | 3 | Exact recorded scalar version; not a statement about installed firmware. |
| FIRMWARE_TARGET_KIND_MANIFEST | 4 | Recorded manifest identity only; no manifest body or artifact location. |

<a name="v1-LeakHandlingStatus"></a>

### LeakHandlingStatus

LeakHandlingStatus describes Flow&#39;s handling of a leakage event for a
component. It describes handling progress, not the component&#39;s current leak
or power state.

| Name | Number | Description |
| ---- | ------ | ----------- |
| LEAK_HANDLING_STATUS_UNKNOWN | 0 | Flow could not determine the status. |
| LEAK_HANDLING_STATUS_NONE | 1 | No supported leakage-handling Task targets this component. |
| LEAK_HANDLING_STATUS_SHUTTING_DOWN | 2 | A forced-shutdown Task is waiting, pending, or running. |
| LEAK_HANDLING_STATUS_DOWN | 3 | A forced-shutdown Task completed. This is not current power state. |
| LEAK_HANDLING_STATUS_FAILED | 4 | The latest supported leakage-handling Task failed or was terminated. |

<a name="v1-LeakStatus"></a>

### LeakStatus

LeakStatus is Flow&#39;s view of whether coolant leak detection has fired for
a component. The leak-detection loop sets it from core&#39;s tray-leak-detection
health alert; LEAK_STATUS_UNKNOWN is the resting value for components the
loop has not yet evaluated.

| Name | Number | Description |
| ---- | ------ | ----------- |
| LEAK_STATUS_UNKNOWN | 0 |  |
| LEAK_STATUS_DETECTED | 1 |  |
| LEAK_STATUS_NOT_DETECTED | 2 |  |

<a name="v1-OperationRunPhysicalLocationOrdering-Strategy"></a>

### OperationRunPhysicalLocationOrdering.Strategy

| Name | Number | Description |
| ---- | ------ | ----------- |
| STRATEGY_UNKNOWN | 0 |  |
| STRATEGY_ROW_BY_ROW | 1 |  |
| STRATEGY_ONE_PER_ROW_ROUND_ROBIN | 2 |  |

<a name="v1-OperationRunSafetyGateScope"></a>

### OperationRunSafetyGateScope

| Name | Number | Description |
| ---- | ------ | ----------- |
| OPERATION_RUN_SAFETY_GATE_SCOPE_UNKNOWN | 0 |  |
| OPERATION_RUN_SAFETY_GATE_SCOPE_CURRENT_PHASE | 1 |  |
| OPERATION_RUN_SAFETY_GATE_SCOPE_CUMULATIVE_RUN | 2 |  |

<a name="v1-OperationRunStatus"></a>

### OperationRunStatus

| Name | Number | Description |
| ---- | ------ | ----------- |
| OPERATION_RUN_STATUS_UNKNOWN | 0 |  |
| OPERATION_RUN_STATUS_PENDING | 1 |  |
| OPERATION_RUN_STATUS_RUNNING | 2 |  |
| OPERATION_RUN_STATUS_PAUSED | 3 |  |
| OPERATION_RUN_STATUS_COMPLETED | 4 |  |
| OPERATION_RUN_STATUS_CANCELLED | 5 |  |
| OPERATION_RUN_STATUS_FAILED | 6 |  |
| OPERATION_RUN_STATUS_COMPLETED_WITH_FAILURES | 7 |  |

<a name="v1-OperationRunStatusReason"></a>

### OperationRunStatusReason

| Name | Number | Description |
| ---- | ------ | ----------- |
| OPERATION_RUN_STATUS_REASON_UNKNOWN | 0 |  |
| OPERATION_RUN_STATUS_REASON_NONE | 1 |  |
| OPERATION_RUN_STATUS_REASON_OPERATOR_PAUSED | 2 |  |
| OPERATION_RUN_STATUS_REASON_PHASE_GATE | 3 |  |
| OPERATION_RUN_STATUS_REASON_SAFETY_GATE | 4 |  |
| OPERATION_RUN_STATUS_REASON_CONFLICT_RETRY_TIMEOUT | 5 |  |

<a name="v1-OperationRunTargetPhaseScope"></a>

### OperationRunTargetPhaseScope

| Name | Number | Description |
| ---- | ------ | ----------- |
| OPERATION_RUN_TARGET_PHASE_SCOPE_UNKNOWN | 0 |  |
| OPERATION_RUN_TARGET_PHASE_SCOPE_CURRENT_PHASE | 1 | Default. Targets in the first materialized phase with non-terminal targets. |
| OPERATION_RUN_TARGET_PHASE_SCOPE_COMPLETED_PHASES | 2 | Targets in materialized phases before the current phase. If no current phase exists, every materialized phase is completed. |
| OPERATION_RUN_TARGET_PHASE_SCOPE_CURRENT_AND_COMPLETED_PHASES | 3 | All materialized targets through the current phase. If no current phase exists, this includes every materialized phase. |

<a name="v1-OperationRunTargetStatus"></a>

### OperationRunTargetStatus

| Name | Number | Description |
| ---- | ------ | ----------- |
| OPERATION_RUN_TARGET_STATUS_UNKNOWN | 0 |  |
| OPERATION_RUN_TARGET_STATUS_PENDING | 1 |  |
| OPERATION_RUN_TARGET_STATUS_BLOCKED | 2 |  |
| OPERATION_RUN_TARGET_STATUS_SUBMITTED | 3 |  |
| OPERATION_RUN_TARGET_STATUS_COMPLETED | 4 |  |
| OPERATION_RUN_TARGET_STATUS_FAILED | 5 |  |
| OPERATION_RUN_TARGET_STATUS_TERMINATED | 6 |  |
| OPERATION_RUN_TARGET_STATUS_SKIPPED | 7 |  |
| OPERATION_RUN_TARGET_STATUS_CLAIMED | 8 |  |

<a name="v1-OperationType"></a>

### OperationType

| Name | Number | Description |
| ---- | ------ | ----------- |
| OPERATION_TYPE_UNKNOWN | 0 |  |
| OPERATION_TYPE_POWER_CONTROL | 1 |  |
| OPERATION_TYPE_FIRMWARE_CONTROL | 2 |  |

<a name="v1-OverlapPolicy"></a>

### OverlapPolicy

OverlapPolicy controls what happens when a schedule fires while the previous
execution for the same scope is still active.

| Name | Number | Description |
| ---- | ------ | ----------- |
| OVERLAP_POLICY_UNSPECIFIED | 0 |  |
| OVERLAP_POLICY_SKIP | 1 | skip this firing cycle for any scope whose last task is still active |
| OVERLAP_POLICY_QUEUE | 2 | submit unconditionally; the task manager queues behind the active task |

<a name="v1-Phase"></a>

### Phase

Phase is Flow&#39;s coarse operability bucket. Component phases are derived from
Core&#39;s type-specific state machines; Rack.operation_status aggregates those
component phases.

| Name | Number | Description |
| ---- | ------ | ----------- |
| PHASE_UNKNOWN | 0 |  |
| PHASE_INITIALIZING | 1 |  |
| PHASE_READY | 2 |  |
| PHASE_IN_USE | 3 |  |
| PHASE_ERROR | 4 |  |
| PHASE_DELETING | 5 |  |

<a name="v1-PowerControlOp"></a>

### PowerControlOp

| Name | Number | Description |
| ---- | ------ | ----------- |
| POWER_CONTROL_OP_UNKNOWN | 0 |  |
| POWER_CONTROL_OP_ON | 1 | Power On |
| POWER_CONTROL_OP_FORCE_ON | 2 |  |
| POWER_CONTROL_OP_OFF | 3 | Power Off graceful shutdown |
| POWER_CONTROL_OP_FORCE_OFF | 4 |  |
| POWER_CONTROL_OP_RESTART | 5 | Restart (OS level reboot) graceful restart |
| POWER_CONTROL_OP_FORCE_RESTART | 6 |  |
| POWER_CONTROL_OP_WARM_RESET | 7 | Reset (hardware level) |
| POWER_CONTROL_OP_COLD_RESET | 8 |  |

<a name="v1-PowerControlOperation"></a>

### PowerControlOperation

| Name | Number | Description |
| ---- | ------ | ----------- |
| POWER_CONTROL_OPERATION_UNSPECIFIED | 0 |  |
| POWER_CONTROL_OPERATION_POWER_ON | 1 |  |
| POWER_CONTROL_OPERATION_FORCE_POWER_ON | 2 |  |
| POWER_CONTROL_OPERATION_POWER_OFF | 3 |  |
| POWER_CONTROL_OPERATION_FORCE_POWER_OFF | 4 |  |
| POWER_CONTROL_OPERATION_RESTART | 5 |  |
| POWER_CONTROL_OPERATION_FORCE_RESTART | 6 |  |
| POWER_CONTROL_OPERATION_WARM_RESET | 7 |  |
| POWER_CONTROL_OPERATION_COLD_RESET | 8 |  |

<a name="v1-PowerDetailsReadError"></a>

### PowerDetailsReadError

Flow lookup failures are distinct from errors returned inside Core values.
Dependency error strings and credentials are never included.

| Name | Number | Description |
| ---- | ------ | ----------- |
| POWER_DETAILS_READ_ERROR_UNSPECIFIED | 0 | Not emitted as an error by power-details RPCs. |
| POWER_DETAILS_READ_ERROR_NOT_LINKED | 1 | The section lacks its required identity: a managed Core ID for Core sections, a Flow rack assignment for tasks, or a retained external component/rack identifier for an external target result. |
| POWER_DETAILS_READ_ERROR_NOT_CONFIGURED | 2 | Flow has no NICo provider client. |
| POWER_DETAILS_READ_ERROR_UNSUPPORTED | 3 | Core lacks the RPC or did not provide this section, or the inventory component type does not support power details. |
| POWER_DETAILS_READ_ERROR_DEADLINE_EXCEEDED | 4 | A child read exceeded its caller or provider deadline. |
| POWER_DETAILS_READ_ERROR_READ_FAILED | 5 | The dependency returned an error other than unsupported/deadline, or a stored managed ID cannot be decoded as the requested Core component type. |
| POWER_DETAILS_READ_ERROR_INVALID_RESPONSE | 6 | A dependency returned the wrong identity/cardinality, an absent required value, an inventory type that differs from the selected type, or task data that cannot be converted to the declared operation or UUID. |
| POWER_DETAILS_READ_ERROR_LIMIT_EXCEEDED | 7 | The rack power-task count, waiting-context task count, or encoded response exceeded its documented bound. A task-count overflow makes that task section unavailable. An oversized encoded rack response can omit waiting context with this error, preserving all members, tasks and references. If the remaining rack response is too large, the RPC fails with ResourceExhausted. |

<a name="v1-PowerTaskRelevance"></a>

### PowerTaskRelevance

Why this task is included for a tray, including rack member references.
Only rack-level PowerTaskDetails leave relevance unspecified.

| Name | Number | Description |
| ---- | ------ | ----------- |
| POWER_TASK_RELEVANCE_UNSPECIFIED | 0 |  |
| POWER_TASK_RELEVANCE_SELECTED | 1 | The task&#39;s recorded UUID/type selection explicitly includes this tray. |
| POWER_TASK_RELEVANCE_RACK_AFFECTED | 2 | The task selects a power shelf on this rack; the tray is not a selected target. |

<a name="v1-RackFilterField"></a>

### RackFilterField

RackFilterField represents the supported filter field types for rack queries

| Name | Number | Description |
| ---- | ------ | ----------- |
| RACK_FILTER_FIELD_UNSPECIFIED | 0 |  |
| RACK_FILTER_FIELD_NAME | 1 | Filter by rack name |
| RACK_FILTER_FIELD_MANUFACTURER | 2 | Filter by manufacturer |
| RACK_FILTER_FIELD_MODEL | 3 | Filter by model (stored in description JSONB) |

<a name="v1-RackOrderByField"></a>

### RackOrderByField

RackOrderByField represents the supported order by field types for rack queries

| Name | Number | Description |
| ---- | ------ | ----------- |
| RACK_ORDER_BY_FIELD_UNSPECIFIED | 0 |  |
| RACK_ORDER_BY_FIELD_NAME | 1 | Order by rack name |
| RACK_ORDER_BY_FIELD_MANUFACTURER | 2 | Order by manufacturer |
| RACK_ORDER_BY_FIELD_MODEL | 3 | Order by model |

<a name="v1-RackPowerState"></a>

### RackPowerState

Known observed values plus Mixed for disagreement. Desired uses only On, Off,
Unknown or Mixed; disabled management is coverage, never a desired Off vote.

| Name | Number | Description |
| ---- | ------ | ----------- |
| RACK_POWER_STATE_UNKNOWN | 0 | Applicable evidence is missing or unknown, or no member reported a state. Known disagreement takes precedence and reports Mixed instead. |
| RACK_POWER_STATE_ON | 1 |  |
| RACK_POWER_STATE_OFF | 2 |  |
| RACK_POWER_STATE_POWERING_ON | 3 |  |
| RACK_POWER_STATE_POWERING_OFF | 4 |  |
| RACK_POWER_STATE_PAUSED | 5 |  |
| RACK_POWER_STATE_RESET | 6 |  |
| RACK_POWER_STATE_MIXED | 7 | At least two known applicable member states disagree. |

<a name="v1-ScheduleSpecType"></a>

### ScheduleSpecType

| Name | Number | Description |
| ---- | ------ | ----------- |
| SCHEDULE_SPEC_TYPE_UNSPECIFIED | 0 |  |
| SCHEDULE_SPEC_TYPE_INTERVAL | 1 | spec is a Go duration string, e.g. &#34;24h&#34; |
| SCHEDULE_SPEC_TYPE_CRON | 2 | spec is a 5-field cron expression |
| SCHEDULE_SPEC_TYPE_ONE_TIME | 3 | spec is an RFC3339 timestamp |

<a name="v1-TaskAdmission"></a>

### TaskAdmission

TaskAdmission is the conflict outcome a task would have if it were submitted.

| Name | Number | Description |
| ---- | ------ | ----------- |
| TASK_ADMISSION_UNSPECIFIED | 0 |  |
| TASK_ADMISSION_RUN | 1 | No conflicting active task, so admission would neither queue nor reject. |
| TASK_ADMISSION_QUEUE | 2 | A conflicting task is active and the request chose CONFLICT_STRATEGY_QUEUE; the task would wait until the rack is available. |
| TASK_ADMISSION_REJECT | 3 | The task would not be admitted (conflicting task with CONFLICT_STRATEGY_REJECT, or the rack&#39;s waiting queue is full). A real submission of the same request fails as a whole. |

<a name="v1-TaskExecutorType"></a>

### TaskExecutorType

| Name | Number | Description |
| ---- | ------ | ----------- |
| TASK_EXECUTOR_TYPE_UNKNOWN | 0 |  |
| TASK_EXECUTOR_TYPE_TEMPORAL | 1 |  |

<a name="v1-TaskKind"></a>

### TaskKind

Task kinds include rack lifecycle work not represented by OperationType.

| Name | Number | Description |
| ---- | ------ | ----------- |
| TASK_KIND_UNSPECIFIED | 0 | The stored task type has no known API kind. |
| TASK_KIND_POWER_CONTROL | 1 | Power control for selected rack components. |
| TASK_KIND_FIRMWARE_CONTROL | 2 | Firmware control for selected rack components. |
| TASK_KIND_BRING_UP | 3 | Rack bring-up work. |
| TASK_KIND_DECOMMISSION | 4 | Rack decommissioning work. |
| TASK_KIND_INJECT_EXPECTATION | 5 | Installing expected inventory for a rack. |
| TASK_KIND_COMPONENT_RESET | 6 |  |

<a name="v1-TaskStatus"></a>

### TaskStatus

| Name | Number | Description |
| ---- | ------ | ----------- |
| TASK_STATUS_UNKNOWN | 0 |  |
| TASK_STATUS_PENDING | 1 |  |
| TASK_STATUS_RUNNING | 2 |  |
| TASK_STATUS_COMPLETED | 3 |  |
| TASK_STATUS_FAILED | 4 |  |
| TASK_STATUS_TERMINATED | 5 |  |
| TASK_STATUS_WAITING | 6 | TASK_STATUS_WAITING means the task was queued because a conflicting task is active on the rack. It will be promoted automatically when the rack becomes available, or can be cancelled explicitly via CancelTask. |

<a name="v1-Flow"></a>

### Flow

| Method Name | Request Type | Response Type | Description |
| ----------- | ------------ | ------------- | ----------- |
| Version | [VersionRequest](#v1-VersionRequest) | [BuildInfo](#v1-BuildInfo) | Version |
| CreateTaskSchedule | [CreateTaskScheduleRequest](#v1-CreateTaskScheduleRequest) | [TaskSchedule](#v1-TaskSchedule) | Task schedules |
| GetTaskSchedule | [GetTaskScheduleRequest](#v1-GetTaskScheduleRequest) | [TaskSchedule](#v1-TaskSchedule) |  |
| ListTaskSchedules | [ListTaskSchedulesRequest](#v1-ListTaskSchedulesRequest) | [ListTaskSchedulesResponse](#v1-ListTaskSchedulesResponse) |  |
| UpdateTaskSchedule | [UpdateTaskScheduleRequest](#v1-UpdateTaskScheduleRequest) | [TaskSchedule](#v1-TaskSchedule) |  |
| PauseTaskSchedule | [PauseTaskScheduleRequest](#v1-PauseTaskScheduleRequest) | [TaskSchedule](#v1-TaskSchedule) |  |
| ResumeTaskSchedule | [ResumeTaskScheduleRequest](#v1-ResumeTaskScheduleRequest) | [TaskSchedule](#v1-TaskSchedule) |  |
| DeleteTaskSchedule | [DeleteTaskScheduleRequest](#v1-DeleteTaskScheduleRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |
| TriggerTaskSchedule | [TriggerTaskScheduleRequest](#v1-TriggerTaskScheduleRequest) | [SubmitTaskResponse](#v1-SubmitTaskResponse) |  |
| AddTaskScheduleScope | [AddTaskScheduleScopeRequest](#v1-AddTaskScheduleScopeRequest) | [AddTaskScheduleScopeResponse](#v1-AddTaskScheduleScopeResponse) | add one or more racks to a schedule&#39;s scope |
| RemoveTaskScheduleScope | [RemoveTaskScheduleScopeRequest](#v1-RemoveTaskScheduleScopeRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) | remove a single rack from a schedule&#39;s scope by scope ID |
| UpdateTaskScheduleScope | [UpdateTaskScheduleScopeRequest](#v1-UpdateTaskScheduleScopeRequest) | [UpdateTaskScheduleScopeResponse](#v1-UpdateTaskScheduleScopeResponse) | reconcile the full scope against a desired target_spec |
| ListTaskScheduleScopes | [ListTaskScheduleScopesRequest](#v1-ListTaskScheduleScopesRequest) | [ListTaskScheduleScopesResponse](#v1-ListTaskScheduleScopesResponse) | list all racks in a schedule&#39;s scope |
| CheckScheduleConflicts | [CheckScheduleConflictsRequest](#v1-CheckScheduleConflictsRequest) | [CheckScheduleConflictsResponse](#v1-CheckScheduleConflictsResponse) | advisory: returns existing schedules that may conflict with a proposed operation |
| CreateExpectedRack | [CreateExpectedRackRequest](#v1-CreateExpectedRackRequest) | [CreateExpectedRackResponse](#v1-CreateExpectedRackResponse) | Rack CRUD |
| GetRackInfoByID | [GetRackInfoByIDRequest](#v1-GetRackInfoByIDRequest) | [GetRackInfoResponse](#v1-GetRackInfoResponse) |  |
| GetRackInfoBySerial | [GetRackInfoBySerialRequest](#v1-GetRackInfoBySerialRequest) | [GetRackInfoResponse](#v1-GetRackInfoResponse) |  |
| GetListOfRacks | [GetListOfRacksRequest](#v1-GetListOfRacksRequest) | [GetListOfRacksResponse](#v1-GetListOfRacksResponse) |  |
| PatchRack | [PatchRackRequest](#v1-PatchRackRequest) | [PatchRackResponse](#v1-PatchRackResponse) |  |
| DeleteRack | [DeleteRackRequest](#v1-DeleteRackRequest) | [DeleteRackResponse](#v1-DeleteRackResponse) |  |
| PurgeRack | [PurgeRackRequest](#v1-PurgeRackRequest) | [PurgeRackResponse](#v1-PurgeRackResponse) |  |
| UpgradeFirmware | [UpgradeFirmwareRequest](#v1-UpgradeFirmwareRequest) | [SubmitTaskResponse](#v1-SubmitTaskResponse) | Rack operations |
| BringUpRack | [BringUpRackRequest](#v1-BringUpRackRequest) | [SubmitTaskResponse](#v1-SubmitTaskResponse) |  |
| IngestRack | [IngestRackRequest](#v1-IngestRackRequest) | [SubmitTaskResponse](#v1-SubmitTaskResponse) |  |
| DecommissionRack | [DecommissionRackRequest](#v1-DecommissionRackRequest) | [SubmitTaskResponse](#v1-SubmitTaskResponse) |  |
| PowerOnRack | [PowerOnRackRequest](#v1-PowerOnRackRequest) | [SubmitTaskResponse](#v1-SubmitTaskResponse) |  |
| PowerOffRack | [PowerOffRackRequest](#v1-PowerOffRackRequest) | [SubmitTaskResponse](#v1-SubmitTaskResponse) |  |
| PowerResetRack | [PowerResetRackRequest](#v1-PowerResetRackRequest) | [SubmitTaskResponse](#v1-SubmitTaskResponse) |  |
| ACPowerCycleRack | [ACPowerCycleRackRequest](#v1-ACPowerCycleRackRequest) | [SubmitTaskResponse](#v1-SubmitTaskResponse) |  |
| PreviewPowerOnRack | [PowerOnRackRequest](#v1-PowerOnRackRequest) | [PreviewTaskResponse](#v1-PreviewTaskResponse) | Preview RPCs take the same request as their submit counterpart and report the tasks a real submission would create, without creating, locking, or dispatching anything. |
| PreviewPowerOffRack | [PowerOffRackRequest](#v1-PowerOffRackRequest) | [PreviewTaskResponse](#v1-PreviewTaskResponse) |  |
| PreviewPowerResetRack | [PowerResetRackRequest](#v1-PowerResetRackRequest) | [PreviewTaskResponse](#v1-PreviewTaskResponse) |  |
| PreviewACPowerCycleRack | [ACPowerCycleRackRequest](#v1-ACPowerCycleRackRequest) | [PreviewTaskResponse](#v1-PreviewTaskResponse) |  |
| FactoryResetSwitches | [FactoryResetSwitchesRequest](#v1-FactoryResetSwitchesRequest) | [SubmitTaskResponse](#v1-SubmitTaskResponse) | Restores NVOS or SDN configuration defaults on switches. Accepted work is polled; uncertain submissions are never automatically repeated. No reprovisioning. |
| GetComponentInfoByID | [GetComponentInfoByIDRequest](#v1-GetComponentInfoByIDRequest) | [GetComponentInfoResponse](#v1-GetComponentInfoResponse) | Component CRUD |
| GetComponentInfoBySerial | [GetComponentInfoBySerialRequest](#v1-GetComponentInfoBySerialRequest) | [GetComponentInfoResponse](#v1-GetComponentInfoResponse) |  |
| GetComponents | [GetComponentsRequest](#v1-GetComponentsRequest) | [GetComponentsResponse](#v1-GetComponentsResponse) |  |
| ValidateComponents | [ValidateComponentsRequest](#v1-ValidateComponentsRequest) | [ValidateComponentsResponse](#v1-ValidateComponentsResponse) |  |
| AddComponent | [AddComponentRequest](#v1-AddComponentRequest) | [AddComponentResponse](#v1-AddComponentResponse) |  |
| PatchComponent | [PatchComponentRequest](#v1-PatchComponentRequest) | [PatchComponentResponse](#v1-PatchComponentResponse) |  |
| DeleteComponent | [DeleteComponentRequest](#v1-DeleteComponentRequest) | [DeleteComponentResponse](#v1-DeleteComponentResponse) |  |
| PurgeComponent | [PurgeComponentRequest](#v1-PurgeComponentRequest) | [PurgeComponentResponse](#v1-PurgeComponentResponse) |  |
| CreateNVLDomain | [CreateNVLDomainRequest](#v1-CreateNVLDomainRequest) | [CreateNVLDomainResponse](#v1-CreateNVLDomainResponse) | NVL Domain |
| AttachRacksToNVLDomain | [AttachRacksToNVLDomainRequest](#v1-AttachRacksToNVLDomainRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |
| DetachRacksFromNVLDomain | [DetachRacksFromNVLDomainRequest](#v1-DetachRacksFromNVLDomainRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |
| GetListOfNVLDomains | [GetListOfNVLDomainsRequest](#v1-GetListOfNVLDomainsRequest) | [GetListOfNVLDomainsResponse](#v1-GetListOfNVLDomainsResponse) |  |
| GetRacksForNVLDomain | [GetRacksForNVLDomainRequest](#v1-GetRacksForNVLDomainRequest) | [GetRacksForNVLDomainResponse](#v1-GetRacksForNVLDomainResponse) |  |
| GetNVLinkDomain | [GetNVLinkDomainRequest](#v1-GetNVLinkDomainRequest) | [GetNVLinkDomainResponse](#v1-GetNVLinkDomainResponse) |  |
| GetListOfNVLinkDomains | [GetListOfNVLinkDomainsRequest](#v1-GetListOfNVLinkDomainsRequest) | [GetListOfNVLinkDomainsResponse](#v1-GetListOfNVLinkDomainsResponse) |  |
| DeleteNVLinkDomain | [DeleteNVLinkDomainRequest](#v1-DeleteNVLinkDomainRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) | Requests deletion of a Core-owned domain from Core. The domain stays listed, with deletion_requested_at set, until Core completes removal. |
| ListTasks | [ListTasksRequest](#v1-ListTasksRequest) | [ListTasksResponse](#v1-ListTasksResponse) | Tasks |
| GetTasksByIDs | [GetTasksByIDsRequest](#v1-GetTasksByIDsRequest) | [GetTasksByIDsResponse](#v1-GetTasksByIDsResponse) |  |
| CancelTask | [CancelTaskRequest](#v1-CancelTaskRequest) | [CancelTaskResponse](#v1-CancelTaskResponse) |  |
| CreateOperationRule | [CreateOperationRuleRequest](#v1-CreateOperationRuleRequest) | [CreateOperationRuleResponse](#v1-CreateOperationRuleResponse) | Operation rules |
| UpdateOperationRule | [UpdateOperationRuleRequest](#v1-UpdateOperationRuleRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |
| DeleteOperationRule | [DeleteOperationRuleRequest](#v1-DeleteOperationRuleRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |
| GetOperationRule | [GetOperationRuleRequest](#v1-GetOperationRuleRequest) | [OperationRule](#v1-OperationRule) |  |
| ListOperationRules | [ListOperationRulesRequest](#v1-ListOperationRulesRequest) | [ListOperationRulesResponse](#v1-ListOperationRulesResponse) |  |
| SetRuleAsDefault | [SetRuleAsDefaultRequest](#v1-SetRuleAsDefaultRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |
| CreateEventRule | [CreateEventRuleRequest](#v1-CreateEventRuleRequest) | [EventRule](#v1-EventRule) | Creates a policy atomically with its initial enabled state and complete action conditions. Omission of enabled defaults to disabled. After request and policy validation succeeds, an occupied name returns AlreadyExists without mutation, with google.rpc.ResourceInfo: resource_type=&#34;event_rule&#34;, resource_name=&lt;existing policy UUID&gt;. New firmware actions must supply both window endpoints or neither, even when initially disabled. Stored policies with partial windows remain readable. Deploy upgraded Flow on every serving instance before deploying callers that rely on initial-state, resource-kind, or operation-rule override support. Older servers implement this method but can silently ignore enabled, resource_kinds, and TaskOperation.rule_id; method availability does not prove that these fields are enforced. An ignored override uses normal rule resolution. SOURCE also requires upgraded Flow on every serving instance; older servers reject that unsupported target strategy. COMPONENT retains its original behavior. |
| GetEventRule | [GetEventRuleRequest](#v1-GetEventRuleRequest) | [EventRule](#v1-EventRule) |  |
| GetEffectiveEventRule | [GetEffectiveEventRuleRequest](#v1-GetEffectiveEventRuleRequest) | [EventRule](#v1-EventRule) |  |
| ListEventRules | [ListEventRulesRequest](#v1-ListEventRulesRequest) | [ListEventRulesResponse](#v1-ListEventRulesResponse) | Lists persisted and built-in policies. Optional event type, enabled state, exact name, and explicit binding presence filters combine with AND before pagination. Persisted matches precede built-ins; each group is ordered by ascending rule ID. Omitted pagination defaults to offset 0 and limit 100. Deploy upgraded Flow on every serving instance before callers rely on name or bound filters. Older servers implement this RPC but can silently ignore those fields and return a broader page and total. |
| UpdateEventRule | [UpdateEventRuleRequest](#v1-UpdateEventRuleRequest) | [EventRule](#v1-EventRule) | Updates only a persisted rule&#39;s description, including for a bound rule. The name, event type, actions, UUID, enabled state, and bindings are preserved. Renames and action-list replacement return InvalidArgument. This intentionally narrows the earlier v1 update contract; create a replacement policy for action changes. Repeating the description preserves updated_at. Returns this update&#39;s snapshot. |
| EnableEventRule | [EnableEventRuleRequest](#v1-EnableEventRuleRequest) | [EventRule](#v1-EventRule) | Enables selection after validating the persisted rule&#39;s runtime compatibility. Repeating the enabled state preserves updated_at. Built-in rules are read-only. |
| DisableEventRule | [DisableEventRuleRequest](#v1-DisableEventRuleRequest) | [EventRule](#v1-EventRule) | Disables selection without changing bindings, captured history, or existing Tasks. Repeating the disabled state preserves updated_at. Built-in rules are read-only. |
| DeleteEventRule | [DeleteEventRuleRequest](#v1-DeleteEventRuleRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) | Deletes a persisted policy only when it has no bindings. A bound policy returns AlreadyExists without changing the policy or its bindings, including when disabled. The check and deletion are atomic with binding writes. This intentionally replaces the earlier v1 cascading-delete behavior. Deploy upgraded Flow on every serving instance before deploying callers that depend on this guarantee; older servers still cascade-delete bindings. |
| CreateEventRuleBinding | [CreateEventRuleBindingRequest](#v1-CreateEventRuleBindingRequest) | [EventRuleBinding](#v1-EventRuleBinding) | Event-rule bindings Creates an assignment only when the scope is empty. A rule may be shared across Site and Rack scopes; an occupied scope returns AlreadyExists, including when it already references the requested rule. A missing policy returns InvalidArgument. When event_type is provided, it must match the policy; omission preserves policy-derived event-type selection. |
| ReplaceEventRuleBinding | [ReplaceEventRuleBindingRequest](#v1-ReplaceEventRuleBindingRequest) | [EventRuleBinding](#v1-EventRuleBinding) | Replaces an existing assignment only when expected_revision is positive and matches the observed binding. Missing or nonpositive revisions return InvalidArgument; changed or absent bindings return AlreadyExists after request, scope, and destination-policy validation. Assigning the same policy with the matching revision is a no-op that preserves the revision. |
| GetEventRuleBinding | [GetEventRuleBindingRequest](#v1-GetEventRuleBindingRequest) | [EventRuleBinding](#v1-EventRuleBinding) |  |
| DeleteEventRuleBinding | [DeleteEventRuleBindingRequest](#v1-DeleteEventRuleBindingRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) | Deletes only the binding revision read by the caller. expected_revision is required and positive; omission or a nonpositive value is InvalidArgument. A changed revision or optional expected_rule_id mismatch returns AlreadyExists; an absent binding returns NotFound after request and scope validation succeeds. This intentionally removes earlier v1 unconditional and policy-only deletion. Upgrade every serving Flow instance before callers rely on these preconditions; older servers implement the same RPC but can silently ignore them. |
| ListEventRuleBindings | [ListEventRuleBindingsRequest](#v1-ListEventRuleBindingsRequest) | [ListEventRuleBindingsResponse](#v1-ListEventRuleBindingsResponse) |  |
| ListEventHandlings | [ListEventHandlingsRequest](#v1-ListEventHandlingsRequest) | [ListEventHandlingsResponse](#v1-ListEventHandlingsResponse) | Operational reads over captured event context. Filters apply before pagination. Row limits do not bound response bytes: complete snapshots and Task lists can exceed the client&#39;s receive limit (grpc-go defaults to 4 MiB). A size-related ResourceExhausted delivers neither the page nor its total. Retry with a smaller pagination.limit and unchanged filters and offset. If one record exceeds the receive limit, increase the client&#39;s limit; reducing the requested row count cannot resolve that case. |
| AssociateRuleWithRack | [AssociateRuleWithRackRequest](#v1-AssociateRuleWithRackRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) | Rack-rule associations |
| DisassociateRuleFromRack | [DisassociateRuleFromRackRequest](#v1-DisassociateRuleFromRackRequest) | [.google.protobuf.Empty](https://protobuf.dev/reference/protobuf/google.protobuf/) |  |
| GetRackRuleAssociation | [GetRackRuleAssociationRequest](#v1-GetRackRuleAssociationRequest) | [GetRackRuleAssociationResponse](#v1-GetRackRuleAssociationResponse) |  |
| ListRackRuleAssociations | [ListRackRuleAssociationsRequest](#v1-ListRackRuleAssociationsRequest) | [ListRackRuleAssociationsResponse](#v1-ListRackRuleAssociationsResponse) |  |
| CreateOperationRun | [CreateOperationRunRequest](#v1-CreateOperationRunRequest) | [CreateOperationRunResponse](#v1-CreateOperationRunResponse) | Operation runs |
| GetOperationRun | [GetOperationRunRequest](#v1-GetOperationRunRequest) | [GetOperationRunResponse](#v1-GetOperationRunResponse) |  |
| ListOperationRuns | [ListOperationRunsRequest](#v1-ListOperationRunsRequest) | [ListOperationRunsResponse](#v1-ListOperationRunsResponse) |  |
| ListOperationRunTargets | [ListOperationRunTargetsRequest](#v1-ListOperationRunTargetsRequest) | [ListOperationRunTargetsResponse](#v1-ListOperationRunTargetsResponse) |  |
| PauseOperationRun | [PauseOperationRunRequest](#v1-PauseOperationRunRequest) | [OperationRun](#v1-OperationRun) |  |
| ResumeOperationRun | [ResumeOperationRunRequest](#v1-ResumeOperationRunRequest) | [OperationRun](#v1-OperationRun) |  |
| AdvanceOperationRunPhase | [AdvanceOperationRunPhaseRequest](#v1-AdvanceOperationRunPhaseRequest) | [OperationRun](#v1-OperationRun) |  |
| CancelOperationRun | [CancelOperationRunRequest](#v1-CancelOperationRunRequest) | [OperationRun](#v1-OperationRun) |  |
| GetTrayPowerDetails | [GetTrayPowerDetailsRequest](#v1-GetTrayPowerDetailsRequest) | [GetTrayPowerDetailsResponse](#v1-GetTrayPowerDetailsResponse) | Reads live Core power details and outstanding Flow power tasks independently. This is not an atomic snapshot and does not change power or task state. Caller cancellation fails the RPC; child read failures remain section errors. |
| GetTrayFirmwareDetails | [GetTrayFirmwareDetailsRequest](#v1-GetTrayFirmwareDetailsRequest) | [GetTrayFirmwareDetailsResponse](#v1-GetTrayFirmwareDetailsResponse) | Reads live Core firmware evidence and outstanding Flow firmware tasks. Passive and non-atomic; child failures remain independent section errors. |
| GetRackPowerDetails | [GetRackPowerDetailsRequest](#v1-GetRackPowerDetailsRequest) | [GetRackPowerDetailsResponse](#v1-GetRackPowerDetailsResponse) | Reads full current rack membership once, with batched Core details and one power-task list. This is informational, not an atomic snapshot. It does not change power or task state. |
| GetRackFirmwareDetails | [GetRackFirmwareDetailsRequest](#v1-GetRackFirmwareDetailsRequest) | [GetRackFirmwareDetailsResponse](#v1-GetRackFirmwareDetailsResponse) | Reads current rack membership, batched Core firmware and outstanding Flow firmware tasks. Passive and non-atomic; completed batches remain available when another batch fails. Does not change firmware or task state. |

## Scalar Value Types

| .proto Type | Notes | C++ | Java | Python | Go | C# | PHP | Ruby |
| ----------- | ----- | --- | ---- | ------ | -- | -- | --- | ---- |
| <a name="double" /> double |  | double | double | float | float64 | double | float | Float |
| <a name="float" /> float |  | float | float | float | float32 | float | float | Float |
| <a name="int32" /> int32 | Uses variable-length encoding. Inefficient for encoding negative numbers – if your field is likely to have negative values, use sint32 instead. | int32 | int | int | int32 | int | integer | Bignum or Fixnum (as required) |
| <a name="int64" /> int64 | Uses variable-length encoding. Inefficient for encoding negative numbers – if your field is likely to have negative values, use sint64 instead. | int64 | long | int/long | int64 | long | integer/string | Bignum |
| <a name="uint32" /> uint32 | Uses variable-length encoding. | uint32 | int | int/long | uint32 | uint | integer | Bignum or Fixnum (as required) |
| <a name="uint64" /> uint64 | Uses variable-length encoding. | uint64 | long | int/long | uint64 | ulong | integer/string | Bignum or Fixnum (as required) |
| <a name="sint32" /> sint32 | Uses variable-length encoding. Signed int value. These more efficiently encode negative numbers than regular int32s. | int32 | int | int | int32 | int | integer | Bignum or Fixnum (as required) |
| <a name="sint64" /> sint64 | Uses variable-length encoding. Signed int value. These more efficiently encode negative numbers than regular int64s. | int64 | long | int/long | int64 | long | integer/string | Bignum |
| <a name="fixed32" /> fixed32 | Always four bytes. More efficient than uint32 if values are often greater than 2^28. | uint32 | int | int | uint32 | uint | integer | Bignum or Fixnum (as required) |
| <a name="fixed64" /> fixed64 | Always eight bytes. More efficient than uint64 if values are often greater than 2^56. | uint64 | long | int/long | uint64 | ulong | integer/string | Bignum |
| <a name="sfixed32" /> sfixed32 | Always four bytes. | int32 | int | int | int32 | int | integer | Bignum or Fixnum (as required) |
| <a name="sfixed64" /> sfixed64 | Always eight bytes. | int64 | long | int/long | int64 | long | integer/string | Bignum |
| <a name="bool" /> bool |  | bool | boolean | boolean | bool | bool | boolean | TrueClass/FalseClass |
| <a name="string" /> string | A string must always contain UTF-8 encoded or 7-bit ASCII text. | string | String | str/unicode | string | string | string | String (UTF-8) |
| <a name="bytes" /> bytes | May contain any arbitrary sequence of bytes. | string | ByteString | str | []byte | ByteString | string | String (ASCII-8BIT) |
