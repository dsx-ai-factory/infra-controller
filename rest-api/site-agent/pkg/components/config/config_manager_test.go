// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package config

import (
	"os"
	"testing"

	"github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/conftypes"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestValidateInventorySchedule(t *testing.T) {
	tests := []struct {
		name     string
		schedule string
		wantErr  string
	}{
		{
			// Empty falls back to the built-in default, which is inside the cap.
			name:     "empty schedule is accepted",
			schedule: "",
		},
		{
			name:     "a schedule faster than the maximum is accepted",
			schedule: "@every 1m",
		},
		{
			name:     "a schedule at the maximum is accepted",
			schedule: "@every 5m",
		},
		{
			name:     "a schedule slower than the maximum is rejected",
			schedule: "@every 6m",
			wantErr:  "slower than the 5m0s maximum",
		},
		{
			// Its gaps alternate 8h and 16h, so no single interval describes it.
			name:     "a field expression is rejected",
			schedule: "0 9,17 * * *",
			wantErr:  `must be an "@every" duration`,
		},
		{
			name:     "an unparseable schedule is rejected",
			schedule: "not-a-schedule",
			wantErr:  `must be an "@every" duration`,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			err := validateInventorySchedule(tt.schedule)
			if tt.wantErr == "" {
				require.NoError(t, err)

				return
			}
			require.Error(t, err)
			assert.Contains(t, err.Error(), tt.wantErr)
		})
	}
}

func TestValidateTemporalWorkerConfig(t *testing.T) {
	tests := []struct {
		name                  string
		activityPollers       int
		workflowTaskPollers   int
		activityExecutionSize int
		wantErr               string
	}{
		{
			name:                  "the defaults are accepted",
			activityPollers:       conftypes.DefaultWorkerMaxConcurrentActivityPollers,
			workflowTaskPollers:   conftypes.DefaultWorkerMaxConcurrentWorkflowTaskPollers,
			activityExecutionSize: conftypes.DefaultWorkerMaxConcurrentActivityExecutionSize,
		},
		{
			name:                  "every option at its minimum is accepted",
			activityPollers:       1,
			workflowTaskPollers:   2,
			activityExecutionSize: 1,
		},
		{
			name:                  "every option at its maximum is accepted",
			activityPollers:       20,
			workflowTaskPollers:   20,
			activityExecutionSize: 1000,
		},
		{
			name:                  "zero activity task pollers are rejected",
			activityPollers:       0,
			workflowTaskPollers:   10,
			activityExecutionSize: 128,
			wantErr:               "TEMPORAL_WORKER_MAX_CONCURRENT_ACTIVITY_POLLERS (flag -temporalWorkerMaxConcurrentActivityPollers) 0 must be between 1 and 20",
		},
		{
			name:                  "activity task pollers above the maximum are rejected",
			activityPollers:       21,
			workflowTaskPollers:   10,
			activityExecutionSize: 128,
			wantErr:               "TEMPORAL_WORKER_MAX_CONCURRENT_ACTIVITY_POLLERS (flag -temporalWorkerMaxConcurrentActivityPollers) 21 must be between 1 and 20",
		},
		{
			// The Temporal SDK panics on one workflow task poller.
			name:                  "one workflow task poller is rejected",
			activityPollers:       10,
			workflowTaskPollers:   1,
			activityExecutionSize: 128,
			wantErr:               "TEMPORAL_WORKER_MAX_CONCURRENT_WORKFLOW_TASK_POLLERS (flag -temporalWorkerMaxConcurrentWorkflowTaskPollers) 1 must be between 2 and 20",
		},
		{
			name:                  "workflow task pollers above the maximum are rejected",
			activityPollers:       10,
			workflowTaskPollers:   21,
			activityExecutionSize: 128,
			wantErr:               "TEMPORAL_WORKER_MAX_CONCURRENT_WORKFLOW_TASK_POLLERS (flag -temporalWorkerMaxConcurrentWorkflowTaskPollers) 21 must be between 2 and 20",
		},
		{
			name:                  "a zero activity execution size is rejected",
			activityPollers:       10,
			workflowTaskPollers:   10,
			activityExecutionSize: 0,
			wantErr:               "TEMPORAL_WORKER_MAX_CONCURRENT_ACTIVITY_EXECUTION_SIZE (flag -temporalWorkerMaxConcurrentActivityExecutionSize) 0 must be between 1 and 1000",
		},
		{
			name:                  "an activity execution size above the maximum is rejected",
			activityPollers:       10,
			workflowTaskPollers:   10,
			activityExecutionSize: 1001,
			wantErr:               "TEMPORAL_WORKER_MAX_CONCURRENT_ACTIVITY_EXECUTION_SIZE (flag -temporalWorkerMaxConcurrentActivityExecutionSize) 1001 must be between 1 and 1000",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			err := validateTemporalWorkerConfig(conftypes.TemporalConfig{
				WorkerMaxConcurrentActivityPollers:       tt.activityPollers,
				WorkerMaxConcurrentWorkflowTaskPollers:   tt.workflowTaskPollers,
				WorkerMaxConcurrentActivityExecutionSize: tt.activityExecutionSize,
			})
			if tt.wantErr == "" {
				require.NoError(t, err)

				return
			}
			require.EqualError(t, err, tt.wantErr)
		})
	}
}

func TestIntFromEnv(t *testing.T) {
	const variable = "SITE_AGENT_INT_FROM_ENV_TEST"
	const fallback = 7

	tests := []struct {
		name    string
		set     bool
		value   string
		want    int
		wantErr string
	}{
		{
			name: "an unset variable returns the fallback",
			want: fallback,
		},
		{
			name: "an empty variable returns the fallback",
			set:  true,
			want: fallback,
		},
		{
			name:  "an integer is returned",
			set:   true,
			value: "15",
			want:  15,
		},
		{
			name:    "a non-integer is rejected with the variable name",
			set:     true,
			value:   "abc",
			wantErr: `SITE_AGENT_INT_FROM_ENV_TEST "abc" is not a valid integer`,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			// Setenv restores the variable after the row, so the unset row can clear it.
			t.Setenv(variable, tt.value)
			if !tt.set {
				require.NoError(t, os.Unsetenv(variable))
			}

			got, err := intFromEnv(variable, fallback)
			if tt.wantErr != "" {
				require.EqualError(t, err, tt.wantErr)

				return
			}
			require.NoError(t, err)
			assert.Equal(t, tt.want, got)
		})
	}
}
