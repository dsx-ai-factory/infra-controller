// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package infinibandpartition

import (
	wfmgr "github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/workflow"
	swa "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
	sww "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/workflow"
)

// RegisterPublisher registers InfiniBandPartition inventory workflow and activity with Temporal
func (api *API) RegisterPublisher() error {
	ManagerAccess.Data.EB.Log.Info().Msg("InfiniBandPartition: Registering inventory workflow and activity")

	// Register DiscoverInfiniBandPartitionInventory workflow
	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterWorkflow(sww.DiscoverInfiniBandPartitionInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("InfiniBandPartition: Successfully registered DiscoverInfiniBandPartitionInventory workflow")

	// Register DiscoverInfiniBandPartitionInventory activity
	inventoryManager := swa.NewManageInfiniBandPartitionInventory(wfmgr.InventoryConfig(InventoryCarbidePageSize))

	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterActivity(inventoryManager.DiscoverInfiniBandPartitionInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("InfiniBandPartition: Successfully registered DiscoverInfiniBandPartitionInventory activity")

	return api.RegisterCron()
}
