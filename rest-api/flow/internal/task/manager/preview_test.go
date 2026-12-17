// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package manager

import (
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/operation"
	taskcommon "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/common"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/conflict"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operationrules"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	taskdef "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/task"
	identifier "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/Identifier"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
)

func previewRackRequest(t *testing.T, rackID uuid.UUID, strategy operation.ConflictStrategy) *operation.Request {
	t.Helper()
	return &operation.Request{
		Operation:        testPowerControlOperation(t),
		ConflictStrategy: strategy,
		TargetSpec: operation.TargetSpec{
			Racks: []operation.RackTarget{{Identifier: identifier.Identifier{ID: rackID}}},
		},
	}
}

// TestManagerImpl_PreviewTask_Admission covers the three admission outcomes a
// real submission can reach for a rack, and proves that none of them leaves a
// trace: no transaction, no rack lock, and no task row.
func TestManagerImpl_PreviewTask_Admission(t *testing.T) {
	const maxWaiting = 2

	for _, tc := range []struct {
		name         string
		conflicting  bool
		strategy     operation.ConflictStrategy
		waitingCount int
		want         TaskAdmission
		wantReason   string
	}{
		{name: "no active task runs", want: TaskAdmissionRun},
		{
			name: "conflict with reject strategy is rejected", conflicting: true,
			strategy: operation.ConflictStrategyReject,
			want:     TaskAdmissionReject, wantReason: "already has a conflicting task",
		},
		{
			name: "conflict with queue strategy waits", conflicting: true,
			strategy: operation.ConflictStrategyQueue,
			want:     TaskAdmissionQueue, wantReason: "would wait",
		},
		{
			name: "conflict with full queue is rejected", conflicting: true,
			strategy: operation.ConflictStrategyQueue, waitingCount: maxWaiting,
			want: TaskAdmissionReject, wantReason: "queue is full (2/2",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rackID := uuid.New()
			selected := newTestRack(rackID, "rack-1")
			compute := newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute-1")
			selected.AddComponent(compute)

			store := &managerTaskStore{waitingCount: tc.waitingCount}
			if tc.conflicting {
				store.activeTasksByRack = map[uuid.UUID][]*taskdef.Task{rackID: {{
					ID: uuid.New(), RackID: rackID, Operation: testPowerControlOperation(t),
					Attributes: taskcommon.TaskAttributes{
						ComponentsByType: map[devicetypes.ComponentType][]uuid.UUID{
							devicetypes.ComponentTypeCompute: {compute.Info.ID},
						},
					},
					Status: taskcommon.TaskStatusRunning,
				}}}
			}
			m := &ManagerImpl{
				inventoryStore:    &submitTaskInventory{rack: selected},
				taskStore:         store,
				ruleResolver:      operationrules.NewResolver(store),
				conflictResolver:  conflict.NewResolver(store),
				maxWaitingPerRack: maxWaiting,
			}

			previews, err := m.PreviewTask(t.Context(), previewRackRequest(t, rackID, tc.strategy))

			require.NoError(t, err)
			require.Len(t, previews, 1)
			got := previews[0]
			require.Equal(t, tc.want, got.Admission)
			if tc.wantReason == "" {
				require.Empty(t, got.AdmissionReason)
			} else {
				require.Contains(t, got.AdmissionReason, tc.wantReason)
			}
			require.Equal(t, rackID, got.RackID)
			require.Equal(t, "rack-1", got.RackName)
			require.Equal(t, []PreviewComponent{{Type: devicetypes.ComponentTypeCompute, ID: compute.Info.ID}}, got.Components)
			require.NotEmpty(t, got.RuleName)

			require.Zero(t, store.runTransactionCalls, "dry run must not open a transaction")
			require.Empty(t, store.lockedRackIDs, "dry run must not lock the rack")
			require.Zero(t, store.createTaskCalls, "dry run must not persist a task")
		})
	}
}

// TestManagerImpl_PreviewTask_ExecutionMode shows that the preview applies the
// same target admission as a real submission: strict mode fails on an
// unlinked component, while best effort reports it as skipped.
func TestManagerImpl_PreviewTask_ExecutionMode(t *testing.T) {
	for _, tc := range []struct {
		name        string
		mode        taskcommon.ExecutionMode
		wantErr     string
		wantSkipped int
	}{
		{name: "strict rejects unlinked target", mode: taskcommon.ExecutionModeStrict, wantErr: "not linked"},
		{name: "best effort reports skipped target", mode: taskcommon.ExecutionModeBestEffort, wantSkipped: 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rackID := uuid.New()
			selected := newTestRack(rackID, "rack-1")
			selected.AddComponent(newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute-1"))
			unlinked := newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeNVSwitch, "switch-1")
			unlinked.ComponentID = ""
			selected.AddComponent(unlinked)

			store := &managerTaskStore{}
			m := &ManagerImpl{
				inventoryStore:   &submitTaskInventory{rack: selected},
				taskStore:        store,
				ruleResolver:     operationrules.NewResolver(store),
				conflictResolver: conflict.NewResolver(store),
			}
			req := previewRackRequest(t, rackID, operation.ConflictStrategyReject)
			req.ExecutionMode = tc.mode

			previews, err := m.PreviewTask(t.Context(), req)

			if tc.wantErr != "" {
				require.ErrorContains(t, err, tc.wantErr)
				return
			}
			require.NoError(t, err)
			require.Len(t, previews, 1)
			require.Len(t, previews[0].Components, 1)
			require.Len(t, previews[0].Skipped, tc.wantSkipped)
			require.Equal(t, unlinked.Info.ID, previews[0].Skipped[0].ID)
			require.NotEmpty(t, previews[0].Skipped[0].Reason)
		})
	}
}

// TestManagerImpl_PreviewTask_RuleScope proves the preview lists what the rule
// operates on, not everything the selection resolved: the default AC power
// cycle rule only has a compute step.
func TestManagerImpl_PreviewTask_RuleScope(t *testing.T) {
	rackID := uuid.New()
	selected := newTestRack(rackID, "rack-1")
	compute := newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute-1")
	nvswitch := newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeNVSwitch, "switch-1")
	selected.AddComponent(compute)
	selected.AddComponent(nvswitch)

	info, err := (&operations.PowerControlTaskInfo{Operation: operations.PowerOperationColdReset}).Marshal()
	require.NoError(t, err)
	req := previewRackRequest(t, rackID, operation.ConflictStrategyReject)
	req.Operation = operation.Wrapper{
		Type: taskcommon.TaskTypePowerControl,
		Code: taskcommon.OpCodePowerControlColdReset,
		Info: info,
	}

	store := &managerTaskStore{}
	m := &ManagerImpl{
		inventoryStore:   &submitTaskInventory{rack: selected},
		taskStore:        store,
		ruleResolver:     operationrules.NewResolver(store),
		conflictResolver: conflict.NewResolver(store),
	}

	previews, err := m.PreviewTask(t.Context(), req)

	require.NoError(t, err)
	require.Len(t, previews, 1)
	require.Len(t, previews[0].Components, 1)
	require.Equal(t, compute.Info.ID, previews[0].Components[0].ID)
	require.Len(t, previews[0].Skipped, 1)
	require.Equal(t, nvswitch.Info.ID, previews[0].Skipped[0].ID)
	require.NotEmpty(t, previews[0].Skipped[0].Reason)
}

// TestManagerImpl_PreviewTask_Unsupported proves unsupported requests are
// refused instead of previewed inaccurately.
func TestManagerImpl_PreviewTask_Unsupported(t *testing.T) {
	for _, tc := range []struct {
		name   string
		mutate func(*operation.Request)
		want   string
	}{
		{
			name: "non power-control operation",
			mutate: func(r *operation.Request) {
				r.Operation = operation.Wrapper{Type: taskcommon.TaskTypeBringUp, Code: taskcommon.OpCodeIngest}
			},
			want: "not supported",
		},
		{
			name:   "preemption",
			mutate: func(r *operation.Request) { r.ConflictStrategy = operation.ConflictStrategyPreempt },
			want:   "preemption",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rackID := uuid.New()
			store := &managerTaskStore{}
			inventory := &submitTaskInventory{rack: newTestRack(rackID, "rack-1")}
			m := &ManagerImpl{inventoryStore: inventory, taskStore: store}
			req := previewRackRequest(t, rackID, operation.ConflictStrategyReject)
			tc.mutate(req)

			_, err := m.PreviewTask(t.Context(), req)

			require.Equal(t, codes.InvalidArgument, status.Code(err))
			require.ErrorContains(t, err, tc.want)
			require.Zero(t, inventory.getRackCalls, "must fail before resolving targets")
		})
	}
}
