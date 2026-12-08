// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"time"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
)

// APIFirmwareSource identifies a firmware reader or the effective host configuration.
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
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_TRACKING_READ_FAILED:      "TrackingReadFailed",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_JOB_NOT_FOUND:             "JobNotFound",
	corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_POLL_FAILED:               "PollFailed",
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
	// Source is the selected Redfish or RMS reader, including after a read failure;
	// nil before selection or when the source is unavailable or unrecognized.
	Source *APIFirmwareSource `json:"source"`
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
	// Source identifies effective host configuration or RMS comparisons, including
	// after a read failure; nil before selection or for an unavailable or unknown source.
	Source *APIFirmwareSource `json:"source"`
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

// FromCoreProto maps Core error codes to public categories, defaulting to `InvalidResponse`.
func (e *APIFirmwareReadError) FromCoreProto(p corev1.ComponentFirmwareErrorCode) {
	*e = enumOr(coreFirmwareErrorNames, p, "InvalidResponse")
}

// FromProto retains RMS classifications and marks newer wire values `Unrecognized`.
func (s *APIFirmwareComparisonStatus) FromProto(p corev1.ComponentFirmwareComparisonStatus) {
	*s = enumOr(firmwareComparisonStatusNames, p, "Unrecognized")
}
