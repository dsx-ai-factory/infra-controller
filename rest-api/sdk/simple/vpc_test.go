// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package simple

import (
	"net/http"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestClient_GetVpc(t *testing.T) {
	tests := []struct {
		name    string
		body    string
		siteID  string
		labels  map[string]string
		status  string
		wantErr bool
	}{
		{
			name:   "returns site, labels and status",
			body:   `{"id":"vpc-1","name":"vpc-1","description":null,"org":"test-org","infrastructureProviderId":"provider-1","tenantId":"tenant-1","siteId":"site-2","controllerVpcId":null,"networkVirtualizationType":null,"slaacEnabled":false,"routingProfile":null,"powerResourceGroup":null,"routingProfileOverrides":null,"requestedVni":null,"vni":null,"networkSecurityGroupId":null,"networkSecurityGroupPropagationDetails":null,"nvLinkLogicalPartitionId":null,"labels":{"nvlink_partition_id":"partition-1","env":"dev"},"status":"Deleting","statusHistory":[],"created":"2026-01-15T12:00:00Z","updated":"2026-01-15T12:00:00Z"}`,
			siteID: "site-2",
			labels: map[string]string{"nvlink_partition_id": "partition-1", "env": "dev"},
			status: "Deleting",
		},
		{
			name:    "returns error when response misses required fields",
			body:    `{}`,
			wantErr: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			client := newJSONResponseClient(t, tt.body)
			vpc, apiErr := client.GetVpc(t.Context(), "vpc-1")
			if tt.wantErr {
				require.NotNil(t, apiErr)
				assert.Equal(t, http.StatusOK, apiErr.Code)
				assert.Nil(t, vpc)
				return
			}
			require.Nil(t, apiErr)
			require.NotNil(t, vpc)
			assert.Equal(t, tt.siteID, vpc.SiteID)
			assert.Equal(t, tt.labels, vpc.Labels)
			assert.Equal(t, tt.status, vpc.Status)
		})
	}
}
