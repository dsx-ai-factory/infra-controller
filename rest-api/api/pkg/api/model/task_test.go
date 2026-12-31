// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"net/url"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
	"github.com/NVIDIA/infra-controller/rest-api/sdk/standard"
)

func TestAPITaskStats_FromProto(t *testing.T) {
	tests := []struct {
		name    string
		initial APITaskStats
		stats   *flowv1.TaskStats
		want    APITaskStats
	}{
		{
			name: "nil stats clear counts",
			initial: APITaskStats{
				PendingTaskCount: 2,
				ActiveTaskCount:  3,
			},
			want: APITaskStats{},
		},
		{
			name: "combines waiting and pending counts",
			stats: &flowv1.TaskStats{
				WaitingTaskCount: 2,
				PendingTaskCount: 3,
				RunningTaskCount: 4,
			},
			want: APITaskStats{
				PendingTaskCount: 5,
				ActiveTaskCount:  4,
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := tt.initial
			got.FromProto(tt.stats)
			assert.Equal(t, tt.want, got)
		})
	}
}

func TestNewAPITask(t *testing.T) {
	tests := []struct {
		name     string
		task     *flowv1.Task
		expected *APITask
	}{
		{
			name:     "nil task returns empty APITask",
			task:     nil,
			expected: &APITask{},
		},
		{
			name: "task with all fields",
			task: &flowv1.Task{
				Id:          &flowv1.UUID{Id: "task-123"},
				Operation:   "power_on",
				RackId:      &flowv1.UUID{Id: "rack-456"},
				Description: "Power on rack components",
				Status:      flowv1.TaskStatus_TASK_STATUS_RUNNING,
				Message:     "Processing 3 of 5 components",
			},
			expected: &APITask{
				ID:          "task-123",
				Status:      "Running",
				Description: "Power on rack components",
				Message:     "Processing 3 of 5 components",
			},
		},
		{
			name: "task with pending status",
			task: &flowv1.Task{
				Id:          &flowv1.UUID{Id: "task-001"},
				Description: "Firmware upgrade",
				Status:      flowv1.TaskStatus_TASK_STATUS_PENDING,
			},
			expected: &APITask{
				ID:          "task-001",
				Status:      "Pending",
				Description: "Firmware upgrade",
			},
		},
		{
			name: "task with completed status maps to succeeded",
			task: &flowv1.Task{
				Id:          &flowv1.UUID{Id: "task-002"},
				Description: "Bring up rack",
				Status:      flowv1.TaskStatus_TASK_STATUS_COMPLETED,
				Message:     "All components ready",
			},
			expected: &APITask{
				ID:          "task-002",
				Status:      "Succeeded",
				Description: "Bring up rack",
				Message:     "All components ready",
			},
		},
		{
			name: "task with failed status",
			task: &flowv1.Task{
				Id:          &flowv1.UUID{Id: "task-003"},
				Description: "Power off rack",
				Status:      flowv1.TaskStatus_TASK_STATUS_FAILED,
				Message:     "BMC unreachable",
			},
			expected: &APITask{
				ID:          "task-003",
				Status:      "Failed",
				Description: "Power off rack",
				Message:     "BMC unreachable",
			},
		},
		{
			name: "task with unknown status",
			task: &flowv1.Task{
				Id:     &flowv1.UUID{Id: "task-004"},
				Status: flowv1.TaskStatus_TASK_STATUS_UNKNOWN,
			},
			expected: &APITask{
				ID:     "task-004",
				Status: "Unknown",
			},
		},
		{
			name: "task with nil ID",
			task: &flowv1.Task{
				Description: "Orphan task",
				Status:      flowv1.TaskStatus_TASK_STATUS_PENDING,
			},
			expected: &APITask{
				Status:      "Pending",
				Description: "Orphan task",
			},
		},
		{
			name: "task with terminated status",
			task: &flowv1.Task{
				Id:      &flowv1.UUID{Id: "task-005"},
				Status:  flowv1.TaskStatus_TASK_STATUS_TERMINATED,
				Message: "Expired: queue timeout reached",
			},
			expected: &APITask{
				ID:      "task-005",
				Status:  "Terminated",
				Message: "Expired: queue timeout reached",
			},
		},
		{
			name: "task with waiting status is pending in REST",
			task: &flowv1.Task{
				Id:     &flowv1.UUID{Id: "task-006"},
				Status: flowv1.TaskStatus_TASK_STATUS_WAITING,
			},
			expected: &APITask{
				ID:     "task-006",
				Status: "Pending",
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			result := NewAPITask(tt.task)
			assert.NotNil(t, result)
			assert.Equal(t, tt.expected.ID, result.ID)
			assert.Equal(t, tt.expected.Status, result.Status)
			assert.Equal(t, tt.expected.Description, result.Description)
			assert.Equal(t, tt.expected.Message, result.Message)
			assert.Nil(t, result.Started)
			assert.Nil(t, result.Finished)
			assert.Nil(t, result.RuleID)
		})
	}
}

func TestNewAPIRackTask_RuleID(t *testing.T) {
	t.Run("nil applied_rule_id leaves RuleID unset", func(t *testing.T) {
		got := NewAPITask(&flowv1.Task{
			Id:     &flowv1.UUID{Id: "task-a"},
			Status: flowv1.TaskStatus_TASK_STATUS_RUNNING,
		})
		assert.Nil(t, got.RuleID)
	})
	t.Run("empty-string id is treated as unset", func(t *testing.T) {
		got := NewAPITask(&flowv1.Task{
			Id:            &flowv1.UUID{Id: "task-b"},
			Status:        flowv1.TaskStatus_TASK_STATUS_RUNNING,
			AppliedRuleId: &flowv1.UUID{Id: ""},
		})
		assert.Nil(t, got.RuleID)
	})
	t.Run("non-empty id is surfaced", func(t *testing.T) {
		got := NewAPITask(&flowv1.Task{
			Id:            &flowv1.UUID{Id: "task-c"},
			Status:        flowv1.TaskStatus_TASK_STATUS_RUNNING,
			AppliedRuleId: &flowv1.UUID{Id: "550e8400-e29b-41d4-a716-446655440000"},
		})
		require.NotNil(t, got.RuleID)
		assert.Equal(t, "550e8400-e29b-41d4-a716-446655440000", *got.RuleID)
	})
}

func TestNewAPIRackTask_Timestamps(t *testing.T) {
	createdTime := time.Date(2026, 1, 1, 9, 0, 0, 0, time.UTC)
	updatedTime := time.Date(2026, 1, 1, 9, 30, 0, 0, time.UTC)
	startTime := time.Date(2026, 1, 1, 10, 0, 0, 0, time.UTC)
	endTime := time.Date(2026, 1, 1, 11, 0, 0, 0, time.UTC)

	task := &flowv1.Task{
		Id:         &flowv1.UUID{Id: "task-ts"},
		Status:     flowv1.TaskStatus_TASK_STATUS_COMPLETED,
		CreatedAt:  timestamppb.New(createdTime),
		UpdatedAt:  timestamppb.New(updatedTime),
		StartedAt:  timestamppb.New(startTime),
		FinishedAt: timestamppb.New(endTime),
	}

	result := NewAPITask(task)

	assert.True(t, result.Created.Equal(createdTime))
	assert.True(t, result.Updated.Equal(updatedTime))
	assert.NotNil(t, result.Started)
	assert.NotNil(t, result.Finished)
	assert.True(t, result.Started.Equal(startTime))
	assert.True(t, result.Finished.Equal(endTime))
}

func TestNewAPITask_Report(t *testing.T) {
	t.Run("report omitted by default", func(t *testing.T) {
		task := &flowv1.Task{
			Id:     &flowv1.UUID{Id: "task-rep-1"},
			Status: flowv1.TaskStatus_TASK_STATUS_RUNNING,
			Report: `{"version":1,"stages":[]}`,
		}

		result := NewAPITask(task)

		assert.Nil(t, result.Report, "Report must default to nil so the JSON field is omitted")
	})

	t.Run("WithTaskReport decodes a v1 payload into the typed struct with camelCase keys", func(t *testing.T) {
		body := `{
			"version": 1,
			"stages": [
				{
					"number": 1,
					"status": "completed",
					"started_at": "2026-06-08T18:00:00Z",
					"finished_at": "2026-06-08T18:00:42Z",
					"steps": [
						{
							"component_type": "Compute",
							"status": "completed",
							"total_components": 4,
							"completed_components": 3,
							"failed_components": 1,
							"started_at": "2026-06-08T18:00:00Z",
							"finished_at": "2026-06-08T18:00:42Z"
						}
					]
				}
			]
		}`
		task := &flowv1.Task{
			Id:     &flowv1.UUID{Id: "task-rep-2"},
			Status: flowv1.TaskStatus_TASK_STATUS_RUNNING,
			Report: body,
		}

		result := NewAPITask(task, WithTaskReport())

		require.NotNil(t, result.Report)
		assert.Equal(t, 1, result.Report.Version)
		require.Len(t, result.Report.Stages, 1)
		assert.Equal(t, 1, result.Report.Stages[0].Number)
		assert.Equal(t, APITaskReportV1StatusCompleted, result.Report.Stages[0].Status)
		require.Len(t, result.Report.Stages[0].Steps, 1)
		assert.Equal(t, "Compute", result.Report.Stages[0].Steps[0].ComponentType)
		assert.Equal(t, 4, result.Report.Stages[0].Steps[0].TotalComponents)
		assert.Equal(t, 3, result.Report.Stages[0].Steps[0].SucceededComponents)
		assert.Equal(t, 1, result.Report.Stages[0].Steps[0].FailedComponents)
		assert.Equal(t, "2026-06-08T18:00:00Z", result.Report.Stages[0].Steps[0].StartedAt)

		// Round-trip through json.Marshal to verify camelCase keys land on the wire.
		out, err := json.Marshal(result.Report)
		require.NoError(t, err)
		var wire map[string]any
		require.NoError(t, json.Unmarshal(out, &wire))
		stages := wire["stages"].([]any)
		step := stages[0].(map[string]any)["steps"].([]any)[0].(map[string]any)
		assert.Contains(t, step, "componentType", "must use camelCase on the wire, not component_type")
		assert.Contains(t, step, "totalComponents")
		assert.Contains(t, step, "succeededComponents")
		assert.NotContains(t, step, "completedComponents")
		assert.Contains(t, step, "failedComponents")
		assert.Contains(t, step, "startedAt")
		assert.NotContains(t, step, "component_type")
	})

	t.Run("report counters are present even for legacy and zero-valued reports", func(t *testing.T) {
		for _, tc := range []struct {
			name                     string
			status                   string
			fields                   string
			total, completed, failed float64
		}{
			{name: "legacy skipped step", status: "skipped"},
			{name: "successful poll", status: "completed", fields: `,"total_components":2,"completed_components":2`, total: 2, completed: 2},
			{name: "failed poll", status: "failed", fields: `,"total_components":2,"failed_components":2`, total: 2, failed: 2},
		} {
			t.Run(tc.name, func(t *testing.T) {
				task := &flowv1.Task{Report: `{"version":1,"stages":[{"number":1,"steps":[{"component_type":"Compute","status":"` + tc.status + `"` + tc.fields + `}]}]}`}
				result := NewAPITask(task, WithTaskReport())
				require.NotNil(t, result.Report)
				out, err := json.Marshal(result)
				require.NoError(t, err)
				var wire map[string]any
				require.NoError(t, json.Unmarshal(out, &wire))
				stage := wire["report"].(map[string]any)["stages"].([]any)[0].(map[string]any)
				step := stage["steps"].([]any)[0].(map[string]any)
				assert.Equal(t, tc.total, step["totalComponents"])
				assert.Equal(t, tc.completed, step["succeededComponents"])
				assert.NotContains(t, step, "completedComponents")
				assert.Equal(t, tc.failed, step["failedComponents"])
				stepJSON, err := json.Marshal(step)
				require.NoError(t, err)
				var sdkStep standard.TaskReportV1Step
				require.NoError(t, json.Unmarshal(stepJSON, &sdkStep))
				assert.Equal(t, int32(tc.total), sdkStep.GetTotalComponents())
				assert.Equal(t, int32(tc.completed), sdkStep.GetSucceededComponents())
				assert.Equal(t, int32(tc.failed), sdkStep.GetFailedComponents())
			})
		}
	})

	t.Run("WithTaskReport on empty proto report yields nil", func(t *testing.T) {
		task := &flowv1.Task{
			Id:     &flowv1.UUID{Id: "task-rep-3"},
			Status: flowv1.TaskStatus_TASK_STATUS_PENDING,
		}

		result := NewAPITask(task, WithTaskReport())

		assert.Nil(t, result.Report, "Empty proto report must not surface as an empty JSON value")
	})

	t.Run("WithTaskReport on malformed JSON yields nil", func(t *testing.T) {
		task := &flowv1.Task{
			Id:     &flowv1.UUID{Id: "task-rep-4"},
			Status: flowv1.TaskStatus_TASK_STATUS_RUNNING,
			Report: `{`,
		}

		result := NewAPITask(task, WithTaskReport())

		assert.Nil(t, result.Report, "Malformed report must not surface as a partial struct")
	})

	t.Run("WithTaskReport on non-v1 payload yields nil", func(t *testing.T) {
		task := &flowv1.Task{
			Id:     &flowv1.UUID{Id: "task-rep-5"},
			Status: flowv1.TaskStatus_TASK_STATUS_RUNNING,
			Report: `{"version":2,"stages":[]}`,
		}

		result := NewAPITask(task, WithTaskReport())

		assert.Nil(t, result.Report, "v2+ payload must not be exposed behind the v1 contract")
	})
}

func TestAPIGetTasksRequest_TaskOptions(t *testing.T) {
	t.Run("default request yields no options", func(t *testing.T) {
		req := APIGetTasksRequest{SiteID: "s"}
		assert.Empty(t, req.TaskOptions())
	})

	t.Run("includeReport=true yields WithTaskReport()", func(t *testing.T) {
		req := APIGetTasksRequest{SiteID: "s", IncludeReport: true}
		opts := req.TaskOptions()
		require.Len(t, opts, 1)

		// The option must decode Task.report when the proto report is non-empty.
		task := &flowv1.Task{
			Id:     &flowv1.UUID{Id: "task-built"},
			Status: flowv1.TaskStatus_TASK_STATUS_RUNNING,
			Report: `{"version":1,"stages":[]}`,
		}
		got := NewAPITask(task, opts...)
		require.NotNil(t, got.Report)
		assert.Equal(t, 1, got.Report.Version)
	})
}

func TestAPIGetTaskRequest_Validate(t *testing.T) {
	tests := []struct {
		name    string
		request APIGetTaskRequest
		wantErr bool
	}{
		{
			name:    "valid request",
			request: APIGetTaskRequest{SiteID: "550e8400-e29b-41d4-a716-446655440000"},
			wantErr: false,
		},
		{
			name:    "missing siteId",
			request: APIGetTaskRequest{},
			wantErr: true,
		},
		{
			name:    "empty siteId",
			request: APIGetTaskRequest{SiteID: ""},
			wantErr: true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			err := tt.request.Validate()
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestAPITaskReportV1_UnmarshalJSON(t *testing.T) {
	var rep APITaskReportV1
	require.NoError(t, json.Unmarshal([]byte(`{"version":1,"stages":[{"number":1,"status":"failed","steps":[{"component_type":"Compute","status":"failed","total_components":2,"targets":[{"identifier":"mac-1","identifier_type":"mac_address","status":"unknown","error":"operation timed out"},{"identifier":"mac-2","identifier_type":"mac_address","status":"skipped","error":"preceding stage failed"}]}]}],"target_resolution":{"execution_mode":"BestEffort","selected":2,"submitted":1,"skipped":[{"component_id":"550e8400-e29b-41d4-a716-446655440000","component_type":"Compute","slot_id":9,"tray_index":2,"host_id":1,"reason":"unaddressable_target"}]}}`), &rep))
	require.Len(t, rep.Stages[0].Steps[0].Targets, 2)
	require.Equal(t, TaskTargetStatusUnknown, rep.Stages[0].Steps[0].Targets[0].Status)
	require.Equal(t, "operation timed out", rep.Stages[0].Steps[0].Targets[0].Error)
	require.Equal(t, TaskTargetIdentifierMAC, rep.Stages[0].Steps[0].Targets[0].IdentifierType)
	require.NotNil(t, rep.TargetResolution)
	require.Equal(t, 2, rep.TargetResolution.Selected)
	require.Equal(t, "BestEffort", rep.TargetResolution.ExecutionMode)
	raw, err := json.Marshal(rep)
	require.NoError(t, err)
	var wire map[string]any
	require.NoError(t, json.Unmarshal(raw, &wire))
	resolution := wire["targetResolution"].(map[string]any)
	require.Equal(t, "BestEffort", resolution["executionMode"])
	require.NotContains(t, resolution, "mode")
	skipped := resolution["skipped"].([]any)[0].(map[string]any)
	require.Equal(t, float64(9), skipped["slotId"])
	require.NotContains(t, skipped, "slot_id")
	require.NotContains(t, skipped, "componentId")
	require.Equal(t, TaskTargetReasonUnaddressable, skipped["reason"])
	var sdkReport standard.TaskReportV1
	require.NoError(t, json.Unmarshal(raw, &sdkReport))
	sdkResolution := sdkReport.GetTargetResolution()
	require.Equal(t, standard.EXECUTIONMODE_BEST_EFFORT, sdkResolution.GetExecutionMode())
	require.Len(t, sdkResolution.GetSkipped(), 1)
	// Reused decoders must clear fields absent from legacy reports.
	require.NoError(t, json.Unmarshal([]byte(`{"version":1,"stages":[]}`), &rep))
	require.Nil(t, rep.TargetResolution)
	raw, err = json.Marshal(rep)
	require.NoError(t, err)
	require.Contains(t, string(raw), `"targetResolution":null`)
}

func TestAPIGetTasksRequest_Validate(t *testing.T) {
	for _, tc := range []struct {
		name        string
		query       APIGetTasksRequest
		bad         bool
		missingSite bool
	}{
		{name: "all Tasks"},
		{name: "missing Site", bad: true, missingSite: true},
		{name: "zero rule UUID", query: APIGetTasksRequest{AutomationRuleID: proto.String("00000000-0000-0000-0000-000000000000")}, bad: true},
		{name: "unsupported event", query: APIGetTasksRequest{Trigger: proto.String("future.event")}, bad: true},
		{name: "empty trigger", query: APIGetTasksRequest{Trigger: proto.String("")}, bad: true},
		{name: "invalid rule UUID", query: APIGetTasksRequest{AutomationRuleID: proto.String("not-a-uuid")}, bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			q := tc.query
			if !tc.missingSite {
				q.SiteID = uuid.NewString()
			}
			err := q.Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIGetTasksRequest_ToProto(t *testing.T) {
	page := automationPageForTest(t)
	for _, tc := range []struct {
		name  string
		query APIGetTasksRequest
		page  *pagination.PageRequest
		want  *flowv1.ListTasksRequest
	}{
		{name: "all automation Tasks", query: APIGetTasksRequest{AutomationTriggeredOnly: true}, want: &flowv1.ListTasksRequest{EventFilter: &flowv1.EventTaskFilter{}}},
		{name: "no filters", want: &flowv1.ListTasksRequest{}},
		{name: "active Tasks without pagination", query: APIGetTasksRequest{ActiveOnly: true}, want: &flowv1.ListTasksRequest{ActiveOnly: true}},
		{
			name:  "captured associations",
			query: APIGetTasksRequest{Trigger: proto.String(AutomationTriggerHardwareLeak), AutomationRuleID: proto.String("550e8400-e29b-41d4-a716-446655440000"), ActiveOnly: true, IncludeReport: true},
			page:  page,
			want:  &flowv1.ListTasksRequest{EventFilter: &flowv1.EventTaskFilter{EventType: proto.String("hardware.leak.detected"), PolicyId: &flowv1.UUID{Id: "550e8400-e29b-41d4-a716-446655440000"}}, Pagination: &flowv1.Pagination{Offset: 20, Limit: 10}, ActiveOnly: true, WithReport: true},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			query := tc.query
			query.SiteID = uuid.NewString()
			require.NoError(t, query.Validate())
			require.True(t, proto.Equal(tc.want, query.ToProto(tc.page)))
		})
	}
}

func TestAPIGetTasksRequest_QueryValues(t *testing.T) {
	const policyID = "63f1c140-81c9-4711-8c3a-1664aaed2cd9"
	pageNumber, pageSize := 2, 10
	page := pagination.PageRequest{PageNumber: &pageNumber, PageSize: &pageSize}
	for _, tc := range []struct {
		name    string
		request APIGetTasksRequest
		page    pagination.PageRequest
		want    url.Values
	}{
		{name: "legacy defaults omit false flags and absent paging", want: url.Values{"siteId": {"site-1"}}},
		{name: "legacy report flag", request: APIGetTasksRequest{IncludeReport: true}, want: url.Values{"siteId": {"site-1"}, "includeReport": {"true"}}},
		{name: "legacy flags and paging", request: APIGetTasksRequest{ActiveOnly: true, IncludeReport: true}, page: page, want: url.Values{"siteId": {"site-1"}, "activeOnly": {"true"}, "includeReport": {"true"}, "pageNumber": {"2"}, "pageSize": {"10"}}},
		{name: "trigger participates", request: APIGetTasksRequest{Trigger: proto.String("HardwareLeak")}, want: url.Values{"siteId": {"site-1"}, "trigger": {"HardwareLeak"}}},
		{name: "automation rule participates", request: APIGetTasksRequest{AutomationRuleID: proto.String(policyID)}, want: url.Values{"siteId": {"site-1"}, "automationRuleId": {policyID}}},
		{name: "automation-only flag participates", request: APIGetTasksRequest{AutomationTriggeredOnly: true}, want: url.Values{"siteId": {"site-1"}, "automationTriggeredOnly": {"true"}}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			request := tc.request
			request.SiteID = "site-1"
			require.Equal(t, tc.want, request.QueryValues(tc.page))
		})
	}
}
