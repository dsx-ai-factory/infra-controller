// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"slices"
	"time"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
)

// APITrayFirmwareState combines independently available firmware evidence for one
// inventory member. Missing external IDs stay nil; Flow UUIDs are not public IDs.
type APITrayFirmwareState struct {
	// ID is the managed component's external inventory ID, or nil without one.
	ID *string `json:"id"`
	// Type is the component type, or `Unknown` for an unrecognized service value.
	Type string `json:"type"`
	// RackID is the assigned rack's external ID, including retained deleted racks;
	// nil without an assignment or when its external identity cannot be read.
	RackID *string `json:"rackId"`
	// Actual contains live inventory and any member or collection read failures.
	Actual APIFirmwareObservation `json:"actual"`
	// Desired describes independently collected effective firmware expectations.
	Desired APIExpectedFirmware `json:"desired"`
	// Operations separates recorded Core actions from outstanding Flow tasks.
	Operations APIFirmwareOperations `json:"operations"`
}

// FromProto replaces every section. Nil input leaves public IDs nil, sets Type
// to `Unknown`, and reports `Unsupported` for each section.
func (d *APITrayFirmwareState) FromProto(p *flowv1.TrayFirmwareDetails) {
	*d = APITrayFirmwareState{
		Type: enumOr(ProtoToAPIComponentTypeName, p.GetComponentType(), "Unknown"),
	}
	if p != nil {
		d.ID, d.RackID = p.ComponentId, p.RackExternalId
	}
	d.Actual.FromProto(p.GetActual())
	d.Desired.FromProto(p.GetDesired())
	d.Operations.FromProto(p.GetOperations())
}

// APIFirmwareSource retains the reader or expectation source internally, outside the REST response.
type APIFirmwareSource string

// APIFirmwareReadError categorizes unavailable evidence without dependency diagnostics.
// A read error does not establish that a firmware update failed.
type APIFirmwareReadError string

// APIFirmwareComparisonStatus is RMS's classification of a logical comparison,
// not a locally computed verdict about every physical component.
type APIFirmwareComparisonStatus string

var firmwareSourceNames = map[corev1.ComponentFirmwareSource]APIFirmwareSource{
	corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_REDFISH:                      "Redfish",
	corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_RMS:                          "RMS",
	corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_EFFECTIVE_HOST_CONFIGURATION: "EffectiveHostConfiguration",
}

var firmwareReadErrorNames = map[flowv1.FirmwareDetailsReadError]APIFirmwareReadError{
	flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED:        "NotLinked",
	flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_CONFIGURED:    "NotConfigured",
	flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_UNSUPPORTED:       "Unsupported",
	flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_DEADLINE_EXCEEDED: "DeadlineExceeded",
	flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_READ_FAILED:       "ReadFailed",
	flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_INVALID_RESPONSE:  "InvalidResponse",
	flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_LIMIT_EXCEEDED:    "LimitExceeded",
}

var coreFirmwareErrorNames = map[corev1.ComponentFirmwareErrorCode]APIFirmwareReadError{
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_NOT_FOUND:                 "NotFound",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_INELIGIBLE:                "Ineligible",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_DISABLED:                  "Disabled",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_UNSUPPORTED:               "Unsupported",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_ENDPOINT_UNAVAILABLE:      "EndpointUnavailable",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_CREDENTIALS_UNAVAILABLE:   "CredentialsUnavailable",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_CONFIGURATION_UNAVAILABLE: "ConfigurationUnavailable",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_MANIFEST_UNAVAILABLE:      "ManifestUnavailable",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_READ_FAILED:               "ReadFailed",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_LIMIT_EXCEEDED:            "LimitExceeded",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_DEADLINE_EXCEEDED:         "DeadlineExceeded",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_TRACKING_READ_FAILED:      "ReadFailed",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_JOB_NOT_FOUND:             "ReadFailed",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_POLL_FAILED:               "ReadFailed",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_STATUS_UNAVAILABLE:        "StatusUnavailable",
}

var firmwareComparisonStatusNames = map[corev1.ComponentFirmwareComparisonStatus]APIFirmwareComparisonStatus{
	corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_UNSPECIFIED:  "Unspecified",
	corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_MATCHED:      "Matched",
	corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_MISMATCHED:   "Mismatched",
	corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_MISSING:      "Missing",
	corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_UNVERIFIED:   "Unverified",
	corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_UNRECOGNIZED: "Unrecognized",
}

// APIFirmwareObservation reports one live inventory collection. A member failure
// stays with that member so it cannot hide firmware returned for healthy peers.
type APIFirmwareObservation struct {
	// Source retains the selected reader internally, including after a read failure;
	// nil before selection or when the source is unavailable or unrecognized.
	Source *APIFirmwareSource `json:"-"`
	// Observed is NICo's receipt time, or nil without a usable collection time.
	Observed *time.Time `json:"observed"`
	// Entries preserves backend order and duplicates; empty when Error is set.
	Entries []APIFirmwareInventoryEntry `json:"entries"`
	// Error explains why the collection could not be read, or nil on success.
	// Individual member failures remain in Entries and do not set this error.
	Error *APIFirmwareReadError `json:"error"`
}

// APIFirmwareInventoryEntry keeps the lookup identity separate from reported
// metadata. A failed member retains its lookup ID when the backend supplies one.
type APIFirmwareInventoryEntry struct {
	// InventoryID is the backend lookup identifier, or nil when none was supplied.
	// It is independent of the reported component ID; an empty string stays empty.
	InventoryID *string `json:"inventoryId"`
	// Component is the reported metadata, or nil when the member could not be read.
	Component *APIFirmwareInstalledComponent `json:"component"`
	// Error explains why this member could not be read, or nil on success.
	Error *APIFirmwareReadError `json:"error"`
}

// APIFirmwareInstalledComponent preserves metadata presence as reported by Core.
// Some backends cannot distinguish an omitted string from an empty one.
// A version does not establish which image is active or staged.
type APIFirmwareInstalledComponent struct {
	// ID is the reported component ID, independent of the inventory lookup ID;
	// nil when the backend supplies no distinct ID.
	ID *string `json:"id"`
	// Name is the reported component name, or nil when absent. Names need not be unique.
	Name *string `json:"name"`
	// Version is the reported version, including backend vendor normalization,
	// or nil when absent. An empty string stays empty.
	Version *string `json:"version"`
}

// APIExpectedFirmware reports effective host defaults or RMS comparisons.
// These expectations are independent of firmware requested by an operation.
type APIExpectedFirmware struct {
	// Source retains the expectation origin internally, including
	// after a read failure; nil before selection or for an unavailable or unknown source.
	Source *APIFirmwareSource `json:"-"`
	// Observed is NICo's comparison receipt time; host defaults have none.
	Observed *time.Time `json:"observed"`
	// Host is the matched effective host configuration, or nil for comparisons
	// or an unavailable result.
	Host *APIExpectedHostFirmware `json:"host"`
	// Comparisons is nil for host defaults or a failed read; an empty available
	// comparison is an explicit empty list. Rows do not identify physical instances.
	Comparisons []APIFirmwareComparison `json:"comparisons"`
	// Error explains why expectations could not be read, or nil on success.
	// Host and Comparisons are both nil when Error is set.
	Error *APIFirmwareReadError `json:"error"`
}

// APIExpectedHostFirmware contains the catalog match and its effective defaults.
type APIExpectedHostFirmware struct {
	// Vendor is the vendor selected by the matched host catalog entry.
	Vendor string `json:"vendor"`
	// Model is the hardware model selected by the matched host catalog entry.
	Model string `json:"model"`
	// Entries follow the service's component-name order; a match may have no defaults.
	Entries []APIExpectedHostFirmwareComponent `json:"entries"`
}

// APIExpectedHostFirmwareComponent identifies a configured default using the
// same component type and drive model as host firmware configuration.
type APIExpectedHostFirmwareComponent struct {
	// Type is nil when Core omits the typed reference or its type is unrecognized.
	Type *HostFirmwareComponentType `json:"type"`
	// DriveModel is Core's drive model, or nil when no model was supplied.
	DriveModel *string `json:"driveModel"`
	// Version is the effective configured default version, preserved exactly.
	Version string `json:"version"`
}

// APIFirmwareComparison preserves a logical RMS comparison without inferring
// instance identity, active image choice, or complete manifest compliance.
type APIFirmwareComparison struct {
	// ComponentName is the opaque logical component selector, or nil when unavailable.
	ComponentName *string `json:"componentName"`
	// ProposedVersion is the proposed manifest version, or nil when unavailable.
	ProposedVersion *string `json:"proposedVersion"`
	// SKU is RMS's SKU selector, not a REST SKU ID; nil when unavailable.
	// Absence does not establish a wildcard.
	SKU *string `json:"sku"`
	// Status is the reported logical classification; `Unspecified` means none was supplied,
	// and `Unrecognized` means the API or its provider does not recognize the classification.
	Status APIFirmwareComparisonStatus `json:"status"`
}

// FromProto clears stale results and treats absent inventory as unsupported,
// rather than presenting a successful empty collection to REST clients.
func (d *APIFirmwareObservation) FromProto(p *flowv1.FirmwareActualDetails) {
	*d = APIFirmwareObservation{Entries: []APIFirmwareInventoryEntry{}, Error: cutil.GetPtr[APIFirmwareReadError]("Unsupported")}
	if p == nil {
		return
	}
	failure, isError := p.Result.(*flowv1.FirmwareActualDetails_Error)
	if isError {
		d.Error.FromProto(failure.Error)
		return
	}
	value := p.GetValue()
	if value == nil {
		return
	}
	var source APIFirmwareSource
	source.FromProto(value.Source)
	if source != "" {
		d.Source = &source
	}
	switch result := value.Result.(type) {
	case *corev1.ComponentFirmwareInstalled_Inventory:
		if result.Inventory == nil {
			return
		}
		d.Observed, d.Error = detailsTimestamp(value.ObservedAt), nil
		for _, entry := range result.Inventory.Entries {
			var member APIFirmwareInventoryEntry
			member.FromProto(entry)
			d.Entries = append(d.Entries, member)
		}
	case *corev1.ComponentFirmwareInstalled_Error:
		d.Error.FromCoreProto(result.Error.GetCode())
	}
}

// FromProto keeps failed and missing members in place without fabricating metadata.
func (d *APIFirmwareInventoryEntry) FromProto(p *corev1.ComponentFirmwareInventoryEntry) {
	*d = APIFirmwareInventoryEntry{Error: cutil.GetPtr[APIFirmwareReadError]("Unsupported")}
	if p == nil {
		return
	}
	d.InventoryID = p.InventoryId
	switch result := p.Result.(type) {
	case *corev1.ComponentFirmwareInventoryEntry_Component:
		if result.Component == nil {
			return
		}
		d.Component = &APIFirmwareInstalledComponent{}
		d.Component.FromProto(result.Component)
		d.Error = nil
	case *corev1.ComponentFirmwareInventoryEntry_Error:
		d.Error.FromCoreProto(result.Error.GetCode())
	}
}

// FromProto copies reported identity, name and version without falling back to the inventory lookup ID.
func (d *APIFirmwareInstalledComponent) FromProto(p *corev1.ComponentFirmwareInstalledComponent) {
	*d = APIFirmwareInstalledComponent{}
	if p != nil {
		d.ID, d.Name, d.Version = p.Id, p.Name, p.Version
	}
}

// FromProto preserves which expectation source answered, including source selection
// before a failure.
func (d *APIExpectedFirmware) FromProto(p *flowv1.FirmwareDesiredDetails) {
	*d = APIExpectedFirmware{Error: cutil.GetPtr[APIFirmwareReadError]("Unsupported")}
	if p == nil {
		return
	}
	failure, isError := p.Result.(*flowv1.FirmwareDesiredDetails_Error)
	if isError {
		d.Error.FromProto(failure.Error)
		return
	}
	value := p.GetValue()
	if value == nil {
		return
	}
	var source APIFirmwareSource
	source.FromProto(value.Source)
	if source != "" {
		d.Source = &source
	}
	switch result := value.Result.(type) {
	case *corev1.ComponentFirmwareExpected_Host:
		if result.Host == nil {
			return
		}
		d.Host = &APIExpectedHostFirmware{}
		d.Host.FromProto(result.Host)
		d.Error = nil
	case *corev1.ComponentFirmwareExpected_Comparisons:
		if result.Comparisons == nil {
			return
		}
		d.Comparisons = []APIFirmwareComparison{}
		for _, comparison := range result.Comparisons.Entries {
			var entry APIFirmwareComparison
			entry.FromProto(comparison)
			d.Comparisons = append(d.Comparisons, entry)
		}
		d.Observed, d.Error = detailsTimestamp(value.ObservedAt), nil
	case *corev1.ComponentFirmwareExpected_Error:
		d.Error.FromCoreProto(result.Error.GetCode())
	}
}

// FromProto retains the matched catalog identity, including a valid empty default list.
func (d *APIExpectedHostFirmware) FromProto(p *corev1.ComponentHostFirmwareExpectations) {
	*d = APIExpectedHostFirmware{Vendor: p.GetVendor(), Model: p.GetModel(), Entries: []APIExpectedHostFirmwareComponent{}}
	for _, entry := range p.GetEntries() {
		var expectation APIExpectedHostFirmwareComponent
		expectation.FromProto(entry)
		d.Entries = append(d.Entries, expectation)
	}
}

// FromProto retains the default version even when an older producer omits the
// typed reference. Configuration strings are not parsed to infer a missing type.
func (d *APIExpectedHostFirmwareComponent) FromProto(p *corev1.ComponentHostFirmwareExpectation) {
	*d = APIExpectedHostFirmwareComponent{Version: p.GetVersion()}
	component := p.GetComponentRef()
	if component == nil {
		return
	}

	var componentType HostFirmwareComponentType
	componentType.FromProto(component.Type)
	if componentType != "" {
		d.Type = &componentType
	}
	d.DriveModel = component.DriveModel
}

// FromProto preserves comparison selectors and classifications. Raw status
// integers remain internal diagnostics rather than part of the REST response.
func (d *APIFirmwareComparison) FromProto(p *corev1.ComponentFirmwareComparison) {
	*d = APIFirmwareComparison{Status: "Unspecified"}
	if p == nil {
		return
	}
	d.ComponentName, d.ProposedVersion, d.SKU = p.Component, p.ProposedVersion, p.SkuId
	d.Status.FromProto(p.Status)
}

// FromProto clears absent or unrecognized sources; callers represent that as null.
func (s *APIFirmwareSource) FromProto(p *corev1.ComponentFirmwareSource) {
	*s = ""
	if p != nil {
		*s = firmwareSourceNames[*p]
	}
}

// FromProto maps unspecified or unknown Flow error categories to `InvalidResponse`.
func (e *APIFirmwareReadError) FromProto(p flowv1.FirmwareDetailsReadError) {
	*e = enumOr(firmwareReadErrorNames, p, "InvalidResponse")
}

// FromCoreProto groups tracking and polling failures as ReadFailed. Unknown codes
// become InvalidResponse rather than a public dependency-specific error.
func (e *APIFirmwareReadError) FromCoreProto(p corev1.ComponentFirmwareErrorCode) {
	*e = enumOr(coreFirmwareErrorNames, p, "InvalidResponse")
}

// FromProto retains RMS classifications and marks newer wire values `Unrecognized`.
func (s *APIFirmwareComparisonStatus) FromProto(p corev1.ComponentFirmwareComparisonStatus) {
	*s = enumOr(firmwareComparisonStatusNames, p, "Unrecognized")
}

// APIFirmwareOperations reports recorded controller work and outstanding tasks.
// Empty lists do not establish that an update completed.
type APIFirmwareOperations struct {
	// Actions lists current work, requests, jobs, then unresolved references,
	// preserving service order within each category.
	Actions []APIFirmwareAction `json:"actions"`
	// ActionsError preserves independent read failures; healthy actions remain visible.
	// Nil means all action sections were available, including successful empty reads.
	ActionsError *APIFirmwareActionReadErrors `json:"actionsError"`
	// Tasks lists outstanding firmware tasks in creation-time then ID order;
	// empty when TasksError is set.
	Tasks []APIFirmwareTask `json:"tasks"`
	// TasksError explains an unavailable task list, not task execution failure.
	// `LimitExceeded` applies to the rack task count before tray filtering, or to
	// the encoded Flow response after optional data is removed.
	TasksError *APIFirmwareReadError `json:"tasksError"`
}

// APIFirmwareActionReadErrors identifies which independent reads were unavailable.
// Every field is nullable; the containing ActionsError is nil when all are nil.
type APIFirmwareActionReadErrors struct {
	// Read is the aggregate read error, or nil when the action response was available.
	Read *APIFirmwareReadError `json:"read"`
	// Stored is the managed-member read error, including `Unsupported` for an omitted section.
	Stored *APIFirmwareReadError `json:"stored"`
	// RackContext is the owning-rack read error; independent per-device work survives.
	RackContext *APIFirmwareReadError `json:"rackContext"`
	// Backend explains unavailable backend evidence; `Unsupported` covers an omitted section or unsupported reader.
	Backend *APIFirmwareReadError `json:"backend"`
}

// APIFirmwareActionKind identifies which firmware action payload is populated.
type APIFirmwareActionKind string

// APIFirmwareAction contains exactly one populated payload. These are independent
// records, not correlated steps or a unified history of an update.
type APIFirmwareAction struct {
	// Kind is `Current`, `Request`, `Job`, or `Unresolved`, matching the populated payload.
	Kind APIFirmwareActionKind `json:"kind"`
	// Current is recorded controller work, including work awaiting controller cleanup.
	Current *APIFirmwareCurrentWork `json:"current"`
	// Request is a saved request, without a promise of approval or admission.
	Request *APIFirmwareRequest `json:"request"`
	// Job is an entry from the backend's active-job list; State describes what was observed.
	Job *APIFirmwareJob `json:"job"`
	// Unresolved retains a job reference whose state could not be established.
	Unresolved *APIFirmwareUnresolvedReference `json:"unresolved"`
}

// APIFirmwareCurrentWork describes the controller's saved target and job handles.
// A saved job handle does not establish that the backend is executing it.
type APIFirmwareCurrentWork struct {
	// Target is the recorded target, or nil when the target kind is unavailable.
	Target *APIFirmwareActionTarget `json:"target"`
	// JobID is the recorded firmware/image job handle, or nil when unknown.
	JobID *string `json:"jobId"`
	// Started is the recorded start, or nil without a usable timestamp.
	Started *time.Time `json:"started"`
	// PasswordRecoveryJobID retains a separate recovery handle internally; it is not part of the REST response.
	PasswordRecoveryJobID *string `json:"-"`
}

// APIFirmwareRequestSource names the saved record supplying request evidence.
type APIFirmwareRequestSource string

// APIFirmwareRequest is outstanding intent and can replace work already executing.
type APIFirmwareRequest struct {
	// Source identifies the saved request record, or `Unknown` for an unrecognized value.
	Source APIFirmwareRequestSource `json:"source"`
	// Target is the saved target, independent of a later configured default.
	Target *APIFirmwareActionTarget `json:"target"`
	// Requested is the saved request time, or nil for unavailable metadata.
	Requested *time.Time `json:"requested"`
	// Initiator preserves a supplied empty string; nil means it was not recorded.
	Initiator *string `json:"initiator"`
}

// APIFirmwareActionTarget contains one recorded target kind. Missing leaf fields
// mean unknown metadata; installed firmware and defaults never fill those gaps.
type APIFirmwareActionTarget struct {
	// Host is the recorded host component/version, or nil for other kinds.
	Host *APIFirmwareHostTarget `json:"host"`
	// FirmwareObject is the recorded firmware-object identity, or nil for other kinds.
	FirmwareObject *APIFirmwareObjectTarget `json:"firmwareObject"`
	// NVOS is the recorded system-image target, or nil for other kinds.
	NVOS *APIFirmwareNVOSTarget `json:"nvos"`
}

// APIFirmwareHostTarget uses the typed host component reference for recorded work.
type APIFirmwareHostTarget struct {
	// Type is nil when the typed reference is absent or unrecognized.
	Type *HostFirmwareComponentType `json:"type"`
	// DriveModel preserves the supplied drive model, or nil when absent.
	DriveModel *string `json:"driveModel"`
	// Version is the recorded target version, or nil when unknown.
	Version *string `json:"version"`
}

// APIFirmwareObjectTarget exposes an object identity without its body or location.
type APIFirmwareObjectTarget struct {
	// ObjectID is the recorded object identity, or nil when unknown or withheld
	// for safe display.
	ObjectID *string `json:"objectId"`
}

// APIFirmwareNVOSTarget describes a saved system-image target.
type APIFirmwareNVOSTarget struct {
	// ObjectID is the recorded firmware-object identity, or nil when unknown or
	// withheld for safe display.
	ObjectID *string `json:"objectId"`
	// Version is the recorded NVOS version, or nil when unknown.
	Version *string `json:"version"`
}

// APIFirmwareJobKind names the protocol owning a retained backend handle.
type APIFirmwareJobKind string

// APIFirmwareJobState describes backend work; `Unknown` means an unrecognized service value.
type APIFirmwareJobState string

// APIFirmwareJob is a passive observation of a retained job, not remote discovery.
type APIFirmwareJob struct {
	// Kind identifies the protocol owning JobID.
	Kind APIFirmwareJobKind `json:"kind"`
	// JobID is the exact retained handle, not a remote echoed replacement.
	JobID string `json:"jobId"`
	// State is `Queued`, `InProgress`, `Verifying`, or `Unknown` for an unrecognized value.
	State APIFirmwareJobState `json:"state"`
	// Source retains the reader internally, or nil when absent or unrecognized.
	Source *APIFirmwareSource `json:"-"`
	// Observed is NICo's batch reply receipt, not a remote job timestamp.
	Observed *time.Time `json:"observed"`
}

// APIFirmwareUnresolvedReference retains a job handle whose state could not be read.
// An unavailable state does not mean the update failed.
type APIFirmwareUnresolvedReference struct {
	// Kind identifies the protocol associated with JobID.
	Kind APIFirmwareJobKind `json:"kind"`
	// JobID remains available even when the backend no longer knows the job.
	JobID string `json:"jobId"`
	// Error explains why the job's state could not be established.
	Error APIFirmwareReadError `json:"error"`
	// Source retains the reader internally, or nil when absent or unrecognized.
	Source *APIFirmwareSource `json:"-"`
	// Observed is NICo's batch reply receipt, or nil without a usable timestamp.
	Observed *time.Time `json:"observed"`
}

// FromProto replaces both lists independently, preserving usable evidence beside
// read failures and treating absent sections as `Unsupported`.
func (d *APIFirmwareOperations) FromProto(p *flowv1.FirmwareOperations) {
	d.actionsFromProto(p.GetActions())
	d.tasksFromProto(p.GetTasks())
}

// tasksFromProto replaces the task list independently so tray and rack responses
// can share availability handling without constructing an unrelated action section.
func (d *APIFirmwareOperations) tasksFromProto(tasks *flowv1.FirmwareTaskDetailsList) {
	d.Tasks, d.TasksError = []APIFirmwareTask{}, cutil.GetPtr[APIFirmwareReadError]("Unsupported")
	if tasks == nil {
		return
	}
	if tasks.Error != nil {
		d.TasksError.FromProto(*tasks.Error)
		return
	}
	d.TasksError = nil
	for _, task := range tasks.Entries {
		var entry APIFirmwareTask
		entry.FromProto(task)
		d.Tasks = append(d.Tasks, entry)
	}
}

// actionsFromProto preserves each evidence category and its independent failure.
// No action ID or relationship between a request and a job is synthesized.
func (d *APIFirmwareOperations) actionsFromProto(p *flowv1.FirmwareActionDetails) {
	d.Actions = []APIFirmwareAction{}
	d.ActionsError = &APIFirmwareActionReadErrors{Read: cutil.GetPtr[APIFirmwareReadError]("Unsupported")}
	failure, isError := p.GetResult().(*flowv1.FirmwareActionDetails_Error)
	if isError {
		d.ActionsError.Read.FromProto(failure.Error)
		return
	}
	value := p.GetValue()
	if value == nil {
		return
	}
	d.ActionsError = &APIFirmwareActionReadErrors{}
	stored := value.GetStored()
	if stored == nil {
		d.ActionsError.Stored = cutil.GetPtr[APIFirmwareReadError]("Unsupported")
	} else {
		if stored.Error != nil {
			d.ActionsError.Stored = new(APIFirmwareReadError)
			d.ActionsError.Stored.FromCoreProto(stored.Error.Code)
		}
		if stored.RackContextError != nil {
			d.ActionsError.RackContext = new(APIFirmwareReadError)
			d.ActionsError.RackContext.FromCoreProto(stored.RackContextError.Code)
		}
		for _, current := range stored.Current {
			entry := &APIFirmwareCurrentWork{}
			entry.FromProto(current)
			d.Actions = append(d.Actions, APIFirmwareAction{Kind: "Current", Current: entry})
		}
		for _, request := range stored.OutstandingRequests {
			entry := &APIFirmwareRequest{}
			entry.FromProto(request)
			d.Actions = append(d.Actions, APIFirmwareAction{Kind: "Request", Request: entry})
		}
	}

	backend := value.GetBackend()
	if backend == nil {
		d.ActionsError.Backend = cutil.GetPtr[APIFirmwareReadError]("Unsupported")
	} else {
		if backend.Error != nil {
			d.ActionsError.Backend = new(APIFirmwareReadError)
			d.ActionsError.Backend.FromCoreProto(backend.Error.Code)
		}
		var source APIFirmwareSource
		source.FromProto(backend.Source)
		var sourcePtr *APIFirmwareSource
		if source != "" {
			sourcePtr = &source
		}
		observed := detailsTimestamp(backend.ObservedAt)
		for _, job := range backend.ActiveJobs {
			entry := &APIFirmwareJob{JobID: job.GetJobId(), Source: sourcePtr, Observed: observed}
			entry.Kind.FromProto(job.GetKind())
			entry.State.FromProto(job.GetState())
			d.Actions = append(d.Actions, APIFirmwareAction{Kind: "Job", Job: entry})
		}
		for _, reference := range backend.UnresolvedReferences {
			entry := &APIFirmwareUnresolvedReference{JobID: reference.GetJobId(), Source: sourcePtr, Observed: observed}
			entry.Kind.FromProto(reference.GetKind())
			entry.Error.FromCoreProto(reference.GetError().GetCode())
			d.Actions = append(d.Actions, APIFirmwareAction{Kind: "Unresolved", Unresolved: entry})
		}
	}
	if *d.ActionsError == (APIFirmwareActionReadErrors{}) {
		d.ActionsError = nil
	}
}

// FromProto retains recorded handles and times without inferring backend activity.
func (d *APIFirmwareCurrentWork) FromProto(p *corev1.ComponentCurrentFirmwareWork) {
	*d = APIFirmwareCurrentWork{}
	if p == nil {
		return
	}
	d.JobID, d.Started, d.PasswordRecoveryJobID = p.JobId, detailsTimestamp(p.StartedAt), p.PasswordRecoveryJobId
	if p.GetTarget().GetTarget() != nil {
		d.Target = &APIFirmwareActionTarget{}
		d.Target.FromProto(p.Target)
	}
}

// FromProto keeps saved request metadata separate from admitted or observed work.
func (d *APIFirmwareRequest) FromProto(p *corev1.ComponentFirmwareRequest) {
	*d = APIFirmwareRequest{}
	d.Source.FromProto(p.GetSource())
	if p == nil {
		return
	}
	d.Requested, d.Initiator = detailsTimestamp(p.RequestedAt), p.Initiator
	if p.GetTarget().GetTarget() != nil {
		d.Target = &APIFirmwareActionTarget{}
		d.Target.FromProto(p.Target)
	}
}

// FromProto preserves the recorded target kind and unknown leaf metadata. Typed
// host references are authoritative; legacy component strings are not parsed.
// Keep this filter for Flow versions predating the tray REST endpoint in
// https://github.com/dsx-ai-factory/infra-controller/issues/8640, which can forward
// unsafe object IDs. Older responses may contain artifact locations; only the ID
// is withheld, preserving the action and its target kind.
func (d *APIFirmwareActionTarget) FromProto(p *corev1.ComponentFirmwareWorkTarget) {
	*d = APIFirmwareActionTarget{}
	switch target := p.GetTarget().(type) {
	case *corev1.ComponentFirmwareWorkTarget_Host:
		d.Host = &APIFirmwareHostTarget{}
		d.Host.FromProto(target.Host)
	case *corev1.ComponentFirmwareWorkTarget_FirmwareObject:
		d.FirmwareObject = &APIFirmwareObjectTarget{}
		if target.FirmwareObject != nil && cutil.IsDisplayableFirmwareObjectID(target.FirmwareObject.GetObjectId()) {
			d.FirmwareObject.ObjectID = target.FirmwareObject.ObjectId
		}
	case *corev1.ComponentFirmwareWorkTarget_Nvos:
		d.NVOS = &APIFirmwareNVOSTarget{}
		if target.Nvos != nil {
			d.NVOS.Version = target.Nvos.Version
			if cutil.IsDisplayableFirmwareObjectID(target.Nvos.GetObjectId()) {
				d.NVOS.ObjectID = target.Nvos.ObjectId
			}
		}
	}
}

// FromProto keeps the recorded version even when a typed component is absent.
func (d *APIFirmwareHostTarget) FromProto(p *corev1.ComponentHostFirmwareTarget) {
	*d = APIFirmwareHostTarget{}
	if p == nil {
		return
	}
	d.Version = p.Version
	component := p.GetComponentRef()
	if component != nil {
		var componentType HostFirmwareComponentType
		componentType.FromProto(component.Type)
		if componentType != "" {
			d.Type = &componentType
		}
		d.DriveModel = component.DriveModel
	}
}

// FromProto categorizes saved requests; unrecognized sources become `Unknown`.
func (s *APIFirmwareRequestSource) FromProto(p corev1.ComponentFirmwareRequestSource) {
	switch p {
	case corev1.ComponentFirmwareRequestSource_COMPONENT_FIRMWARE_REQUEST_SOURCE_HOST_REPROVISION:
		*s = "HostReprovision"
	case corev1.ComponentFirmwareRequestSource_COMPONENT_FIRMWARE_REQUEST_SOURCE_SWITCH_REPROVISION:
		*s = "SwitchReprovision"
	case corev1.ComponentFirmwareRequestSource_COMPONENT_FIRMWARE_REQUEST_SOURCE_SHELF_REPROVISION:
		*s = "ShelfReprovision"
	case corev1.ComponentFirmwareRequestSource_COMPONENT_FIRMWARE_REQUEST_SOURCE_RACK_MAINTENANCE:
		*s = "RackMaintenance"
	default:
		*s = "Unknown"
	}
}

// FromProto identifies the job protocol; unrecognized kinds become `Unknown`.
func (k *APIFirmwareJobKind) FromProto(p corev1.ComponentFirmwareJobKind) {
	switch p {
	case corev1.ComponentFirmwareJobKind_COMPONENT_FIRMWARE_JOB_KIND_FIRMWARE_OBJECT:
		*k = "FirmwareObject"
	case corev1.ComponentFirmwareJobKind_COMPONENT_FIRMWARE_JOB_KIND_SWITCH_SYSTEM_IMAGE:
		*k = "SwitchSystemImage"
	default:
		*k = "Unknown"
	}
}

// FromProto preserves nonterminal states; unrecognized states become `Unknown`.
func (s *APIFirmwareJobState) FromProto(p corev1.ComponentFirmwareActiveJobState) {
	switch p {
	case corev1.ComponentFirmwareActiveJobState_COMPONENT_FIRMWARE_ACTIVE_JOB_STATE_QUEUED:
		*s = "Queued"
	case corev1.ComponentFirmwareActiveJobState_COMPONENT_FIRMWARE_ACTIVE_JOB_STATE_IN_PROGRESS:
		*s = "InProgress"
	case corev1.ComponentFirmwareActiveJobState_COMPONENT_FIRMWARE_ACTIVE_JOB_STATE_VERIFYING:
		*s = "Verifying"
	default:
		*s = "Unknown"
	}
}

// APIFirmwareTaskOperation names the firmware operation requested through Flow.
type APIFirmwareTaskOperation string

// APIFirmwareTargetKind distinguishes an explicit version or manifest from the
// updater's configured default and unavailable request metadata.
type APIFirmwareTargetKind string

// APIFirmwareTask reports saved firmware intent independently of installed
// firmware, effective defaults, and hardware execution.
type APIFirmwareTask struct {
	// ID is the Flow task UUID, usable with the existing task management APIs.
	ID string `json:"id"`
	// RackID is the external inventory rack ID, or nil when TargetsError is set.
	RackID *string `json:"rackId"`
	// Operation is the requested operation, or `Unknown` for an unrecognized value.
	Operation APIFirmwareTaskOperation `json:"operation"`
	// Targets is the complete recorded selection, grouped by type with external IDs
	// sorted lexically within each group, or nil when TargetsError is set.
	Targets []APITaskTargetGroup `json:"targets"`
	// TargetsError explains unavailable identities without hiding the task metadata.
	TargetsError *APIFirmwareReadError `json:"targetsError"`
	// Status uses the public task status; `Waiting` and `Pending` both report `Pending`.
	Status APITaskStatus `json:"status"`
	// Created is the recorded creation time, or nil without a usable timestamp.
	Created *time.Time `json:"created"`
	// Updated is the recorded update time, or nil without a usable timestamp.
	Updated *time.Time `json:"updated"`
	// Started is the recorded execution start, not proof of hardware dispatch.
	Started *time.Time `json:"started"`
	// RequestedTargets preserves shared or explicitly type-specific request metadata.
	// Nil means the service did not supply a recognized selection.
	RequestedTargets *APIFirmwareRequestedTargets `json:"requestedTargets"`
	// SubTargets preserves recorded selectors; empty uses backend defaults without opting into `dpu`.
	SubTargets []string `json:"subTargets"`
	// OverrideReadinessCheck records whether the request asked to bypass the readiness gate.
	OverrideReadinessCheck bool `json:"overrideReadinessCheck"`
	// OverrideVersionCheck records a requested version-check bypass; backend support determines its effect.
	OverrideVersionCheck bool `json:"overrideVersionCheck"`
	// RequestedWindowStart is the recorded requested window start in Unix seconds; omitted or stored-zero bounds are nil.
	RequestedWindowStart *int64 `json:"requestedWindowStart"`
	// RequestedWindowEnd is the recorded requested window end in Unix seconds; omitted or stored-zero bounds are nil.
	// The requested window does not establish whether the selected backend enforces it.
	RequestedWindowEnd *int64 `json:"requestedWindowEnd"`
	// WaitingContext describes scheduling for `Waiting` tasks; nil for other statuses.
	WaitingContext *APIFirmwareTaskWaitingContext `json:"waitingContext"`
}

// APIFirmwareRequestedTargets distinguishes shared input from explicit type
// sections. Exactly one of Shared and ByType is populated; neither implies membership.
type APIFirmwareRequestedTargets struct {
	// Shared is the common requested target, or nil for type-specific input.
	Shared *APIFirmwareTargetMetadata `json:"shared"`
	// ByType contains only supplied sections in component-type order, or nil for shared input.
	ByType []APIFirmwareTargetForType `json:"byType"`
}

// APIFirmwareTargetForType preserves one explicitly supplied type section.
type APIFirmwareTargetForType struct {
	// Type is the recorded component type, or `Unknown` for an unrecognized value.
	Type string `json:"type"`
	// Target is the sanitized requested version or manifest metadata.
	Target APIFirmwareTargetMetadata `json:"target"`
}

// APIFirmwareTargetMetadata contains display metadata, never a manifest body or URL.
type APIFirmwareTargetMetadata struct {
	// Kind identifies the retained metadata; missing or unrecognized kinds use `Unavailable`.
	Kind APIFirmwareTargetKind `json:"kind"`
	// Value preserves the exact `Version` input, including whitespace, or `Manifest` ID.
	// It does not establish which firmware the updater will select; other kinds use nil.
	Value *string `json:"value"`
}

// APIFirmwareTaskWaitingContext reports other work in the rack without claiming
// a saved waiting reason, readiness verdict, or queue position.
type APIFirmwareTaskWaitingContext struct {
	// ActiveConflicts lists `Pending`/`Running` tasks that conflict under the scheduler rule,
	// ordered by creation time then ID. Both lists are empty when Error is set.
	ActiveConflicts []APITaskSummary `json:"activeConflicts"`
	// EarlierWaiting lists strictly earlier `Waiting` tasks, ordered by creation time then ID.
	EarlierWaiting []APITaskSummary `json:"earlierWaiting"`
	// Error is a context read failure, or nil on success.
	Error *APIFirmwareReadError `json:"error"`
}

// FromProto keeps task intent usable when its full external selection cannot be
// read. Firmware tasks select recorded members only, without power's rack effects.
func (d *APIFirmwareTask) FromProto(p *flowv1.FirmwareTaskDetails) {
	*d = APIFirmwareTask{
		ID:                     p.GetId().GetId(),
		Created:                detailsTimestamp(p.GetCreatedAt()),
		Updated:                detailsTimestamp(p.GetUpdatedAt()),
		Started:                detailsTimestamp(p.GetStartedAt()),
		SubTargets:             append([]string{}, p.GetSubTargets()...),
		OverrideReadinessCheck: p.GetOverrideReadinessCheck(),
		OverrideVersionCheck:   p.GetOverrideVersionCheck(),
		TargetsError:           cutil.GetPtr[APIFirmwareReadError]("Unsupported"),
	}
	d.Status.FromProto(p.GetStatus())
	d.Operation.FromProto(p.GetOperation())
	if p != nil {
		d.RequestedWindowStart, d.RequestedWindowEnd = p.StartTime, p.EndTime
	}
	if p.GetRequestedTargets().GetSelection() != nil {
		d.RequestedTargets = &APIFirmwareRequestedTargets{}
		d.RequestedTargets.FromProto(p.GetRequestedTargets())
	}
	// REST combines `Waiting` and admitted `Pending`. Missing waiting context must
	// remain visible so clients do not mistake it for an evaluated empty result.
	// Context on other statuses is ignored because Flow supplies it only while waiting.
	if p.GetStatus() == flowv1.TaskStatus_TASK_STATUS_WAITING {
		d.WaitingContext = &APIFirmwareTaskWaitingContext{}
		d.WaitingContext.FromProto(p.GetWaitingContext())
	}

	external := p.GetExternalTargets()
	if external == nil {
		return
	}
	if external.Error != nil {
		d.TargetsError.FromProto(*external.Error)
		return
	}
	d.TargetsError = cutil.GetPtr[APIFirmwareReadError]("InvalidResponse")
	if external.RackId == "" {
		return
	}

	groups, complete := taskTargetGroupsFromProto(p.GetTargets(), external.Targets)
	if !complete {
		return
	}
	// Validate the full selection before sorting its public identities for clients.
	for _, group := range groups {
		slices.Sort(group.ComponentIDs)
	}
	d.RackID, d.Targets, d.TargetsError = &external.RackId, groups, nil
}

// FromProto replaces metadata without inferring type sections from task membership.
func (d *APIFirmwareRequestedTargets) FromProto(p *flowv1.FirmwareRequestedTargets) {
	*d = APIFirmwareRequestedTargets{}
	switch selection := p.GetSelection().(type) {
	case *flowv1.FirmwareRequestedTargets_Shared:
		d.Shared = &APIFirmwareTargetMetadata{}
		d.Shared.FromProto(selection.Shared)
	case *flowv1.FirmwareRequestedTargets_ByType:
		d.ByType = []APIFirmwareTargetForType{}
		for _, item := range selection.ByType.GetEntries() {
			entry := APIFirmwareTargetForType{Type: enumOr(ProtoToAPIRackComponentTypeName, item.GetComponentType(), "Unknown")}
			entry.Target.FromProto(item.GetTarget())
			d.ByType = append(d.ByType, entry)
		}
	}
}

// FromProto exposes only the metadata selected by its kind. `Unknown` metadata
// cannot turn into a configured-default request or expose arbitrary text.
func (d *APIFirmwareTargetMetadata) FromProto(p *flowv1.FirmwareTargetMetadata) {
	*d = APIFirmwareTargetMetadata{}
	d.Kind.FromProto(p.GetKind())
	if d.Kind == "Version" || d.Kind == "Manifest" {
		d.Value = cutil.GetPtr(p.GetValue())
	}
}

// FromProto clears stale context; missing context reports `Unsupported`, while
// an evaluated empty context has two empty lists and no error.
func (d *APIFirmwareTaskWaitingContext) FromProto(p *flowv1.FirmwareTaskWaitingContext) {
	*d = APIFirmwareTaskWaitingContext{ActiveConflicts: []APITaskSummary{}, EarlierWaiting: []APITaskSummary{}}
	if p == nil {
		d.Error = cutil.GetPtr[APIFirmwareReadError]("Unsupported")
		return
	}
	if p.Error != nil {
		d.Error = new(APIFirmwareReadError)
		d.Error.FromProto(*p.Error)
		return
	}
	for _, task := range p.ActiveConflicts {
		entry := APITaskSummary{}
		entry.FromProto(task)
		d.ActiveConflicts = append(d.ActiveConflicts, entry)
	}
	for _, task := range p.EarlierWaiting {
		entry := APITaskSummary{}
		entry.FromProto(task)
		d.EarlierWaiting = append(d.EarlierWaiting, entry)
	}
}

// FromProto maps recorded firmware operations; unrecognized operations become `Unknown`.
func (o *APIFirmwareTaskOperation) FromProto(p flowv1.FirmwareControlOperation) {
	switch p {
	case flowv1.FirmwareControlOperation_FIRMWARE_CONTROL_OPERATION_UPGRADE:
		*o = "Upgrade"
	case flowv1.FirmwareControlOperation_FIRMWARE_CONTROL_OPERATION_DOWNGRADE:
		*o = "Downgrade"
	case flowv1.FirmwareControlOperation_FIRMWARE_CONTROL_OPERATION_ROLLBACK:
		*o = "Rollback"
	default:
		*o = "Unknown"
	}
}

// FromProto preserves explicit defaults; missing or unrecognized kinds become `Unavailable`.
func (k *APIFirmwareTargetKind) FromProto(p flowv1.FirmwareTargetKind) {
	switch p {
	case flowv1.FirmwareTargetKind_FIRMWARE_TARGET_KIND_CONFIGURED_DEFAULT:
		*k = "ConfiguredDefault"
	case flowv1.FirmwareTargetKind_FIRMWARE_TARGET_KIND_VERSION:
		*k = "Version"
	case flowv1.FirmwareTargetKind_FIRMWARE_TARGET_KIND_MANIFEST:
		*k = "Manifest"
	default:
		*k = "Unavailable"
	}
}
