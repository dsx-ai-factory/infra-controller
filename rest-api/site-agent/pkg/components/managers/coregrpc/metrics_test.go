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
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	"github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/datatypes/elektratypes"
	"github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/datatypes/managertypes"
)

// TestRPCLogCorrelation checks every log line a failed RPC produces: the
// response line from RecordRpcResponse and the failure lines from
// UpdateGrpcClientState.
func TestRPCLogCorrelation(t *testing.T) {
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
			NewCoreGrpcManager(&elektratypes.Elektra{Managers: managertypes.NewManagerType(), Log: zerolog.New(&logs)}, nil, nil)
			metrics := &grpcClientMetrics{responseLatency: prometheus.NewHistogramVec(
				prometheus.HistogramOpts{Name: "test_latency_seconds"}, []string{"grpc_method", "grpc_status_code"})}

			var info sdkactivity.Info
			record := func(ctx context.Context) error {
				if sdkactivity.IsActivity(ctx) {
					info = sdkactivity.GetInfo(ctx)
				}
				ctx = trace.ContextWithSpanContext(ctx, spanContext)
				metrics.RecordRpcResponse(ctx, "/test.Test/Call", "Unavailable", time.Millisecond)
				(&API{}).UpdateGrpcClientState(ctx, status.Error(codes.Unavailable, "connection refused"))
				return nil
			}
			if tt.inActivity {
				var suite testsuite.WorkflowTestSuite
				env := suite.NewTestActivityEnvironment()
				env.RegisterActivity(record)
				_, err := env.ExecuteActivity(record)
				require.NoError(t, err)
				require.NotEmpty(t, info.WorkflowExecution.ID)
				require.NotEmpty(t, info.WorkflowExecution.RunID)
				require.Positive(t, info.Attempt)
			} else {
				require.NoError(t, record(context.Background()))
			}

			decoder := json.NewDecoder(&logs)
			for _, message := range []string{
				"method=/test.Test/Call, code=Unavailable, duration=1ms",
				"Core gRPC: Failed to send request to server",
				"Core gRPC: Connection down",
			} {
				var entry map[string]any
				require.NoError(t, decoder.Decode(&entry))
				assert.Equal(t, message, entry["message"])
				assert.Equal(t, spanContext.TraceID().String(), entry["trace_id"])
				if !tt.inActivity {
					assert.NotContains(t, entry, "WorkflowID")
					assert.NotContains(t, entry, "RunID")
					assert.NotContains(t, entry, "Attempt")
					continue
				}
				assert.Equal(t, info.WorkflowExecution.ID, entry["WorkflowID"])
				assert.Equal(t, info.WorkflowExecution.RunID, entry["RunID"])
				assert.EqualValues(t, info.Attempt, entry["Attempt"])
			}
			assert.False(t, decoder.More(), "unexpected extra log lines")
		})
	}
}
