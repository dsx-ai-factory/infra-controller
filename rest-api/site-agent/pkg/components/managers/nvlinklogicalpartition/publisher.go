// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package nvlinklogicalpartition

import (
	wfmgr "github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/workflow"
	swa "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
	sww "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/workflow"
)

// RegisterPublisher registers NVLinkLogicalPartition inventory workflow and activity with Temporal
func (api *API) RegisterPublisher() error {
	ManagerAccess.Data.EB.Log.Info().Msg("NVLinkLogicalPartition: Registering inventory workflow and activity")

	// Register DiscoverNVLinkLogicalPartitionInventory workflow
	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterWorkflow(sww.DiscoverNVLinkLogicalPartitionInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("NVLinkLogicalPartition: Successfully registered DiscoverNVLinkLogicalPartitionInventory workflow")

	// Register DiscoverNVLinkLogicalPartitionInventory activity
	inventoryManager := swa.NewManageNVLinkLogicalPartitionInventory(wfmgr.InventoryConfig(InventoryCarbidePageSize))

	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterActivity(inventoryManager.DiscoverNVLinkLogicalPartitionInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("NVLinkLogicalPartition: Successfully registered DiscoverNVLinkLogicalPartitionInventory activity")

	return api.RegisterCron()
}
