// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package service

import (
	"context"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/firmwareauth"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/operation"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/secret"
	taskcommon "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/common"
	taskmanager "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/manager"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"
)

func TestFlowServerImpl_PowerOnRack(t *testing.T) {
	cipher := newServiceTestCipher(t)
	credentials := &pb.DeviceCredentialOverrides{Bmc: &pb.DeviceLogin{Username: "operator", Password: "device-secret"}}
	for _, tc := range []struct {
		name     string
		direct   bool
		key      *secret.Cipher
		wantCode codes.Code
	}{
		{"encrypts before submitting", true, cipher, codes.OK},
		{"direct dispatch required", false, cipher, codes.InvalidArgument},
		{"missing key rejects before submission", true, nil, codes.FailedPrecondition},
	} {
		t.Run(tc.name, func(t *testing.T) {
			manager := &powerControlTaskManager{}
			server := &FlowServerImpl{taskManager: manager, dataCipher: tc.key}
			request := &pb.PowerOnRackRequest{
				TargetSpec: &pb.OperationTargetSpec{
					Targets: &pb.OperationTargetSpec_Components{Components: &pb.ComponentTargets{
						Targets: []*pb.ComponentTarget{{Identifier: &pb.ComponentTarget_Id{Id: &pb.UUID{Id: uuid.NewString()}}}},
					}},
				},
				OverrideReadinessCheck:    tc.direct,
				DeviceCredentialOverrides: credentials,
			}
			_, err := server.PreviewPowerOnRack(context.Background(), request)
			require.Equal(t, tc.wantCode, status.Code(err))
			require.Nil(t, manager.request, "preview must not submit")
			if tc.wantCode == codes.OK {
				require.NotNil(t, manager.previewRequest)
				var preview operations.PowerControlTaskInfo
				require.NoError(t, preview.Unmarshal(manager.previewRequest.Operation.Info))
				login, err := firmwareauth.DecryptPowerDeviceCredentials(cipher, preview.DeviceCredentials)
				require.NoError(t, err)
				require.Equal(t, "device-secret", login.GetBmc().GetPassword())
			} else {
				require.Nil(t, manager.previewRequest)
			}

			_, err = server.PowerOnRack(context.Background(), request)
			require.Equal(t, tc.wantCode, status.Code(err))
			if tc.wantCode != codes.OK {
				require.Nil(t, manager.request)
				return
			}
			require.NotContains(t, string(manager.request.Operation.Info), "device-secret")
			var info operations.PowerControlTaskInfo
			require.NoError(t, info.Unmarshal(manager.request.Operation.Info))
			opened, err := firmwareauth.DecryptPowerDeviceCredentials(cipher, info.DeviceCredentials)
			require.NoError(t, err)
			require.Equal(t, "device-secret", opened.GetBmc().GetPassword())
			_, err = firmwareauth.DecryptDeviceCredentials(cipher, info.DeviceCredentials)
			require.Error(t, err, "power ciphertext cannot be used for firmware")
		})
	}
}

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
	err            error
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
	if m.err != nil {
		return nil, m.err
	}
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

func TestFlowServerImpl_PowerOnRackSubmissionErrors(t *testing.T) {
	tests := []struct {
		name  string
		cause error
		code  codes.Code
	}{
		{name: "rack conflict", cause: taskmanager.ErrRackConflict, code: codes.FailedPrecondition},
		{name: "queue full", cause: taskmanager.ErrQueueFull, code: codes.ResourceExhausted},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			c := flowRPCClient(t, &FlowServerImpl{taskManager: &powerControlTaskManager{err: tt.cause}})
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			response, err := c.PowerOnRack(ctx, &pb.PowerOnRackRequest{TargetSpec: &pb.OperationTargetSpec{Targets: &pb.OperationTargetSpec_Components{Components: &pb.ComponentTargets{Targets: []*pb.ComponentTarget{{Identifier: &pb.ComponentTarget_Id{Id: &pb.UUID{Id: uuid.NewString()}}}}}}}})
			require.Equal(t, tt.code, status.Code(err))
			require.Nil(t, response)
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

// TestFlowServerImpl_PowerControlPreview proves each Preview RPC builds the
// same operation as its submit counterpart, previews instead of submitting, and
// converts the preview for the wire.
func TestFlowServerImpl_PowerControlPreview(t *testing.T) {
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
		call func(*FlowServerImpl) (*pb.PreviewTaskResponse, error)
		want operations.PowerOperation
	}{
		{
			name: "power on",
			call: func(s *FlowServerImpl) (*pb.PreviewTaskResponse, error) {
				return s.PreviewPowerOnRack(context.Background(), &pb.PowerOnRackRequest{TargetSpec: targetSpec})
			},
			want: operations.PowerOperationPowerOn,
		},
		{
			name: "power off",
			call: func(s *FlowServerImpl) (*pb.PreviewTaskResponse, error) {
				return s.PreviewPowerOffRack(context.Background(), &pb.PowerOffRackRequest{TargetSpec: targetSpec})
			},
			want: operations.PowerOperationPowerOff,
		},
		{
			name: "power reset",
			call: func(s *FlowServerImpl) (*pb.PreviewTaskResponse, error) {
				return s.PreviewPowerResetRack(context.Background(), &pb.PowerResetRackRequest{TargetSpec: targetSpec})
			},
			want: operations.PowerOperationRestart,
		},
		{
			name: "AC power cycle",
			call: func(s *FlowServerImpl) (*pb.PreviewTaskResponse, error) {
				return s.PreviewACPowerCycleRack(context.Background(), &pb.ACPowerCycleRackRequest{TargetSpec: targetSpec})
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
			require.Nil(t, manager.request, "preview must not submit a task")
			require.NotNil(t, manager.previewRequest)
			var info operations.PowerControlTaskInfo
			require.NoError(t, info.Unmarshal(manager.previewRequest.Operation.Info))
			assert.Equal(t, tc.want, info.Operation)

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
