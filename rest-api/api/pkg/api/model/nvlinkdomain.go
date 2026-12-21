// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"fmt"
	"net/url"
	"strconv"
	"strings"
	"time"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"

	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
)

// APIBatchUpdateNVLinkDomainPowerStateRequest is the request body for power
// controlling one or more NVLink Domains.
type APIBatchUpdateNVLinkDomainPowerStateRequest struct {
	SiteID          string   `json:"siteId"`
	NVLinkDomainIDs []string `json:"domainIds"`
	State           string   `json:"state"`
	// RuleID pins every task spawned by this batch to one Operation Rule.
	// See APIUpdatePowerStateRequest.RuleID for semantics.
	RuleID *string `json:"ruleId"`
	// OverrideReadinessCheck applies the readiness bypass to every spawned task.
	// See APIUpdatePowerStateRequest for semantics.
	OverrideReadinessCheck bool `json:"overrideReadinessCheck"`
	// ExecutionMode selects Strict (default) or BestEffort target isolation.
	ExecutionMode *string `json:"executionMode"`
}

// Validate checks the NVLink Domain IDs and power-control fields.
func (r *APIBatchUpdateNVLinkDomainPowerStateRequest) Validate() error {
	r.State = normalizePowerControlState(r.State)
	return validation.ValidateStruct(r,
		validation.Field(&r.ExecutionMode, validation.Required.When(r.ExecutionMode != nil), validation.In(ExecutionModeStrict, ExecutionModeBestEffort)),
		validation.Field(&r.SiteID,
			validation.Required.Error("siteId is required"),
			validationis.UUID.Error(validationErrorInvalidUUID)),
		validation.Field(&r.NVLinkDomainIDs,
			validation.Required.Error("domainIds must contain at least one NVLink Domain ID"),
			validation.By(validateNVLinkDomainIDs)),
		validation.Field(&r.State,
			validation.Required.Error(validationErrorValueRequired),
			validation.In(validPowerControlStatesAny...).Error(
				fmt.Sprintf("must be one of %v", ValidPowerControlStates))),
		validation.Field(&r.RuleID, validationis.UUID.Error(validationErrorInvalidUUID)),
	)
}

// APINVLinkDomainFirmwareUpdateRequest updates firmware on one NVLink Domain. It
// omits tray sub-target selection because an NVLink Domain resolves to its
// member trays.
type APINVLinkDomainFirmwareUpdateRequest struct {
	SiteID string `json:"siteId"`
	// Version is the target firmware version. When nil or empty, the operation
	// uses the default firmware version for each targeted component.
	Version *string `json:"version"`
	// RuleID pins the firmware operation to one Operation Rule.
	// See APIUpdateFirmwareRequest.RuleID for semantics.
	RuleID *string `json:"ruleId"`
	// OverrideReadinessCheck bypasses readiness checks for the operation.
	// See APIUpdateFirmwareRequest for semantics.
	OverrideReadinessCheck bool `json:"overrideReadinessCheck"`
	// ExecutionMode selects Strict (default) or BestEffort target isolation.
	ExecutionMode *string `json:"executionMode"`
	// OverrideVersionCheck overrides firmware version-based checks for the
	// operation. See APIUpdateFirmwareRequest for semantics.
	OverrideVersionCheck bool `json:"overrideVersionCheck"`
}

// Validate checks the firmware-update fields.
func (r *APINVLinkDomainFirmwareUpdateRequest) Validate() error {
	return validation.ValidateStruct(r,
		validation.Field(&r.ExecutionMode, validation.Required.When(r.ExecutionMode != nil), validation.In(ExecutionModeStrict, ExecutionModeBestEffort)),
		validation.Field(&r.SiteID,
			validation.Required.Error("siteId is required"),
			validationis.UUID.Error(validationErrorInvalidUUID)),
		validation.Field(&r.RuleID, validationis.UUID.Error(validationErrorInvalidUUID)),
	)
}

// APIBatchNVLinkDomainFirmwareUpdateRequest is the request body for updating
// firmware on one or more NVLink Domains.
type APIBatchNVLinkDomainFirmwareUpdateRequest struct {
	SiteID          string   `json:"siteId"`
	NVLinkDomainIDs []string `json:"domainIds"`
	// Version is the target firmware version. When nil or empty, the operation
	// uses the default firmware version for each targeted component.
	Version *string `json:"version"`
	// RuleID pins every task spawned by this batch to one Operation Rule.
	// See APIUpdateFirmwareRequest.RuleID for semantics.
	RuleID *string `json:"ruleId"`
	// OverrideReadinessCheck applies the readiness bypass to every spawned task.
	// See APIUpdateFirmwareRequest for semantics.
	OverrideReadinessCheck bool `json:"overrideReadinessCheck"`
	// ExecutionMode selects Strict (default) or BestEffort target isolation.
	ExecutionMode *string `json:"executionMode"`
	// OverrideVersionCheck applies the firmware version-check override to every
	// spawned task. See APIUpdateFirmwareRequest for semantics.
	OverrideVersionCheck bool `json:"overrideVersionCheck"`
}

// Validate checks the NVLink Domain IDs and firmware-update fields.
func (r *APIBatchNVLinkDomainFirmwareUpdateRequest) Validate() error {
	return validation.ValidateStruct(r,
		validation.Field(&r.ExecutionMode, validation.Required.When(r.ExecutionMode != nil), validation.In(ExecutionModeStrict, ExecutionModeBestEffort)),
		validation.Field(&r.SiteID,
			validation.Required.Error("siteId is required"),
			validationis.UUID.Error(validationErrorInvalidUUID)),
		validation.Field(&r.NVLinkDomainIDs,
			validation.Required.Error("domainIds must contain at least one NVLink Domain ID"),
			validation.By(validateNVLinkDomainIDs)),
		validation.Field(&r.RuleID, validationis.UUID.Error(validationErrorInvalidUUID)),
	)
}

func validateNVLinkDomainIDs(value any) error {
	nvLinkDomainIDs := value.([]string)
	errs := validation.Errors{}
	seen := make(map[string]struct{}, len(nvLinkDomainIDs))
	for i, nvLinkDomainID := range nvLinkDomainIDs {
		if strings.TrimSpace(nvLinkDomainID) == "" {
			errs[strconv.Itoa(i)] = validation.NewError(
				"validation_domain_id",
				"NVLink Domain ID must not be blank",
			)
			continue
		}
		if _, exists := seen[nvLinkDomainID]; exists {
			errs[strconv.Itoa(i)] = validation.NewError(
				"validation_duplicate_domain_id",
				fmt.Sprintf("duplicates NVLink Domain ID %s", nvLinkDomainID),
			)
			continue
		}
		seen[nvLinkDomainID] = struct{}{}
	}

	return errs.Filter()
}

// ValidateNVLinkDomainID requires a nonblank NVLink Domain ID.
func ValidateNVLinkDomainID(nvLinkDomainID string) error {
	if strings.TrimSpace(nvLinkDomainID) == "" {
		return fmt.Errorf("NVLink Domain ID must not be blank")
	}

	return nil
}

// NVLinkDomainTargetSpec builds a Flow operation target spec from NVLink Domain IDs.
func NVLinkDomainTargetSpec(nvLinkDomainIDs []string) *flowv1.OperationTargetSpec {
	targets := make([]*flowv1.NVLDomainTarget, 0, len(nvLinkDomainIDs))
	for _, nvLinkDomainID := range nvLinkDomainIDs {
		targets = append(targets, &flowv1.NVLDomainTarget{
			Identifier: &flowv1.NVLDomainTarget_ExternalId{
				ExternalId: nvLinkDomainID,
			},
		})
	}

	return &flowv1.OperationTargetSpec{
		Targets: &flowv1.OperationTargetSpec_NvlDomains{
			NvlDomains: &flowv1.NVLDomainTargets{Targets: targets},
		},
	}
}

// APINVLinkDomainGetRequest selects the Site for a domain read.
type APINVLinkDomainGetRequest struct {
	SiteID string `query:"siteId"`
}

func (r *APINVLinkDomainGetRequest) Validate() error {
	return validation.ValidateStruct(r, validation.Field(&r.SiteID, validation.Required, validationis.UUID))
}

// APINVLinkDomainDeleteRequest selects the Site for a domain deletion.
type APINVLinkDomainDeleteRequest struct {
	SiteID string `query:"siteId"`
}

func (r *APINVLinkDomainDeleteRequest) Validate() error {
	return validation.ValidateStruct(r, validation.Field(&r.SiteID, validation.Required, validationis.UUID))
}

type APINVLinkDomainGetAllRequest struct {
	SiteID     string   `query:"siteId"`
	Name       []string `query:"name"`
	PageNumber string   `query:"pageNumber"`
	PageSize   string   `query:"pageSize"`
	OrderBy    string   `query:"orderBy"`
}

func (r *APINVLinkDomainGetAllRequest) Validate() error {
	return validation.ValidateStruct(r, validation.Field(&r.SiteID, validation.Required, validationis.UUID))
}

func (r *APINVLinkDomainGetAllRequest) ToQueryInfo() *flowv1.StringQueryInfo {
	if len(r.Name) == 0 {
		return nil
	}
	return &flowv1.StringQueryInfo{Patterns: r.Name, UseOr: len(r.Name) > 1}
}

func (r *APINVLinkDomainGetAllRequest) QueryValues() url.Values {
	v := url.Values{"siteId": {r.SiteID}, "pageNumber": {r.PageNumber}, "pageSize": {r.PageSize}, "orderBy": {r.OrderBy}}
	for _, name := range r.Name {
		v.Add("name", name)
	}
	return v
}

// APINVLinkDomain is the NVLink domain response.
type APINVLinkDomain struct {
	ID                  string                   `json:"id"`
	RackGroupID         string                   `json:"rackGroupId"`
	NMXCClusterID       *string                  `json:"nmxcClusterId"`
	Name                string                   `json:"name"`
	Topology            *string                  `json:"topology"`
	OperationStatus     string                   `json:"operationStatus"`
	LifecycleState      *string                  `json:"lifecycleState"`
	LifecycleError      *string                  `json:"lifecycleError"`
	DeletionRequestedAt *time.Time               `json:"deletionRequestedAt"`
	Members             []*APINVLinkDomainMember `json:"members"`
}

// APINVLinkDomainMember is a declared tray position and the tray discovered at it.
type APINVLinkDomainMember struct {
	RackIndex     uint32  `json:"rackIndex"`
	SlotIndex     uint32  `json:"slotIndex"`
	ComponentType string  `json:"componentType"`
	ComponentID   *string `json:"componentId"`
}

// FromProto converts Flow domain inventory into the REST response.
func (d *APINVLinkDomain) FromProto(r *flowv1.NVLinkDomain) {
	if r == nil {
		return
	}
	d.ID = r.GetId()
	d.RackGroupID = r.GetRackGroupId()
	d.NMXCClusterID = r.NmxcClusterId
	d.Name = r.GetName()
	d.Topology = r.Topology
	d.OperationStatus = enumOr(ProtoToAPIPhaseName, r.GetOperationStatus(), "Unknown")
	d.LifecycleState = r.LifecycleState
	d.LifecycleError = r.LifecycleError
	d.DeletionRequestedAt = nil
	if r.GetDeletionRequestedAt() != nil {
		deletionRequestedAt := r.GetDeletionRequestedAt().AsTime()
		d.DeletionRequestedAt = &deletionRequestedAt
	}
	d.Members = make([]*APINVLinkDomainMember, 0, len(r.GetMembers()))
	for _, member := range r.GetMembers() {
		d.Members = append(d.Members, &APINVLinkDomainMember{
			RackIndex:     member.GetRackIndex(),
			SlotIndex:     member.GetSlotIndex(),
			ComponentType: member.GetComponentType(),
			ComponentID:   member.ComponentId,
		})
	}
}

// NewAPINVLinkDomain creates an API domain from Flow domain inventory.
func NewAPINVLinkDomain(r *flowv1.NVLinkDomain) *APINVLinkDomain {
	if r == nil {
		return nil
	}
	d := &APINVLinkDomain{}
	d.FromProto(r)
	return d
}
