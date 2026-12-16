// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package workflow

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"
	"time"

	"github.com/rs/zerolog"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	sdkactivity "go.temporal.io/sdk/activity"
	"go.temporal.io/sdk/testsuite"
	zlogadapter "logur.dev/adapter/zerolog"
	"logur.dev/logur"

	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
)

func TestInvokeGRPCProxy(t *testing.T) {
	cases := []struct {
		name            string
		workflowFn      any
		activityName    string
		fullMethod      string
		activityErr     error
		activityTimeout time.Duration
	}{
		{
			name:         "core",
			workflowFn:   InvokeCoreGRPC,
			activityName: "InvokeCoreGRPCOnSite",
			fullMethod:   "/forge.Forge/Test",
		},
		{
			name:         "flow",
			workflowFn:   InvokeFlowGRPC,
			activityName: "InvokeFlowGRPCOnSite",
			fullMethod:   "/v1.Flow/Version",
		},
		{
			name:            "core activity failure",
			activityTimeout: 3 * time.Second,
			workflowFn:      InvokeCoreGRPC,
			activityName:    "InvokeCoreGRPCOnSite",
			fullMethod:      "/forge.Forge/Test",
			activityErr:     errors.New("backend call failed"),
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var suite testsuite.WorkflowTestSuite
			var logs bytes.Buffer
			setWorkflowTestLogger(&suite, &logs)
			env := suite.NewTestWorkflowEnvironment()
			var activityDeadline time.Time
			var hasActivityDeadline bool
			var workflowID, runID string

			env.RegisterActivityWithOptions(
				func(ctx context.Context, _ grpcproxy.Request) (grpcproxy.Response, error) {
					activityDeadline, hasActivityDeadline = ctx.Deadline()
					execution := sdkactivity.GetInfo(ctx).WorkflowExecution
					workflowID, runID = execution.ID, execution.RunID
					return grpcproxy.Response{}, tc.activityErr
				},
				sdkactivity.RegisterOptions{Name: tc.activityName},
			)

			env.ExecuteWorkflow(tc.workflowFn, grpcproxy.Request{FullMethod: tc.fullMethod, ActivityTimeout: tc.activityTimeout})

			require.True(t, env.IsWorkflowCompleted())
			require.NotEmpty(t, workflowID)
			require.NotEmpty(t, runID)
			wantFields := map[string]string{"Method": tc.fullMethod, "WorkflowID": workflowID, "RunID": runID}
			assertWorkflowLog(t, logs.String(), "Starting workflow", wantFields)
			if tc.activityErr != nil {
				require.ErrorContains(t, env.GetWorkflowError(), tc.activityErr.Error())
				wantFields["Activity"] = tc.activityName
				assertWorkflowLog(t, logs.String(), "Failed to execute activity from workflow", wantFields)
			} else {
				require.NoError(t, env.GetWorkflowError())
				assertWorkflowLog(t, logs.String(), "Completing workflow", wantFields)
			}
			require.True(t, hasActivityDeadline)

			// The deadline must track ActivityStartToCloseTimeout rather than
			// any fixed duration, so tuning the ladder does not require
			// editing this test.
			want := grpcproxy.ActivityStartToCloseTimeout
			if tc.activityTimeout > 0 {
				want = tc.activityTimeout
			}
			remaining := time.Until(activityDeadline)
			assert.Greater(t, remaining, want-time.Second)
			assert.LessOrEqual(t, remaining, want)
		})
	}
}

func setWorkflowTestLogger(suite *testsuite.WorkflowTestSuite, logs *bytes.Buffer) {
	// The test environment does not add execution fields to workflow.GetLogger.
	// Match the production SDK logger using the test environment's execution IDs.
	logger := zerolog.New(zerolog.SyncWriter(logs)).With().Timestamp().
		Str("WorkflowID", "default-test-workflow-id").Str("RunID", "default-test-run-id").Logger()
	suite.SetLogger(logur.LoggerToKV(zlogadapter.New(logger)))
}

func assertWorkflowLog(t *testing.T, logs, message string, wantFields map[string]string) {
	t.Helper()
	for line := range strings.SplitSeq(strings.TrimSpace(logs), "\n") {
		var entry map[string]any
		require.NoError(t, json.Unmarshal([]byte(line), &entry))
		if entry["message"] != message {
			continue
		}
		for key, value := range wantFields {
			assert.Equal(t, value, entry[key], key)
		}
		assert.NotEmpty(t, entry["time"])
		return
	}
	t.Errorf("missing log message %q in:\n%s", message, logs)
}
