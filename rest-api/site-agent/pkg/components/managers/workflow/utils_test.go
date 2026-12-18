// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package workflow

import (
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"go.temporal.io/sdk/mocks"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	"github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/conftypes"
	swa "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
	cClient "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
	swu "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/util"
)

// TestInventoryDefaultScheduleIsReportable pins the default against the two rules the rest of the
// system applies to a configured schedule. Config validation skips an unset schedule, so a default
// that broke either rule would leave the Site collecting on it while Cloud fell back to assuming
// DefaultInventoryReceiptInterval.
func TestInventoryDefaultScheduleIsReportable(t *testing.T) {
	interval, err := swu.InventoryIntervalFromSchedule(InventoryDefaultSchedule)
	require.NoError(t, err, "the default schedule must carry a derivable interval")
	assert.LessOrEqual(t, interval, cutil.MaxInventoryReceiptInterval,
		"the default schedule must not be slower than the supported maximum")
}

func TestInventoryConfig(t *testing.T) {
	tests := []struct {
		name          string
		cloudPageSize int
		sitePageSize  int
	}{
		{name: "configured Cloud page size and given Core page size", cloudPageSize: 40, sitePageSize: 100},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			siteID := uuid.New()
			conf := &conftypes.Config{}
			conf.Temporal.ClusterID = siteID.String()
			conf.Temporal.TemporalPublishQueue = "cloud"
			conf.Temporal.InventoryCloudPageSize = tt.cloudPageSize
			data := newHealthTestManager(t, conf)
			publisher := mocks.NewClient(t)
			coreClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
			data.Managers.Workflow.Temporal.Publisher = publisher
			data.Managers.CoreGrpc.Client = coreClient

			assert.Equal(t, swa.ManageInventoryConfig{
				SiteID:                siteID,
				CoreGrpcAtomicClient:  coreClient,
				TemporalPublishClient: publisher,
				TemporalPublishQueue:  "cloud",
				SitePageSize:          tt.sitePageSize,
				CloudPageSize:         tt.cloudPageSize,
			}, InventoryConfig(tt.sitePageSize))
		})
	}
}
