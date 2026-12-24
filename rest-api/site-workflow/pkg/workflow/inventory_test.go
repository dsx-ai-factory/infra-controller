// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package workflow

import (
	"context"
	"testing"
	"time"

	iActivity "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	sdkactivity "go.temporal.io/sdk/activity"
	"go.temporal.io/sdk/testsuite"
)

// TestInventoryActivityStartToCloseTimeout pins the activity deadline of every inventory
// discovery workflow that uses inventoryActivityStartToCloseTimeout.
func TestInventoryActivityStartToCloseTimeout(t *testing.T) {
	tests := []struct {
		name     string
		workflow any
		activity any
	}{
		{
			name:     "CollectAndPublishMachineInventory",
			workflow: CollectAndPublishMachineInventory,
			activity: new(iActivity.ManageMachineInventory).CollectAndPublishMachineInventory,
		},
		{
			name:     "DiscoverDhcpOptionSetInventory",
			workflow: DiscoverDhcpOptionSetInventory,
			activity: new(iActivity.ManageDhcpOptionSetInventory).DiscoverDhcpOptionSetInventory,
		},
		{
			name:     "DiscoverDpuExtensionServiceInventory",
			workflow: DiscoverDpuExtensionServiceInventory,
			activity: new(iActivity.ManageDpuExtensionServiceInventory).DiscoverDpuExtensionServiceInventory,
		},
		{
			name:     "DiscoverExpectedMachineInventory",
			workflow: DiscoverExpectedMachineInventory,
			activity: new(iActivity.ManageExpectedMachineInventory).DiscoverExpectedMachineInventory,
		},
		{
			name:     "DiscoverExpectedPowerShelfInventory",
			workflow: DiscoverExpectedPowerShelfInventory,
			activity: new(iActivity.ManageExpectedPowerShelfInventory).DiscoverExpectedPowerShelfInventory,
		},
		{
			name:     "DiscoverExpectedRackGroupInventory",
			workflow: DiscoverExpectedRackGroupInventory,
			activity: new(iActivity.ManageExpectedRackGroupInventory).DiscoverExpectedRackGroupInventory,
		},
		{
			name:     "DiscoverExpectedRackInventory",
			workflow: DiscoverExpectedRackInventory,
			activity: new(iActivity.ManageExpectedRackInventory).DiscoverExpectedRackInventory,
		},
		{
			name:     "DiscoverExpectedSwitchInventory",
			workflow: DiscoverExpectedSwitchInventory,
			activity: new(iActivity.ManageExpectedSwitchInventory).DiscoverExpectedSwitchInventory,
		},
		{
			name:     "DiscoverInfiniBandPartitionInventory",
			workflow: DiscoverInfiniBandPartitionInventory,
			activity: new(iActivity.ManageInfiniBandPartitionInventory).DiscoverInfiniBandPartitionInventory,
		},
		{
			name:     "DiscoverInstanceInventory",
			workflow: DiscoverInstanceInventory,
			activity: new(iActivity.ManageInstanceInventory).DiscoverInstanceInventory,
		},
		{
			name:     "DiscoverInstanceTypeInventory",
			workflow: DiscoverInstanceTypeInventory,
			activity: new(iActivity.ManageInstanceTypeInventory).DiscoverInstanceTypeInventory,
		},
		{
			name:     "DiscoverIpxeTemplateInventory",
			workflow: DiscoverIpxeTemplateInventory,
			activity: new(iActivity.ManageIpxeTemplateInventory).DiscoverIpxeTemplateInventory,
		},
		{
			name:     "DiscoverNVLinkLogicalPartitionInventory",
			workflow: DiscoverNVLinkLogicalPartitionInventory,
			activity: new(iActivity.ManageNVLinkLogicalPartitionInventory).DiscoverNVLinkLogicalPartitionInventory,
		},
		{
			name:     "DiscoverNetworkSecurityGroupInventory",
			workflow: DiscoverNetworkSecurityGroupInventory,
			activity: new(iActivity.ManageNetworkSecurityGroupInventory).DiscoverNetworkSecurityGroupInventory,
		},
		{
			name:     "DiscoverOperatingSystemInventory",
			workflow: DiscoverOperatingSystemInventory,
			activity: new(iActivity.ManageOperatingSystemInventory).DiscoverOperatingSystemInventory,
		},
		{
			name:     "DiscoverOsImageInventory",
			workflow: DiscoverOsImageInventory,
			activity: new(iActivity.ManageOsImageInventory).DiscoverOsImageInventory,
		},
		{
			name:     "DiscoverSSHKeyGroupInventory",
			workflow: DiscoverSSHKeyGroupInventory,
			activity: new(iActivity.ManageSSHKeyGroupInventory).DiscoverSSHKeyGroupInventory,
		},
		{
			name:     "DiscoverSiteConfigInventory",
			workflow: DiscoverSiteConfigInventory,
			activity: new(iActivity.ManageSiteConfigInventory).DiscoverSiteConfigInventory,
		},
		{
			name:     "DiscoverSkuInventory",
			workflow: DiscoverSkuInventory,
			activity: new(iActivity.ManageSkuInventory).DiscoverSkuInventory,
		},
		{
			name:     "DiscoverSpectrumXPartitionInventory",
			workflow: DiscoverSpectrumXPartitionInventory,
			activity: new(iActivity.ManageSpectrumXPartitionInventory).DiscoverSpectrumXPartitionInventory,
		},
		{
			name:     "DiscoverSubnetInventory",
			workflow: DiscoverSubnetInventory,
			activity: new(iActivity.ManageSubnetInventory).DiscoverSubnetInventory,
		},
		{
			name:     "DiscoverTenantInventory",
			workflow: DiscoverTenantInventory,
			activity: new(iActivity.ManageTenantInventory).DiscoverTenantInventory,
		},
		{
			name:     "DiscoverVPCInventory",
			workflow: DiscoverVPCInventory,
			activity: new(iActivity.ManageVPCInventory).DiscoverVPCInventory,
		},
		{
			name:     "DiscoverVpcPeeringInventory",
			workflow: DiscoverVpcPeeringInventory,
			activity: new(iActivity.ManageVpcPeeringInventory).DiscoverVpcPeeringInventory,
		},
		{
			name:     "DiscoverVpcPrefixInventory",
			workflow: DiscoverVpcPrefixInventory,
			activity: new(iActivity.ManageVpcPrefixInventory).DiscoverVpcPrefixInventory,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var suite testsuite.WorkflowTestSuite
			env := suite.NewTestWorkflowEnvironment()
			env.RegisterActivity(tt.activity)
			var timeout time.Duration
			env.OnActivity(tt.activity, mock.Anything).Return(func(ctx context.Context) error {
				timeout = sdkactivity.GetInfo(ctx).StartToCloseTimeout
				return nil
			})

			env.ExecuteWorkflow(tt.workflow)

			require.True(t, env.IsWorkflowCompleted())
			require.NoError(t, env.GetWorkflowError())
			require.Equal(t, 9*time.Minute, timeout)
			env.AssertExpectations(t)
		})
	}
}
