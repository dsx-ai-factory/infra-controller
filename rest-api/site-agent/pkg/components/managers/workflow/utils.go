// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package workflow

import (
	"github.com/google/uuid"

	swa "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
)

// InventoryDefaultSchedule is the schedule inventory discovery runs on when the deployment does
// not configure one.
const InventoryDefaultSchedule = "@every 3m"

// EffectiveCronSchedule returns the schedule every inventory discovery cron runs on. The Site
// Agent reports the interval derived from this same value to Cloud, which uses it to decide when
// reported data is stale, so the two must not diverge.
func EffectiveCronSchedule() string {
	if ManagerAccess.Conf.EB.Temporal.TemporalInventorySchedule != "" {
		return ManagerAccess.Conf.EB.Temporal.TemporalInventorySchedule
	}
	return InventoryDefaultSchedule
}

// InventoryConfig returns the settings an inventory activity on the shared collector is built with.
func InventoryConfig(sitePageSize int) swa.ManageInventoryConfig {
	return swa.ManageInventoryConfig{
		SiteID:                uuid.MustParse(ManagerAccess.Conf.EB.Temporal.ClusterID),
		CoreGrpcAtomicClient:  ManagerAccess.Data.EB.Managers.CoreGrpc.Client,
		TemporalPublishClient: ManagerAccess.Data.EB.Managers.Workflow.Temporal.Publisher,
		TemporalPublishQueue:  ManagerAccess.Conf.EB.Temporal.TemporalPublishQueue,
		SitePageSize:          sitePageSize,
		CloudPageSize:         ManagerAccess.Conf.EB.Temporal.InventoryCloudPageSize,
	}
}
