// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package machine

import (
	wfmgr "github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/workflow"
	swa "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
	sww "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/workflow"
)

// RegisterPublisher registers Machine inventory workflow and activity with Temporal
func (api *API) RegisterPublisher() error {
	ManagerAccess.Data.EB.Log.Info().Msg("Machine: Registering inventory workflow and activity")

	// Register CollectAndPublishMachineInventory workflow
	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterWorkflow(sww.CollectAndPublishMachineInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("Machine: Successfully registered CollectAndPublishMachineInventory workflow")

	// Register CollectAndPublishMachineInventory activity
	machineInventoryManager := swa.NewManageMachineInventory(wfmgr.InventoryConfig(InventoryCarbidePageSize))

	ManagerAccess.Data.EB.Managers.Workflow.Temporal.Worker.RegisterActivity(machineInventoryManager.CollectAndPublishMachineInventory)
	ManagerAccess.Data.EB.Log.Info().Msg("Machine: Successfully registered CollectAndPublishMachineInventory activity")

	api.RegisterCron()
	return nil
}
