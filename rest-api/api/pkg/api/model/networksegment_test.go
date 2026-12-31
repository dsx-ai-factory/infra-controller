// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"testing"

	"github.com/stretchr/testify/assert"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestAPINetworkSegmentGetAllRequest_Validate(t *testing.T) {
	const siteID = "5a2e0f68-6a2f-4c61-9b8d-5d1f3e0c7a11"

	tests := []struct {
		name    string
		req     APINetworkSegmentGetAllRequest
		wantErr bool
	}{
		{"site only", APINetworkSegmentGetAllRequest{SiteID: siteID}, false},
		{"HostInband type", APINetworkSegmentGetAllRequest{SiteID: siteID, Type: cutil.GetPtr(APINetworkSegmentTypeHostInband)}, false},
		{"Admin type", APINetworkSegmentGetAllRequest{SiteID: siteID, Type: cutil.GetPtr(APINetworkSegmentTypeAdmin)}, false},
		{"Underlay type", APINetworkSegmentGetAllRequest{SiteID: siteID, Type: cutil.GetPtr(APINetworkSegmentTypeUnderlay)}, false},
		{"Tenant type is not listed", APINetworkSegmentGetAllRequest{SiteID: siteID, Type: cutil.GetPtr(APINetworkSegmentType("Tenant"))}, true},
		{"missing site", APINetworkSegmentGetAllRequest{}, true},
		{"invalid site", APINetworkSegmentGetAllRequest{SiteID: "not-a-uuid"}, true},
		{"empty type", APINetworkSegmentGetAllRequest{SiteID: siteID, Type: cutil.GetPtr(APINetworkSegmentType(""))}, true},
		{"unknown type", APINetworkSegmentGetAllRequest{SiteID: siteID, Type: cutil.GetPtr(APINetworkSegmentType("Bogus"))}, true},
		{"response-only Unknown type", APINetworkSegmentGetAllRequest{SiteID: siteID, Type: cutil.GetPtr(APINetworkSegmentTypeUnknown)}, true},
		{"wrong type case", APINetworkSegmentGetAllRequest{SiteID: siteID, Type: cutil.GetPtr(APINetworkSegmentType("hostinband"))}, true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			err := tt.req.Validate()
			assert.Equal(t, tt.wantErr, err != nil)
		})
	}
}

func TestAPINetworkSegmentType_ToProto(t *testing.T) {
	tests := []struct {
		name string
		in   APINetworkSegmentType
		want corev1.NetworkSegmentType
	}{
		{"tenant is not listed", "Tenant", corev1.NetworkSegmentType(-1)},
		{"admin", APINetworkSegmentTypeAdmin, corev1.NetworkSegmentType_ADMIN},
		{"underlay", APINetworkSegmentTypeUnderlay, corev1.NetworkSegmentType_UNDERLAY},
		{"host inband", APINetworkSegmentTypeHostInband, corev1.NetworkSegmentType_HOST_INBAND},
		{"empty", "", corev1.NetworkSegmentType(-1)},
		{"unknown", "Bogus", corev1.NetworkSegmentType(-1)},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			assert.Equal(t, tt.want, tt.in.ToProto())
		})
	}
}

func TestAPINetworkSegmentType_FromProto(t *testing.T) {
	tests := []struct {
		name string
		in   corev1.NetworkSegmentType
		want APINetworkSegmentType
	}{
		{"tenant is not listed", corev1.NetworkSegmentType_TENANT, APINetworkSegmentTypeUnknown},
		{"admin", corev1.NetworkSegmentType_ADMIN, APINetworkSegmentTypeAdmin},
		{"underlay", corev1.NetworkSegmentType_UNDERLAY, APINetworkSegmentTypeUnderlay},
		{"host inband", corev1.NetworkSegmentType_HOST_INBAND, APINetworkSegmentTypeHostInband},
		{"unknown", corev1.NetworkSegmentType(99), APINetworkSegmentTypeUnknown},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var got APINetworkSegmentType
			got.FromProto(tt.in)
			assert.Equal(t, tt.want, got)
		})
	}
}

func TestAPINetworkSegmentStatus_FromProto(t *testing.T) {
	tests := []struct {
		name  string
		proto corev1.TenantState
		want  APINetworkSegmentStatus
	}{
		{"provisioning", corev1.TenantState_PROVISIONING, APINetworkSegmentStatusProvisioning},
		{"ready", corev1.TenantState_READY, APINetworkSegmentStatusReady},
		{"terminating reads as deleting", corev1.TenantState_TERMINATING, APINetworkSegmentStatusDeleting},
		{"state Core does not report for segments", corev1.TenantState_CONFIGURING, APINetworkSegmentStatusUnknown},
		{"unknown", corev1.TenantState(99), APINetworkSegmentStatusUnknown},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := APINetworkSegmentStatusReady
			got.FromProto(tt.proto)
			assert.Equal(t, tt.want, got)
		})
	}
}

func TestAPINetworkSegmentGetAllRequest_ToProto(t *testing.T) {
	tests := []struct {
		name string
		req  APINetworkSegmentGetAllRequest
		want []corev1.NetworkSegmentType
	}{
		{
			"no type lists every type but Tenant",
			APINetworkSegmentGetAllRequest{},
			[]corev1.NetworkSegmentType{corev1.NetworkSegmentType_ADMIN, corev1.NetworkSegmentType_UNDERLAY, corev1.NetworkSegmentType_HOST_INBAND},
		},
		{
			"requested type only",
			APINetworkSegmentGetAllRequest{Type: cutil.GetPtr(APINetworkSegmentTypeHostInband)},
			[]corev1.NetworkSegmentType{corev1.NetworkSegmentType_HOST_INBAND},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := tt.req.ToProto()
			assert.Equal(t, tt.want, got.GetSegmentTypes())
			assert.Nil(t, got.Name)
			assert.Nil(t, got.TenantOrgId)
		})
	}
}

func TestNewAPINetworkSegment(t *testing.T) {
	tests := []struct {
		name string
		in   *corev1.NetworkSegment
		want *APINetworkSegment
	}{
		{"nil input", nil, nil},
		{
			"bound segment",
			&corev1.NetworkSegment{
				Id:       &corev1.NetworkSegmentId{Value: "seg-1"},
				Metadata: &corev1.Metadata{Name: "inband"},
				Config: &corev1.NetworkSegmentConfig{
					VpcId:       &corev1.VpcId{Value: "vpc-1"},
					SegmentType: corev1.NetworkSegmentType_HOST_INBAND,
					Prefixes:    []*corev1.NetworkPrefix{{Prefix: "10.0.0.0/24"}, {Prefix: "fd00::/64"}},
				},
				Status: &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_READY},
			},
			&APINetworkSegment{
				ID:       "seg-1",
				Name:     "inband",
				Type:     APINetworkSegmentTypeHostInband,
				Prefixes: []string{"10.0.0.0/24", "fd00::/64"},
				VpcID:    cutil.GetPtr("vpc-1"),
				Status:   APINetworkSegmentStatusReady,
			},
		},
		{
			"unbound segment without prefixes",
			&corev1.NetworkSegment{
				Id:     &corev1.NetworkSegmentId{Value: "seg-2"},
				Config: &corev1.NetworkSegmentConfig{SegmentType: corev1.NetworkSegmentType_ADMIN},
			},
			&APINetworkSegment{
				ID:       "seg-2",
				Type:     APINetworkSegmentTypeAdmin,
				Prefixes: []string{},
				Status:   APINetworkSegmentStatusProvisioning,
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			assert.Equal(t, tt.want, NewAPINetworkSegment(tt.in))
		})
	}
}

func TestAPINetworkSegment_FromProto(t *testing.T) {
	stale := func() APINetworkSegment {
		return APINetworkSegment{
			ID:       "seg-1",
			Name:     "inband",
			Type:     APINetworkSegmentTypeHostInband,
			Prefixes: []string{"10.0.0.0/24"},
			VpcID:    cutil.GetPtr("vpc-1"),
			Status:   APINetworkSegmentStatusReady,
		}
	}

	tests := []struct {
		name string
		in   *corev1.NetworkSegment
		want APINetworkSegment
	}{
		{name: "nil segment leaves the model unchanged", in: nil, want: stale()},
		{
			name: "unbound segment clears a previous VPC ID",
			in: &corev1.NetworkSegment{
				Id:     &corev1.NetworkSegmentId{Value: "seg-1"},
				Config: &corev1.NetworkSegmentConfig{SegmentType: corev1.NetworkSegmentType_HOST_INBAND},
				Status: &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_READY},
			},
			want: APINetworkSegment{
				ID:       "seg-1",
				Type:     APINetworkSegmentTypeHostInband,
				Prefixes: []string{},
				Status:   APINetworkSegmentStatusReady,
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := stale()
			got.FromProto(tt.in)
			assert.Equal(t, tt.want, got)
		})
	}
}
