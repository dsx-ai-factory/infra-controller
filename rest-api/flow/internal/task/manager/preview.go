// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package manager

import (
	"bytes"
	"context"
	"fmt"
	"slices"

	"github.com/google/uuid"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/operation"
	taskcommon "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/common"
	taskdef "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/task"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	flowerrors "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/errors"
)

// TaskAdmission is the conflict outcome a task would have if it were submitted.
type TaskAdmission string

const (
	// TaskAdmissionRun means no conflicting task is active and the task would
	// start immediately.
	TaskAdmissionRun TaskAdmission = "run"
	// TaskAdmissionQueue means a conflicting task is active and the request
	// chose to queue, so the task would wait for the rack.
	TaskAdmissionQueue TaskAdmission = "queue"
	// TaskAdmissionReject means the task would not be admitted.
	TaskAdmissionReject TaskAdmission = "reject"
)

// PreviewComponent identifies a component a would-be task targets or skips.
type PreviewComponent struct {
	Type devicetypes.ComponentType
	ID   uuid.UUID
	// Reason is set only on skipped components.
	Reason string
}

// TaskPreview describes the task a submission would create for one rack.
type TaskPreview struct {
	RackID     uuid.UUID
	RackName   string
	Components []PreviewComponent
	Skipped    []PreviewComponent
	// RuleID is uuid.Nil when a built-in default rule would apply.
	RuleID          uuid.UUID
	RuleName        string
	Admission       TaskAdmission
	AdmissionReason string
}

// PreviewTask reports the tasks SubmitTask would create for req without
// creating, locking, or dispatching anything. It runs the same request
// validation, target resolution, rule selection, and applicability checks as
// SubmitTask, then evaluates conflicts read-only.
//
// The result is a point-in-time snapshot: SubmitTask serializes admission
// under a per-rack lock, so a later submission can still be queued or rejected
// if rack state changes in between. Checks that run at execution time, such as
// component readiness, are not evaluated.
//
// Only power-control operations are supported; other operation types build
// their tasks differently and are rejected rather than previewed inaccurately.
func (m *ManagerImpl) PreviewTask(
	ctx context.Context,
	req *operation.Request,
) ([]TaskPreview, error) {
	if err := validateTaskRequest(req); err != nil {
		return nil, err
	}
	if req.Operation.Type != taskcommon.TaskTypePowerControl {
		return nil, flowerrors.GRPCErrorInvalidArgument(fmt.Sprintf(
			"dry run is not supported for %s operations", req.Operation.Type,
		))
	}
	if req.ConflictStrategy == operation.ConflictStrategyPreempt {
		return nil, flowerrors.GRPCErrorInvalidArgument("dry run does not support preemption")
	}

	targets, err := m.validateTask(ctx, req, nil)
	if err != nil {
		return nil, err
	}

	rackIDs := make([]uuid.UUID, 0, len(targets.racks))
	for id := range targets.racks {
		rackIDs = append(rackIDs, id)
	}
	slices.SortFunc(rackIDs, func(a, b uuid.UUID) int { return bytes.Compare(a[:], b[:]) })

	previews := make([]TaskPreview, 0, len(rackIDs))
	for _, id := range rackIDs {
		targetRack := targets.racks[id]
		resolution := targets.resolutions[id]

		rule, err := m.resolveOperationRule(ctx, req.Operation, id)
		if err != nil {
			return nil, err
		}
		stepTypes := map[devicetypes.ComponentType]struct{}{}
		for _, step := range rule.RuleDefinition.Steps {
			stepTypes[step.ComponentType] = struct{}{}
		}

		preview := TaskPreview{
			RackID: id, RackName: targetRack.Info.Name,
			RuleID: rule.ID, RuleName: rule.Name,
		}

		skipped := map[uuid.UUID]struct{}{}
		if resolution != nil {
			for _, s := range resolution.Skipped {
				skipped[s.ComponentID] = struct{}{}
				preview.Skipped = append(preview.Skipped, PreviewComponent{
					Type: s.ComponentType, ID: s.ComponentID, Reason: s.Reason,
				})
			}
		}
		for _, c := range targetRack.Components {
			if _, isSkipped := skipped[c.Info.ID]; isSkipped {
				continue
			}
			pc := PreviewComponent{Type: c.Type, ID: c.Info.ID}
			// Only component types with a rule step are operated on; the rule,
			// not the selection, decides the execution scope.
			if _, ok := stepTypes[c.Type]; !ok {
				pc.Reason = "component type has no step in the operation rule"
				preview.Skipped = append(preview.Skipped, pc)
				continue
			}
			preview.Components = append(preview.Components, pc)
		}

		// Build the task exactly as SubmitTask does so the conflict check sees
		// the same operation and component membership.
		task := newTaskForRack(ctx, req, targetRack, resolution)
		preview.Admission, preview.AdmissionReason, err = m.previewAdmission(ctx, req, id, &task)
		if err != nil {
			return nil, err
		}
		previews = append(previews, preview)
	}
	return previews, nil
}

// previewAdmission mirrors lockRackAndResolveConflict without taking the rack
// lock or writing the task.
func (m *ManagerImpl) previewAdmission(
	ctx context.Context,
	req *operation.Request,
	rackID uuid.UUID,
	task *taskdef.Task,
) (TaskAdmission, string, error) {
	hasConflict, err := m.conflictResolver.HasConflict(ctx, task)
	if err != nil {
		return "", "", err
	}
	if !hasConflict {
		return TaskAdmissionRun, "", nil
	}

	if req.ConflictStrategy != operation.ConflictStrategyQueue {
		return TaskAdmissionReject,
			fmt.Sprintf("rack %s already has a conflicting task", rackID), nil
	}

	count, err := m.taskStore.CountWaitingTasksForRack(ctx, rackID)
	if err != nil {
		return "", "", err
	}
	if count >= m.maxWaitingPerRack {
		return TaskAdmissionReject,
			fmt.Sprintf("rack %s waiting queue is full (%d/%d tasks)", rackID, count, m.maxWaitingPerRack), nil
	}
	return TaskAdmissionQueue,
		fmt.Sprintf("rack %s already has a conflicting task; this task would wait for it", rackID), nil
}
