// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package networksecuritygroup

import (
	wfmgr "github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/workflow"
	swa "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
	sww "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/workflow"
)

// RegisterPublisher registers NetworkSecurityGroup inventory workflow and activity with Temporal
func (api *API) RegisterPublisher() error {
	ManagerAccess.Data.EB.Log.Info().Msg("NetworkSecurityGroup: Registering inventory workflow and activity")

	// Register DiscoverNetworkSecurityGroupInventory workflow
	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterWorkflow(sww.DiscoverNetworkSecurityGroupInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("NetworkSecurityGroup: Successfully registered DiscoverNetworkSecurityGroupInventory workflow")

	// Register DiscoverNetworkSecurityGroupInventory activity
	inventoryManager := swa.NewManageNetworkSecurityGroupInventory(wfmgr.InventoryConfig(InventoryCarbidePageSize))

	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterActivity(inventoryManager.DiscoverNetworkSecurityGroupInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("NetworkSecurityGroup: Successfully registered DiscoverNetworkSecurityGroupInventory activity")

	return api.RegisterCron()
}
