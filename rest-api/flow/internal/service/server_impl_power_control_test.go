// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package service

import (
	"context"
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/operation"
	taskcommon "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/common"
	taskmanager "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/manager"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"
)

func TestFlowServerImpl_ACPowerCycleRack(t *testing.T) {
	manager := &powerControlTaskManager{}
	server := &FlowServerImpl{taskManager: manager}
	targetID := uuid.New()

	response, err := server.ACPowerCycleRack(context.Background(), &pb.ACPowerCycleRackRequest{
		TargetSpec: &pb.OperationTargetSpec{
			Targets: &pb.OperationTargetSpec_Components{
				Components: &pb.ComponentTargets{
					Targets: []*pb.ComponentTarget{{
						Identifier: &pb.ComponentTarget_Id{Id: &pb.UUID{Id: targetID.String()}},
					}},
				},
			},
		},
		Description:            "AC power cycle test",
		OverrideReadinessCheck: true,
		ExecutionMode:          pb.ExecutionMode_EXECUTION_MODE_BEST_EFFORT,
	})

	require.NoError(t, err)
	require.Len(t, response.GetTaskIds(), 1)
	require.NotNil(t, manager.request)
	require.Equal(t, taskcommon.ExecutionModeBestEffort, manager.request.ExecutionMode)
	assert.Equal(t, "AC power cycle test", manager.request.Description)

	var info operations.PowerControlTaskInfo
	require.NoError(t, info.Unmarshal(manager.request.Operation.Info))
	assert.Equal(t, operations.PowerOperationColdReset, info.Operation)
	assert.False(t, info.Forced)
	assert.True(t, info.OverrideReadinessCheck)
}

type powerControlTaskManager struct {
	request        *operation.Request
	previewRequest *operation.Request
	previews       []taskmanager.TaskPreview
}

func (*powerControlTaskManager) Start(context.Context) error { return nil }
func (*powerControlTaskManager) Stop(context.Context)        {}
func (m *powerControlTaskManager) SubmitTask(
	_ context.Context,
	request *operation.Request,
) ([]uuid.UUID, error) {
	m.request = request
	return []uuid.UUID{uuid.New()}, nil
}
func (*powerControlTaskManager) CancelTask(context.Context, uuid.UUID) error { return nil }

func TestExecutionModeFromProto(t *testing.T) {
	for _, tc := range []struct {
		name    string
		value   pb.ExecutionMode
		want    taskcommon.ExecutionMode
		invalid bool
	}{
		{name: "omitted defaults strict", want: taskcommon.ExecutionModeStrict},
		{name: "best effort", value: pb.ExecutionMode_EXECUTION_MODE_BEST_EFFORT, want: taskcommon.ExecutionModeBestEffort},
		{name: "strict", value: pb.ExecutionMode_EXECUTION_MODE_STRICT, want: taskcommon.ExecutionModeStrict},
		{name: "unknown rejected", value: pb.ExecutionMode(99), invalid: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := executionModeFromProto(tc.value)
			if tc.invalid {
				require.Equal(t, codes.InvalidArgument, status.Code(err))
				return
			}
			require.NoError(t, err)
			require.Equal(t, tc.want, got)
		})
	}
}

func (m *powerControlTaskManager) PreviewTask(
	_ context.Context,
	request *operation.Request,
) ([]taskmanager.TaskPreview, error) {
	m.previewRequest = request
	return m.previews, nil
}

// TestFlowServerImpl_PowerControlDryRun proves each power RPC forwards dry_run,
// previews instead of submitting, and converts the preview for the wire.
func TestFlowServerImpl_PowerControlDryRun(t *testing.T) {
	targetSpec := &pb.OperationTargetSpec{
		Targets: &pb.OperationTargetSpec_Racks{
			Racks: &pb.RackTargets{Targets: []*pb.RackTarget{{
				Identifier: &pb.RackTarget_ExternalId{ExternalId: "rack-1"},
			}}},
		},
	}
	rackID, ruleID, computeID := uuid.New(), uuid.New(), uuid.New()

	for _, tc := range []struct {
		name string
		call func(*FlowServerImpl) (*pb.SubmitTaskResponse, error)
		want operations.PowerOperation
	}{
		{
			name: "power on",
			call: func(s *FlowServerImpl) (*pb.SubmitTaskResponse, error) {
				return s.PowerOnRack(context.Background(), &pb.PowerOnRackRequest{TargetSpec: targetSpec, DryRun: true})
			},
			want: operations.PowerOperationPowerOn,
		},
		{
			name: "power off",
			call: func(s *FlowServerImpl) (*pb.SubmitTaskResponse, error) {
				return s.PowerOffRack(context.Background(), &pb.PowerOffRackRequest{TargetSpec: targetSpec, DryRun: true})
			},
			want: operations.PowerOperationPowerOff,
		},
		{
			name: "power reset",
			call: func(s *FlowServerImpl) (*pb.SubmitTaskResponse, error) {
				return s.PowerResetRack(context.Background(), &pb.PowerResetRackRequest{TargetSpec: targetSpec, DryRun: true})
			},
			want: operations.PowerOperationRestart,
		},
		{
			name: "AC power cycle",
			call: func(s *FlowServerImpl) (*pb.SubmitTaskResponse, error) {
				return s.ACPowerCycleRack(context.Background(), &pb.ACPowerCycleRackRequest{TargetSpec: targetSpec, DryRun: true})
			},
			want: operations.PowerOperationColdReset,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			manager := &powerControlTaskManager{previews: []taskmanager.TaskPreview{
				{
					RackID: rackID, RackName: "rack-1", RuleID: ruleID, RuleName: "custom",
					Components: []taskmanager.PreviewComponent{{Type: devicetypes.ComponentTypeCompute, ID: computeID}},
					Admission:  taskmanager.TaskAdmissionQueue, AdmissionReason: "busy",
				},
				{RackID: uuid.New(), RuleName: "default", Admission: taskmanager.TaskAdmissionRun},
			}}

			response, err := tc.call(&FlowServerImpl{taskManager: manager})

			require.NoError(t, err)
			require.Nil(t, manager.request, "dry run must not submit a task")
			require.NotNil(t, manager.previewRequest)
			var info operations.PowerControlTaskInfo
			require.NoError(t, info.Unmarshal(manager.previewRequest.Operation.Info))
			assert.Equal(t, tc.want, info.Operation)

			assert.True(t, response.GetDryRun())
			assert.Empty(t, response.GetTaskIds())
			require.Len(t, response.GetWouldBeTasks(), 2)
			first := response.GetWouldBeTasks()[0]
			assert.Equal(t, rackID.String(), first.GetRackId().GetId())
			assert.Equal(t, ruleID.String(), first.GetRuleId().GetId())
			assert.Equal(t, pb.TaskAdmission_TASK_ADMISSION_QUEUE, first.GetAdmission())
			assert.Equal(t, "busy", first.GetAdmissionReason())
			require.Len(t, first.GetComponents(), 1)
			assert.Equal(t, pb.ComponentType_COMPONENT_TYPE_COMPUTE, first.GetComponents()[0].GetType())
			assert.Equal(t, computeID.String(), first.GetComponents()[0].GetId().GetId())
			assert.Nil(t, response.GetWouldBeTasks()[1].GetRuleId(), "built-in default rule has no ID")
		})
	}
}
