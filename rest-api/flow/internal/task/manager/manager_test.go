// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package manager

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/common/utils"
	dbquery "github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/query"
	inventorystore "github.com/NVIDIA/infra-controller/rest-api/flow/internal/inventory/store"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/operation"
	taskcommon "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/common"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/conflict"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operationrules"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/report"
	taskstore "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/store"
	taskdef "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/task"
	identifier "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/Identifier"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/bmc"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/component"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/rack"
)

type submitTaskInventory struct {
	inventorystore.Store
	racks        map[uuid.UUID]*rack.Rack
	rack         *rack.Rack
	components   map[uuid.UUID]*component.Component
	getRackCalls int
	getRackErr   error
	onGetRack    func()
}

func (s *submitTaskInventory) GetRackByIdentifier(
	_ context.Context,
	ident identifier.Identifier,
	_ bool,
) (*rack.Rack, error) {
	s.getRackCalls++
	if s.onGetRack != nil {
		s.onGetRack()
	}
	if s.racks != nil {
		return s.racks[ident.ID], s.getRackErr
	}
	return s.rack, s.getRackErr
}

func (s *submitTaskInventory) GetComponentByID(
	_ context.Context,
	id uuid.UUID,
) (*component.Component, error) {
	return s.components[id], nil
}

func TestManagerImpl_SubmitTask(t *testing.T) {
	t.Run("per-rack rejection propagation", testSubmitTaskRejections)
	t.Run("missing recorded member commits Failed on idempotent recovery", func(t *testing.T) {
		if os.Getenv("DB_PORT") == "" {
			t.Skip("requires runner-managed PostgreSQL")
		}
		config, err := cdb.ConfigFromEnv()
		require.NoError(t, err)
		session, err := utils.UnitTestDB(t.Context(), t, config)
		require.NoError(t, err)
		t.Cleanup(session.Close)
		store := taskstore.NewPostgres(session)
		rackID := uuid.New()
		r := newTestRack(rackID, "rack")
		r.AddComponent(newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute"))
		req := &operation.Request{Operation: testPowerControlOperation(t), RequiredRackID: rackID, IdempotencyKey: uuid.NewString(), TargetSpec: operation.TargetSpec{Racks: []operation.RackTarget{{Identifier: identifier.Identifier{ID: rackID}}}}}
		task := newTaskForRack(t.Context(), req, r, &taskcommon.TargetResolution{ExecutionMode: taskcommon.ExecutionModeStrict, Selected: 1, Submitted: 1})
		task.Status = taskcommon.TaskStatusPending
		require.NoError(t, store.CreateTask(t.Context(), &task))
		r.Components = nil
		exec := &managerExecutor{}
		m := &ManagerImpl{taskStore: store, inventoryStore: &submitTaskInventory{rack: r}, executor: exec}
		_, err = m.SubmitTask(t.Context(), req)
		require.ErrorIs(t, err, errRecordedTargetsChanged)
		saved, err := store.GetTask(t.Context(), task.ID)
		require.NoError(t, err)
		require.Equal(t, taskcommon.TaskStatusFailed, saved.Status)
		active, err := store.ListActiveTasksForRack(t.Context(), rackID)
		require.NoError(t, err)
		require.Empty(t, active, "terminal state must survive the error returned to the caller")
		require.Zero(t, exec.executeCalls)
		ids, err := m.SubmitTask(t.Context(), req)
		require.NoError(t, err)
		require.Equal(t, []uuid.UUID{task.ID}, ids)
	})

	t.Run("preserves target snapshots through queued and pending recovery", func(t *testing.T) {
		rackID := uuid.New()
		selected := newTestRack(rackID, "rack-1")
		linked := newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute-1")
		missing := newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeCompute, "")
		missing.ComponentID = ""
		selected.AddComponent(linked)
		selected.AddComponent(missing)
		store := &managerTaskStore{activeTasksByRack: map[uuid.UUID][]*taskdef.Task{rackID: {{ID: uuid.New(), RackID: rackID, Operation: testPowerControlOperation(t), Attributes: taskcommon.TaskAttributes{ComponentsByType: map[devicetypes.ComponentType][]uuid.UUID{devicetypes.ComponentTypeCompute: {linked.Info.ID}}}, Status: taskcommon.TaskStatusRunning}}}}
		exec := &managerExecutor{executionID: "workflow-1"}
		inv := &submitTaskInventory{rack: selected}
		m := &ManagerImpl{inventoryStore: inv, taskStore: store, executor: exec, ruleResolver: operationrules.NewResolver(store), conflictResolver: conflict.NewResolver(store), maxWaitingPerRack: 5}
		req := &operation.Request{Operation: testPowerControlOperation(t), ExecutionMode: taskcommon.ExecutionModeBestEffort, ConflictStrategy: operation.ConflictStrategyQueue, TargetSpec: operation.TargetSpec{Racks: []operation.RackTarget{{Identifier: identifier.Identifier{ID: rackID}}}}}
		ids, err := m.SubmitTask(t.Context(), req)
		require.NoError(t, err)
		require.Len(t, ids, 1)
		require.Zero(t, exec.executeCalls)
		require.Len(t, store.createdTasks, 1)
		// Persist/reload the JSON attributes so the proof covers the stored contract.
		original := store.createdTasks[0]
		raw, err := json.Marshal(original.Attributes)
		require.NoError(t, err)
		var attrs taskcommon.TaskAttributes
		require.NoError(t, json.Unmarshal(raw, &attrs))
		original.Attributes = attrs
		rep, err := report.Unmarshal(original.Report)
		require.NoError(t, err)
		require.Equal(t, 1, rep.TargetResolution.Submitted)
		require.Len(t, rep.TargetResolution.Skipped, 1)
		selected.Components[1].ComponentID = "newly-linked"
		selected.AddComponent(newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeCompute, "new-device"))
		original.Status = taskcommon.TaskStatusPending
		store.tasksByID = map[uuid.UUID]*taskdef.Task{original.ID: original}
		require.NoError(t, m.promoteTask(t.Context(), original.ID))
		require.Len(t, exec.lastRequest.Info.Components, 1)
		require.Equal(t, "compute-1", exec.lastRequest.Info.Components[0].ComponentID)
		require.Equal(t, attrs.TargetResolution, exec.lastRequest.Info.TargetResolution)
		// Recover an admitted but unscheduled task using the same idempotency key.
		// Newly linked/skipped inventory must not be re-planned on that retry.
		original.ExecutionID = ""
		original.IdempotencyKey = "pending-recovery"
		store.taskByIdempotencyKey = map[string]*taskdef.Task{original.IdempotencyKey: original}
		req.IdempotencyKey = original.IdempotencyKey
		req.RequiredRackID = rackID
		recovered, err := m.SubmitTask(t.Context(), req)
		require.NoError(t, err)
		require.Equal(t, []uuid.UUID{original.ID}, recovered)
		require.Len(t, exec.lastRequest.Info.Components, 1)
		require.Equal(t, attrs.TargetResolution, exec.lastRequest.Info.TargetResolution)
		// A component disappearing cannot silently shrink the accepted set.
		original.ExecutionID = ""
		selected.Components = selected.Components[1:]
		err = m.promoteTask(t.Context(), original.ID)
		require.ErrorContains(t, err, "no longer present")
		require.Equal(t, taskcommon.TaskStatusFailed, store.statusUpdates[len(store.statusUpdates)-1].Status)

	})

	t.Run("NVOS restart snapshot", testNVOSRestartSubmission)
	t.Run("NVOS restart preflight", func(t *testing.T) {
		testNVOSRestartPreflight(t, (*ManagerImpl).SubmitTask)
	})
	t.Run("pending NVOS retry keeps its accepted scope", testPendingNVOSRetryScope)
	t.Run("preemption", testPreemptingAdmission)
	t.Run("ordinary forced shutdown does not preempt", testSubmitTaskDoesNotPreemptForcedShutdown)
	t.Run("rejects a Compute component target with an NVSwitch-only rack rule", func(t *testing.T) {
		rackID := uuid.New()
		componentID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		compute := newTestComponentWithRackID(
			componentID,
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		)
		store := &managerTaskStore{operationRule: &operationrules.OperationRule{
			ID:   uuid.New(),
			Name: "NVSwitch-only power rule",
			RuleDefinition: operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{
				ComponentType: devicetypes.ComponentTypeNVSwitch,
				Stage:         1,
			}}},
		}}
		manager := &ManagerImpl{
			inventoryStore: &submitTaskInventory{
				rack:       resolvedRack,
				components: map[uuid.UUID]*component.Component{componentID: compute},
			},
			taskStore:    store,
			ruleResolver: operationrules.NewResolver(store),
		}

		taskIDs, err := manager.SubmitTask(context.Background(), &operation.Request{
			Operation: testPowerControlOperation(t),
			TargetSpec: operation.TargetSpec{Components: []operation.ComponentTarget{{
				UUID: componentID,
			}}},
		})

		require.Nil(t, taskIDs)
		require.Equal(t, codes.FailedPrecondition, status.Code(err))
		require.ErrorContains(t, err, "no step applicable to targeted component types [Compute]")
		require.Zero(t, store.createTaskCalls)
	})

	t.Run("rejects unsupported firmware options before creating a task", func(t *testing.T) {
		rackID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		resolvedRack.AddComponent(newTestComponent(
			uuid.New(),
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		))
		store := &managerTaskStore{}
		executor := &managerExecutor{
			validateErr: errors.New("compute firmware sub-target selection is not supported"),
		}
		manager := &ManagerImpl{
			inventoryStore: &submitTaskInventory{rack: resolvedRack},
			taskStore:      store,
			ruleResolver:   operationrules.NewResolver(store),
			executor:       executor,
		}

		taskIDs, err := manager.SubmitTask(context.Background(), &operation.Request{
			Operation: testFirmwareControlOperation(t),
			TargetSpec: operation.TargetSpec{Racks: []operation.RackTarget{{
				Identifier: identifier.Identifier{ID: rackID},
			}}},
		})

		require.Nil(t, taskIDs)
		require.Equal(t, codes.FailedPrecondition, status.Code(err))
		require.ErrorContains(t, err, "compute firmware sub-target selection is not supported")
		require.Equal(t, 1, executor.validateCalls)
		require.Zero(t, executor.executeCalls)
		require.Zero(t, store.createTaskCalls)
	})

	t.Run("rejects an unlinked operation target", func(t *testing.T) {
		rackID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		unlinkedID := uuid.New()
		unlinked := newTestComponent(
			unlinkedID,
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		)
		unlinked.ComponentID = ""
		resolvedRack.AddComponent(unlinked)

		store := &managerTaskStore{}
		manager := &ManagerImpl{
			inventoryStore: &submitTaskInventory{rack: resolvedRack},
			taskStore:      store,
		}

		_, err := manager.SubmitTask(context.Background(), &operation.Request{
			Operation: testPowerControlOperation(t),
			TargetSpec: operation.TargetSpec{
				Racks: []operation.RackTarget{{
					Identifier: identifier.Identifier{ID: rackID},
				}},
			},
		})

		require.ErrorContains(t, err, "selected components not linked to actual inventory (1)")
		require.ErrorContains(t, err, unlinkedID.String())
		require.Zero(t, store.createTaskCalls)
	})

	t.Run("returns a scheduled idempotent task before inventory validation", func(t *testing.T) {
		rackID := uuid.New()
		taskID := uuid.New()
		idempotencyKey := "operation-run-target:" + uuid.NewString()
		store := &managerTaskStore{
			taskByIdempotencyKey: map[string]*taskdef.Task{
				idempotencyKey: {
					ID:             taskID,
					RackID:         rackID,
					ExecutionID:    `{"workflow_id":"workflow","run_id":"run"}`,
					IdempotencyKey: idempotencyKey,
				},
			},
		}
		inventory := &submitTaskInventory{}
		manager := &ManagerImpl{inventoryStore: inventory, taskStore: store}

		taskIDs, err := manager.SubmitTask(context.Background(), &operation.Request{
			Operation:      testPowerControlOperation(t),
			RequiredRackID: rackID,
			IdempotencyKey: idempotencyKey,
			TargetSpec: operation.TargetSpec{
				Racks: []operation.RackTarget{{
					Identifier: identifier.Identifier{ID: rackID},
				}},
			},
		})

		require.NoError(t, err)
		require.Equal(t, []uuid.UUID{taskID}, taskIDs)
		require.Zero(t, inventory.getRackCalls)
		require.Zero(t, store.createTaskCalls)
	})

	t.Run("returns a waiting idempotent task before inventory validation", func(t *testing.T) {
		rackID := uuid.New()
		taskID := uuid.New()
		idempotencyKey := "operation-run-target:" + uuid.NewString()
		deadline := time.Now().Add(time.Hour)
		store := &managerTaskStore{
			taskByIdempotencyKey: map[string]*taskdef.Task{
				idempotencyKey: {
					ID:             taskID,
					RackID:         rackID,
					Status:         taskcommon.TaskStatusWaiting,
					QueueExpiresAt: &deadline,
					IdempotencyKey: idempotencyKey,
				},
			},
		}
		inventory := &submitTaskInventory{}
		manager := &ManagerImpl{inventoryStore: inventory, taskStore: store}

		taskIDs, err := manager.SubmitTask(context.Background(), &operation.Request{
			Operation:      testPowerControlOperation(t),
			RequiredRackID: rackID,
			IdempotencyKey: idempotencyKey,
			TargetSpec: operation.TargetSpec{
				Racks: []operation.RackTarget{{
					Identifier: identifier.Identifier{ID: rackID},
				}},
			},
		})

		require.NoError(t, err)
		require.Equal(t, []uuid.UUID{taskID}, taskIDs)
		require.Zero(t, inventory.getRackCalls)
		require.Zero(t, store.createTaskCalls)
	})

	t.Run("rejects an idempotency key belonging to another rack", func(t *testing.T) {
		requestedRackID := uuid.New()
		existingRackID := uuid.New()
		idempotencyKey := "operation-run-target:" + uuid.NewString()
		store := &managerTaskStore{
			taskByIdempotencyKey: map[string]*taskdef.Task{
				idempotencyKey: {
					ID:             uuid.New(),
					RackID:         existingRackID,
					ExecutionID:    `{"workflow_id":"workflow","run_id":"run"}`,
					IdempotencyKey: idempotencyKey,
				},
			},
		}
		inventory := &submitTaskInventory{}
		manager := &ManagerImpl{inventoryStore: inventory, taskStore: store}

		taskIDs, err := manager.SubmitTask(context.Background(), &operation.Request{
			Operation:      testPowerControlOperation(t),
			RequiredRackID: requestedRackID,
			IdempotencyKey: idempotencyKey,
			TargetSpec: operation.TargetSpec{
				Racks: []operation.RackTarget{{
					Identifier: identifier.Identifier{ID: requestedRackID},
				}},
			},
		})

		require.Nil(t, taskIDs)
		require.ErrorContains(t, err, "idempotency key")
		require.ErrorContains(t, err, existingRackID.String())
		require.ErrorContains(t, err, requestedRackID.String())
		require.Zero(t, inventory.getRackCalls)
		require.Zero(t, store.createTaskCalls)
	})

	t.Run("rejects unlinked ingest with an actual inventory rule", func(t *testing.T) {
		rackID := uuid.New()
		ruleID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		unlinked := newTestComponent(
			uuid.New(),
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		)
		unlinked.ComponentID = ""
		resolvedRack.AddComponent(unlinked)

		rule := &operationrules.OperationRule{
			ID:            ruleID,
			OperationType: taskcommon.TaskTypeBringUp,
			OperationCode: taskcommon.OpCodeIngest,
			RuleDefinition: operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{
				ComponentType: devicetypes.ComponentTypeCompute,
				Stage:         1,
				MainOperation: operationrules.ActionConfig{Name: operationrules.ActionPowerControl},
			}}},
		}
		store := &managerTaskStore{rulesByID: map[uuid.UUID]*operationrules.OperationRule{ruleID: rule}}
		manager := &ManagerImpl{
			inventoryStore: &submitTaskInventory{rack: resolvedRack},
			taskStore:      store,
			ruleResolver:   operationrules.NewResolver(store),
		}

		_, err := manager.SubmitTask(context.Background(), &operation.Request{
			Operation: testIngestOperation(t, &ruleID),
			RuleID:    &ruleID,
			TargetSpec: operation.TargetSpec{
				Racks: []operation.RackTarget{{
					Identifier: identifier.Identifier{ID: rackID},
				}},
			},
		})

		require.ErrorContains(t, err, "selected components not linked to actual inventory (1)")
		require.Zero(t, store.createTaskCalls)
	})
}

func TestManagerImpl_CancelTask(t *testing.T) {
	taskID := uuid.New()
	store := &managerTaskStore{tasksByID: map[uuid.UUID]*taskdef.Task{
		taskID: {
			ID:     taskID,
			Status: taskcommon.TaskStatusFailed,
		},
	}}
	executor := &managerExecutor{}
	manager := &ManagerImpl{taskStore: store, executor: executor}

	err := manager.CancelTask(context.Background(), taskID)

	require.ErrorIs(t, err, ErrTaskNotCancellable)
	require.ErrorContains(t, err, "status failed")
	require.Zero(t, executor.terminateCalls)
	require.Empty(t, store.statusUpdates)
}

func TestValidateSubmissionRackTargets_InjectExpectationNeedsNoRule(t *testing.T) {
	rackID := uuid.New()
	resolvedRack := newTestRack(rackID, "rack-1")
	unlinked := newTestComponent(
		uuid.New(),
		rackID,
		devicetypes.ComponentTypeCompute,
		"compute-1",
	)
	unlinked.ComponentID = ""
	resolvedRack.AddComponent(unlinked)

	_, err := (&ManagerImpl{}).validateSubmissionRackTargets(
		context.Background(),
		&operation.Request{Operation: operation.Wrapper{
			Type: taskcommon.TaskTypeInjectExpectation,
			Code: taskcommon.OpCodeInjectExpectation,
		}},
		map[uuid.UUID]*rack.Rack{rackID: resolvedRack},
		nil,
		nil,
	)

	require.NoError(t, err)
}

func TestManagerImpl_ExecuteTask(t *testing.T) {
	t.Run("allows inject expectation without rule steps", func(t *testing.T) {
		rackID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		unlinked := newTestComponent(
			uuid.New(),
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		)
		unlinked.ComponentID = ""
		resolvedRack.AddComponent(unlinked)
		executor := &managerExecutor{executionID: "workflow-id"}
		manager := &ManagerImpl{executor: executor}

		resp, err := manager.executeTask(
			context.Background(),
			&taskdef.Task{
				ID:     uuid.New(),
				RackID: rackID,
				Operation: operation.Wrapper{
					Type: taskcommon.TaskTypeInjectExpectation,
					Code: taskcommon.OpCodeInjectExpectation,
				},
			},
			resolvedRack,
			&operationrules.OperationRule{
				Name: "Minimal Default Rule",
			},
		)

		require.NoError(t, err)
		require.Equal(t, "workflow-id", resp.ExecutionID)
		require.Equal(t, 1, executor.executeCalls)
	})

	t.Run("rejects an unlinked operation target", func(t *testing.T) {
		rackID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		unlinked := newTestComponent(
			uuid.New(),
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		)
		unlinked.ComponentID = ""
		resolvedRack.AddComponent(unlinked)

		manager := &ManagerImpl{}
		resp, err := manager.executeTask(
			context.Background(),
			&taskdef.Task{
				ID:        uuid.New(),
				RackID:    rackID,
				Operation: testPowerControlOperation(t),
			},
			resolvedRack,
			&operationrules.OperationRule{RuleDefinition: operationrules.RuleDefinition{}},
		)

		require.Nil(t, resp)
		require.ErrorContains(t, err, "operation cannot be executed")
		require.ErrorContains(t, err, "selected components not linked to actual inventory (1)")
	})

	t.Run("rejects unlinked ingest with an actual inventory rule", func(t *testing.T) {
		rackID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		unlinked := newTestComponent(
			uuid.New(),
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		)
		unlinked.ComponentID = ""
		resolvedRack.AddComponent(unlinked)
		ruleDef := &operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{
			MainOperation: operationrules.ActionConfig{Name: operationrules.ActionPowerControl},
		}}}

		resp, err := (&ManagerImpl{}).executeTask(
			context.Background(),
			&taskdef.Task{
				ID:        uuid.New(),
				RackID:    rackID,
				Operation: testIngestOperation(t, nil),
			},
			resolvedRack,
			&operationrules.OperationRule{RuleDefinition: *ruleDef},
		)

		require.Nil(t, resp)
		require.ErrorContains(t, err, "operation cannot be executed")
		require.ErrorContains(t, err, "selected components not linked to actual inventory (1)")
	})
}

func TestManagerImpl_ResolveAndExecuteTask(t *testing.T) {
	t.Run("persists rule failures across entry points", testRuleResolutionFailure)
	t.Run("records dispatch failure after context cancellation", func(t *testing.T) {
		ctx, cancel := context.WithCancel(t.Context())
		cancel()
		rackID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		resolvedRack.AddComponent(newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeNVSwitch, "switch-1"))
		store := &managerTaskStore{}
		manager := &ManagerImpl{taskStore: store, executor: &managerExecutor{executeErr: context.Canceled}}
		task := &taskdef.Task{ID: uuid.New(), RackID: rackID, Operation: operation.Wrapper{Type: taskcommon.TaskTypeComponentReset, Code: taskcommon.OpCodeNVOSFactoryReset}}
		err := manager.resolveAndExecuteTask(ctx, task, resolvedRack)
		require.ErrorIs(t, err, context.Canceled)
		require.Len(t, store.statusUpdates, 1)
		require.Equal(t, taskcommon.TaskStatusFailed, store.statusUpdates[0].Status)
		require.NoError(t, store.statusUpdateContextErr)
		require.True(t, store.statusUpdateContextHasDeadline)
	})
	t.Run("rejects a resolved rule with no applicable component step", func(t *testing.T) {
		rackID := uuid.New()
		ruleID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		resolvedRack.AddComponent(newTestComponent(
			uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute-1",
		))
		rule := &operationrules.OperationRule{
			ID:             ruleID,
			Name:           "NVSwitch-only power rule",
			OperationType:  taskcommon.TaskTypePowerControl,
			OperationCode:  taskcommon.OpCodePowerControlPowerOn,
			RuleDefinition: operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{ComponentType: devicetypes.ComponentTypeNVSwitch, Stage: 1}}},
		}
		store := &managerTaskStore{operationRule: rule}
		executor := &managerExecutor{}
		manager := &ManagerImpl{
			taskStore:    store,
			executor:     executor,
			ruleResolver: operationrules.NewResolver(store),
		}
		task := &taskdef.Task{
			ID:        uuid.New(),
			RackID:    rackID,
			Operation: testPowerControlOperation(t),
			Status:    taskcommon.TaskStatusPending,
		}

		err := manager.resolveAndExecuteTask(context.Background(), task, resolvedRack)

		require.Equal(t, codes.FailedPrecondition, status.Code(err))
		require.ErrorContains(t, err, "no step applicable to targeted component types [Compute]")
		require.Zero(t, executor.executeCalls)
		require.Len(t, store.statusUpdates, 1)
		require.Equal(t, taskcommon.TaskStatusFailed, store.statusUpdates[0].Status)
	})

	t.Run("explicit compatible rule overrides an incompatible rack rule", func(t *testing.T) {
		rackID := uuid.New()
		explicitRuleID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		resolvedRack.AddComponent(newTestComponent(
			uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute-1",
		))
		explicitRule := &operationrules.OperationRule{
			ID:             explicitRuleID,
			Name:           "Compute power rule",
			OperationType:  taskcommon.TaskTypePowerControl,
			OperationCode:  taskcommon.OpCodePowerControlPowerOn,
			RuleDefinition: operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{ComponentType: devicetypes.ComponentTypeCompute, Stage: 1}}},
		}
		store := &managerTaskStore{
			rulesByID: map[uuid.UUID]*operationrules.OperationRule{explicitRuleID: explicitRule},
			operationRule: &operationrules.OperationRule{
				ID:             uuid.New(),
				Name:           "NVSwitch-only rack rule",
				RuleDefinition: operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{ComponentType: devicetypes.ComponentTypeNVSwitch, Stage: 1}}},
			},
		}
		executor := &managerExecutor{executionID: "workflow-id"}
		manager := &ManagerImpl{
			taskStore:    store,
			executor:     executor,
			ruleResolver: operationrules.NewResolver(store),
		}
		task := &taskdef.Task{
			ID:        uuid.New(),
			RackID:    rackID,
			Operation: testPowerControlOperationWithRule(t, explicitRuleID),
			Status:    taskcommon.TaskStatusPending,
		}

		err := manager.resolveAndExecuteTask(context.Background(), task, resolvedRack)

		require.NoError(t, err)
		require.Equal(t, 1, executor.executeCalls)
	})

	t.Run("explicit incompatible rule does not fall back to a compatible rack rule", func(t *testing.T) {
		rackID := uuid.New()
		explicitRuleID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		resolvedRack.AddComponent(newTestComponent(
			uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute-1",
		))
		store := &managerTaskStore{
			rulesByID: map[uuid.UUID]*operationrules.OperationRule{
				explicitRuleID: {
					ID:             explicitRuleID,
					Name:           "NVSwitch-only explicit rule",
					RuleDefinition: operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{ComponentType: devicetypes.ComponentTypeNVSwitch, Stage: 1}}},
				},
			},
			operationRule: &operationrules.OperationRule{
				ID:             uuid.New(),
				Name:           "Compatible rack rule",
				RuleDefinition: operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{ComponentType: devicetypes.ComponentTypeCompute, Stage: 1}}},
			},
		}
		executor := &managerExecutor{}
		manager := &ManagerImpl{
			taskStore:    store,
			executor:     executor,
			ruleResolver: operationrules.NewResolver(store),
		}

		err := manager.resolveAndExecuteTask(context.Background(), &taskdef.Task{
			ID:        uuid.New(),
			RackID:    rackID,
			Operation: testPowerControlOperationWithRule(t, explicitRuleID),
			Status:    taskcommon.TaskStatusPending,
		}, resolvedRack)

		require.Equal(t, codes.FailedPrecondition, status.Code(err))
		require.ErrorContains(t, err, explicitRuleID.String())
		require.Zero(t, executor.executeCalls)
	})

	t.Run("compatible database default and hardcoded fallback both execute", func(t *testing.T) {
		rackID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		resolvedRack.AddComponent(newTestComponent(
			uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute-1",
		))
		databaseRuleID := uuid.New()
		tests := []struct {
			name            string
			operationRule   *operationrules.OperationRule
			wantAppliedRule *uuid.UUID
		}{
			{
				name: "database default",
				operationRule: &operationrules.OperationRule{
					ID:             databaseRuleID,
					Name:           "Database default",
					RuleDefinition: operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{ComponentType: devicetypes.ComponentTypeCompute, Stage: 1}}},
				},
				wantAppliedRule: &databaseRuleID,
			},
			{name: "hardcoded fallback"},
		}

		for _, test := range tests {
			t.Run(test.name, func(t *testing.T) {
				store := &managerTaskStore{operationRule: test.operationRule}
				executor := &managerExecutor{executionID: "workflow-id"}
				manager := &ManagerImpl{
					taskStore:    store,
					executor:     executor,
					ruleResolver: operationrules.NewResolver(store),
				}
				task := &taskdef.Task{
					ID:        uuid.New(),
					RackID:    rackID,
					Operation: testPowerControlOperation(t),
					Status:    taskcommon.TaskStatusPending,
				}
				if test.operationRule == nil {
					staleRuleID := uuid.New()
					task.AppliedRuleID = &staleRuleID
				}
				err := manager.resolveAndExecuteTask(context.Background(), task, resolvedRack)

				require.NoError(t, err)
				require.Equal(t, 1, executor.executeCalls)
				require.Equal(t, test.wantAppliedRule, task.AppliedRuleID)
				require.Equal(t, test.wantAppliedRule, store.updatedScheduledTask.AppliedRuleID)
			})
		}
	})

	t.Run("terminates execution and returns a scheduling persistence failure", func(t *testing.T) {
		tests := []struct {
			name              string
			cancelParent      bool
			terminateErr      error
			wantStatusUpdates int
		}{
			{name: "cleanup succeeds", wantStatusUpdates: 1},
			{name: "canceled request still cleans up", cancelParent: true, wantStatusUpdates: 1},
			{name: "cleanup failure preserves the persistence error", terminateErr: errors.New("temporal unavailable")},
		}

		for _, test := range tests {
			t.Run(test.name, func(t *testing.T) {
				rackID := uuid.New()
				resolvedRack := newTestRack(rackID, "rack-1")
				resolvedRack.AddComponent(newTestComponent(
					uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute-1",
				))
				store := &managerTaskStore{updateScheduledErr: errors.New("database unavailable")}
				executor := &managerExecutor{
					executionID:  "workflow-id",
					terminateErr: test.terminateErr,
				}
				manager := &ManagerImpl{
					taskStore:    store,
					executor:     executor,
					ruleResolver: operationrules.NewResolver(store),
				}
				task := &taskdef.Task{
					ID:        uuid.New(),
					RackID:    rackID,
					Operation: testPowerControlOperation(t),
					Status:    taskcommon.TaskStatusPending,
				}

				ctx, cancel := context.WithCancel(context.Background())
				if test.cancelParent {
					cancel()
				}
				err := manager.resolveAndExecuteTask(ctx, task, resolvedRack)
				cancel()

				require.ErrorContains(t, err, "failed to persist scheduled task")
				require.ErrorContains(t, err, "database unavailable")
				if test.terminateErr != nil {
					require.NotErrorIs(t, err, test.terminateErr)
				}
				require.Equal(t, 1, executor.terminateCalls)
				require.Equal(t, executor.executionID, executor.terminatedExecutionID)
				require.Equal(t, schedulingPersistenceFailure, executor.terminationReason)
				require.NoError(t, executor.terminationContextErr)
				require.True(t, executor.terminationContextHasDeadline)
				require.Len(t, store.statusUpdates, test.wantStatusUpdates)
				if test.wantStatusUpdates > 0 {
					require.Equal(t, taskcommon.TaskStatusFailed, store.statusUpdates[0].Status)
					require.NoError(t, store.statusUpdateContextErr)
					require.True(t, store.statusUpdateContextHasDeadline)
				}
			})
		}
	})

	t.Run("retries unlinked targets until the deadline", func(t *testing.T) {
		rackID := uuid.New()
		componentID := uuid.New()
		deadline := time.Now().Add(time.Hour)
		resolvedRack := newTestRack(rackID, "rack-1")
		component := newTestComponent(
			componentID,
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		)
		component.ComponentID = ""
		resolvedRack.AddComponent(component)
		task := &taskdef.Task{
			ID:             uuid.New(),
			RackID:         rackID,
			Operation:      testPowerControlOperation(t),
			Status:         taskcommon.TaskStatusPending,
			QueueExpiresAt: &deadline,
		}
		store := &managerTaskStore{}
		executor := &managerExecutor{executionID: `{"workflow_id":"workflow","run_id":"run"}`}
		manager := &ManagerImpl{
			taskStore:    store,
			executor:     executor,
			ruleResolver: operationrules.NewResolver(store),
		}

		err := manager.resolveAndExecuteTask(context.Background(), task, resolvedRack)

		require.NoError(t, err)
		require.Equal(t, taskcommon.TaskStatusWaiting, task.Status)
		require.Len(t, store.statusUpdates, 1)
		require.Equal(t, taskcommon.TaskStatusWaiting, store.statusUpdates[0].Status)
		require.Equal(t, deadline, *store.statusUpdates[0].QueueExpiresAt)
		require.Equal(t, 1, store.runTransactionCalls)
		require.Len(t, store.lockedRackIDs, 1)
		require.Equal(t, 1, store.countWaitingCalls)
		require.Zero(t, executor.executeCalls)

		// A later promotion reloads the same task after inventory linkage recovers.
		task.Status = taskcommon.TaskStatusPending
		resolvedRack.Components[0].ComponentID = "machine-1"
		err = manager.resolveAndExecuteTask(context.Background(), task, resolvedRack)

		require.NoError(t, err)
		require.Equal(t, 1, executor.executeCalls)
		require.Equal(t, 1, store.updateScheduledCalls)
		require.Equal(t, executor.executionID, store.updatedScheduledTask.ExecutionID)
	})

	t.Run("terminates unlinked targets at the deadline", func(t *testing.T) {
		rackID := uuid.New()
		deadline := time.Now().Add(-time.Minute)
		resolvedRack := newTestRack(rackID, "rack-1")
		unlinked := newTestComponent(
			uuid.New(),
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		)
		unlinked.ComponentID = ""
		resolvedRack.AddComponent(unlinked)
		task := &taskdef.Task{
			ID:             uuid.New(),
			RackID:         rackID,
			Operation:      testPowerControlOperation(t),
			Status:         taskcommon.TaskStatusPending,
			QueueExpiresAt: &deadline,
		}
		store := &managerTaskStore{}
		manager := &ManagerImpl{
			taskStore:    store,
			executor:     &managerExecutor{},
			ruleResolver: operationrules.NewResolver(store),
		}

		err := manager.resolveAndExecuteTask(context.Background(), task, resolvedRack)

		require.NoError(t, err)
		require.Equal(t, taskcommon.TaskStatusTerminated, task.Status)
		require.Len(t, store.statusUpdates, 1)
		require.Equal(t, taskcommon.TaskStatusTerminated, store.statusUpdates[0].Status)
		require.Nil(t, store.statusUpdates[0].QueueExpiresAt)
		require.Nil(t, task.QueueExpiresAt)
		require.Zero(t, store.runTransactionCalls)
	})

	t.Run("terminates when the waiting queue is full", func(t *testing.T) {
		rackID := uuid.New()
		deadline := time.Now().Add(time.Hour)
		resolvedRack := newTestRack(rackID, "rack-1")
		unlinked := newTestComponent(
			uuid.New(),
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		)
		unlinked.ComponentID = ""
		resolvedRack.AddComponent(unlinked)
		task := &taskdef.Task{
			ID:             uuid.New(),
			RackID:         rackID,
			Operation:      testPowerControlOperation(t),
			Status:         taskcommon.TaskStatusPending,
			QueueExpiresAt: &deadline,
		}
		store := &managerTaskStore{waitingCount: 1}
		manager := &ManagerImpl{
			taskStore:         store,
			executor:          &managerExecutor{},
			ruleResolver:      operationrules.NewResolver(store),
			maxWaitingPerRack: 1,
		}

		err := manager.resolveAndExecuteTask(context.Background(), task, resolvedRack)

		require.NoError(t, err)
		require.Equal(t, taskcommon.TaskStatusTerminated, task.Status)
		require.Nil(t, task.QueueExpiresAt)
		require.Len(t, store.statusUpdates, 1)
		require.Equal(t, taskcommon.TaskStatusTerminated, store.statusUpdates[0].Status)
		require.Nil(t, store.statusUpdates[0].QueueExpiresAt)
		require.Contains(t, task.Message, "waiting queue is full while target linkage is unavailable (1/1 tasks)")
		require.Equal(t, 1, store.runTransactionCalls)
		require.Len(t, store.lockedRackIDs, 1)
		require.Equal(t, 1, store.countWaitingCalls)
	})
}

func TestManagerImpl_PromoteTask(t *testing.T) {
	for _, missing := range []bool{false, true} {
		t.Run(map[bool]string{false: "transient inventory error permits retry", true: "missing recorded member fails task"}[missing], func(t *testing.T) {
			rackID := uuid.New()
			r := newTestRack(rackID, "rack")
			r.AddComponent(newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute"))
			task := newTaskForRack(t.Context(), &operation.Request{Operation: testPowerControlOperation(t)}, r,
				&taskcommon.TargetResolution{ExecutionMode: taskcommon.ExecutionModeStrict, Selected: 1, Submitted: 1})
			task.Status = taskcommon.TaskStatusPending
			transientErr := errors.New("inventory temporarily unavailable")
			inventory := &submitTaskInventory{rack: r, getRackErr: transientErr}
			if missing {
				inventory.getRackErr = nil
				r.Components = nil
			}
			store := &managerTaskStore{tasksByID: map[uuid.UUID]*taskdef.Task{task.ID: &task}}
			exec := &managerExecutor{executionID: "workflow"}
			m := &ManagerImpl{inventoryStore: inventory, taskStore: store, executor: exec, ruleResolver: operationrules.NewResolver(store)}
			err := m.promoteTask(t.Context(), task.ID)
			require.Zero(t, exec.executeCalls)
			if missing {
				require.ErrorIs(t, err, errRecordedTargetsChanged)
				require.Len(t, store.statusUpdates, 1)
				require.Equal(t, taskcommon.TaskStatusFailed, store.statusUpdates[0].Status)
				return
			}
			require.ErrorIs(t, err, transientErr)
			require.Len(t, store.statusUpdates, 1)
			require.Equal(t, taskcommon.TaskStatusWaiting, store.statusUpdates[0].Status)
			inventory.getRackErr = nil
			task.Status = taskcommon.TaskStatusPending
			require.NoError(t, m.promoteTask(t.Context(), task.ID))
			require.Equal(t, 1, exec.executeCalls)
			require.Equal(t, "workflow", store.updatedScheduledTask.ExecutionID)
		})
	}

	for _, ruleFailure := range []bool{true, false} {
		t.Run(map[bool]string{true: "rule lookup retry keeps dispatch ready", false: "pre-claim membership failure preserves a newer owner"}[ruleFailure], func(t *testing.T) {
			if os.Getenv("DB_PORT") == "" {
				t.Skip("requires runner-managed PostgreSQL")
			}
			config, err := cdb.ConfigFromEnv()
			require.NoError(t, err)
			session, err := utils.UnitTestDB(t.Context(), t, config)
			require.NoError(t, err)
			t.Cleanup(session.Close)
			persisted := taskstore.NewPostgres(session)
			store := &failingRuleReadStore{Store: persisted}
			rackID := uuid.New()
			r := newTestRack(rackID, "rack")
			r.AddComponent(newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute"))
			op := testPowerControlOperation(t)
			if ruleFailure {
				ruleID := uuid.New()
				require.NoError(t, persisted.CreateRule(t.Context(), &operationrules.OperationRule{ID: ruleID, Name: "retry-rule",
					OperationType: taskcommon.TaskTypePowerControl, OperationCode: taskcommon.OpCodePowerControlPowerOn,
					RuleDefinition: operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{ComponentType: devicetypes.ComponentTypeCompute, Stage: 1}}}}))
				op = testPowerControlOperationWithRule(t, ruleID)
				store.failures = 1
			}
			task := newTaskForRack(t.Context(), &operation.Request{Operation: op}, r, &taskcommon.TargetResolution{Selected: 1, Submitted: 1})
			task.Status = taskcommon.TaskStatusPending
			task.Attributes.BatchDispatch = taskcommon.BatchDispatchReady
			require.NoError(t, persisted.CreateTask(t.Context(), &task))
			inventory := &submitTaskInventory{rack: r}
			exec := &managerExecutor{executionID: "recovered-rule"}
			m := &ManagerImpl{taskStore: store, inventoryStore: inventory, executor: exec, ruleResolver: operationrules.NewResolver(store)}
			if !ruleFailure {
				inventory.rack = newTestRack(rackID, "rack")
				inventory.onGetRack = func() {
					claimed, claimErr := persisted.ClaimBatchDispatch(t.Context(), task.ID)
					require.NoError(t, claimErr)
					require.True(t, claimed)
					task.ExecutionID = "foreground-owner"
					task.ExecutorType = taskcommon.ExecutorTypeTemporal
					require.NoError(t, persisted.UpdateScheduledTask(t.Context(), &task))
					updated, updateErr := persisted.UpdateTaskStatus(t.Context(), &taskdef.TaskStatusUpdate{ID: task.ID, Status: taskcommon.TaskStatusRunning})
					require.NoError(t, updateErr)
					require.True(t, updated)
				}
			}
			err = m.promoteTask(t.Context(), task.ID)
			require.Error(t, err)
			require.Zero(t, exec.executeCalls)
			saved, loadErr := persisted.GetTask(t.Context(), task.ID)
			require.NoError(t, loadErr)
			if ruleFailure {
				require.Equal(t, taskcommon.TaskStatusWaiting, saved.Status)
				require.Equal(t, taskcommon.BatchDispatchReady, saved.Attributes.BatchDispatch)
				updated, updateErr := persisted.UpdateTaskStatus(t.Context(), &taskdef.TaskStatusUpdate{ID: task.ID, Status: taskcommon.TaskStatusPending})
				require.NoError(t, updateErr)
				require.True(t, updated)
				require.NoError(t, m.promoteTask(t.Context(), task.ID))
				saved, loadErr = persisted.GetTask(t.Context(), task.ID)
				require.NoError(t, loadErr)
				require.Equal(t, "recovered-rule", saved.ExecutionID)
			} else {
				require.Equal(t, taskcommon.TaskStatusRunning, saved.Status)
				require.Equal(t, "foreground-owner", saved.ExecutionID)
			}
		})
	}

	t.Run("preserves target scope", func(t *testing.T) {
		rackID := uuid.New()
		computeID := uuid.New()
		switchID := uuid.New()
		taskID := uuid.New()
		ruleID := uuid.New()
		fullRack := newTestRack(rackID, "rack-1")
		fullRack.AddComponent(newTestComponent(
			computeID, rackID, devicetypes.ComponentTypeCompute, "compute-1",
		))
		fullRack.AddComponent(newTestComponent(
			switchID, rackID, devicetypes.ComponentTypeNVSwitch, "switch-1",
		))
		task := &taskdef.Task{
			ID:        taskID,
			RackID:    rackID,
			Operation: testPowerControlOperation(t),
			Status:    taskcommon.TaskStatusPending,
			Attributes: taskcommon.TaskAttributes{ComponentsByType: map[devicetypes.ComponentType][]uuid.UUID{
				devicetypes.ComponentTypeCompute: {computeID},
			}},
		}
		store := &managerTaskStore{
			tasksByID: map[uuid.UUID]*taskdef.Task{taskID: task},
			operationRule: &operationrules.OperationRule{
				ID:   ruleID,
				Name: "Full rack power rule",
				RuleDefinition: operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{
					{ComponentType: devicetypes.ComponentTypeNVSwitch, Stage: 1},
					{ComponentType: devicetypes.ComponentTypeCompute, Stage: 2},
				}},
			},
		}
		executor := &managerExecutor{executionID: "workflow-id"}
		manager := &ManagerImpl{
			inventoryStore: &submitTaskInventory{rack: fullRack},
			taskStore:      store,
			executor:       executor,
			ruleResolver:   operationrules.NewResolver(store),
		}

		err := manager.promoteTask(context.Background(), taskID)

		require.NoError(t, err)
		require.Equal(t, ruleID, *store.updatedScheduledTask.AppliedRuleID)
		require.Len(t, executor.lastRequest.Info.Components, 1)
		require.Equal(t, devicetypes.ComponentTypeCompute, executor.lastRequest.Info.Components[0].Type)
		require.Equal(t, "compute-1", executor.lastRequest.Info.Components[0].ComponentID)
	})
}

func TestManagerImpl_CreateAndExecuteTask(t *testing.T) {
	t.Run("waits when a target unlinks after admission", func(t *testing.T) {
		rackID := uuid.New()
		resolvedRack := newTestRack(rackID, "rack-1")
		unlinked := newTestComponent(
			uuid.New(),
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		)
		unlinked.ComponentID = ""
		resolvedRack.AddComponent(unlinked)
		store := &managerTaskStore{}
		executor := &managerExecutor{}
		manager := &ManagerImpl{
			taskStore:           store,
			executor:            executor,
			ruleResolver:        operationrules.NewResolver(store),
			conflictResolver:    conflict.NewResolver(store),
			defaultQueueTimeout: 30 * time.Minute,
		}
		startedAt := time.Now()

		taskID, err := manager.createAndExecuteTask(context.Background(), &operation.Request{
			Operation:        testPowerControlOperation(t),
			ConflictStrategy: operation.ConflictStrategyReject,
		}, resolvedRack, nil)

		require.NoError(t, err)
		require.NotEqual(t, uuid.Nil, taskID)
		require.Equal(t, 1, store.createTaskCalls)
		require.Len(t, store.statusUpdates, 1)
		update := store.statusUpdates[0]
		require.Equal(t, taskID, update.ID)
		require.Equal(t, taskcommon.TaskStatusWaiting, update.Status)
		require.NotNil(t, update.QueueExpiresAt)
		require.WithinDuration(
			t,
			startedAt.Add(manager.defaultQueueTimeout),
			*update.QueueExpiresAt,
			time.Second,
		)
		require.Zero(t, executor.executeCalls)
	})
}

func TestValidateResolvedRackTargets(t *testing.T) {
	tests := []struct {
		name         string
		op           operation.Wrapper
		ruleDef      *operationrules.RuleDefinition
		componentIDs []string
		macAddresses []string
		wantError    string
	}{
		{
			name: "linked components allow a disruptive operation",
			op: operation.Wrapper{
				Type: taskcommon.TaskTypePowerControl,
				Code: taskcommon.OpCodePowerControlPowerOff,
			},
			componentIDs: []string{"machine-1", "machine-2"},
		},
		{
			name: "unlinked component with MAC allows firmware operation",
			op: operation.Wrapper{
				Type: taskcommon.TaskTypeFirmwareControl,
				Code: taskcommon.OpCodeFirmwareControlUpgrade,
			},
			componentIDs: []string{"machine-1", ""},
			macAddresses: []string{"aa:bb:cc:dd:ee:01", "aa:bb:cc:dd:ee:02"},
		},
		{
			name: "unlinked component without MAC rejects firmware operation",
			op: operation.Wrapper{
				Type: taskcommon.TaskTypeFirmwareControl,
				Code: taskcommon.OpCodeFirmwareControlUpgrade,
			},
			componentIDs: []string{"machine-1", ""},
			wantError:    "selected components not linked to actual inventory (1)",
		},
		{
			name: "ingestion allows an unlinked expected component",
			op: operation.Wrapper{
				Type: taskcommon.TaskTypeBringUp,
				Code: taskcommon.OpCodeIngest,
			},
			ruleDef: &operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{
				MainOperation: operationrules.ActionConfig{Name: operationrules.ActionInjectExpectation},
			}}},
			componentIDs: []string{""},
		},
		{
			name: "ingestion with an actual inventory action rejects an unlinked component",
			op: operation.Wrapper{
				Type: taskcommon.TaskTypeBringUp,
				Code: taskcommon.OpCodeIngest,
			},
			ruleDef: &operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{
				MainOperation: operationrules.ActionConfig{Name: operationrules.ActionPowerControl},
			}}},
			componentIDs: []string{""},
			wantError:    "selected components not linked to actual inventory (1)",
		},
		{
			name: "inject expectation allows an unlinked expected component",
			op: operation.Wrapper{
				Type: taskcommon.TaskTypeInjectExpectation,
				Code: taskcommon.OpCodeInjectExpectation,
			},
			componentIDs: []string{""},
		},
		{
			name: "empty selected scope rejects every operation",
			op: operation.Wrapper{
				Type: taskcommon.TaskTypeBringUp,
				Code: taskcommon.OpCodeIngest,
			},
			wantError: "racks have no selected components",
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			rackID := uuid.New()
			resolvedRack := newTestRack(rackID, "rack-1")
			componentFlowIDs := make([]uuid.UUID, 0, len(test.componentIDs))
			for i, externalID := range test.componentIDs {
				flowID := uuid.New()
				componentFlowIDs = append(componentFlowIDs, flowID)
				comp := newTestComponent(
					flowID,
					rackID,
					devicetypes.ComponentTypeCompute,
					fmt.Sprintf("compute-%d", i),
				)
				comp.ComponentID = externalID
				if i < len(test.macAddresses) && test.macAddresses[i] != "" {
					mac, parseErr := net.ParseMAC(test.macAddresses[i])
					require.NoError(t, parseErr)
					comp.AddBMC(devicetypes.BMCTypeHost, bmc.BMC{MAC: bmc.MACAddress{HardwareAddr: mac}})
				}
				resolvedRack.AddComponent(comp)
			}

			err := validateResolvedRackTargets(
				test.op,
				test.ruleDef,
				map[uuid.UUID]*rack.Rack{rackID: resolvedRack},
			)
			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
				for i, externalID := range test.componentIDs {
					if externalID == "" {
						require.ErrorContains(t, err, componentFlowIDs[i].String())
					}
				}
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestWorkflowComponentsFrom(t *testing.T) {
	rackID := uuid.New()
	comp := newTestComponent(uuid.New(), rackID, devicetypes.ComponentTypeCompute, "compute-1")
	comp.ComponentID = "machine-1"
	mac, err := net.ParseMAC("aa:bb:cc:dd:ee:ff")
	require.NoError(t, err)
	comp.AddBMC(devicetypes.BMCTypeHost, bmc.BMC{MAC: bmc.MACAddress{HardwareAddr: mac}})
	resolvedRack := newTestRack(rackID, "rack-1")
	resolvedRack.AddComponent(comp)

	components := workflowComponentsFrom(resolvedRack)
	require.Len(t, components, 1)
	require.Equal(t, "machine-1", components[0].ComponentID)
	require.Equal(t, "aa:bb:cc:dd:ee:ff", components[0].MACAddress)
}

func TestManagerImpl_CreateAndExecuteIdempotentTask(t *testing.T) {
	t.Run("returns an existing scheduled task before rack conflict", func(t *testing.T) {
		ctx := context.Background()
		rackID := uuid.New()
		componentID := uuid.New()
		taskID := uuid.New()
		idempotencyKey := "operation-run-target:" + uuid.NewString()
		op := testPowerControlOperation(t)
		targetRack := newTestRack(rackID, "rack-1")
		targetRack.AddComponent(newTestComponent(
			componentID,
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		))
		existingTask := &taskdef.Task{
			ID:             taskID,
			Operation:      op,
			RackID:         rackID,
			Status:         taskcommon.TaskStatusPending,
			ExecutionID:    `{"workflow_id":"workflow","run_id":"run"}`,
			IdempotencyKey: idempotencyKey,
			Attributes: taskcommon.TaskAttributes{
				ComponentsByType: map[devicetypes.ComponentType][]uuid.UUID{
					devicetypes.ComponentTypeCompute: {componentID},
				},
			},
		}
		store := &managerTaskStore{
			activeTasksByRack: map[uuid.UUID][]*taskdef.Task{
				rackID: {
					{
						ID:        uuid.New(),
						Operation: op,
						RackID:    rackID,
						Status:    taskcommon.TaskStatusRunning,
						Attributes: taskcommon.TaskAttributes{
							ComponentsByType: map[devicetypes.ComponentType][]uuid.UUID{
								devicetypes.ComponentTypeCompute: {componentID},
							},
						},
					},
				},
			},
			taskByIdempotencyKey: map[string]*taskdef.Task{
				idempotencyKey: existingTask,
			},
		}
		manager := &ManagerImpl{
			taskStore:           store,
			conflictResolver:    conflict.NewResolver(store),
			maxWaitingPerRack:   defaultMaxWaitingPerRack,
			defaultQueueTimeout: defaultQueueTimeout,
		}

		gotTaskID, err := manager.createAndExecuteTask(ctx, &operation.Request{
			Operation:        op,
			Description:      "retry operation-run target",
			ConflictStrategy: operation.ConflictStrategyReject,
			RequiredRackID:   rackID,
			IdempotencyKey:   idempotencyKey,
		}, targetRack, nil)

		require.NoError(t, err)
		require.Equal(t, taskID, gotTaskID)
		require.Zero(t, store.listActiveCalls)
		require.Zero(t, store.createTaskCalls)
	})

	t.Run("schedules an existing pending task without an execution ID", func(t *testing.T) {
		ctx := context.Background()
		rackID := uuid.New()
		componentID := uuid.New()
		taskID := uuid.New()
		idempotencyKey := "operation-run-target:" + uuid.NewString()
		op := testPowerControlOperation(t)
		targetRack := newTestRack(rackID, "rack-1")
		targetRack.AddComponent(newTestComponent(
			componentID,
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		))
		existingTask := &taskdef.Task{
			ID:             taskID,
			Operation:      op,
			RackID:         rackID,
			Status:         taskcommon.TaskStatusPending,
			IdempotencyKey: idempotencyKey,
			Attributes: taskcommon.TaskAttributes{
				TraceID: "1234567890abcdef1234567890abcdef",
				ComponentsByType: map[devicetypes.ComponentType][]uuid.UUID{
					devicetypes.ComponentTypeCompute: {componentID},
				},
			},
		}
		store := &managerTaskStore{
			taskByIdempotencyKey: map[string]*taskdef.Task{
				idempotencyKey: existingTask,
			},
		}
		executor := &managerExecutor{executionID: `{"workflow_id":"workflow","run_id":"run"}`}
		manager := &ManagerImpl{
			taskStore:           store,
			executor:            executor,
			maxWaitingPerRack:   defaultMaxWaitingPerRack,
			defaultQueueTimeout: defaultQueueTimeout,
		}

		gotTaskID, err := manager.createAndExecuteTask(ctx, &operation.Request{
			Operation:        op,
			Description:      "retry operation-run target",
			ConflictStrategy: operation.ConflictStrategyReject,
			RequiredRackID:   rackID,
			IdempotencyKey:   idempotencyKey,
		}, targetRack, nil)

		require.NoError(t, err)
		require.Equal(t, taskID, gotTaskID)
		require.Equal(t, 1, executor.executeCalls)
		require.Equal(t, taskID, executor.lastRequest.Info.TaskID)
		require.Equal(t, existingTask.Attributes.TraceID, executor.lastRequest.Info.TraceID)
		require.Equal(t, 1, store.updateScheduledCalls)
		require.Equal(t, executor.executionID, store.updatedScheduledTask.ExecutionID)
		require.Zero(t, store.listActiveCalls)
		require.Zero(t, store.createTaskCalls)
	})

	t.Run("rejects an existing task for a different rack", func(t *testing.T) {
		requestedRackID := uuid.New()
		existingRackID := uuid.New()
		idempotencyKey := "operation-run-target:" + uuid.NewString()
		targetRack := newTestRack(requestedRackID, "rack-1")
		store := &managerTaskStore{
			taskByIdempotencyKey: map[string]*taskdef.Task{
				idempotencyKey: {
					ID:             uuid.New(),
					RackID:         existingRackID,
					IdempotencyKey: idempotencyKey,
				},
			},
		}
		manager := &ManagerImpl{taskStore: store}

		taskID, err := manager.createAndExecuteTask(context.Background(), &operation.Request{
			Operation:      testPowerControlOperation(t),
			RequiredRackID: requestedRackID,
			IdempotencyKey: idempotencyKey,
		}, targetRack, nil)

		require.Equal(t, uuid.Nil, taskID)
		require.ErrorContains(t, err, "idempotency key")
		require.ErrorContains(t, err, existingRackID.String())
		require.ErrorContains(t, err, requestedRackID.String())
		require.Equal(t, 1, store.lockKeyCalls)
		require.Empty(t, store.lockedRackIDs)
		require.Zero(t, store.createTaskCalls)
		require.Zero(t, store.updateScheduledCalls)
	})

	t.Run("cleans up scheduling persistence failure after transaction", func(t *testing.T) {
		tests := []struct {
			name                 string
			existingTask         bool
			updateScheduledErr   error
			transactionCommitErr error
			alreadyScheduled     bool
			wantTerminateCalls   int
			wantStatusUpdates    int
		}{
			{name: "new task rolls back without a status update", updateScheduledErr: errors.New("database unavailable"), wantTerminateCalls: 1},
			{name: "existing task is marked failed", existingTask: true, updateScheduledErr: errors.New("database unavailable"), wantTerminateCalls: 1, wantStatusUpdates: 1},
			{name: "commit failure cleans up the started execution", transactionCommitErr: errors.New("commit unavailable"), wantTerminateCalls: 1},
			{name: "commit failure does not terminate an existing execution", existingTask: true, alreadyScheduled: true, transactionCommitErr: errors.New("commit unavailable")},
		}

		for _, test := range tests {
			t.Run(test.name, func(t *testing.T) {
				rackID := uuid.New()
				componentID := uuid.New()
				idempotencyKey := "operation-run-target:" + uuid.NewString()
				op := testPowerControlOperation(t)
				targetRack := newTestRack(rackID, "rack-1")
				targetRack.AddComponent(newTestComponent(
					componentID,
					rackID,
					devicetypes.ComponentTypeCompute,
					"compute-1",
				))
				store := &managerTaskStore{
					taskByIdempotencyKey: map[string]*taskdef.Task{},
					updateScheduledErr:   test.updateScheduledErr,
					transactionCommitErr: test.transactionCommitErr,
				}
				if test.existingTask {
					executionID := ""
					if test.alreadyScheduled {
						executionID = `{"workflow_id":"existing","run_id":"run"}`
					}
					store.taskByIdempotencyKey[idempotencyKey] = &taskdef.Task{
						ID:             uuid.New(),
						Operation:      op,
						RackID:         rackID,
						Status:         taskcommon.TaskStatusPending,
						IdempotencyKey: idempotencyKey,
						ExecutionID:    executionID,
						Attributes: taskcommon.TaskAttributes{ComponentsByType: map[devicetypes.ComponentType][]uuid.UUID{
							devicetypes.ComponentTypeCompute: {componentID},
						}},
					}
				}
				executor := &managerExecutor{
					executionID:       `{"workflow_id":"workflow","run_id":"run"}`,
					transactionActive: func() bool { return store.transactionActive },
				}
				manager := &ManagerImpl{
					taskStore:        store,
					executor:         executor,
					ruleResolver:     operationrules.NewResolver(store),
					conflictResolver: conflict.NewResolver(store),
				}

				taskID, err := manager.createAndExecuteTask(context.Background(), &operation.Request{
					Operation:        op,
					ConflictStrategy: operation.ConflictStrategyReject,
					RequiredRackID:   rackID,
					IdempotencyKey:   idempotencyKey,
				}, targetRack, nil)

				require.Equal(t, uuid.Nil, taskID)
				if test.wantTerminateCalls > 0 {
					require.ErrorContains(t, err, "failed to persist scheduled task")
				} else {
					require.ErrorContains(t, err, "commit unavailable")
				}
				require.Equal(t, test.wantTerminateCalls, executor.terminateCalls)
				require.False(t, executor.terminationObservedTransaction)
				require.Len(t, store.statusUpdates, test.wantStatusUpdates)
				if test.wantStatusUpdates > 0 {
					require.Equal(t, taskcommon.TaskStatusFailed, store.statusUpdates[0].Status)
				}
			})
		}
	})

	t.Run("serializes concurrent retries until execution is persisted", func(t *testing.T) {
		rackID := uuid.New()
		componentID := uuid.New()
		taskID := uuid.New()
		idempotencyKey := "operation-run-target:" + uuid.NewString()
		op := testPowerControlOperation(t)
		targetRack := newTestRack(rackID, "rack-1")
		targetRack.AddComponent(newTestComponent(
			componentID,
			rackID,
			devicetypes.ComponentTypeCompute,
			"compute-1",
		))
		baseStore := &managerTaskStore{
			taskByIdempotencyKey: map[string]*taskdef.Task{
				idempotencyKey: {
					ID:             taskID,
					Operation:      op,
					RackID:         rackID,
					Status:         taskcommon.TaskStatusPending,
					IdempotencyKey: idempotencyKey,
					Attributes: taskcommon.TaskAttributes{
						ComponentsByType: map[devicetypes.ComponentType][]uuid.UUID{
							devicetypes.ComponentTypeCompute: {componentID},
						},
					},
				},
			},
		}
		transactionAttempts := make(chan struct{}, 2)
		store := &serialManagerTaskStore{
			managerTaskStore:    baseStore,
			transactionAttempts: transactionAttempts,
		}
		executor := &blockingManagerExecutor{
			managerExecutor: managerExecutor{
				executionID: `{"workflow_id":"workflow","run_id":"run"}`,
			},
			started: make(chan struct{}),
			release: make(chan struct{}),
		}
		manager := &ManagerImpl{
			taskStore: store,
			executor:  executor,
		}
		req := &operation.Request{
			Operation:        op,
			ConflictStrategy: operation.ConflictStrategyReject,
			RequiredRackID:   rackID,
			IdempotencyKey:   idempotencyKey,
		}

		results := make(chan uuid.UUID, 2)
		errs := make(chan error, 2)
		var submissions sync.WaitGroup
		submissions.Add(2)
		submit := func() {
			defer submissions.Done()
			gotTaskID, err := manager.createAndExecuteTask(t.Context(), req, targetRack, nil)
			results <- gotTaskID
			errs <- err
		}

		go submit()
		<-transactionAttempts
		<-executor.started
		go submit()
		<-transactionAttempts
		close(executor.release)
		submissions.Wait()
		close(results)
		close(errs)

		for err := range errs {
			require.NoError(t, err)
		}
		for gotTaskID := range results {
			require.Equal(t, taskID, gotTaskID)
		}
		require.EqualValues(t, 1, executor.calls.Load())
		require.Equal(t, 1, baseStore.updateScheduledCalls)
	})
}

func testPowerControlOperation(t *testing.T) operation.Wrapper {
	t.Helper()

	info, err := (&operations.PowerControlTaskInfo{
		Operation: operations.PowerOperationPowerOn,
	}).Marshal()
	require.NoError(t, err)

	return operation.Wrapper{
		Type: taskcommon.TaskTypePowerControl,
		Code: taskcommon.OpCodePowerControlPowerOn,
		Info: info,
	}
}

func testFirmwareControlOperation(t *testing.T) operation.Wrapper {
	t.Helper()

	info, err := (&operations.FirmwareControlTaskInfo{
		Operation:  operations.FirmwareOperationUpgrade,
		SubTargets: []string{"bmc"},
	}).Marshal()
	require.NoError(t, err)

	return operation.Wrapper{
		Type: taskcommon.TaskTypeFirmwareControl,
		Code: taskcommon.OpCodeFirmwareControlUpgrade,
		Info: info,
	}
}

func testPowerControlOperationWithRule(
	t *testing.T,
	ruleID uuid.UUID,
) operation.Wrapper {
	t.Helper()

	info, err := (&operations.PowerControlTaskInfo{
		Operation: operations.PowerOperationPowerOn,
		RuleID:    ruleID.String(),
	}).Marshal()
	require.NoError(t, err)

	return operation.Wrapper{
		Type: taskcommon.TaskTypePowerControl,
		Code: taskcommon.OpCodePowerControlPowerOn,
		Info: info,
	}
}

func testIngestOperation(t *testing.T, ruleID *uuid.UUID) operation.Wrapper {
	t.Helper()

	info := &operations.BringUpTaskInfo{OpCode: taskcommon.OpCodeIngest}
	if ruleID != nil {
		info.RuleID = ruleID.String()
	}
	raw, err := info.Marshal()
	require.NoError(t, err)

	return operation.Wrapper{
		Type: taskcommon.TaskTypeBringUp,
		Code: taskcommon.OpCodeIngest,
		Info: raw,
	}
}

type managerTaskStore struct {
	taskstore.Store
	waitingByRack   map[uuid.UUID]int
	statusUpdateErr error

	createdTasks                   []*taskdef.Task
	activeTasksByRack              map[uuid.UUID][]*taskdef.Task
	taskByIdempotencyKey           map[string]*taskdef.Task
	listActiveCalls                int
	createTaskCalls                int
	lockKeyCalls                   int
	lockedRackIDs                  []uuid.UUID
	updateScheduledCalls           int
	updateScheduledErr             error
	updatedScheduledTask           *taskdef.Task
	statusUpdates                  []*taskdef.TaskStatusUpdate
	skipStatusUpdate               bool
	statusUpdateContextErr         error
	statusUpdateContextHasDeadline bool
	runTransactionCalls            int
	transactionActive              bool
	transactionCommitErr           error
	countWaitingCalls              int
	waitingCount                   int
	rulesByID                      map[uuid.UUID]*operationrules.OperationRule
	operationRule                  *operationrules.OperationRule
	tasksByID                      map[uuid.UUID]*taskdef.Task
}

type serialManagerTaskStore struct {
	*managerTaskStore
	idempotencyMu       sync.Mutex
	transactionAttempts chan<- struct{}
}

func (s *serialManagerTaskStore) RunInTransaction(
	ctx context.Context,
	fn func(context.Context) error,
) error {
	s.transactionAttempts <- struct{}{}
	err := fn(ctx)
	s.idempotencyMu.Unlock()
	return err
}

func (s *serialManagerTaskStore) LockIdempotencyKey(_ context.Context, _ string) error {
	s.idempotencyMu.Lock()
	return nil
}

func (s *serialManagerTaskStore) UpdateScheduledTask(
	ctx context.Context,
	task *taskdef.Task,
) error {
	err := s.managerTaskStore.UpdateScheduledTask(ctx, task)
	if err != nil {
		return err
	}

	persisted := *task
	s.taskByIdempotencyKey[task.IdempotencyKey] = &persisted
	return nil
}

func (s *managerTaskStore) RunInTransaction(
	ctx context.Context,
	fn func(context.Context) error,
) error {
	s.runTransactionCalls++
	s.transactionActive = true
	defer func() { s.transactionActive = false }()
	if err := fn(ctx); err != nil {
		return err
	}
	return s.transactionCommitErr
}

func (s *managerTaskStore) CreateTask(_ context.Context, task *taskdef.Task) error {
	cloned := *task
	s.createdTasks = append(s.createdTasks, &cloned)
	if s.tasksByID == nil {
		s.tasksByID = make(map[uuid.UUID]*taskdef.Task)
	}
	s.tasksByID[cloned.ID] = &cloned
	s.createTaskCalls++
	return nil
}

func (s *managerTaskStore) LockRack(_ context.Context, rackID uuid.UUID) error {
	s.lockedRackIDs = append(s.lockedRackIDs, rackID)
	return nil
}

func (s *managerTaskStore) LockIdempotencyKey(_ context.Context, _ string) error {
	s.lockKeyCalls++
	return nil
}

func (s *managerTaskStore) GetTaskByIdempotencyKey(
	_ context.Context,
	key string,
) (*taskdef.Task, error) {
	return s.taskByIdempotencyKey[key], nil
}

func (s *managerTaskStore) GetTask(_ context.Context, id uuid.UUID) (*taskdef.Task, error) {
	return s.tasksByID[id], nil
}

func (s *managerTaskStore) GetTasks(_ context.Context, _ []uuid.UUID) ([]*taskdef.Task, error) {
	panic("managerTaskStore.GetTasks: not implemented")
}

func (s *managerTaskStore) ListTasks(
	_ context.Context,
	_ *taskcommon.TaskListOptions,
	_ *dbquery.Pagination,
) ([]*taskdef.Task, int32, error) {
	panic("managerTaskStore.ListTasks: not implemented")
}

func (s *managerTaskStore) ListNonTerminalTasksForRacks(
	_ context.Context,
	_ []uuid.UUID,
) ([]*taskdef.Task, error) {
	panic("managerTaskStore.ListNonTerminalTasksForRacks: not implemented")
}

func (s *managerTaskStore) ListPowerTasksForRack(_ context.Context, _ uuid.UUID) ([]taskdef.PowerTaskDetails, error) {
	panic("managerTaskStore.ListPowerTasksForRack: not implemented")
}

func (s *managerTaskStore) ListFirmwareTasksForRack(_ context.Context, _ uuid.UUID) ([]taskdef.FirmwareTaskDetails, error) {
	panic("managerTaskStore.ListFirmwareTasksForRack: not implemented")
}

func (s *managerTaskStore) LatestLeakageShutdownTaskStatuses(
	_ context.Context,
	_ []uuid.UUID,
) (map[uuid.UUID]taskcommon.TaskStatus, error) {
	panic("managerTaskStore.LatestLeakageShutdownTaskStatuses: not implemented")
}

func (s *managerTaskStore) UpdateScheduledTask(_ context.Context, task *taskdef.Task) error {
	s.updateScheduledCalls++
	s.updatedScheduledTask = task
	return s.updateScheduledErr
}

func (s *managerTaskStore) UpdateTaskStatus(
	ctx context.Context,
	update *taskdef.TaskStatusUpdate,
) (bool, error) {
	s.statusUpdateContextErr = ctx.Err()
	_, s.statusUpdateContextHasDeadline = ctx.Deadline()
	s.statusUpdates = append(s.statusUpdates, update)
	return !s.skipStatusUpdate && s.statusUpdateErr == nil, s.statusUpdateErr
}

func (s *managerTaskStore) UpdateTaskReport(
	_ context.Context,
	_ *taskdef.TaskReportUpdate,
) error {
	panic("managerTaskStore.UpdateTaskReport: not implemented")
}

func (s *managerTaskStore) ListActiveTasksForRack(
	_ context.Context,
	rackID uuid.UUID,
) ([]*taskdef.Task, error) {
	s.listActiveCalls++
	return s.activeTasksByRack[rackID], nil
}

func (s *managerTaskStore) ListWaitingTasksForRack(
	_ context.Context,
	_ uuid.UUID,
) ([]*taskdef.Task, error) {
	panic("managerTaskStore.ListWaitingTasksForRack: not implemented")
}

func (s *managerTaskStore) CountWaitingTasksForRack(_ context.Context, id uuid.UUID) (int, error) {
	s.countWaitingCalls++
	if s.waitingByRack != nil {
		return s.waitingByRack[id], nil
	}
	return s.waitingCount, nil
}

func (s *managerTaskStore) ListRacksWithWaitingTasks(_ context.Context) ([]uuid.UUID, error) {
	panic("managerTaskStore.ListRacksWithWaitingTasks: not implemented")
}

func (s *managerTaskStore) CreateRule(
	_ context.Context,
	_ *operationrules.OperationRule,
) error {
	panic("managerTaskStore.CreateRule: not implemented")
}

func (s *managerTaskStore) UpdateRule(
	_ context.Context,
	_ uuid.UUID,
	_ map[string]interface{},
) error {
	panic("managerTaskStore.UpdateRule: not implemented")
}

func (s *managerTaskStore) DeleteRule(_ context.Context, _ uuid.UUID) error {
	panic("managerTaskStore.DeleteRule: not implemented")
}

func (s *managerTaskStore) SetRuleAsDefault(_ context.Context, _ uuid.UUID) error {
	panic("managerTaskStore.SetRuleAsDefault: not implemented")
}

func (s *managerTaskStore) GetRule(
	_ context.Context,
	id uuid.UUID,
) (*operationrules.OperationRule, error) {
	return s.rulesByID[id], nil
}

func (s *managerTaskStore) GetRuleByName(
	_ context.Context,
	_ string,
) (*operationrules.OperationRule, error) {
	panic("managerTaskStore.GetRuleByName: not implemented")
}

func (s *managerTaskStore) GetDefaultRule(
	_ context.Context,
	_ taskcommon.TaskType,
	_ string,
) (*operationrules.OperationRule, error) {
	panic("managerTaskStore.GetDefaultRule: not implemented")
}

func (s *managerTaskStore) GetRuleByOperationAndRack(
	_ context.Context,
	_ taskcommon.TaskType,
	_ string,
	_ *uuid.UUID,
) (*operationrules.OperationRule, error) {
	return s.operationRule, nil
}

func (s *managerTaskStore) ListRules(
	_ context.Context,
	_ *taskcommon.OperationRuleListOptions,
	_ *dbquery.Pagination,
) ([]*operationrules.OperationRule, int32, error) {
	panic("managerTaskStore.ListRules: not implemented")
}

func (s *managerTaskStore) AssociateRuleWithRack(
	_ context.Context,
	_ uuid.UUID,
	_ uuid.UUID,
) error {
	panic("managerTaskStore.AssociateRuleWithRack: not implemented")
}

func (s *managerTaskStore) DisassociateRuleFromRack(
	_ context.Context,
	_ uuid.UUID,
	_ taskcommon.TaskType,
	_ string,
) error {
	panic("managerTaskStore.DisassociateRuleFromRack: not implemented")
}

func (s *managerTaskStore) GetRackRuleAssociation(
	_ context.Context,
	_ uuid.UUID,
	_ taskcommon.TaskType,
	_ string,
) (*uuid.UUID, error) {
	panic("managerTaskStore.GetRackRuleAssociation: not implemented")
}

func (s *managerTaskStore) ListRackRuleAssociations(
	_ context.Context,
	_ uuid.UUID,
) ([]*operationrules.RackRuleAssociation, error) {
	panic("managerTaskStore.ListRackRuleAssociations: not implemented")
}

var _ interface {
	RunInTransaction(context.Context, func(context.Context) error) error
} = (*managerTaskStore)(nil)

type managerExecutor struct {
	onExecute func(*taskdef.ExecutionRequest)

	executionID                    string
	validateCalls                  int
	validateErr                    error
	onValidate                     func(*taskdef.ExecutionRequest) error
	lastValidatedRequest           *taskdef.ExecutionRequest
	executeCalls                   int
	executeErr                     error
	onExecuteContext               func(context.Context)
	lastRequest                    *taskdef.ExecutionRequest
	terminateCalls                 int
	terminatedExecutionID          string
	terminationReason              string
	terminateErr                   error
	terminationContextErr          error
	terminationContextHasDeadline  bool
	transactionActive              func() bool
	terminationObservedTransaction bool
}

type blockingManagerExecutor struct {
	managerExecutor
	calls   atomic.Int32
	started chan struct{}
	release chan struct{}
}

func (e *blockingManagerExecutor) Execute(
	_ context.Context,
	_ *taskdef.ExecutionRequest,
) (*taskdef.ExecutionResponse, error) {
	if e.calls.Add(1) == 1 {
		close(e.started)
	}
	<-e.release
	return &taskdef.ExecutionResponse{ExecutionID: e.executionID}, nil
}

func (e *managerExecutor) Start(context.Context) error {
	return nil
}

func (e *managerExecutor) Stop(context.Context) error {
	return nil
}

func (e *managerExecutor) Type() taskcommon.ExecutorType {
	return taskcommon.ExecutorTypeTemporal
}

func (e *managerExecutor) Validate(req *taskdef.ExecutionRequest) error {
	e.validateCalls++
	e.lastValidatedRequest = req
	if e.onValidate != nil {
		return e.onValidate(req)
	}
	return e.validateErr
}

func (e *managerExecutor) Execute(
	ctx context.Context,
	req *taskdef.ExecutionRequest,
) (*taskdef.ExecutionResponse, error) {
	e.executeCalls++
	if e.onExecuteContext != nil {
		e.onExecuteContext(ctx)
	}
	e.lastRequest = req
	if e.onExecute != nil {
		e.onExecute(req)
	}
	if e.executeErr != nil {
		return nil, e.executeErr
	}
	return &taskdef.ExecutionResponse{ExecutionID: e.executionID}, nil
}

func (e *managerExecutor) CheckStatus(
	context.Context,
	string,
) (*taskdef.ExecutionStatus, error) {
	panic("managerExecutor.CheckStatus: not implemented")
}

func (e *managerExecutor) TerminateTask(
	ctx context.Context,
	executionID string,
	reason string,
) error {
	e.terminateCalls++
	e.terminatedExecutionID = executionID
	e.terminationReason = reason
	e.terminationContextErr = ctx.Err()
	_, e.terminationContextHasDeadline = ctx.Deadline()
	if e.transactionActive != nil {
		e.terminationObservedTransaction = e.transactionActive()
	}
	return e.terminateErr
}

// ListTaskContextForRack fails unexpected context reads in task-manager tests.
func (s *managerTaskStore) ListTaskContextForRack(_ context.Context, _ uuid.UUID) ([]taskdef.TaskContextMetadata, error) {
	panic("unexpected task context read")
}

func (s *managerTaskStore) ListTasksForReconciliation(context.Context, taskcommon.ExecutorType, uuid.UUID, int) ([]*taskdef.Task, error) {
	panic("unexpected ListTasksForReconciliation")
}
func (s *managerTaskStore) FinishTaskExecution(context.Context, *taskdef.Task, *taskdef.ExecutionStatus) (bool, error) {
	panic("unexpected FinishTaskExecution")
}

func TestValidateResolvedRackTargets_ComponentReset(t *testing.T) {
	for _, tc := range []struct {
		name         string
		typ          devicetypes.ComponentType
		externalID   string
		empty        bool
		wantCode     codes.Code
		wantUnlinked bool
	}{
		{name: "ingested switch", typ: devicetypes.ComponentTypeNVSwitch, externalID: "switch-1", wantCode: codes.OK},
		{name: "compute rejected", typ: devicetypes.ComponentTypeCompute, externalID: "host-1", wantCode: codes.InvalidArgument},
		{name: "unlinked switch rejected", typ: devicetypes.ComponentTypeNVSwitch, wantCode: codes.FailedPrecondition, wantUnlinked: true},
		{name: "empty selection rejected", empty: true, wantCode: codes.InvalidArgument},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rackID := uuid.New()
			r := newTestRack(rackID, "rack-1")
			if !tc.empty {
				r.Components = []component.Component{newTestComponent(uuid.New(), rackID, tc.typ, tc.externalID)}
			}
			err := validateResolvedRackTargets(operation.Wrapper{Type: taskcommon.TaskTypeComponentReset, Code: taskcommon.OpCodeNVOSFactoryReset}, nil, map[uuid.UUID]*rack.Rack{rackID: r})
			require.Equal(t, tc.wantCode, status.Code(err))
			if tc.wantUnlinked {
				var unlinked *unlinkedTargetsError
				require.ErrorAs(t, err, &unlinked)
			}
		})
	}
}

func TestManagerImpl_CreateResetTasks(t *testing.T) {
	for _, tc := range []struct {
		name             string
		conflictOnSecond bool
		cancelAfterFirst bool
	}{
		{name: "all rack tasks returned"},
		{name: "conflicting rack prevents every dispatch", conflictOnSecond: true},
		{name: "caller cancellation does not abandon accepted peers", cancelAfterFirst: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			first := uuid.MustParse("00000000-0000-0000-0000-000000000001")
			second := uuid.MustParse("00000000-0000-0000-0000-000000000002")
			racks := map[uuid.UUID]*rack.Rack{}
			for _, id := range []uuid.UUID{first, second} {
				r := newTestRack(id, id.String())
				r.Components = []component.Component{newTestComponent(uuid.New(), id, devicetypes.ComponentTypeNVSwitch, "switch-"+id.String())}
				racks[id] = r
			}
			store := &managerTaskStore{activeTasksByRack: map[uuid.UUID][]*taskdef.Task{}}
			if tc.conflictOnSecond {
				store.activeTasksByRack[second] = []*taskdef.Task{{Operation: operation.Wrapper{Type: taskcommon.TaskTypePowerControl}}}
			}
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			executor := &managerExecutor{}
			executor.onExecuteContext = func(scheduleCtx context.Context) {
				if tc.cancelAfterFirst && executor.executeCalls == 1 {
					cancel()
				}
				require.NoError(t, scheduleCtx.Err())
				_, bounded := scheduleCtx.Deadline()
				require.True(t, bounded)
			}
			manager := &ManagerImpl{taskStore: store, conflictResolver: conflict.NewResolver(store), executor: executor}
			info := &operations.ComponentResetTaskInfo{}
			raw, err := info.Marshal()
			require.NoError(t, err)
			ids, err := manager.createResetTasks(ctx, &operation.Request{Operation: operation.Wrapper{Type: info.Type(), Code: info.CodeString(), Info: raw}}, racks)
			if tc.conflictOnSecond {
				require.ErrorIs(t, err, ErrRackConflict)
				require.Empty(t, ids)
				require.Zero(t, store.createTaskCalls)
				require.Zero(t, store.updateScheduledCalls)
			} else {
				require.NoError(t, err)
				require.Len(t, ids, 2)
				require.Equal(t, 2, store.createTaskCalls)
				require.Equal(t, 2, store.updateScheduledCalls)
				require.Equal(t, 2, executor.executeCalls)
			}
		})
	}
}

func (s *managerTaskStore) ListPendingBatchDispatches(context.Context) ([]*taskdef.Task, error) {
	var tasks []*taskdef.Task
	for _, t := range s.tasksByID {
		if t.Status == taskcommon.TaskStatusPending && !t.IsScheduled() && t.Attributes.BatchDispatch == taskcommon.BatchDispatchReady {
			tasks = append(tasks, t)
		}
	}
	return tasks, nil
}

func (s *managerTaskStore) ClaimBatchDispatch(ctx context.Context, id uuid.UUID) (bool, error) {
	err := ctx.Err()
	if err != nil {
		return false, err
	}
	t := s.tasksByID[id]
	if t == nil || t.Status != taskcommon.TaskStatusPending || t.IsScheduled() || t.Attributes.BatchDispatch != taskcommon.BatchDispatchReady {
		return false, nil
	}
	t.Attributes.BatchDispatch = taskcommon.BatchDispatchStarted
	return true, nil
}

type failingRuleReadStore struct {
	taskstore.Store
	failures int
}

func (s *failingRuleReadStore) GetRule(ctx context.Context, id uuid.UUID) (*operationrules.OperationRule, error) {
	if s.failures > 0 {
		s.failures--
		return nil, errors.New("temporary rule read failure")
	}
	return s.Store.GetRule(ctx, id)
}

func TestNotifyingTaskStore_UpdateTaskStatus(t *testing.T) {
	t.Run("skips lookup and notification when a terminal callback changes no row", func(t *testing.T) {
		// This fake's GetTasks is deliberately unimplemented: a skipped write
		// must not continue into the lookup/notification path.
		store := &managerTaskStore{skipStatusUpdate: true}
		wrapped := newNotifyingTaskStore(store, nil)
		updated, err := wrapped.UpdateTaskStatus(t.Context(), &taskdef.TaskStatusUpdate{ID: uuid.New(), Status: taskcommon.TaskStatusCompleted})
		require.NoError(t, err)
		require.False(t, updated)
	})
}

// blockingRecoveryStore models a store call still unwinding after cancellation.
type blockingRecoveryStore struct {
	*managerTaskStore
	entered   chan struct{}
	cancelled chan struct{}
	release   chan struct{}
}

func (s *blockingRecoveryStore) ListPendingBatchDispatches(ctx context.Context) ([]*taskdef.Task, error) {
	close(s.entered)
	<-ctx.Done()
	close(s.cancelled)
	<-s.release
	return nil, ctx.Err()
}

func (s *blockingRecoveryStore) ListTasksForReconciliation(context.Context, taskcommon.ExecutorType, uuid.UUID, int) ([]*taskdef.Task, error) {
	return nil, nil
}

func (s *blockingRecoveryStore) ListRacksWithWaitingTasks(context.Context) ([]uuid.UUID, error) {
	return nil, nil
}

func TestManagerImpl_Stop(t *testing.T) {
	store := &blockingRecoveryStore{managerTaskStore: &managerTaskStore{}, entered: make(chan struct{}), cancelled: make(chan struct{}), release: make(chan struct{})}
	m := &ManagerImpl{taskStore: store, executor: &managerExecutor{}}
	m.promoter = conflict.NewPromoter(store, m.promoteTask, conflict.PromoterConfig{})
	require.NoError(t, m.Start(t.Context()))
	<-store.entered
	stopped := make(chan struct{})
	go func() {
		m.Stop(context.Background())
		close(stopped)
	}()
	<-store.cancelled
	select {
	case <-stopped:
		t.Error("Stop returned before recovery exited")
	case <-time.After(50 * time.Millisecond):
	}
	close(store.release)
	select {
	case <-stopped:
	case <-time.After(5 * time.Second):
		t.Fatal("Stop did not finish after recovery exited")
	}
}

func testSubmitTaskRejections(t *testing.T) {
	tests := []struct {
		name      string
		strategy  operation.ConflictStrategy
		cause     error
		wantTasks int
	}{
		{name: "rack conflict", cause: ErrRackConflict},
		{name: "queue full", strategy: operation.ConflictStrategyQueue, cause: ErrQueueFull},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			op := testPowerControlOperation(t)
			inventory := &submitTaskInventory{racks: map[uuid.UUID]*rack.Rack{}}
			store := &managerTaskStore{activeTasksByRack: map[uuid.UUID][]*taskdef.Task{}, waitingByRack: map[uuid.UUID]int{}, operationRule: &operationrules.OperationRule{ID: uuid.New(), RuleDefinition: operationrules.RuleDefinition{Steps: []operationrules.SequenceStep{{ComponentType: devicetypes.ComponentTypeCompute, Stage: 1}}}}}
			targets := []operation.RackTarget{}
			for i := range 1 {
				id := uuid.New()
				componentID := uuid.New()
				r := newTestRack(id, fmt.Sprintf("rack-%d", i))
				r.AddComponent(newTestComponent(componentID, id, devicetypes.ComponentTypeCompute, "compute"))
				inventory.racks[id] = r
				targets = append(targets, operation.RackTarget{Identifier: identifier.Identifier{ID: id}})
				store.activeTasksByRack[id] = []*taskdef.Task{{ID: uuid.New(), RackID: id, Operation: op, Status: taskcommon.TaskStatusRunning, Attributes: taskcommon.TaskAttributes{ComponentsByType: map[devicetypes.ComponentType][]uuid.UUID{devicetypes.ComponentTypeCompute: {componentID}}}}}
				store.waitingByRack[id] = 1
			}
			executor := &managerExecutor{}
			manager := &ManagerImpl{inventoryStore: inventory, taskStore: store, executor: executor, ruleResolver: operationrules.NewResolver(store), conflictResolver: conflict.NewResolver(store), maxWaitingPerRack: 1, defaultQueueTimeout: time.Hour}
			ids, err := manager.SubmitTask(context.Background(), &operation.Request{Operation: op, TargetSpec: operation.TargetSpec{Racks: targets}, ConflictStrategy: tt.strategy})
			if tt.cause != nil {
				require.ErrorIs(t, err, tt.cause)
				for _, target := range targets {
					require.ErrorContains(t, err, target.Identifier.ID.String())
				}
			} else {
				require.NoError(t, err)
			}
			require.Len(t, ids, tt.wantTasks)
			require.Equal(t, tt.wantTasks, store.createTaskCalls)
			require.Zero(t, executor.executeCalls)
			for _, task := range store.createdTasks {
				require.Equal(t, taskcommon.TaskStatusWaiting, task.Status)
				require.Contains(t, ids, task.ID)
			}
		})
	}
}
