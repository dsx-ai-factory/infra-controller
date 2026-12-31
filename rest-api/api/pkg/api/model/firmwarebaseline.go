// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"cmp"
	"errors"
	"fmt"
	"strings"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"github.com/samber/lo"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	// FirmwareBaselineManifestMaxBytes caps the raw manifest text at 1.7 MB.
	// This is deliberately lower than the 4 MiB message limit of the Core gRPC
	// endpoint, for Temporal stability: the request reaches Core as the input
	// of a Temporal proxy workflow, and Temporal rejects any payload over
	// 2 MiB by default. The manifest is embedded there as an escaped JSON
	// string, which is larger than the raw text, so the cap leaves headroom
	// below that limit.
	FirmwareBaselineManifestMaxBytes = 1_700_000

	// FirmwareBaselineManifestLargeBytes is the raw size above which escaping
	// could still push an accepted manifest past Temporal's payload limit: the
	// headroom under FirmwareBaselineManifestMaxBytes covers typical JSON, not
	// text dense in quotes, newlines or HTML-sensitive characters. Up to 1 MiB
	// even a doubling in size fits. A larger manifest is named as a possible
	// cause when its proxy request fails without a specific reason.
	FirmwareBaselineManifestLargeBytes = 1 << 20
)

// APIFirmwareBaselineCreateOrUpdateRequest is the PUT /firmware/baseline body.
type APIFirmwareBaselineCreateOrUpdateRequest struct {
	SiteID string `json:"siteId"`
	// Manifest is the original SOT JSON text. Core stores it without reformatting.
	Manifest string                   `json:"manifest"`
	Scope    APIFirmwareBaselineScope `json:"scope"`
}

// Validate checks the request envelope and the manifest's size. The manifest
// is not parsed here: Core validates its structure, board versions and
// compatibility with the scope.
func (req *APIFirmwareBaselineCreateOrUpdateRequest) Validate() error {
	// Length counts bytes, the unit the transport limits are expressed in.
	manifestSize := validation.Length(0, FirmwareBaselineManifestMaxBytes).
		Error(fmt.Sprintf("must not exceed %d bytes", FirmwareBaselineManifestMaxBytes))
	return validation.ValidateStruct(req,
		validation.Field(&req.SiteID, validation.Required.Error(validationErrorValueRequired), validationis.UUID.Error(validationErrorInvalidUUID)),
		validation.Field(&req.Manifest, validation.Required.Error(validationErrorValueRequired), manifestSize),
		validation.Field(&req.Scope),
	)
}

// ToProto converts the validated request; siteId is used only for routing.
func (req APIFirmwareBaselineCreateOrUpdateRequest) ToProto() *corev1.SetFirmwareBaselineRequest {
	return &corev1.SetFirmwareBaselineRequest{
		Manifest: req.Manifest,
		Scope:    req.Scope.ToProto(),
	}
}

// APIFirmwareBaselineVendorModel selects host machines outside racks.
type APIFirmwareBaselineVendorModel struct {
	Vendor string `json:"vendor"`
	Model  string `json:"model"`
}

// Validate requires both names. Core resolves vendor aliases and canonical spelling.
func (vm APIFirmwareBaselineVendorModel) Validate() error {
	required := validation.Required.Error(validationErrorValueRequired)
	nonBlank := validation.Match(util.NotAllWhitespaceRegexp).Error(validationErrorValueRequired)
	return validation.ValidateStruct(&vm,
		validation.Field(&vm.Vendor, required, nonBlank),
		validation.Field(&vm.Model, required, nonBlank),
	)
}

// APIFirmwareBaselineScope identifies exactly one set of devices.
type APIFirmwareBaselineScope struct {
	RackProfileID *string                         `json:"rackProfileId"`
	VendorModel   *APIFirmwareBaselineVendorModel `json:"vendorModel"`
	RackID        *string                         `json:"rackId"`
	DeviceID      *string                         `json:"deviceId"`
}

// Validate rejects ambiguous or empty selectors before mapping the scope oneof.
func (s APIFirmwareBaselineScope) Validate() error {
	selectors := []bool{s.RackProfileID != nil, s.VendorModel != nil, s.RackID != nil, s.DeviceID != nil}
	if lo.Count(selectors, true) != 1 {
		return validation.Errors{
			validationCommonErrorField: errors.New("exactly one of rackProfileId, vendorModel, rackId or deviceId must be specified"),
		}
	}
	nonBlank := validation.Match(util.NotAllWhitespaceRegexp).Error(validationErrorValueRequired)
	return validation.ValidateStruct(&s,
		validation.Field(&s.RackProfileID, validation.NilOrNotEmpty, nonBlank),
		validation.Field(&s.VendorModel),
		validation.Field(&s.RackID, validation.NilOrNotEmpty, nonBlank),
		validation.Field(&s.DeviceID, validation.By(s.validateDeviceID)),
	)
}

func (s APIFirmwareBaselineScope) validateDeviceID(_ interface{}) error {
	if s.DeviceID != nil && s.deviceType() == "" {
		return errors.New("must identify a host machine, switch or power shelf")
	}
	return nil
}

// Only stable hosts (fm100h), not DPUs or predicted hosts, can be assigned
// a baseline. Core validates the hardware-derived portion of the ID.
func (s APIFirmwareBaselineScope) deviceType() FirmwareBaselineDeviceType {
	switch {
	case strings.HasPrefix(*s.DeviceID, ComputeTrayIDPrefix+"h"):
		return FirmwareBaselineDeviceTypeCompute
	case strings.HasPrefix(*s.DeviceID, NVSwitchTrayIDPrefix):
		return FirmwareBaselineDeviceTypeSwitch
	case strings.HasPrefix(*s.DeviceID, PowerShelfTrayIDPrefix):
		return FirmwareBaselineDeviceTypePowerShelf
	default:
		return ""
	}
}

func (s APIFirmwareBaselineScope) MarshalZerologObject(e *zerolog.Event) {
	switch {
	case s.RackProfileID != nil:
		e.Str("rackProfileId", *s.RackProfileID)
	case s.VendorModel != nil:
		e.Str("vendor", s.VendorModel.Vendor).
			Str("model", s.VendorModel.Model)
	case s.RackID != nil:
		e.Str("rackId", *s.RackID)
	case s.DeviceID != nil:
		e.Str("deviceId", *s.DeviceID)
	}
}

// ToProto converts a validated selector to the corresponding Core scope.
func (s APIFirmwareBaselineScope) ToProto() *corev1.FirmwareBaselineScope {
	scope := &corev1.FirmwareBaselineScope{}
	switch {
	case s.RackProfileID != nil:
		scope.Scope = &corev1.FirmwareBaselineScope_RackProfileId{RackProfileId: &corev1.RackProfileId{Id: *s.RackProfileID}}
	case s.VendorModel != nil:
		scope.Scope = &corev1.FirmwareBaselineScope_VendorModel{VendorModel: &corev1.FirmwareBaselineVendorModel{
			Vendor: s.VendorModel.Vendor,
			Model:  s.VendorModel.Model,
		}}
	case s.RackID != nil:
		scope.Scope = &corev1.FirmwareBaselineScope_RackId{RackId: &corev1.RackId{Id: *s.RackID}}
	case s.DeviceID != nil:
		device := &corev1.DeviceId{}
		switch s.deviceType() {
		case FirmwareBaselineDeviceTypeCompute:
			device.Value = &corev1.DeviceId_MachineId{MachineId: &corev1.MachineId{Id: *s.DeviceID}}
		case FirmwareBaselineDeviceTypeSwitch:
			device.Value = &corev1.DeviceId_SwitchId{SwitchId: &corev1.SwitchId{Id: *s.DeviceID}}
		case FirmwareBaselineDeviceTypePowerShelf:
			device.Value = &corev1.DeviceId_PowerShelfId{PowerShelfId: &corev1.PowerShelfId{Id: *s.DeviceID}}
		}
		scope.Scope = &corev1.FirmwareBaselineScope_DeviceId{DeviceId: device}
	}
	return scope
}

// FromProto replaces the selector, including when the scope is absent.
func (s *APIFirmwareBaselineScope) FromProto(p *corev1.FirmwareBaselineScope) {
	*s = APIFirmwareBaselineScope{}
	switch scope := p.GetScope().(type) {
	case *corev1.FirmwareBaselineScope_RackProfileId:
		s.RackProfileID = new(scope.RackProfileId.GetId())
	case *corev1.FirmwareBaselineScope_VendorModel:
		s.VendorModel = &APIFirmwareBaselineVendorModel{
			Vendor: scope.VendorModel.GetVendor(),
			Model:  scope.VendorModel.GetModel(),
		}
	case *corev1.FirmwareBaselineScope_RackId:
		s.RackID = new(scope.RackId.GetId())
	case *corev1.FirmwareBaselineScope_DeviceId:
		device := scope.DeviceId
		s.DeviceID = new(cmp.Or(device.GetMachineId().GetId(), device.GetSwitchId().GetId(), device.GetPowerShelfId().GetId()))
	}
}

// FirmwareBaselineDeviceType is the kind of device covered by an assignment.
type FirmwareBaselineDeviceType string

const (
	FirmwareBaselineDeviceTypeCompute    FirmwareBaselineDeviceType = "Compute"
	FirmwareBaselineDeviceTypeSwitch     FirmwareBaselineDeviceType = "Switch"
	FirmwareBaselineDeviceTypePowerShelf FirmwareBaselineDeviceType = "PowerShelf"
)

// FromProto maps a Core rack capability to its REST device type.
func (t *FirmwareBaselineDeviceType) FromProto(p corev1.RackCapabilityType) {
	switch p {
	case corev1.RackCapabilityType_RACK_CAPABILITY_TYPE_COMPUTE:
		*t = FirmwareBaselineDeviceTypeCompute
	case corev1.RackCapabilityType_RACK_CAPABILITY_TYPE_SWITCH:
		*t = FirmwareBaselineDeviceTypeSwitch
	case corev1.RackCapabilityType_RACK_CAPABILITY_TYPE_POWER_SHELF:
		*t = FirmwareBaselineDeviceTypePowerShelf
	case corev1.RackCapabilityType_RACK_CAPABILITY_TYPE_UNSPECIFIED:
		*t = ""
	default:
		log.Warn().Str("deviceType", p.String()).Msg("unsupported firmware baseline device type")
		*t = ""
	}
}

// FirmwareBaselineAssignmentChange describes the effect on one device type.
type FirmwareBaselineAssignmentChange string

const (
	FirmwareBaselineAssignmentChangeSet       FirmwareBaselineAssignmentChange = "Set"
	FirmwareBaselineAssignmentChangeReplaced  FirmwareBaselineAssignmentChange = "Replaced"
	FirmwareBaselineAssignmentChangeUnchanged FirmwareBaselineAssignmentChange = "Unchanged"
	// Kept means the manifest omitted a version for this type, so its prior baseline still applies.
	FirmwareBaselineAssignmentChangeKept FirmwareBaselineAssignmentChange = "Kept"
)

// FromProto maps a Core assignment change to its REST value.
func (c *FirmwareBaselineAssignmentChange) FromProto(p corev1.FirmwareBaselineAssignmentChange) {
	switch p {
	case corev1.FirmwareBaselineAssignmentChange_FIRMWARE_BASELINE_ASSIGNMENT_CHANGE_SET:
		*c = FirmwareBaselineAssignmentChangeSet
	case corev1.FirmwareBaselineAssignmentChange_FIRMWARE_BASELINE_ASSIGNMENT_CHANGE_REPLACED:
		*c = FirmwareBaselineAssignmentChangeReplaced
	case corev1.FirmwareBaselineAssignmentChange_FIRMWARE_BASELINE_ASSIGNMENT_CHANGE_UNCHANGED:
		*c = FirmwareBaselineAssignmentChangeUnchanged
	case corev1.FirmwareBaselineAssignmentChange_FIRMWARE_BASELINE_ASSIGNMENT_CHANGE_KEPT:
		*c = FirmwareBaselineAssignmentChangeKept
	case corev1.FirmwareBaselineAssignmentChange_FIRMWARE_BASELINE_ASSIGNMENT_CHANGE_UNSPECIFIED:
		*c = ""
	default:
		log.Warn().Str("change", p.String()).Msg("unsupported firmware baseline assignment change")
		*c = ""
	}
}

// APIFirmwareBaselineAssignmentResult reports the baseline in effect after the request.
type APIFirmwareBaselineAssignmentResult struct {
	DeviceType FirmwareBaselineDeviceType       `json:"deviceType"`
	Change     FirmwareBaselineAssignmentChange `json:"change"`
	BaselineID string                           `json:"baselineId"`
	// PreviousBaselineID is present only for Replaced.
	PreviousBaselineID *string `json:"previousBaselineId"`
}

// FromProto populates one device type's assignment result.
func (r *APIFirmwareBaselineAssignmentResult) FromProto(p *corev1.FirmwareBaselineAssignmentResult) {
	r.DeviceType.FromProto(p.GetDeviceType())
	r.Change.FromProto(p.GetChange())
	r.BaselineID = p.GetBaselineId().GetId()
	r.PreviousBaselineID = nil
	if p.GetPreviousBaselineId() != nil {
		r.PreviousBaselineID = new(p.GetPreviousBaselineId().GetId())
	}
}

// APIFirmwareBaselineAssignment identifies a narrower assignment that takes precedence.
type APIFirmwareBaselineAssignment struct {
	Scope      APIFirmwareBaselineScope   `json:"scope"`
	DeviceType FirmwareBaselineDeviceType `json:"deviceType"`
	BaselineID string                     `json:"baselineId"`
}

// FromProto populates an overriding assignment.
func (a *APIFirmwareBaselineAssignment) FromProto(p *corev1.FirmwareBaselineAssignment) {
	a.Scope.FromProto(p.GetScope())
	a.DeviceType.FromProto(p.GetDeviceType())
	a.BaselineID = p.GetBaselineId().GetId()
}

// APIFirmwareBaselineResponse is the PUT /firmware/baseline response.
type APIFirmwareBaselineResponse struct {
	BaselineID            string                                `json:"baselineId"`
	Assignments           []APIFirmwareBaselineAssignmentResult `json:"assignments"`
	OverridingAssignments []APIFirmwareBaselineAssignment       `json:"overridingAssignments"`
	Warnings              []string                              `json:"warnings"`
}

// FromProto preserves Core's assignment and warning order and emits empty lists as [].
func (resp *APIFirmwareBaselineResponse) FromProto(p *corev1.SetFirmwareBaselineResponse) {
	if p == nil {
		return
	}
	resp.BaselineID = p.GetBaselineId().GetId()
	resp.Assignments = make([]APIFirmwareBaselineAssignmentResult, len(p.GetAssignments()))
	for i, result := range p.GetAssignments() {
		resp.Assignments[i].FromProto(result)
	}
	resp.OverridingAssignments = make([]APIFirmwareBaselineAssignment, len(p.GetOverridingAssignments()))
	for i, assignment := range p.GetOverridingAssignments() {
		resp.OverridingAssignments[i].FromProto(assignment)
	}
	resp.Warnings = append([]string{}, p.GetWarnings()...)
}
