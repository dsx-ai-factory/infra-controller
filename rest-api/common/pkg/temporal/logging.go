// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package temporal

import (
	"context"

	"github.com/rs/zerolog"
	"go.temporal.io/sdk/activity"
)

// LoggerWithActivityExecution adds the owning Temporal workflow execution to
// a logger. Callers outside a Temporal activity keep the original logger.
func LoggerWithActivityExecution(ctx context.Context, logger zerolog.Logger) zerolog.Logger {
	if !activity.IsActivity(ctx) {
		return logger
	}
	execution := activity.GetInfo(ctx).WorkflowExecution
	return logger.With().Str("WorkflowID", execution.ID).Str("RunID", execution.RunID).Logger()
}
