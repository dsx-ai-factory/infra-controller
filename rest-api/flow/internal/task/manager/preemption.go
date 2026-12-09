// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package manager

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/google/uuid"
	"github.com/rs/zerolog/log"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/operation"
	taskcommon "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/common"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/conflict"
	taskdef "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/task"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/rack"
)

// Commit the displaced tasks' terminal state and the preempting reservation
// together, before contacting Temporal. A dispatch failure must not roll back
// the fence and allow an old readiness waiter to resume hardware operations.
func (m *ManagerImpl) createAndExecutePreemptingTask(ctx context.Context, req *operation.Request, targetRack *rack.Rack, resolutions ...*taskcommon.TargetResolution) (uuid.UUID, error) {
	task := newTaskForRack(ctx, req, targetRack, resolutions...)
	if err := initializeTargetReport(&task); err != nil {
		return uuid.Nil, err
	}
	preserve := req.SubmitOptions.PreserveConflictingTask
	var displaced []*taskdef.Task
	existingReservation := false
	var resolutionErr error
	err := m.taskStore.RunInTransaction(ctx, func(txCtx context.Context) error {
		displaced = nil
		existingReservation = false
		resolutionErr = nil
		if req.HasIdempotencyKey() {
			if err := m.taskStore.LockIdempotencyKey(txCtx, req.IdempotencyKey); err != nil {
				return err
			}
			existing, err := m.taskStore.GetTaskByIdempotencyKey(txCtx, req.IdempotencyKey)
			if err != nil {
				return err
			}
			if existing != nil {
				if err := validateIdempotentTaskRack(req, existing); err != nil {
					return err
				}
				task = *existing
				existingReservation = true
				if task.IsScheduled() || task.Status.IsFinished() {
					return nil
				}
			}
		}
		if err := m.taskStore.LockRack(txCtx, task.RackID); err != nil {
			return err
		}
		if existingReservation && task.Status == taskcommon.TaskStatusPending {
			// A resumed reservation bypasses new-request preflight. Recheck its
			// saved operation before displacing any other task.
			rule, err := m.resolveOperationRule(txCtx, task.Operation, task.RackID)
			if err != nil || rule == nil {
				if err == nil {
					err = fmt.Errorf("resolver returned nil rule (should never happen)")
				}
				resolutionErr = &ruleResolutionError{cause: fmt.Errorf("failed to resolve operation rule: %w", err)}
				// Commit only this Pending reservation's failure. Returning its
				// resolution error here would roll the status update back.
				if statusErr := m.failUnscheduledTask(txCtx, task.ID, resolutionErr); statusErr != nil {
					return errors.Join(resolutionErr, statusErr)
				}
				return nil
			}
		}
		tasks, err := m.taskStore.ListActiveTasksForRack(txCtx, task.RackID)
		if err != nil {
			return err
		}
		waiting, err := m.taskStore.ListWaitingTasksForRack(txCtx, task.RackID)
		if err != nil {
			return err
		}
		tasks = append(tasks, waiting...)
		for _, existing := range tasks {
			if existing.ID == task.ID || !conflict.Conflicts(&task, existing) {
				continue
			}
			if preserve != nil && preserve(existing.Operation) {
				continue
			}
			updated, err := m.taskStore.UpdateTaskStatus(txCtx, &taskdef.TaskStatusUpdate{
				ID: existing.ID, Status: taskcommon.TaskStatusTerminated,
				Message: fmt.Sprintf("Preempted by task %s; resubmit manually when safe", task.ID),
			})
			if err != nil {
				return err
			}
			if updated {
				displaced = append(displaced, existing)
			}
		}
		task.Status = taskcommon.TaskStatusPending
		task.Message = "Preempting task: bypassing the conflict queue"
		if existingReservation {
			_, err := m.taskStore.UpdateTaskStatus(txCtx, &taskdef.TaskStatusUpdate{ID: task.ID, Status: task.Status, Message: task.Message})
			return err
		}
		return m.taskStore.CreateTask(txCtx, &task)
	})
	if err != nil {
		return uuid.Nil, err
	}
	if resolutionErr != nil {
		return uuid.Nil, resolutionErr
	}
	// Termination is cleanup, not the dispatch fence. Run it after the new
	// submission so a slow/unavailable termination RPC cannot delay dispatch.
	defer m.terminatePreempted(ctx, displaced)
	if req.HasIdempotencyKey() {
		return m.createAndExecuteIdempotentTask(ctx, req, targetRack, nil, resolutions...)
	}
	if err := m.resolveAndExecuteTask(ctx, &task, targetRack); err != nil {
		return uuid.Nil, err
	}
	return task.ID, nil
}

func (m *ManagerImpl) terminatePreempted(ctx context.Context, tasks []*taskdef.Task) {
	cleanupCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 5*time.Second)
	defer cancel()
	for _, task := range tasks {
		if !task.IsScheduled() {
			continue
		}
		if cleanupCtx.Err() != nil {
			return
		}
		err := m.executor.TerminateTask(cleanupCtx, task.ExecutionID, "Preempted by another task")
		if err != nil {
			log.Warn().Err(err).Str("task_id", task.ID.String()).Msg("Failed to terminate preempted workflow; persisted task fence remains active")
		}
	}
}
