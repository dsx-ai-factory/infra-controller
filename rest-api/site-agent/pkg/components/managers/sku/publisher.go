// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package sku

import (
	wfmgr "github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/workflow"
	swa "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
	sww "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/workflow"
)

// RegisterPublisher registers SKU inventory workflow and activity with Temporal
func (api *API) RegisterPublisher() error {
	ManagerAccess.Data.EB.Log.Info().Msg("SKU: Registering inventory workflow and activity")

	// Register DiscoverSkuInventory workflow
	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterWorkflow(sww.DiscoverSkuInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("SKU: Successfully registered DiscoverSkuInventory workflow")

	// Register DiscoverSkuInventory activity
	inventoryManager := swa.NewManageSkuInventory(wfmgr.InventoryConfig(InventoryCarbidePageSize))

	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterActivity(inventoryManager.DiscoverSkuInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("SKU: Successfully registered DiscoverSkuInventory activity")

	return api.RegisterCron()
}
