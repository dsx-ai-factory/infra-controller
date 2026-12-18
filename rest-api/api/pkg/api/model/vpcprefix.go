// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"errors"
	"fmt"
	"net/netip"
	"time"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model/util"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/vpcprefix"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	ipam "github.com/NVIDIA/infra-controller/rest-api/ipam"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	// VpcPrefixAttachmentL3 is the default per-interface FNN linknet attachment.
	VpcPrefixAttachmentL3 = "L3"
	// VpcPrefixAttachmentL2 is shared stretchable VLAN/L2VNI attachment.
	VpcPrefixAttachmentL2 = "L2"

	validationErrorIPBlockIDRequired    = "IPBlockID is required in request"
	validationErrorVpcPrefixAttachment  = "attachment must be L2 or L3"
	validationErrorVpcPrefixL2PrefixLen = "attachment=L2 rejects IPv4 prefix lengths of 31 or greater and IPv6 prefix lengths of 127 or greater"
)

// APIVpcPrefixCreateRequest is the data structure to capture user request to create a new VpcPrefix
type APIVpcPrefixCreateRequest struct {
	// Name is the name of the VpcPrefix
	Name string `json:"name"`
	// Labels is a set of user-defined key-value pairs
	Labels map[string]string `json:"labels"`
	// VpcID is the ID of the vpc containing the VpcPrefix
	VpcID string `json:"vpcId"`
	// IPBlockID is the derived ipBlockId for the tenant from an allocation
	IPBlockID *string `json:"ipBlockId"`
	// Prefix is the exact CIDR to reserve from the IP Block
	Prefix *string `json:"prefix"`
	// PrefixLength is the length of the prefix
	PrefixLength *int `json:"prefixLength"`
	// Attachment is L3 (default) or L2; omit means L3.
	Attachment *string `json:"attachment"`
}

// GetPrefixLength returns the requested prefix length from either allocation
// selector. Callers must run Validate first.
func (vpcr *APIVpcPrefixCreateRequest) GetPrefixLength() (int, error) {
	if vpcr.PrefixLength != nil {
		return *vpcr.PrefixLength, nil
	}
	if vpcr.Prefix == nil {
		return 0, errors.New("exactly one of `prefix` or `prefixLength` must be specified")
	}

	prefix, err := netip.ParsePrefix(*vpcr.Prefix)
	if err != nil {
		return 0, fmt.Errorf("prefix %q must be a valid CIDR", *vpcr.Prefix)
	}
	return prefix.Bits(), nil
}

// ValidatePrefixLength checks the effective prefix length against the maximum
// resolved from the IP Block family and VPC address mode. Callers run Validate
// first because those values are not part of the request body.
// isIPv4 is the resolved IP Block address family (true for IPv4, false for IPv6).
func (vpcr *APIVpcPrefixCreateRequest) ValidatePrefixLength(maxPrefixLength int, isIPv4 bool) error {
	prefixLength, err := vpcr.GetPrefixLength()
	if err != nil {
		return validation.Errors{
			validationCommonErrorField: err,
		}
	}
	if prefixLength > maxPrefixLength {
		field := "prefixLength"
		message := fmt.Sprintf("prefixLength must be at most %d for this IP Block and VPC", maxPrefixLength)
		if vpcr.Prefix != nil {
			field = "prefix"
			message = fmt.Sprintf("prefix %q must have a prefix length of at most %d for this IP Block and VPC", *vpcr.Prefix, maxPrefixLength)
		}
		return validation.Errors{
			field: errors.New(message),
		}
	}

	if vpcr.ResolvedAttachment() == VpcPrefixAttachmentL2 {
		if (isIPv4 && prefixLength >= 31) || (!isIPv4 && prefixLength >= 127) {
			field := "prefixLength"
			if vpcr.Prefix != nil {
				field = "prefix"
			}
			return validation.Errors{
				field: errors.New(validationErrorVpcPrefixL2PrefixLen),
			}
		}
	}

	return nil
}

func (vpcr *APIVpcPrefixCreateRequest) validatePrefix() error {
	if (vpcr.Prefix == nil) == (vpcr.PrefixLength == nil) {
		return validation.Errors{
			validationCommonErrorField: errors.New("exactly one of `prefix` or `prefixLength` must be specified"),
		}
	}

	if vpcr.PrefixLength != nil {
		return validation.ValidateStruct(vpcr,
			validation.Field(&vpcr.PrefixLength,
				validation.Required.Error(validationErrorValueRequired),
				validation.Min(vpcprefix.PrefixLengthMinimum).Error(fmt.Sprintf("prefixLength must be at least %d", vpcprefix.PrefixLengthMinimum)),
				validation.Max(vpcprefix.PrefixLengthMaximum).Error(fmt.Sprintf("prefixLength must be at most %d", vpcprefix.PrefixLengthMaximum))),
		)
	}

	inputPrefix := *vpcr.Prefix
	prefix, err := netip.ParsePrefix(inputPrefix)
	if err != nil {
		return validation.Errors{
			"prefix": fmt.Errorf("prefix %q must be a valid CIDR", inputPrefix),
		}
	}
	if prefix.Addr().Is4In6() {
		return validation.Errors{
			"prefix": fmt.Errorf("prefix %q must not use an IPv4-mapped IPv6 address", inputPrefix),
		}
	}
	if prefix != prefix.Masked() {
		return validation.Errors{
			"prefix": fmt.Errorf("prefix %q must be network-aligned", inputPrefix),
		}
	}
	if prefix.Bits() < vpcprefix.PrefixLengthMinimum || prefix.Bits() > vpcprefix.PrefixLengthMaximum {
		return validation.Errors{
			"prefix": fmt.Errorf(
				"prefix %q has prefix length %d; must be between %d and %d",
				inputPrefix,
				prefix.Bits(),
				vpcprefix.PrefixLengthMinimum,
				vpcprefix.PrefixLengthMaximum,
			),
		}
	}

	canonicalPrefix := prefix.String()
	vpcr.Prefix = &canonicalPrefix
	return nil
}

// Validate ensure the values passed in request are acceptable
func (vpcr *APIVpcPrefixCreateRequest) Validate() error {
	err := validation.ValidateStruct(vpcr,
		validation.Field(&vpcr.Name,
			validation.Required.Error(validationErrorStringLength),
			validation.Length(2, 256).Error(validationErrorStringLength)),
		validation.Field(&vpcr.VpcID,
			validation.Required.Error(validationErrorValueRequired),
			validationis.UUID.Error(validationErrorInvalidUUID)),
		validation.Field(&vpcr.IPBlockID,
			validation.Required.Error(validationErrorIPBlockIDRequired),
			validation.When(vpcr.IPBlockID != nil, validationis.UUID.Error(validationErrorInvalidUUID))),
	)

	if err != nil {
		return err
	}

	err = util.ValidateLabels(vpcr.Labels)
	if err != nil {
		return err
	}

	attachment := vpcr.ResolvedAttachment()
	if attachment != VpcPrefixAttachmentL3 && attachment != VpcPrefixAttachmentL2 {
		return validation.Errors{
			"attachment": errors.New(validationErrorVpcPrefixAttachment),
		}
	}

	err = vpcr.validatePrefix()
	if err != nil {
		return err
	}

	if attachment == VpcPrefixAttachmentL2 {
		if err := vpcr.validateL2PrefixLength(); err != nil {
			return err
		}
	}

	return nil
}

// validateL2PrefixLength rejects link-sized L2 allocations. When only
// prefixLength is supplied, family is unknown until the IP Block is resolved,
// so only lengths that are invalid for every family (>= 127) are rejected
// here; IPv4 /31 is rejected when an explicit IPv4 prefix is present or later
// in ValidatePrefixLength once the block family is known.
func (vpcr *APIVpcPrefixCreateRequest) validateL2PrefixLength() error {
	if vpcr.Prefix != nil {
		prefix, err := netip.ParsePrefix(*vpcr.Prefix)
		if err != nil {
			return validation.Errors{
				"prefix": fmt.Errorf("prefix %q must be a valid CIDR", *vpcr.Prefix),
			}
		}
		bits := prefix.Bits()
		if prefix.Addr().Is4() && bits >= 31 {
			return validation.Errors{
				"prefix": errors.New(validationErrorVpcPrefixL2PrefixLen),
			}
		}
		if prefix.Addr().Is6() && bits >= 127 {
			return validation.Errors{
				"prefix": errors.New(validationErrorVpcPrefixL2PrefixLen),
			}
		}
		return nil
	}

	prefixLength, err := vpcr.GetPrefixLength()
	if err != nil {
		return validation.Errors{
			validationCommonErrorField: err,
		}
	}
	if prefixLength >= 127 {
		return validation.Errors{
			"prefixLength": errors.New(validationErrorVpcPrefixL2PrefixLen),
		}
	}
	return nil
}

// ResolvedAttachment returns the effective attachment mode (default L3).
func (vpcr *APIVpcPrefixCreateRequest) ResolvedAttachment() string {
	if vpcr.Attachment == nil || *vpcr.Attachment == "" {
		return VpcPrefixAttachmentL3
	}
	return *vpcr.Attachment
}

// ToProto builds the workflow request that asks a Site to create a new
// VpcPrefix for this API request. `vp` is the just-persisted DB record;
// its `ToProto(vpc)` is the source of the canonical wire fields
// (Id, VpcId, Config.Prefix, Metadata.Name, Metadata.Labels). The parent
// `vpc` is needed to translate to the Site-facing VPC ID (`Vpc.GetSiteID`).
//
// The method trusts that the request has already passed `Validate` and
// `ValidatePrefixLength`; the handler supplies the resolved IP Block family
// and VPC SLAAC setting before reaching this conversion.
//
// Precondition: `vpc` must be non-nil; a nil `vpc` produces a
// `VpcPrefixCreationRequest` with an unset `VpcId`, which the Site
// agent will reject. The current handler always provides a hydrated
// parent VPC.
func (vpcr *APIVpcPrefixCreateRequest) ToProto(vp *cdbm.VpcPrefix, vpc *cdbm.Vpc) *corev1.VpcPrefixCreationRequest {
	vpProto := vp.ToProto(vpc)
	req := &corev1.VpcPrefixCreationRequest{
		Id:       vpProto.Id,
		VpcId:    vpProto.VpcId,
		Config:   vpProto.Config,
		Metadata: vpProto.Metadata,
	}
	switch vp.Attachment {
	case VpcPrefixAttachmentL2:
		req.Attachment = corev1.VpcPrefixAttachment_VPC_PREFIX_ATTACHMENT_L2
	default:
		req.Attachment = corev1.VpcPrefixAttachment_VPC_PREFIX_ATTACHMENT_L3
	}
	return req
}

// APIVpcPrefixUpdateRequest is the data structure to capture user request to update a VpcPrefix
type APIVpcPrefixUpdateRequest struct {
	// Name is the name of the VpcPrefix
	Name *string `json:"name"`
	// Labels replaces the VpcPrefix's user-defined key-value pairs when supplied
	Labels map[string]string `json:"labels"`
	// IPBlockID is the derived ipBlockId for the tenant from an allocation
	IPBlockID *string `json:"ipBlockId"`
	// Prefix is the immutable CIDR allocated to the VpcPrefix
	Prefix *string `json:"prefix"`
	// PrefixLength is the length of the prefix
	PrefixLength *int `json:"prefixLength"`
}

// Validate ensure the values passed in request are acceptable
func (vpur *APIVpcPrefixUpdateRequest) Validate() error {
	err := validation.ValidateStruct(vpur,
		validation.Field(&vpur.Name,
			// length validation rule accepts empty string as valid, hence, required is needed
			validation.When(vpur.Name != nil, validation.Required.Error(validationErrorStringLength)),
			validation.When(vpur.Name != nil, validation.Length(2, 256).Error(validationErrorStringLength))),
	)

	if vpur.IPBlockID != nil || vpur.PrefixLength != nil {
		return validation.Errors{
			"prefixLength": errors.New("prefix length modification is not supported at this time"),
		}
	}
	if vpur.Prefix != nil {
		return validation.Errors{
			"prefix": errors.New("prefix modification is not supported"),
		}
	}

	if err != nil {
		return err
	}

	return util.ValidateLabels(vpur.Labels)
}

// ToProto builds the workflow request that pushes this Update's
// merged-into-DB state to a Site. The persisted `vp` is the source of
// the wire fields because the handler has already merged the request's
// (sparse) update fields into the entity by the time this is called;
// sending the post-merge state matches the pre-existing handler
// behaviour. `Metadata.Name` and `Metadata.Labels` flow over; `Prefix`
// is immutable for VpcPrefix and rejected by Validate.
func (vpur *APIVpcPrefixUpdateRequest) ToProto(vp *cdbm.VpcPrefix) *corev1.VpcPrefixUpdateRequest {
	vpProto := vp.ToProto(nil)
	return &corev1.VpcPrefixUpdateRequest{
		Id:       vpProto.Id,
		Metadata: vpProto.Metadata,
	}
}

// APIVpcPrefix is the data structure to capture API representation of a VpcPrefix
type APIVpcPrefix struct {
	// ID is the unique UUID v4 identifier for the VpcPrefix
	ID string `json:"id"`
	// Name is the name of the VpcPrefix
	Name string `json:"name"`
	// Labels is the set of user-defined key-value pairs
	Labels APILabels `json:"labels"`
	// SiteID is the ID of the Site containing the VpcPrefix
	SiteID string `json:"siteId"`
	// Site is the summary of the Site
	Site *APISiteSummary `json:"site,omitempty"`
	// VpcID is the ID of the Vpc containing the VpcPrefix
	VpcID string `json:"vpcId"`
	// Vpc is the summary of the VPC
	Vpc *APIVpcSummary `json:"vpc,omitempty"`
	// IPBlockID is the derived IPBlockId for the tenant from an allocation
	IPBlockID *string `json:"ipBlockId"`
	// IPBlock is the summary of the IPBlock
	IPBlock *APIIPBlockSummary `json:"ipBlock,omitempty"`
	// Prefix includes both IP address and the length of the network, for example: 192.168.1.0/24
	Prefix *string `json:"prefix"`
	// PrefixLength is the length of the network prefix
	PrefixLength int `json:"prefixLength"`
	// Attachment is L3 or L2 (always present).
	Attachment string `json:"attachment"`
	// Status is the status of the VpcPrefix
	Status string `json:"status"`
	// StatusHistory is the history of statuses for the VpcPrefix
	StatusHistory []APIStatusDetail `json:"statusHistory"`
	// UsageStats reports IPv4 usage from VpcPrefixDAO.GetPrefixUsage (in-memory IPAM over /31s from interface IPs) when requested via includeUsageStats
	UsageStats *APIIPBlockUsageStats `json:"usageStats,omitempty"`
	// CreatedAt indicates the ISO datetime string for when the entity was created
	Created time.Time `json:"created"`
	// UpdatedAt indicates the ISO datetime string for when the entity was last updated
	Updated time.Time `json:"updated"`
}

// NewAPIVpcPrefix accepts a DB layer objects and returns an API layer object
func NewAPIVpcPrefix(dbvp *cdbm.VpcPrefix, dbsds []cdbm.StatusDetail, dbpu *ipam.Usage) *APIVpcPrefix {
	attachment := dbvp.Attachment
	if attachment == "" {
		attachment = VpcPrefixAttachmentL3
	}
	apiVpcPrefix := APIVpcPrefix{
		ID:           dbvp.ID.String(),
		Name:         dbvp.Name,
		Labels:       APILabels(dbvp.Labels),
		SiteID:       dbvp.SiteID.String(),
		VpcID:        dbvp.VpcID.String(),
		IPBlockID:    util.GetUUIDPtrToStrPtr(dbvp.IPBlockID),
		Prefix:       &dbvp.Prefix,
		PrefixLength: dbvp.PrefixLength,
		Attachment:   attachment,
		Status:       dbvp.Status,
		Created:      dbvp.Created,
		Updated:      dbvp.Updated,
	}

	if dbpu != nil {
		apiVpcPrefix.UsageStats = &APIIPBlockUsageStats{
			AvailableIPs:              dbpu.AvailableIPs,
			AcquiredIPs:               dbpu.AcquiredIPs,
			AvailablePrefixes:         append([]string{}, dbpu.AvailablePrefixes...),
			AcquiredPrefixes:          dbpu.AcquiredPrefixes,
			AvailableSmallestPrefixes: dbpu.AvailableSmallestPrefixes,
		}
	}

	apiVpcPrefix.StatusHistory = []APIStatusDetail{}
	for _, dbsd := range dbsds {
		apiVpcPrefix.StatusHistory = append(apiVpcPrefix.StatusHistory, NewAPIStatusDetail(dbsd))
	}

	if dbvp.Site != nil {
		apiVpcPrefix.Site = NewAPISiteSummary(dbvp.Site)
	}

	if dbvp.Vpc != nil {
		apiVpcPrefix.Vpc = NewAPIVpcSummary(dbvp.Vpc)
	}

	if dbvp.IPBlock != nil {
		apiVpcPrefix.IPBlock = NewAPIIPBlockSummary(dbvp.IPBlock)
	}

	return &apiVpcPrefix
}

// APIVpcPrefixSummary is the data structure to capture API summary of a VpcPrefix
type APIVpcPrefixSummary struct {
	// ID is the unique UUID v4 identifier for the VpcPrefix
	ID string `json:"id"`
	// Name of the VpcPrefix, only lowercase characters, digits, hyphens and cannot begin/end with hyphen
	Name string `json:"name"`
	// Prefix is the prefix of the network in CIDR notation
	Prefix *string `json:"prefix"`
	// PrefixLength is the length of the network prefix of this VpcPrefix
	PrefixLength int `json:"prefixLength"`
}

// NewAPIVpcPrefixSummary accepts a DB layer VpcPrefix object returns an API layer object
func NewAPIVpcPrefixSummary(dbvp *cdbm.VpcPrefix) *APIVpcPrefixSummary {
	apiVpcPrefixSummary := APIVpcPrefixSummary{
		ID:           dbvp.ID.String(),
		Name:         dbvp.Name,
		Prefix:       &dbvp.Prefix,
		PrefixLength: dbvp.PrefixLength,
	}
	return &apiVpcPrefixSummary
}
