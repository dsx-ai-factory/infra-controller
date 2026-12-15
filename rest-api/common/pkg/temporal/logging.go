// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package temporal

import (
	"context"

	"github.com/rs/zerolog"
	"go.temporal.io/sdk/activity"
)

// LoggerWithActivityExecution adds the owning Temporal workflow execution and
// the activity attempt to a logger, so each retry of an activity can be told
// apart. Callers outside a Temporal activity keep the original logger.
func LoggerWithActivityExecution(ctx context.Context, logger zerolog.Logger) zerolog.Logger {
	if !activity.IsActivity(ctx) {
		return logger
	}
	info := activity.GetInfo(ctx)
	return logger.With().
		Str("WorkflowID", info.WorkflowExecution.ID).
		Str("RunID", info.WorkflowExecution.RunID).
		Int32("Attempt", info.Attempt).
		Logger()
}
