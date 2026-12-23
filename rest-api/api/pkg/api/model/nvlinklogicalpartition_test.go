// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"fmt"
	"testing"
	"time"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	validation "github.com/go-ozzo/ozzo-validation/v4"
	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestAPINVLinkLogicalPartitionGetAllRequest_Validate(t *testing.T) {
	tests := []struct {
		desc        string
		obj         APINVLinkLogicalPartitionGetAllRequest
		expectedKey string
	}{
		{
			desc: "ok when no filters are provided",
			obj:  APINVLinkLogicalPartitionGetAllRequest{},
		},
		{
			desc: "ok when all valid filters are provided",
			obj: APINVLinkLogicalPartitionGetAllRequest{
				SiteID:            uuid.New().String(),
				Name:              []string{"partition-a", ""},
				Status:            string(cdbm.NVLinkLogicalPartitionStatusReady),
				Query:             cutil.GetPtr("training"),
				IncludeRelation:   []string{cdbm.SiteRelationName, cdbm.TenantRelationName},
				IncludeInterfaces: true,
				IncludeVpcs:       true,
				IncludeStats:      true,
			},
		},
		{
			desc:        "error when siteId is not a valid UUID",
			obj:         APINVLinkLogicalPartitionGetAllRequest{SiteID: "not-a-uuid"},
			expectedKey: "siteId",
		},
		{
			desc:        "error when status is invalid",
			obj:         APINVLinkLogicalPartitionGetAllRequest{Status: "InvalidStatus"},
			expectedKey: "status",
		},
		{
			desc:        "error when includeRelation contains empty value",
			obj:         APINVLinkLogicalPartitionGetAllRequest{IncludeRelation: []string{""}},
			expectedKey: "includeRelation",
		},
		{
			desc:        "error when includeRelation contains unsupported entity",
			obj:         APINVLinkLogicalPartitionGetAllRequest{IncludeRelation: []string{"Unsupported"}},
			expectedKey: "includeRelation",
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			err := tc.obj.Validate()
			if tc.expectedKey == "" {
				require.NoError(t, err)
				return
			}
			require.Error(t, err)
			var verrs validation.Errors
			require.ErrorAs(t, err, &verrs)
			assert.Contains(t, verrs, tc.expectedKey)
		})
	}
}

func TestAPINVLinkLogicalPartitionCreateRequest_Validate(t *testing.T) {
	tests := []struct {
		desc      string
		obj       APINVLinkLogicalPartitionCreateRequest
		expectErr bool
	}{
		{
			desc:      "ok when only required fields are provided",
			obj:       APINVLinkLogicalPartitionCreateRequest{Name: "test", SiteID: uuid.New().String()},
			expectErr: false,
		},
		{
			desc:      "ok when all fields are provided",
			obj:       APINVLinkLogicalPartitionCreateRequest{Name: "test", Description: cutil.GetPtr("test"), SiteID: uuid.New().String(), Labels: map[string]string{"workload": "training", "key-only": ""}},
			expectErr: false,
		},
		{
			desc:      "rejects invalid labels",
			obj:       APINVLinkLogicalPartitionCreateRequest{Name: "test", SiteID: uuid.New().String(), Labels: map[string]string{"": "training"}},
			expectErr: true,
		},
		{
			desc:      "error when required fields are not provided",
			obj:       APINVLinkLogicalPartitionCreateRequest{Name: "test"},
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

func TestAPINVLinkLogicalPartitionCreateRequest_ToProto(t *testing.T) {
	id := uuid.New()
	t.Run("sources canonical fields from entity's ToProto", func(t *testing.T) {
		desc := "primary"
		nvllp := &cdbm.NVLinkLogicalPartition{ID: id, Name: "nvllp-a", Org: "org-1", Description: &desc, Labels: cdbm.Labels{"workload": "training", "key-only": ""}}
		req := APINVLinkLogicalPartitionCreateRequest{Name: "nvllp-a", SiteID: uuid.New().String(), Description: &desc, Labels: map[string]string{"workload": "training", "key-only": ""}}
		got := req.ToProto(nvllp)
		require.NotNil(t, got)
		require.NotNil(t, got.Id)
		assert.Equal(t, id.String(), got.Id.Value)
		require.NotNil(t, got.Config)
		assert.Equal(t, "org-1", got.Config.TenantOrganizationId)
		require.NotNil(t, got.Config.Metadata)
		assert.Equal(t, "nvllp-a", got.Config.Metadata.Name)
		assert.Equal(t, "primary", got.Config.Metadata.Description)
		var labels cdbm.Labels
		labels.FromProto(got.Config.Metadata.Labels)
		assert.Equal(t, nvllp.Labels, labels)
	})

	t.Run("omits description when entity has none", func(t *testing.T) {
		nvllp := &cdbm.NVLinkLogicalPartition{ID: id, Name: "nvllp-a", Org: "org-1"}
		req := APINVLinkLogicalPartitionCreateRequest{Name: "nvllp-a", SiteID: uuid.New().String()}
		got := req.ToProto(nvllp)
		require.NotNil(t, got.Config)
		require.NotNil(t, got.Config.Metadata)
		assert.Equal(t, "", got.Config.Metadata.Description)
	})
}

func TestAPINVLinkLogicalPartitionUpdateRequest_ToProto(t *testing.T) {
	id := uuid.New()
	t.Run("always populates metadata.name from entity even when request Name is nil", func(t *testing.T) {
		nvllp := &cdbm.NVLinkLogicalPartition{ID: id, Name: "current-name", Org: "org-1"}
		req := APINVLinkLogicalPartitionUpdateRequest{Description: cutil.GetPtr("only-desc")}
		got := req.ToProto(nvllp)
		require.NotNil(t, got)
		require.NotNil(t, got.Id)
		assert.Equal(t, id.String(), got.Id.Value)
		require.NotNil(t, got.Config)
		assert.Equal(t, "org-1", got.Config.TenantOrganizationId)
		require.NotNil(t, got.Config.Metadata)
		assert.Equal(t, "current-name", got.Config.Metadata.Name)
	})

	t.Run("uses entity description when present", func(t *testing.T) {
		desc := "updated-desc"
		nvllp := &cdbm.NVLinkLogicalPartition{ID: id, Name: "current-name", Org: "org-1", Description: &desc}
		req := APINVLinkLogicalPartitionUpdateRequest{Description: &desc}
		got := req.ToProto(nvllp)
		require.NotNil(t, got.Config)
		require.NotNil(t, got.Config.Metadata)
		assert.Equal(t, "updated-desc", got.Config.Metadata.Description)
	})
}

func TestAPINVLinkLogicalPartitionUpdateRequest_Validate(t *testing.T) {
	tests := []struct {
		desc      string
		obj       APINVLinkLogicalPartitionUpdateRequest
		expectErr bool
	}{
		{
			desc:      "ok when only some fields are provided",
			obj:       APINVLinkLogicalPartitionUpdateRequest{Name: cutil.GetPtr("updatedname")},
			expectErr: false,
		},
		{
			desc:      "ok when all fields are provided",
			obj:       APINVLinkLogicalPartitionUpdateRequest{Name: cutil.GetPtr("updatedname"), Description: cutil.GetPtr("updated")},
			expectErr: false,
		},
		{
			desc:      "labels only",
			obj:       APINVLinkLogicalPartitionUpdateRequest{Labels: map[string]string{"workload": ""}},
			expectErr: false,
		},
		{
			desc:      "clear labels",
			obj:       APINVLinkLogicalPartitionUpdateRequest{Labels: map[string]string{}},
			expectErr: false,
		},
		{
			desc:      "invalid labels",
			obj:       APINVLinkLogicalPartitionUpdateRequest{Labels: map[string]string{"": "training"}},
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

func TestAPINVLinkLogicalPartitionNew(t *testing.T) {
	dbVpcs := []cdbm.Vpc{
		{
			ID:          uuid.New(),
			Name:        "test-vpc",
			Description: cutil.GetPtr("test"),
			SiteID:      uuid.New(),
			TenantID:    uuid.New(),
		},
	}

	dbNLPInterfaces := []cdbm.NVLinkInterface{
		{
			ID:                       uuid.New(),
			NVLinkLogicalPartitionID: uuid.New(),
			InstanceID:               uuid.New(),
			DeviceInstance:           0,
			Status:                   cdbm.NVLinkInterfaceStatusPending,
			Created:                  cdb.GetCurTime(),
			Updated:                  cdb.GetCurTime(),
		},
	}

	dbNLP := &cdbm.NVLinkLogicalPartition{
		ID:          uuid.New(),
		Name:        "test-nvl-partition",
		Labels:      cdbm.Labels{"workload": "training", "key-only": ""},
		Description: cutil.GetPtr("test"),
		SiteID:      uuid.New(),
		TenantID:    uuid.New(),
		Status:      cdbm.NVLinkLogicalPartitionStatusPending,
		Created:     cdb.GetCurTime(),
		Updated:     cdb.GetCurTime(),
	}
	dbsds := []cdbm.StatusDetail{
		{
			ID:       uuid.New(),
			EntityID: dbNLP.ID.String(),
			Status:   string(cdbm.NVLinkLogicalPartitionStatusPending),
			Created:  time.Now(),
			Updated:  time.Now(),
		},
	}
	tests := []struct {
		desc            string
		dbVpcs          []cdbm.Vpc
		dbNLPInterfaces []cdbm.NVLinkInterface
		dbNLP           *cdbm.NVLinkLogicalPartition
		dbSds           []cdbm.StatusDetail
	}{
		{
			desc:            "test creating API IB Partition",
			dbVpcs:          dbVpcs,
			dbNLPInterfaces: dbNLPInterfaces,
			dbNLP:           dbNLP,
			dbSds:           dbsds,
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			got := NewAPINVLinkLogicalPartition(tc.dbNLP, tc.dbVpcs, tc.dbNLPInterfaces, tc.dbSds)
			assert.Equal(t, tc.dbNLP.ID.String(), got.ID)
			assert.EqualValues(t, tc.dbNLP.Labels, got.Labels)
			assert.Equal(t, tc.dbVpcs[0].Name, got.Vpcs[0].Name)
		})
	}
}

func TestNewAPINVLinkLogicalPartitionSummary(t *testing.T) {
	dbNLP := &cdbm.NVLinkLogicalPartition{
		ID:          uuid.New(),
		Name:        "test-nvl-partition",
		Description: cutil.GetPtr("test"),
		SiteID:      uuid.New(),
		TenantID:    uuid.New(),
		Status:      cdbm.InfiniBandInterfaceStatusPending,
		Created:     cdb.GetCurTime(),
		Updated:     cdb.GetCurTime(),
	}
	tests := []struct {
		desc  string
		dbObj *cdbm.NVLinkLogicalPartition
	}{
		{
			desc:  "test creating API IB Partition Summary",
			dbObj: dbNLP,
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			got := NewAPINVLinkLogicalPartitionSummary(tc.dbObj)
			assert.Equal(t, tc.dbObj.Name, got.Name)
			assert.Equal(t, tc.dbObj.SiteID.String(), got.SiteID)
		})
	}
}
