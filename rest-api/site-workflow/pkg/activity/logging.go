// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package activity

import (
	"context"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	ctemporal "github.com/NVIDIA/infra-controller/rest-api/common/pkg/temporal"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
)

func activityLogger(ctx context.Context, name string) zerolog.Context {
	logger := ctemporal.LoggerWithActivityExecution(ctx, log.Logger)
	return cotel.LoggerWithTrace(ctx, logger).With().Str("Activity", name)
}
