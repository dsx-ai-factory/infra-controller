// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model/util"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	ipam "github.com/NVIDIA/infra-controller/rest-api/ipam"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/proto"
)

func TestAPIIPBlockCreateRequest_Validate(t *testing.T) {
	prefLen := 24
	prefLen33 := 33
	prefLen0 := 0
	prefLen129 := 129
	prefLen19 := 19

	tests := []struct {
		desc           string
		obj            APIIPBlockCreateRequest
		expectErr      bool
		expectedPrefix string
	}{
		{
			desc:      "error when Name is not provided",
			obj:       APIIPBlockCreateRequest{Description: cutil.GetPtr("ab"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
		{
			desc:      "error when Name is no valid string",
			obj:       APIIPBlockCreateRequest{Name: "a", Description: cutil.GetPtr("ab"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
		{
			desc:      "ok when description is empty",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr(""), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: false,
		},
		{
			desc:      "error when SiteID is not valid uuid",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: "baduuid", RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
		{
			desc:      "error when RoutingType is not valid",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: uuid.New().String(), RoutingType: "unknown routing type", Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
		{
			desc:      "error when Prefix is not valid ip address",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "bad-ip-address", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
		{
			desc:      "error when Prefix is not valid ipv4 address",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "::2001", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
		{
			desc:      "error when dotted-tail IPv6 prefix is declared IPv4",
			obj:       APIIPBlockCreateRequest{Name: "ab", SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "2001:db8::0.0.0.0", PrefixLength: 32, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
		{
			desc:      "error when Prefix is not valid ipv6 address",
			obj:       APIIPBlockCreateRequest{Name: "ab", SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV6},
			expectErr: true,
		},
		{
			desc:           "ok with expanded uppercase IPv6 network address",
			obj:            APIIPBlockCreateRequest{Name: "ab", SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "2001:0DB8:0:0:0:0:0:0", PrefixLength: 64, ProtocolVersion: cdbm.IPBlockProtocolVersionV6},
			expectedPrefix: "2001:db8::",
		},
		{
			desc:      "error when expanded IPv6 prefix has nonzero host bits",
			obj:       APIIPBlockCreateRequest{Name: "ab", SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "2001:0DB8:0:0:0:0:0:1", PrefixLength: 64, ProtocolVersion: cdbm.IPBlockProtocolVersionV6},
			expectErr: true,
		},
		{
			desc:      "error when min PrefixLength is not valid for IPv4",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen0, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
		{
			desc:      "error when max PrefixLength is not valid for ipv4",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen33, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
		{
			desc:      "error when min PrefixLength is not valid for IPv6",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "2001:aabb::0", PrefixLength: prefLen0, ProtocolVersion: cdbm.IPBlockProtocolVersionV6},
			expectErr: true,
		},
		{
			desc:      "error when max PrefixLength is not valid for ipv6",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "2001:aabb::0", PrefixLength: prefLen129, ProtocolVersion: cdbm.IPBlockProtocolVersionV6},
			expectErr: true,
		},
		{
			desc:      "error when max prefix does not match block size",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "100.100.11.11", PrefixLength: prefLen19, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
		{
			desc:      "error when ProtocolVersion is invalid",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: "ipv4"},
			expectErr: true,
		},
		{
			desc:      "error when prefixLength is not specified",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
		{
			desc:      "ok when all fields are speced with prefixLength",
			obj:       APIIPBlockCreateRequest{Name: "ab", Description: cutil.GetPtr("abc"), SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: false,
		},
		{
			desc:      "ok when not required fields are nil",
			obj:       APIIPBlockCreateRequest{Name: "ab", SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: false,
		},
		{
			desc:      "ok with labels",
			obj:       APIIPBlockCreateRequest{Name: "ab", Labels: map[string]string{"owner": "networking"}, SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: false,
		},
		{
			desc:      "ok with a key-only label",
			obj:       APIIPBlockCreateRequest{Name: "ab", Labels: map[string]string{"owner": ""}, SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: false,
		},
		{
			desc:      "error when a label key is empty",
			obj:       APIIPBlockCreateRequest{Name: "ab", Labels: map[string]string{"": "networking"}, SiteID: uuid.New().String(), RoutingType: cdbm.IPBlockRoutingTypePublic, Prefix: "192.164.10.0", PrefixLength: prefLen, ProtocolVersion: cdbm.IPBlockProtocolVersionV4},
			expectErr: true,
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			expectedPrefix := tc.expectedPrefix
			if expectedPrefix == "" {
				expectedPrefix = tc.obj.Prefix
			}
			err := tc.obj.Validate()
			assert.Equal(t, tc.expectErr, err != nil)
			assert.Equal(t, expectedPrefix, tc.obj.Prefix)
			if err != nil {
				fmt.Println(err.Error())
			}
		})
	}
}

func TestAPIIPBlockUpdateRequest_Validate(t *testing.T) {
	tests := []struct {
		desc      string
		obj       APIIPBlockUpdateRequest
		expectErr bool
	}{
		{
			desc:      "ok when Name is not provided",
			obj:       APIIPBlockUpdateRequest{Description: cutil.GetPtr("ab")},
			expectErr: false,
		},
		{
			desc:      "ok when Description is not provided",
			obj:       APIIPBlockUpdateRequest{Name: cutil.GetPtr("ab")},
			expectErr: false,
		},
		{
			desc:      "error when Name is provided but is empty",
			obj:       APIIPBlockUpdateRequest{Name: cutil.GetPtr(""), Description: cutil.GetPtr("ab")},
			expectErr: true,
		},
		{
			desc:      "error when Name is no valid string",
			obj:       APIIPBlockUpdateRequest{Name: cutil.GetPtr("a"), Description: cutil.GetPtr("ab")},
			expectErr: true,
		},
		{
			desc:      "ok when description is not valid with empty",
			obj:       APIIPBlockUpdateRequest{Name: cutil.GetPtr("ab"), Description: cutil.GetPtr("")},
			expectErr: false,
		},
		{
			desc:      "ok when only labels are provided",
			obj:       APIIPBlockUpdateRequest{Labels: map[string]string{"owner": "networking"}},
			expectErr: false,
		},
		{
			desc:      "ok with a key-only label",
			obj:       APIIPBlockUpdateRequest{Labels: map[string]string{"owner": ""}},
			expectErr: false,
		},
		{
			desc:      "error when a label key is empty",
			obj:       APIIPBlockUpdateRequest{Labels: map[string]string{"": "networking"}},
			expectErr: true,
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			err := tc.obj.Validate()
			assert.Equal(t, tc.expectErr, err != nil)
			if err != nil {
				fmt.Println(err.Error())
			}
		})
	}
}

func TestAPIIPBlockNew(t *testing.T) {
	dbObj := &cdbm.IPBlock{
		ID:                       uuid.New(),
		Name:                     "test",
		Managed:                  true,
		SiteID:                   uuid.New(),
		InfrastructureProviderID: uuid.New(),
		TenantID:                 cutil.GetPtr(uuid.New()),
		RoutingType:              cdbm.IPBlockRoutingTypePublic,
		Prefix:                   "192.168.0.0",
		PrefixLength:             16,
		ProtocolVersion:          "IPv4",
		Labels:                   cdbm.Labels{"owner": "networking", "environment": ""},
		Status:                   cdbm.IPBlockStatusPending,
		Created:                  cdb.GetCurTime(),
		Updated:                  cdb.GetCurTime(),
	}
	unmanaged := *dbObj
	unmanaged.Managed = false
	dbsds := []cdbm.StatusDetail{
		{
			ID:       uuid.New(),
			EntityID: dbObj.ID.String(),
			Status:   cdbm.TenantAccountStatusPending,
			Created:  time.Now(),
			Updated:  time.Now(),
		},
	}
	msh := []APIStatusDetail{}
	for _, s := range dbsds {
		msh = append(msh, NewAPIStatusDetail(s))
	}
	tests := []struct {
		desc       string
		dbObj      *cdbm.IPBlock
		sdObj      []cdbm.StatusDetail
		apiObj     *APIIPBlock
		dbUsageObj *ipam.Usage
	}{
		{
			desc:  "test creating API IPBlock",
			dbObj: dbObj,
			sdObj: dbsds,
			dbUsageObj: &ipam.Usage{
				AvailableIPs:              1,
				AvailablePrefixes:         nil,
				AcquiredIPs:               0,
				AcquiredPrefixes:          0,
				AvailableSmallestPrefixes: 0,
			},
			apiObj: &APIIPBlock{
				ID:                       dbObj.ID.String(),
				Name:                     dbObj.Name,
				Managed:                  true,
				Description:              dbObj.Description,
				Labels:                   APILabels{"owner": "networking", "environment": ""},
				SiteID:                   dbObj.SiteID.String(),
				InfrastructureProviderID: dbObj.InfrastructureProviderID.String(),
				TenantID:                 util.GetUUIDPtrToStrPtr(dbObj.TenantID),
				RoutingType:              dbObj.RoutingType,
				Prefix:                   dbObj.Prefix,
				PrefixLength:             dbObj.PrefixLength,
				ProtocolVersion:          dbObj.ProtocolVersion,
				UsageStats: &APIIPBlockUsageStats{
					AvailableIPs:              1,
					AvailablePrefixes:         []string{},
					AcquiredIPs:               0,
					AcquiredPrefixes:          0,
					AvailableSmallestPrefixes: 0,
				},
				Status:        dbObj.Status,
				StatusHistory: msh,
				Created:       dbObj.Created,
				Updated:       dbObj.Updated,
			},
		},
		{
			desc:       "test creating unmanaged API IPBlock with nil usage stats",
			dbObj:      &unmanaged,
			sdObj:      dbsds,
			dbUsageObj: nil,
			apiObj: &APIIPBlock{
				ID:                       dbObj.ID.String(),
				Name:                     dbObj.Name,
				Description:              dbObj.Description,
				Labels:                   APILabels{"owner": "networking", "environment": ""},
				SiteID:                   dbObj.SiteID.String(),
				InfrastructureProviderID: dbObj.InfrastructureProviderID.String(),
				TenantID:                 util.GetUUIDPtrToStrPtr(dbObj.TenantID),
				RoutingType:              dbObj.RoutingType,
				Prefix:                   dbObj.Prefix,
				PrefixLength:             dbObj.PrefixLength,
				ProtocolVersion:          dbObj.ProtocolVersion,
				UsageStats:               nil,
				Status:                   dbObj.Status,
				StatusHistory:            msh,
				Created:                  dbObj.Created,
				Updated:                  dbObj.Updated,
			},
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			got := NewAPIIPBlock(tc.dbObj, tc.sdObj, tc.dbUsageObj)
			assert.Equal(t, tc.apiObj, got)
			data, err := json.Marshal(got)
			require.NoError(t, err)
			var fields map[string]interface{}
			require.NoError(t, json.Unmarshal(data, &fields))
			value, present := fields["managed"]
			require.True(t, present, "false is a supported value, not an omitted field")
			require.Equal(t, tc.dbObj.Managed, value)
			usage, present := fields["usageStats"]
			require.Equal(t, tc.dbUsageObj != nil, present)
			if tc.dbUsageObj == nil {
				require.Nil(t, usage)
			} else {
				require.NotNil(t, usage)
			}
		})
	}
}

func TestAPIIPBlockNewIPBlockSummary(t *testing.T) {
	dbObj := &cdbm.IPBlock{
		ID:                       uuid.New(),
		Name:                     "test",
		Managed:                  true,
		SiteID:                   uuid.New(),
		InfrastructureProviderID: uuid.New(),
		TenantID:                 cutil.GetPtr(uuid.New()),
		RoutingType:              cdbm.IPBlockRoutingTypePublic,
		Prefix:                   "192.168.0.0",
		PrefixLength:             16,
		ProtocolVersion:          "IPv4",
		Status:                   cdbm.IPBlockStatusPending,
		Created:                  cdb.GetCurTime(),
		Updated:                  cdb.GetCurTime(),
	}
	unmanaged := *dbObj
	unmanaged.Managed = false
	tests := []struct {
		desc   string
		dbObj  *cdbm.IPBlock
		apiObj *APIIPBlockSummary
	}{
		{
			desc:  "test creating API IPBlockSummary",
			dbObj: dbObj,
			apiObj: &APIIPBlockSummary{
				ID:           dbObj.ID.String(),
				Name:         dbObj.Name,
				Managed:      true,
				RoutingType:  dbObj.RoutingType,
				Prefix:       dbObj.Prefix,
				PrefixLength: dbObj.PrefixLength,
				Status:       dbObj.Status,
			},
		},
		{
			desc:  "test creating unmanaged API IPBlockSummary",
			dbObj: &unmanaged,
			apiObj: &APIIPBlockSummary{
				ID:           dbObj.ID.String(),
				Name:         dbObj.Name,
				RoutingType:  dbObj.RoutingType,
				Prefix:       dbObj.Prefix,
				PrefixLength: dbObj.PrefixLength,
				Status:       dbObj.Status,
			},
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			got := NewAPIIPBlockSummary(tc.dbObj)
			assert.Equal(t, tc.apiObj, got)
			data, err := json.Marshal(got)
			require.NoError(t, err)
			var fields map[string]interface{}
			require.NoError(t, json.Unmarshal(data, &fields))
			value, present := fields["managed"]
			require.True(t, present, "false is a supported value, not an omitted field")
			require.Equal(t, tc.dbObj.Managed, value)
		})
	}
}

func TestAPIIPBlockCreateRequest_ValidateTenant(t *testing.T) {
	for _, row := range []struct {
		name, prefix, routing, protocol string
		bits                            int
		description                     *string
		valid                           bool
	}{
		{"largest private root", "10.0.0.0", cdbm.IPBlockRoutingTypeDatacenterOnly, cdbm.IPBlockProtocolVersionV4, 8, nil, true},
		{"smallest private root", "172.16.0.0", cdbm.IPBlockRoutingTypeDatacenterOnly, cdbm.IPBlockProtocolVersionV4, 31, cutil.GetPtr(strings.Repeat("é", 512)), true},
		{"third private range", "192.168.0.0", cdbm.IPBlockRoutingTypeDatacenterOnly, cdbm.IPBlockProtocolVersionV4, 16, nil, true},
		{"public IPv4", "8.8.8.0", cdbm.IPBlockRoutingTypeDatacenterOnly, cdbm.IPBlockProtocolVersionV4, 24, nil, false},
		{"private IPv6", "fd00::", cdbm.IPBlockRoutingTypeDatacenterOnly, cdbm.IPBlockProtocolVersionV6, 64, nil, false},
		{"public routing", "10.0.0.0", cdbm.IPBlockRoutingTypePublic, cdbm.IPBlockProtocolVersionV4, 8, nil, false},
		{"host route", "10.0.0.1", cdbm.IPBlockRoutingTypeDatacenterOnly, cdbm.IPBlockProtocolVersionV4, 32, nil, false},
		{"not network aligned", "10.0.0.1", cdbm.IPBlockRoutingTypeDatacenterOnly, cdbm.IPBlockProtocolVersionV4, 24, nil, false},
		{"range extends beyond RFC1918", "192.168.0.0", cdbm.IPBlockRoutingTypeDatacenterOnly, cdbm.IPBlockProtocolVersionV4, 15, nil, false},
		{"NUL description", "10.0.0.0", cdbm.IPBlockRoutingTypeDatacenterOnly, cdbm.IPBlockProtocolVersionV4, 8, cutil.GetPtr("a\x00b"), false},
		{"description byte limit", "10.0.0.0", cdbm.IPBlockRoutingTypeDatacenterOnly, cdbm.IPBlockProtocolVersionV4, 8, cutil.GetPtr(strings.Repeat("é", 513)), false},
	} {
		t.Run(row.name, func(t *testing.T) {
			request := APIIPBlockCreateRequest{Name: "private-root", SiteID: uuid.NewString(), Prefix: row.prefix, PrefixLength: row.bits, RoutingType: row.routing, ProtocolVersion: row.protocol, Description: row.description}
			assert.Equal(t, row.valid, request.ValidateTenant() == nil)
		})
	}
	for _, row := range []struct {
		name, value string
		labels      map[string]string
		field       string
	}{
		{"embedded control character", "a\tb", nil, "name"},
		{"non ASCII name", "réseau", nil, "name"},
		{"non ASCII label key", "private-root", map[string]string{"équipe": "networking"}, "labels"},
	} {
		t.Run(row.name, func(t *testing.T) {
			request := APIIPBlockCreateRequest{Name: row.value, Labels: row.labels, SiteID: uuid.NewString(), Prefix: "10.0.0.0", PrefixLength: 24, RoutingType: cdbm.IPBlockRoutingTypeDatacenterOnly, ProtocolVersion: cdbm.IPBlockProtocolVersionV4}
			err := request.ValidateTenant()
			require.Error(t, err)
			require.Contains(t, err.Error(), row.field)
		})
	}
}

func TestAPIIPBlockUpdateRequest_ValidateTenant(t *testing.T) {
	for _, row := range []struct {
		name    string
		request APIIPBlockUpdateRequest
		valid   bool
	}{
		{"omitted metadata", APIIPBlockUpdateRequest{}, true},
		{"printable ASCII", APIIPBlockUpdateRequest{Name: cutil.GetPtr("private root-2")}, true},
		{"embedded control character", APIIPBlockUpdateRequest{Name: cutil.GetPtr("a\tb")}, false},
		{"non ASCII name", APIIPBlockUpdateRequest{Name: cutil.GetPtr("réseau")}, false},
		{"Unicode and multiline description", APIIPBlockUpdateRequest{Description: cutil.GetPtr("réseau\nprivate")}, true},
		{"empty description", APIIPBlockUpdateRequest{Description: cutil.GetPtr("")}, true},
		{"NUL description", APIIPBlockUpdateRequest{Description: cutil.GetPtr("a\x00b")}, false},
		{"description byte limit", APIIPBlockUpdateRequest{Description: cutil.GetPtr(strings.Repeat("é", 513))}, false},
		{"Unicode label value", APIIPBlockUpdateRequest{Labels: map[string]string{"team": "réseau"}}, true},
		{"key-only label", APIIPBlockUpdateRequest{Labels: map[string]string{"team": ""}}, true},
		{"non ASCII label key", APIIPBlockUpdateRequest{Labels: map[string]string{"équipe": "networking"}}, false},
	} {
		t.Run(row.name, func(t *testing.T) {
			assert.Equal(t, row.valid, row.request.ValidateTenant() == nil)
		})
	}
}

func TestAPIIPBlockCreateRequest_ToSitePrefixCreationRequest(t *testing.T) {
	for _, tc := range []struct {
		name        string
		description *string
		want        string
		labels      map[string]string
		wantLabels  []*corev1.Label
	}{
		{"omitted description and labels", nil, "", nil, nil},
		{"supplied description and labels", cutil.GetPtr("private range"), "private range", map[string]string{"owner": "team"}, []*corev1.Label{{Key: "owner", Value: cutil.GetPtr("team")}}},
		{"key-only label", nil, "", map[string]string{"owner": ""}, []*corev1.Label{{Key: "owner", Value: cutil.GetPtr("")}}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			id := uuid.New()
			request := APIIPBlockCreateRequest{SitePrefixID: id, TenantOrg: "tenant-org", Name: "private", Description: tc.description, Labels: tc.labels, Prefix: "10.1.0.0", PrefixLength: 24}
			got := request.ToSitePrefixCreationRequest()
			require.Equal(t, id.String(), got.GetId().GetValue())
			require.Equal(t, "tenant-org", got.TenantOrganizationId)
			require.Equal(t, "10.1.0.0/24", got.Prefix)
			require.Equal(t, "private", got.GetMetadata().GetName())
			require.Equal(t, tc.want, got.GetMetadata().GetDescription())
			require.Len(t, got.GetMetadata().GetLabels(), len(tc.wantLabels))
			for i := range tc.wantLabels {
				require.True(t, proto.Equal(tc.wantLabels[i], got.GetMetadata().GetLabels()[i]))
			}
			wire, err := json.Marshal(request)
			require.NoError(t, err)
			require.NotContains(t, string(wire), id.String())
			require.NotContains(t, string(wire), "tenant-org")
		})
	}
}

func TestAPIIPBlockUpdateRequest_ToSitePrefixUpdateRequest(t *testing.T) {
	for _, tc := range []struct {
		name                      string
		request                   APIIPBlockUpdateRequest
		wantName, wantDescription string
		wantLabels                []*corev1.Label
	}{
		{"omitted fields preserve Core metadata", APIIPBlockUpdateRequest{}, "core-name", "core-description", []*corev1.Label{{Key: "owner", Value: cutil.GetPtr("retained")}}},
		{"rename preserves description", APIIPBlockUpdateRequest{Name: cutil.GetPtr("renamed")}, "renamed", "core-description", []*corev1.Label{{Key: "owner", Value: cutil.GetPtr("retained")}}},
		{"explicit empty description clears", APIIPBlockUpdateRequest{Description: cutil.GetPtr("")}, "core-name", "", []*corev1.Label{{Key: "owner", Value: cutil.GetPtr("retained")}}},
		{"supplied labels replace Core labels", APIIPBlockUpdateRequest{Labels: map[string]string{"env": "prod"}}, "core-name", "core-description", []*corev1.Label{{Key: "env", Value: cutil.GetPtr("prod")}}},
		{"supplied label can drop its value", APIIPBlockUpdateRequest{Labels: map[string]string{"owner": ""}}, "core-name", "core-description", []*corev1.Label{{Key: "owner", Value: cutil.GetPtr("")}}},
		{"empty labels clear Core labels", APIIPBlockUpdateRequest{Labels: map[string]string{}}, "core-name", "core-description", nil},
	} {
		t.Run(tc.name, func(t *testing.T) {
			id := uuid.New()
			current := &corev1.SitePrefix{Id: &corev1.SitePrefixId{Value: id.String()}, Version: "v3", Metadata: &corev1.Metadata{Name: "core-name", Description: "core-description", Labels: []*corev1.Label{{Key: "owner", Value: cutil.GetPtr("retained")}}}}
			before := proto.Clone(current)
			tc.request.SitePrefixID, tc.request.TenantOrg = id, "tenant-org"
			got := tc.request.ToSitePrefixUpdateRequest(current)
			require.Equal(t, id.String(), got.GetId().GetValue())
			require.Equal(t, "tenant-org", got.TenantOrganizationId)
			require.Equal(t, "v3", got.GetIfVersionMatch())
			require.NotNil(t, got.IfVersionMatch)
			require.Equal(t, tc.wantName, got.Metadata.Name)
			require.Equal(t, tc.wantDescription, got.Metadata.Description)
			require.Len(t, got.Metadata.Labels, len(tc.wantLabels))
			for i := range tc.wantLabels {
				require.True(t, proto.Equal(tc.wantLabels[i], got.Metadata.Labels[i]))
			}
			got.Metadata.Name = "changed"
			for _, label := range got.Metadata.Labels {
				label.Key = "changed"
			}
			require.True(t, proto.Equal(before, current), "conversion must not mutate the authoritative snapshot")
			wire, err := json.Marshal(tc.request)
			require.NoError(t, err)
			require.NotContains(t, string(wire), id.String())
			require.NotContains(t, string(wire), "tenant-org")
		})
	}
}
