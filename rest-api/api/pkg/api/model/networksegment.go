// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"
	"github.com/rs/zerolog/log"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// APINetworkSegmentType names the type of a network segment.
type APINetworkSegmentType string

// Supported APINetworkSegmentType values.
const (
	APINetworkSegmentTypeTenant     APINetworkSegmentType = "Tenant"
	APINetworkSegmentTypeAdmin      APINetworkSegmentType = "Admin"
	APINetworkSegmentTypeUnderlay   APINetworkSegmentType = "Underlay"
	APINetworkSegmentTypeHostInband APINetworkSegmentType = "HostInband"
	// APINetworkSegmentTypeUnknown is response-only; it is not a valid filter.
	APINetworkSegmentTypeUnknown APINetworkSegmentType = "Unknown"
)

// ToProto maps a validated type to its Core enum.
func (t APINetworkSegmentType) ToProto() corev1.NetworkSegmentType {
	switch t {
	case APINetworkSegmentTypeTenant:
		return corev1.NetworkSegmentType_TENANT
	case APINetworkSegmentTypeAdmin:
		return corev1.NetworkSegmentType_ADMIN
	case APINetworkSegmentTypeUnderlay:
		return corev1.NetworkSegmentType_UNDERLAY
	case APINetworkSegmentTypeHostInband:
		return corev1.NetworkSegmentType_HOST_INBAND
	default:
		return corev1.NetworkSegmentType(-1)
	}
}

// FromProto maps Core's type, reporting values this build does not know as Unknown.
func (t *APINetworkSegmentType) FromProto(p corev1.NetworkSegmentType) {
	switch p {
	case corev1.NetworkSegmentType_TENANT:
		*t = APINetworkSegmentTypeTenant
	case corev1.NetworkSegmentType_ADMIN:
		*t = APINetworkSegmentTypeAdmin
	case corev1.NetworkSegmentType_UNDERLAY:
		*t = APINetworkSegmentTypeUnderlay
	case corev1.NetworkSegmentType_HOST_INBAND:
		*t = APINetworkSegmentTypeHostInband
	default:
		log.Warn().Str("NetworkSegmentType", p.String()).Msg("unsupported NetworkSegmentType received from Core")
		*t = APINetworkSegmentTypeUnknown
	}
}

// APINetworkSegmentStatus names the tenant-facing state of a network segment.
type APINetworkSegmentStatus string

// Supported APINetworkSegmentStatus values.
const (
	APINetworkSegmentStatusProvisioning       APINetworkSegmentStatus = "Provisioning"
	APINetworkSegmentStatusReady              APINetworkSegmentStatus = "Ready"
	APINetworkSegmentStatusConfiguring        APINetworkSegmentStatus = "Configuring"
	APINetworkSegmentStatusTerminating        APINetworkSegmentStatus = "Terminating"
	APINetworkSegmentStatusTerminated         APINetworkSegmentStatus = "Terminated"
	APINetworkSegmentStatusFailed             APINetworkSegmentStatus = "Failed"
	APINetworkSegmentStatusDpuReprovisioning  APINetworkSegmentStatus = "DpuReprovisioning"
	APINetworkSegmentStatusHostReprovisioning APINetworkSegmentStatus = "HostReprovisioning"
	APINetworkSegmentStatusUpdating           APINetworkSegmentStatus = "Updating"
	APINetworkSegmentStatusInvalid            APINetworkSegmentStatus = "Invalid"
	APINetworkSegmentStatusRepairing          APINetworkSegmentStatus = "Repairing"
	APINetworkSegmentStatusUnknown            APINetworkSegmentStatus = "Unknown"
)

// FromProto maps Core's tenant state, reporting values this build does not know as Unknown.
func (s *APINetworkSegmentStatus) FromProto(p corev1.TenantState) {
	switch p {
	case corev1.TenantState_PROVISIONING:
		*s = APINetworkSegmentStatusProvisioning
	case corev1.TenantState_READY:
		*s = APINetworkSegmentStatusReady
	case corev1.TenantState_CONFIGURING:
		*s = APINetworkSegmentStatusConfiguring
	case corev1.TenantState_TERMINATING:
		*s = APINetworkSegmentStatusTerminating
	case corev1.TenantState_TERMINATED:
		*s = APINetworkSegmentStatusTerminated
	case corev1.TenantState_FAILED:
		*s = APINetworkSegmentStatusFailed
	case corev1.TenantState_DPU_REPROVISIONING:
		*s = APINetworkSegmentStatusDpuReprovisioning
	case corev1.TenantState_HOST_REPROVISIONING:
		*s = APINetworkSegmentStatusHostReprovisioning
	case corev1.TenantState_UPDATING:
		*s = APINetworkSegmentStatusUpdating
	case corev1.TenantState_INVALID:
		*s = APINetworkSegmentStatusInvalid
	case corev1.TenantState_REPAIRING:
		*s = APINetworkSegmentStatusRepairing
	default:
		log.Warn().Str("TenantState", p.String()).Msg("unsupported Network Segment state received from Core")
		*s = APINetworkSegmentStatusUnknown
	}
}

// APINetworkSegmentGetAllRequest binds query parameters for GET /network-segment.
// Pagination is bound separately via pagination.PageRequest.
type APINetworkSegmentGetAllRequest struct {
	SiteID string                 `query:"siteId"`
	Type   *APINetworkSegmentType `query:"type"`
}

// Validate checks the list query shape.
func (r *APINetworkSegmentGetAllRequest) Validate() error {
	return validation.ValidateStruct(r,
		validation.Field(&r.SiteID,
			validation.Required.Error(validationErrorValueRequired),
			validationis.UUID.Error(validationErrorInvalidUUID),
		),
		validation.Field(&r.Type,
			validation.NilOrNotEmpty,
			validation.In(
				APINetworkSegmentTypeTenant,
				APINetworkSegmentTypeAdmin,
				APINetworkSegmentTypeUnderlay,
				APINetworkSegmentTypeHostInband,
			),
		),
	)
}

// APINetworkSegment is a network segment of a Site.
type APINetworkSegment struct {
	ID       string                `json:"id"`
	Name     string                `json:"name"`
	Type     APINetworkSegmentType `json:"type"`
	Prefixes []string              `json:"prefixes"`
	// VpcID is null when the segment is not bound to a VPC.
	VpcID  *string                 `json:"vpcId"`
	Status APINetworkSegmentStatus `json:"status"`
}

// NewAPINetworkSegment returns the REST model for a Core network segment, or nil for nil input.
func NewAPINetworkSegment(segment *corev1.NetworkSegment) *APINetworkSegment {
	if segment == nil {
		return nil
	}

	apiSegment := &APINetworkSegment{}
	apiSegment.FromProto(segment)
	return apiSegment
}

// FromProto fills the segment from Core. A nil segment is a no-op.
func (ns *APINetworkSegment) FromProto(segment *corev1.NetworkSegment) {
	if segment == nil {
		return
	}

	ns.ID = segment.GetId().GetValue()
	ns.Name = segment.GetMetadata().GetName()
	ns.Type.FromProto(segment.GetConfig().GetSegmentType())
	ns.Status.FromProto(segment.GetStatus().GetTenantState())

	ns.Prefixes = make([]string, 0, len(segment.GetConfig().GetPrefixes()))
	for _, prefix := range segment.GetConfig().GetPrefixes() {
		ns.Prefixes = append(ns.Prefixes, prefix.GetPrefix())
	}

	// Core omits vpc_id for an unbound segment.
	ns.VpcID = nil
	vpcID := segment.GetConfig().GetVpcId().GetValue()
	if vpcID != "" {
		ns.VpcID = &vpcID
	}
}
