// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package tenant

import (
	wfmgr "github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/workflow"
	swa "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
	sww "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/workflow"
)

// RegisterPublisher registers Tenant inventory workflow and activity with Temporal
func (api *API) RegisterPublisher() error {
	ManagerAccess.Data.EB.Log.Info().Msg("Tenant: Registering inventory workflow and activity")

	// Register DiscoverTenantInventory workflow
	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterWorkflow(sww.DiscoverTenantInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("Tenant: Successfully registered DiscoverTenantInventory workflow")

	// Register DiscoverTenantInventory activity
	tenantInventoryManager := swa.NewManageTenantInventory(wfmgr.InventoryConfig(InventoryCarbidePageSize))

	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterActivity(tenantInventoryManager.DiscoverTenantInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("Tenant: Successfully registered DiscoverTenantInventory activity")

	return api.RegisterCron()
}
