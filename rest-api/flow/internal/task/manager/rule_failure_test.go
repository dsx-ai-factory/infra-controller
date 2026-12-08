// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package manager

import (
	"os"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/common/utils"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/operation"
	taskcommon "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/common"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/conflict"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operationrules"
	taskstore "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/store"
	taskdef "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/task"
	identifier "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/Identifier"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
)

func testRuleResolutionFailure(t *testing.T) {
	if os.Getenv("DB_PORT") == "" {
		t.Skip("PostgreSQL environment is required")
	}
	for _, tc := range []struct {
		name        string
		idempotent  bool
		newTask     bool
		publicRetry bool
		preempt     bool
	}{
		{name: "promoted task becomes failed"},
		{name: "existing keyed task commits failure", idempotent: true},
		{name: "public keyed retry commits failure", idempotent: true, publicRetry: true},
		{name: "preempting keyed retry commits failure", idempotent: true, publicRetry: true, preempt: true},
		{name: "new keyed task rolls back creation", idempotent: true, newTask: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			config, err := cdb.ConfigFromEnv()
			require.NoError(t, err)
			session, err := utils.UnitTestDB(t.Context(), t, config)
			require.NoError(t, err)
			t.Cleanup(session.Close)
			store := taskstore.NewPostgres(session)
			rackID, computeID, missingRuleID := uuid.New(), uuid.New(), uuid.New()
			target := newTestRack(rackID, "rack-1")
			target.AddComponent(newTestComponent(computeID, rackID, devicetypes.ComponentTypeCompute, "compute-1"))
			req := &operation.Request{Operation: testPowerControlOperationWithRule(t, missingRuleID), RequiredRackID: rackID, TargetSpec: operation.TargetSpec{Racks: []operation.RackTarget{{Identifier: identifier.Identifier{ID: rackID}}}}}
			if tc.idempotent {
				req.IdempotencyKey = uuid.NewString()
			}
			if tc.preempt {
				req.ConflictStrategy = operation.ConflictStrategyPreempt
			}
			task := newTaskForRack(t.Context(), req, target)
			task.Status = taskcommon.TaskStatusPending
			if !tc.newTask {
				require.NoError(t, store.CreateTask(t.Context(), &task))
			}
			var queued *taskdef.Task
			if tc.preempt {
				queuedTask := newTaskForRack(t.Context(), &operation.Request{Operation: testPowerControlOperation(t)}, target)
				queuedTask.Status = taskcommon.TaskStatusWaiting
				queuedTask.Message = "Queued after preempting reservation"
				deadline := time.Now().UTC().Add(time.Hour).Truncate(time.Microsecond)
				queuedTask.QueueExpiresAt = &deadline
				require.True(t, conflict.Conflicts(&task, &queuedTask))
				require.NoError(t, store.CreateTask(t.Context(), &queuedTask))
				queued = &queuedTask
			}
			executor := &managerExecutor{}
			manager := &ManagerImpl{
				taskStore: store, executor: executor,
				inventoryStore:   &submitTaskInventory{rack: target},
				ruleResolver:     operationrules.NewResolver(store),
				conflictResolver: conflict.NewResolver(store),
			}
			if tc.publicRetry {
				_, err = manager.SubmitTask(t.Context(), req)
			} else if tc.idempotent {
				_, err = manager.createAndExecuteIdempotentTask(t.Context(), req, target, nil)
			} else {
				err = manager.promoteTask(t.Context(), task.ID)
			}
			require.ErrorContains(t, err, missingRuleID.String())
			require.Zero(t, executor.executeCalls)
			require.Zero(t, executor.terminateCalls)
			if queued != nil {
				got, err := store.GetTask(t.Context(), queued.ID)
				require.NoError(t, err)
				require.Equal(t, taskcommon.TaskStatusWaiting, got.Status)
				require.Equal(t, queued.Message, got.Message)
				require.NotNil(t, got.QueueExpiresAt)
				require.True(t, queued.QueueExpiresAt.Equal(*got.QueueExpiresAt))
				require.Nil(t, got.FinishedAt)
			}
			if tc.newTask {
				got, err := store.GetTaskByIdempotencyKey(t.Context(), req.IdempotencyKey)
				require.NoError(t, err)
				require.Nil(t, got)
			} else {
				got, err := store.GetTask(t.Context(), task.ID)
				require.NoError(t, err)
				require.Equal(t, taskcommon.TaskStatusFailed, got.Status)
				require.Contains(t, got.Message, missingRuleID.String())
				require.NotNil(t, got.FinishedAt)
				require.Empty(t, got.ExecutionID)
				active, err := store.ListActiveTasksForRack(t.Context(), rackID)
				require.NoError(t, err)
				require.Empty(t, active)
			}
		})
	}
}

func TestManagerImpl_FailUnscheduledTask(t *testing.T) {
	if os.Getenv("DB_PORT") == "" {
		t.Skip("PostgreSQL environment is required")
	}
	for _, tc := range []struct {
		name        string
		status      taskcommon.TaskStatus
		executionID string
		wantFailed  bool
	}{
		{name: "unscheduled pending", status: taskcommon.TaskStatusPending, wantFailed: true},
		{name: "scheduled pending", status: taskcommon.TaskStatusPending, executionID: "accepted"},
		{name: "running", status: taskcommon.TaskStatusRunning},
		{name: "waiting", status: taskcommon.TaskStatusWaiting},
		{name: "terminal", status: taskcommon.TaskStatusCompleted},
	} {
		t.Run(tc.name, func(t *testing.T) {
			config, err := cdb.ConfigFromEnv()
			require.NoError(t, err)
			session, err := utils.UnitTestDB(t.Context(), t, config)
			require.NoError(t, err)
			t.Cleanup(session.Close)
			store := taskstore.NewPostgres(session)
			task := &taskdef.Task{ID: uuid.New(), RackID: uuid.New(), Operation: testPowerControlOperation(t), Status: tc.status, ExecutionID: tc.executionID, ExecutorType: taskcommon.ExecutorTypeTemporal}
			require.NoError(t, store.CreateTask(t.Context(), task))
			manager := &ManagerImpl{taskStore: store}
			require.NoError(t, manager.failUnscheduledTask(t.Context(), task.ID, &ruleResolutionError{cause: os.ErrNotExist}))
			got, err := store.GetTask(t.Context(), task.ID)
			require.NoError(t, err)
			want := tc.status
			if tc.wantFailed {
				want = taskcommon.TaskStatusFailed
			}
			require.Equal(t, want, got.Status)
			require.Equal(t, tc.executionID, got.ExecutionID)
		})
	}
}
