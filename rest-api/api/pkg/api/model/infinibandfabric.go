// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"cmp"
	"errors"
	"slices"
	"strconv"
	"strings"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// infiniBandPkeyMax is the largest PKey value. Core decides which PKeys can be
// added to an InfiniBand Fabric, since a Fabric can already hold others.
const infiniBandPkeyMax = 0x7fff

const (
	validationErrorInfiniBandPkeyFormat   = "must be a PKey in `0x` hexadecimal or decimal"
	validationErrorInfiniBandPkeyOrder    = "must not be lower than first"
	validationErrorInfiniBandPkeyOverlap  = "ranges must not overlap"
	validationErrorInfiniBandPkeyRangeMin = "at least one PKey range is required"
)

// APIInfiniBandFabricGetAllRequest lists the InfiniBand Fabrics on a Site. The
// json names key validation errors by the wire parameter name.
type APIInfiniBandFabricGetAllRequest struct {
	SiteID string `json:"siteId" query:"siteId"`
}

// APIInfiniBandFabricGetRequest retrieves one InfiniBand Fabric on a Site.
type APIInfiniBandFabricGetRequest struct {
	SiteID string `json:"siteId" query:"siteId"`
	ID     string `json:"-"`
}

// APIInfiniBandFabricUpdateRequest updates the PKey ranges of an InfiniBand
// Fabric on a Site. The ID comes from the path.
type APIInfiniBandFabricUpdateRequest struct {
	ID     string `json:"-"`
	SiteID string `json:"siteId"`
	// PkeyRanges is the complete list of ranges for the Fabric, not a delta.
	PkeyRanges APIInfiniBandFabricPkeyRangeUpdateRequests `json:"pkeyRanges"`
}

// APIInfiniBandFabricPkeyRangeUpdateRequests carries the PKey ranges of an
// update with the rules that span ranges.
type APIInfiniBandFabricPkeyRangeUpdateRequests []APIInfiniBandFabricPkeyRangeUpdateRequest

// APIInfiniBandFabricPkeyRangeUpdateRequest is one PKey range of an update.
type APIInfiniBandFabricPkeyRangeUpdateRequest struct {
	// First is the first PKey of the range, in `0x` hexadecimal or decimal.
	First string `json:"first"`
	// Last is the last PKey of the range. The range includes it.
	Last string `json:"last"`
	// AutoAssign defaults to true when omitted.
	AutoAssign *bool `json:"autoAssign"`
}

// APIInfiniBandFabric is an InfiniBand Fabric on a Site with the PKeys NICo
// can assign on it.
type APIInfiniBandFabric struct {
	ID     string `json:"id"`
	SiteID string `json:"siteId"`
	// PkeyRanges are ascending and don't overlap.
	PkeyRanges []APIInfiniBandFabricPkeyRange `json:"pkeyRanges"`
	PkeyStats  APIInfiniBandFabricPkeyStats   `json:"pkeyStats"`
}

// APIInfiniBandFabricPkeyRange is a run of consecutive PKeys with the same
// assignment mode.
type APIInfiniBandFabricPkeyRange struct {
	First      string `json:"first"`
	Last       string `json:"last"`
	AutoAssign bool   `json:"autoAssign"`
}

// APIInfiniBandFabricPkeyStats counts the PKeys of an InfiniBand Fabric.
type APIInfiniBandFabricPkeyStats struct {
	// Size is the number of PKeys in the ranges.
	Size int `json:"size"`
	Used int `json:"used"`
	Free int `json:"free"`
	// AutoAssignUsed and AutoAssignFree count only the PKeys NICo can pick
	// for a Partition that requests none.
	AutoAssignUsed int `json:"autoAssignUsed"`
	AutoAssignFree int `json:"autoAssignFree"`
}

// Validate checks an InfiniBand Fabric list request.
func (r *APIInfiniBandFabricGetAllRequest) Validate() error {
	return validation.ValidateStruct(r,
		validation.Field(&r.SiteID, validation.Required.Error(validationErrorValueRequired), validationis.UUID.Error(validationErrorInvalidUUID)),
	)
}

// Validate checks an InfiniBand Fabric get request. Core owns the Fabric IDs.
func (r *APIInfiniBandFabricGetRequest) Validate() error {
	return validation.ValidateStruct(r,
		validation.Field(&r.SiteID, validation.Required.Error(validationErrorValueRequired), validationis.UUID.Error(validationErrorInvalidUUID)),
		validation.Field(&r.ID, validation.Required.Error(validationErrorValueRequired)),
	)
}

// Validate checks an InfiniBand Fabric update request. Core decides whether
// the list still includes every PKey the Fabric already has.
func (r *APIInfiniBandFabricUpdateRequest) Validate() error {
	return validation.ValidateStruct(r,
		validation.Field(&r.ID, validation.Required.Error(validationErrorValueRequired)),
		validation.Field(&r.SiteID, validation.Required.Error(validationErrorValueRequired), validationis.UUID.Error(validationErrorInvalidUUID)),
		validation.Field(&r.PkeyRanges, validation.Required.Error(validationErrorInfiniBandPkeyRangeMin)),
	)
}

// Validate checks each range, then rejects ranges that share a PKey.
func (rs APIInfiniBandFabricPkeyRangeUpdateRequests) Validate() error {
	err := validation.Validate([]APIInfiniBandFabricPkeyRangeUpdateRequest(rs), validation.Each())
	if err != nil {
		return err
	}

	// Every bound parsed above, so the errors can be dropped here.
	type bounds struct{ first, last uint16 }
	sorted := make([]bounds, 0, len(rs))
	for _, r := range rs {
		first, _ := parseInfiniBandPkey(r.First)
		last, _ := parseInfiniBandPkey(r.Last)
		sorted = append(sorted, bounds{first: first, last: last})
	}
	slices.SortFunc(sorted, func(a, b bounds) int {
		return cmp.Compare(a.first, b.first)
	})
	// sorted[i] is the range before current, since the loop starts at index 1.
	for i, current := range sorted[1:] {
		if current.first <= sorted[i].last {
			return errors.New(validationErrorInfiniBandPkeyOverlap)
		}
	}
	return nil
}

// Validate checks that both bounds are PKeys and that `last` is not below `first`.
func (r APIInfiniBandFabricPkeyRangeUpdateRequest) Validate() error {
	return validation.ValidateStruct(&r,
		validation.Field(&r.First, validation.Required.Error(validationErrorValueRequired), validation.By(validateInfiniBandPkey)),
		validation.Field(&r.Last, validation.Required.Error(validationErrorValueRequired), validation.By(validateInfiniBandPkey), validation.By(r.validateLast)),
	)
}

// validateLast rejects a range that ends before it starts. A bound that is
// not a PKey is reported by validateInfiniBandPkey instead.
func (r APIInfiniBandFabricPkeyRangeUpdateRequest) validateLast(_ interface{}) error {
	first, err := parseInfiniBandPkey(r.First)
	if err != nil {
		return nil
	}
	last, err := parseInfiniBandPkey(r.Last)
	if err != nil {
		return nil
	}
	if last < first {
		return errors.New(validationErrorInfiniBandPkeyOrder)
	}
	return nil
}

// validateInfiniBandPkey checks that a string is a PKey.
func validateInfiniBandPkey(value interface{}) error {
	text, ok := value.(string)
	if !ok {
		return errors.New(validationErrorInfiniBandPkeyFormat)
	}
	_, err := parseInfiniBandPkey(text)
	return err
}

// parseInfiniBandPkey reads a PKey in `0x` hexadecimal or decimal.
func parseInfiniBandPkey(value string) (uint16, error) {
	digits := strings.ToLower(value)
	base := 10
	if strings.HasPrefix(digits, "0x") {
		digits = digits[2:]
		base = 16
	}
	pkey, err := strconv.ParseUint(digits, base, 16)
	if err != nil || pkey > infiniBandPkeyMax {
		return 0, errors.New(validationErrorInfiniBandPkeyFormat)
	}
	return uint16(pkey), nil
}

// ToProto converts a validated InfiniBand Fabric get request to a Core lookup by ID.
func (r *APIInfiniBandFabricGetRequest) ToProto() *corev1.IBFabricsByIdsRequest {
	return &corev1.IBFabricsByIdsRequest{IbFabricIds: []string{r.ID}}
}

// ToProto converts a validated InfiniBand Fabric update request to its Core
// message. A range that leaves out `autoAssign` is sent as auto-assignable.
func (r *APIInfiniBandFabricUpdateRequest) ToProto() *corev1.IBFabricUpdateRequest {
	ranges := make([]*corev1.IBFabricPkeyRange, 0, len(r.PkeyRanges))
	for _, pkeyRange := range r.PkeyRanges {
		ranges = append(ranges, &corev1.IBFabricPkeyRange{
			First:      pkeyRange.First,
			Last:       pkeyRange.Last,
			AutoAssign: pkeyRange.AutoAssign == nil || *pkeyRange.AutoAssign,
		})
	}
	return &corev1.IBFabricUpdateRequest{
		Id:     r.ID,
		Config: &corev1.IBFabricConfig{PkeyRanges: ranges},
	}
}

// NewAPIInfiniBandFabric creates an API model from a Core InfiniBand Fabric on
// the given Site.
func NewAPIInfiniBandFabric(fabric *corev1.IBFabric, siteID string) *APIInfiniBandFabric {
	if fabric == nil {
		return nil
	}
	resp := &APIInfiniBandFabric{}
	resp.FromProto(fabric)
	resp.SiteID = siteID
	return resp
}

// FromProto converts one Core InfiniBand Fabric. Core does not know the Site
// ID; the caller sets it.
func (r *APIInfiniBandFabric) FromProto(fabric *corev1.IBFabric) {
	if fabric == nil {
		return
	}
	pkeyRanges := fabric.GetConfig().GetPkeyRanges()
	stats := fabric.GetStatus().GetPkeyStats()
	*r = APIInfiniBandFabric{
		ID:         fabric.GetId(),
		PkeyRanges: make([]APIInfiniBandFabricPkeyRange, 0, len(pkeyRanges)),
		PkeyStats: APIInfiniBandFabricPkeyStats{
			Size:           int(stats.GetUsed() + stats.GetFree()),
			Used:           int(stats.GetUsed()),
			Free:           int(stats.GetFree()),
			AutoAssignUsed: int(stats.GetAutoAssignUsed()),
			AutoAssignFree: int(stats.GetAutoAssignFree()),
		},
	}
	for _, pkeyRange := range pkeyRanges {
		r.PkeyRanges = append(r.PkeyRanges, APIInfiniBandFabricPkeyRange{
			First:      pkeyRange.GetFirst(),
			Last:       pkeyRange.GetLast(),
			AutoAssign: pkeyRange.GetAutoAssign(),
		})
	}
}
