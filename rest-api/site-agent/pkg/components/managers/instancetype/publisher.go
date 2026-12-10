// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package instancetype

import (
	wfmgr "github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/workflow"
	swa "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
	sww "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/workflow"
)

// RegisterPublisher registers InstanceType inventory workflow and activity with Temporal
func (api *API) RegisterPublisher() error {
	ManagerAccess.Data.EB.Log.Info().Msg("InstanceType: Registering inventory workflow and activity")

	// Register DiscoverInstanceTypeInventory workflow
	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterWorkflow(sww.DiscoverInstanceTypeInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("InstanceType: Successfully registered DiscoverInstanceTypeInventory workflow")

	// Register DiscoverInstanceTypeInventory activity
	inventoryManager := swa.NewManageInstanceTypeInventory(wfmgr.InventoryConfig(InventoryCarbidePageSize))

	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterActivity(inventoryManager.DiscoverInstanceTypeInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("InstanceType: Successfully registered DiscoverInstanceTypeInventory activity")

	return api.RegisterCron()
}
