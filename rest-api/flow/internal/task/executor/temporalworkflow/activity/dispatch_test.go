// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package activity

import (
	"context"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
	"go.temporal.io/sdk/client"
	"go.temporal.io/sdk/temporal"
	"go.temporal.io/sdk/testsuite"
	"go.temporal.io/sdk/workflow"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/firmwareauth"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/nicoapi"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/componentmanager"
	computenico "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/componentmanager/compute/nico"
	cmconfig "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/componentmanager/config"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/componentmanager/providerapi"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"

	taskcommon "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/common"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/componentmanager/capability"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/task"
)

func TestDispatchTaskID(t *testing.T) {
	id := uuid.New()
	for _, tc := range []struct {
		name, workflowID string
		wantErr          bool
	}{
		{name: "root predecessor run", workflowID: id.String()},
		{name: "component child predecessor run", workflowID: "component-step-" + id.String() + "-Compute"},
		{name: "best effort action child", workflowID: "best-effort-" + id.String() + "-1-0-2-3"},
		{name: "invalid root", workflowID: "unknown", wantErr: true},
		{name: "invalid child", workflowID: "component-step-" + id.String(), wantErr: true},
		{name: "invalid best effort child", workflowID: "best-effort-" + id.String(), wantErr: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := dispatchTaskID(tc.workflowID)
			if tc.wantErr {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
				require.Equal(t, id, got)
			}
		})
	}
}

func TestActivities_PowerControl(t *testing.T) {
	t.Run("opens power credentials for Core dispatch", func(t *testing.T) {
		client := nicoapi.NewMockClient()
		manager := computenico.New(client, nil)
		descriptor := manager.Descriptor()
		registry, err := componentmanager.NewRegistry(
			[]componentmanager.FactorySpec{{
				Descriptor: descriptor,
				Factory: func(*providerapi.ProviderRegistry) (componentmanager.ComponentManager, error) {
					return manager, nil
				},
			}},
			cmconfig.Config{ComponentManagers: map[devicetypes.ComponentType]string{descriptor.Type: descriptor.Implementation}},
			providerapi.NewProviderRegistry(),
		)
		require.NoError(t, err)
		cipher := newActivityTestCipher(t)
		envelope, err := firmwareauth.EncryptPowerDeviceCredentials(cipher, &pb.DeviceCredentialOverrides{
			Bmc: &pb.DeviceLogin{Username: "operator", Password: "device-secret"},
		})
		require.NoError(t, err)
		info := operations.PowerControlTaskInfo{
			Operation:              operations.PowerOperationPowerOn,
			OverrideReadinessCheck: true,
			DeviceCredentials:      envelope,
		}
		activities := New(nil, nil, registry, cipher)
		err = activities.PowerControl(context.Background(), newActivityTestTarget(), info)
		require.NoError(t, err)
		request := client.LastComponentPowerControlRequest()
		require.True(t, request.GetBypassStateController())
		require.Equal(t, "device-secret", request.GetCredentialOverrides().GetBmc().GetPassword())
	})
	t.Run("fails closed on a manager without override support", func(t *testing.T) {
		activities, manager := newCapabilityTestActivities(t, capability.CapabilityPowerControl)
		activities.dataCipher = newActivityTestCipher(t)
		envelope, err := firmwareauth.EncryptPowerDeviceCredentials(activities.dataCipher, &pb.DeviceCredentialOverrides{
			Bmc: &pb.DeviceLogin{Username: "operator", Password: "device-secret"},
		})
		require.NoError(t, err)
		err = activities.PowerControl(context.Background(), newActivityTestTarget(), operations.PowerControlTaskInfo{
			Operation:              operations.PowerOperationPowerOn,
			OverrideReadinessCheck: true,
			DeviceCredentials:      envelope,
		})
		var applicationErr *temporal.ApplicationError
		require.ErrorAs(t, err, &applicationErr)
		require.True(t, applicationErr.NonRetryable())
		require.False(t, manager.called)
	})

	for _, tc := range []struct {
		name   string
		status taskcommon.TaskStatus
	}{
		{name: "best effort child dispatches for running task", status: taskcommon.TaskStatusRunning},
		{name: "best effort child cannot dispatch for terminated task", status: taskcommon.TaskStatusTerminated},
	} {
		t.Run(tc.name, func(t *testing.T) {
			taskID := uuid.New()
			store := &resetOwnershipStore{current: task.Task{ID: taskID, Status: tc.status}}
			activities, manager := newCapabilityTestActivities(t, capability.CapabilityPowerControl)
			activities.updater = store
			var suite testsuite.WorkflowTestSuite
			env := suite.NewTestWorkflowEnvironment()
			env.SetStartWorkflowOptions(client.StartWorkflowOptions{ID: "best-effort-" + taskID.String() + "-1-0-0-0"})
			env.RegisterActivity(activities.PowerControl)
			env.ExecuteWorkflow(func(ctx workflow.Context) error {
				ctx = workflow.WithActivityOptions(ctx, workflow.ActivityOptions{StartToCloseTimeout: time.Minute, RetryPolicy: &temporal.RetryPolicy{MaximumAttempts: 1}})
				return workflow.ExecuteActivity(ctx, activities.PowerControl, newActivityTestTarget(), operations.PowerControlTaskInfo{Operation: operations.PowerOperationPowerOn}).Get(ctx, nil)
			})
			if tc.status.IsFinished() {
				require.Error(t, env.GetWorkflowError())
				var applicationErr *temporal.ApplicationError
				require.ErrorAs(t, env.GetWorkflowError(), &applicationErr)
				require.Equal(t, "TaskPreempted", applicationErr.Type())
				require.True(t, applicationErr.NonRetryable())
			} else {
				require.NoError(t, env.GetWorkflowError())
			}
			require.Equal(t, taskID, store.readID)
			require.Equal(t, 1, store.reads)
			require.Equal(t, !tc.status.IsFinished(), manager.called)
		})
	}
}
