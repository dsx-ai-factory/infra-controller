// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package coregrpc

import (
	"bytes"
	"context"
	"encoding/json"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus"
	"github.com/rs/zerolog"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"go.opentelemetry.io/otel/trace"
	sdkactivity "go.temporal.io/sdk/activity"
	"go.temporal.io/sdk/testsuite"

	"github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/datatypes/elektratypes"
)

func TestGrpcClientMetrics_RecordRpcResponse(t *testing.T) {
	spanContext := trace.NewSpanContext(trace.SpanContextConfig{TraceID: trace.TraceID{1}, SpanID: trace.SpanID{2}})
	tests := []struct {
		name string
		// inActivity runs the call inside a Temporal test activity.
		inActivity bool
	}{
		{name: "activity call carries its workflow execution and attempt", inActivity: true},
		{name: "call outside an activity keeps only the trace id"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			previousAccess := ManagerAccess
			t.Cleanup(func() { ManagerAccess = previousAccess })
			var logs bytes.Buffer
			NewCoreGrpcManager(&elektratypes.Elektra{Log: zerolog.New(&logs)}, nil, nil)
			metrics := &grpcClientMetrics{responseLatency: prometheus.NewHistogramVec(
				prometheus.HistogramOpts{Name: "test_latency_seconds"}, []string{"grpc_method", "grpc_status_code"})}

			var info sdkactivity.Info
			record := func(ctx context.Context) error {
				if sdkactivity.IsActivity(ctx) {
					info = sdkactivity.GetInfo(ctx)
				}
				metrics.RecordRpcResponse(trace.ContextWithSpanContext(ctx, spanContext), "/test.Test/Call", "OK", time.Millisecond)
				return nil
			}
			if tt.inActivity {
				var suite testsuite.WorkflowTestSuite
				env := suite.NewTestActivityEnvironment()
				env.RegisterActivity(record)
				_, err := env.ExecuteActivity(record)
				require.NoError(t, err)
			} else {
				require.NoError(t, record(context.Background()))
			}

			var entry map[string]any
			require.NoError(t, json.Unmarshal(logs.Bytes(), &entry))
			assert.Equal(t, spanContext.TraceID().String(), entry["trace_id"])
			if !tt.inActivity {
				assert.NotContains(t, entry, "WorkflowID")
				assert.NotContains(t, entry, "RunID")
				assert.NotContains(t, entry, "Attempt")
				return
			}
			require.NotEmpty(t, info.WorkflowExecution.ID)
			require.NotEmpty(t, info.WorkflowExecution.RunID)
			require.Positive(t, info.Attempt)
			assert.Equal(t, info.WorkflowExecution.ID, entry["WorkflowID"])
			assert.Equal(t, info.WorkflowExecution.RunID, entry["RunID"])
			assert.EqualValues(t, info.Attempt, entry["Attempt"])
		})
	}
}
