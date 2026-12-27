// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package vpc

import (
	wfmgr "github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/workflow"
	swa "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
	sww "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/workflow"
)

// RegisterPublisher registers VPC inventory workflow and activity with Temporal
func (api *API) RegisterPublisher() error {
	ManagerAccess.Data.EB.Log.Info().Msg("VPC: Registering inventory workflow and activity")

	// Register DiscoverVPCInventory workflow
	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterWorkflow(sww.DiscoverVPCInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("VPC: Successfully registered DiscoverVPCInventory workflow")

	// Register DiscoverVPCInventory activity
	inventoryManager := swa.NewManageVPCInventory(wfmgr.InventoryConfig(InventoryCarbidePageSize))

	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterActivity(inventoryManager.DiscoverVPCInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("VPC: Successfully registered DiscoverVPCInventory activity")

	return api.RegisterCron()
}
