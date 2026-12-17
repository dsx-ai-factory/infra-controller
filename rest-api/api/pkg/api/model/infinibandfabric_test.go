// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"testing"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	testInfiniBandFabricSiteID = "00000000-0000-0000-0000-000000000001"
	testInfiniBandFabricID     = "default"
)

func TestAPIInfiniBandFabricGetAllRequest_Validate(t *testing.T) {
	tests := []struct {
		name    string
		req     APIInfiniBandFabricGetAllRequest
		wantErr string
	}{
		{name: "Site set", req: APIInfiniBandFabricGetAllRequest{SiteID: testInfiniBandFabricSiteID}},
		{name: "missing Site", req: APIInfiniBandFabricGetAllRequest{}, wantErr: "siteId"},
		{name: "invalid Site", req: APIInfiniBandFabricGetAllRequest{SiteID: "invalid"}, wantErr: "siteId"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			err := tt.req.Validate()
			if tt.wantErr == "" {
				require.NoError(t, err)
				return
			}
			require.ErrorContains(t, err, tt.wantErr)
		})
	}
}

func TestAPIInfiniBandFabricGetRequest_Validate(t *testing.T) {
	tests := []struct {
		name    string
		req     APIInfiniBandFabricGetRequest
		wantErr string
	}{
		{name: "Site and ID set", req: APIInfiniBandFabricGetRequest{SiteID: testInfiniBandFabricSiteID, ID: testInfiniBandFabricID}},
		{name: "missing Site", req: APIInfiniBandFabricGetRequest{ID: testInfiniBandFabricID}, wantErr: "siteId"},
		{name: "missing ID", req: APIInfiniBandFabricGetRequest{SiteID: testInfiniBandFabricSiteID}, wantErr: "ID"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			err := tt.req.Validate()
			if tt.wantErr == "" {
				require.NoError(t, err)
				return
			}
			require.ErrorContains(t, err, tt.wantErr)
		})
	}
}

func TestAPIInfiniBandFabricUpdateRequest_Validate(t *testing.T) {
	pkeyRange := func(first, last string) APIInfiniBandFabricPkeyRangeUpdateRequest {
		return APIInfiniBandFabricPkeyRangeUpdateRequest{First: first, Last: last}
	}
	request := func(ranges ...APIInfiniBandFabricPkeyRangeUpdateRequest) APIInfiniBandFabricUpdateRequest {
		return APIInfiniBandFabricUpdateRequest{ID: testInfiniBandFabricID, SiteID: testInfiniBandFabricSiteID, PkeyRanges: ranges}
	}

	tests := []struct {
		name    string
		req     APIInfiniBandFabricUpdateRequest
		wantErr string
	}{
		{name: "hexadecimal range", req: request(pkeyRange("0x100", "0x3ff"))},
		{name: "decimal range", req: request(pkeyRange("256", "1023"))},
		{name: "upper-case hexadecimal", req: request(pkeyRange("0X1A0", "0x1AF"))},
		{name: "single PKey", req: request(pkeyRange("0x500", "0x500"))},
		{name: "lowest and highest PKey", req: request(pkeyRange("0x0", "0x7fff"))},
		{name: "adjacent ranges in any order", req: request(pkeyRange("0x200", "0x2ff"), pkeyRange("0x100", "0x1ff"))},
		{name: "explicit autoAssign", req: request(APIInfiniBandFabricPkeyRangeUpdateRequest{First: "0x100", Last: "0x1ff", AutoAssign: cutil.GetPtr(false)})},
		{name: "missing ID", req: APIInfiniBandFabricUpdateRequest{SiteID: testInfiniBandFabricSiteID, PkeyRanges: APIInfiniBandFabricPkeyRangeUpdateRequests{pkeyRange("0x100", "0x1ff")}}, wantErr: "ID"},
		{name: "missing Site", req: APIInfiniBandFabricUpdateRequest{ID: testInfiniBandFabricID, PkeyRanges: APIInfiniBandFabricPkeyRangeUpdateRequests{pkeyRange("0x100", "0x1ff")}}, wantErr: "siteId"},
		{name: "invalid Site", req: APIInfiniBandFabricUpdateRequest{ID: testInfiniBandFabricID, SiteID: "invalid", PkeyRanges: APIInfiniBandFabricPkeyRangeUpdateRequests{pkeyRange("0x100", "0x1ff")}}, wantErr: "siteId"},
		{name: "missing ranges", req: request(), wantErr: "pkeyRanges: " + validationErrorInfiniBandPkeyRangeMin},
		{name: "missing first", req: request(pkeyRange("", "0x1ff")), wantErr: "first: " + validationErrorValueRequired},
		{name: "missing last", req: request(pkeyRange("0x100", "")), wantErr: "last: " + validationErrorValueRequired},
		{name: "first is not a number", req: request(pkeyRange("0xzz", "0x1ff")), wantErr: "first: " + validationErrorInfiniBandPkeyFormat},
		{name: "hexadecimal digits without the prefix", req: request(pkeyRange("0x100", "1ff")), wantErr: "last: " + validationErrorInfiniBandPkeyFormat},
		{name: "value above the largest PKey", req: request(pkeyRange("0x100", "0x8000")), wantErr: "last: " + validationErrorInfiniBandPkeyFormat},
		{name: "value above 16 bits", req: request(pkeyRange("0x100", "0x10000")), wantErr: "last: " + validationErrorInfiniBandPkeyFormat},
		{name: "last below first", req: request(pkeyRange("0x200", "0x100")), wantErr: "last: " + validationErrorInfiniBandPkeyOrder},
		{name: "overlapping ranges", req: request(pkeyRange("0x100", "0x200"), pkeyRange("0x200", "0x2ff")), wantErr: "pkeyRanges: " + validationErrorInfiniBandPkeyOverlap},
		{name: "range inside another", req: request(pkeyRange("0x300", "0x30f"), pkeyRange("0x100", "0x3ff")), wantErr: "pkeyRanges: " + validationErrorInfiniBandPkeyOverlap},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			err := tt.req.Validate()
			if tt.wantErr == "" {
				require.NoError(t, err)
				return
			}
			require.ErrorContains(t, err, tt.wantErr)
			assert.IsType(t, validation.Errors{}, err)
		})
	}
}

func TestAPIInfiniBandFabricUpdateRequest_ToProto(t *testing.T) {
	req := APIInfiniBandFabricUpdateRequest{
		ID:     testInfiniBandFabricID,
		SiteID: testInfiniBandFabricSiteID,
		PkeyRanges: APIInfiniBandFabricPkeyRangeUpdateRequests{
			{First: "0x100", Last: "0x3ff"},
			{First: "0x400", Last: "0x4ff", AutoAssign: cutil.GetPtr(true)},
			{First: "1280", Last: "1280", AutoAssign: cutil.GetPtr(false)},
		},
	}

	got := req.ToProto()

	assert.Equal(t, testInfiniBandFabricID, got.GetId())
	// The complete list is sent in request order. Core accepts decimal bounds,
	// so they are sent as written.
	require.Len(t, got.GetConfig().GetPkeyRanges(), 3)
	omitted, enabled, disabled := got.GetConfig().GetPkeyRanges()[0], got.GetConfig().GetPkeyRanges()[1], got.GetConfig().GetPkeyRanges()[2]
	assert.Equal(t, "0x100", omitted.GetFirst())
	assert.Equal(t, "0x3ff", omitted.GetLast())
	assert.True(t, omitted.GetAutoAssign(), "an omitted autoAssign defaults to true")
	assert.True(t, enabled.GetAutoAssign())
	assert.Equal(t, "1280", disabled.GetFirst())
	assert.False(t, disabled.GetAutoAssign())
}

func TestAPIInfiniBandFabricGetRequest_ToProto(t *testing.T) {
	req := APIInfiniBandFabricGetRequest{SiteID: testInfiniBandFabricSiteID, ID: testInfiniBandFabricID}

	assert.Equal(t, []string{testInfiniBandFabricID}, req.ToProto().GetIbFabricIds())
}

func TestNewAPIInfiniBandFabric(t *testing.T) {
	tests := []struct {
		name     string
		fabric   *corev1.IBFabric
		wantJSON string
	}{
		{
			name:   "nil Fabric",
			fabric: nil,
		},
		{
			name: "ranges and stats",
			fabric: &corev1.IBFabric{
				Id: testInfiniBandFabricID,
				Config: &corev1.IBFabricConfig{PkeyRanges: []*corev1.IBFabricPkeyRange{
					{First: "0x100", Last: "0x3ff", AutoAssign: true},
					{First: "0x500", Last: "0x500", AutoAssign: false},
				}},
				Status: &corev1.IBFabricStatus{PkeyStats: &corev1.ResourcePoolStats{
					Used: 12, Free: 757, AutoAssignUsed: 11, AutoAssignFree: 757, NonAutoAssignUsed: 1, NonAutoAssignFree: 0,
				}},
			},
			wantJSON: `{
				"id": "default",
				"siteId": "` + testInfiniBandFabricSiteID + `",
				"pkeyRanges": [
					{"first": "0x100", "last": "0x3ff", "autoAssign": true},
					{"first": "0x500", "last": "0x500", "autoAssign": false}
				],
				"pkeyStats": {"size": 769, "used": 12, "free": 757, "autoAssignUsed": 11, "autoAssignFree": 757}
			}`,
		},
		{
			name:   "Fabric without PKeys serializes an empty list",
			fabric: &corev1.IBFabric{Id: testInfiniBandFabricID, Config: &corev1.IBFabricConfig{}, Status: &corev1.IBFabricStatus{PkeyStats: &corev1.ResourcePoolStats{}}},
			wantJSON: `{
				"id": "default",
				"siteId": "` + testInfiniBandFabricSiteID + `",
				"pkeyRanges": [],
				"pkeyStats": {"size": 0, "used": 0, "free": 0, "autoAssignUsed": 0, "autoAssignFree": 0}
			}`,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := NewAPIInfiniBandFabric(tt.fabric, testInfiniBandFabricSiteID)
			if tt.fabric == nil {
				assert.Nil(t, got)
				return
			}
			gotJSON, err := json.Marshal(got)
			require.NoError(t, err)
			assert.JSONEq(t, tt.wantJSON, string(gotJSON))
		})
	}
}
