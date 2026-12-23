// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package common

import (
	"fmt"
	"slices"

	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/deviceinfo"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	"github.com/google/uuid"
)

type TaskType string

const (
	TaskTypeComponentReset    TaskType = "component_reset"
	TaskTypeUnknown           TaskType = "unknown"
	TaskTypeInjectExpectation TaskType = "inject_expectation"
	TaskTypePowerControl      TaskType = "power_control"
	TaskTypeFirmwareControl   TaskType = "firmware_control"
	TaskTypeBringUp           TaskType = "bring_up"
	TaskTypeDecommission      TaskType = "decommission"
)

func TaskTypeFromString(s string) TaskType {
	tt := TaskType(s)
	if tt.IsValid() {
		return tt
	}
	return TaskTypeUnknown
}

func (tt TaskType) IsZero() bool {
	return tt == ""
}

func (tt TaskType) IsValid() bool {
	switch tt {
	case TaskTypeComponentReset, TaskTypeInjectExpectation, TaskTypePowerControl,
		TaskTypeFirmwareControl, TaskTypeBringUp, TaskTypeDecommission:
		return true
	default:
		return false
	}
}

func (tt TaskType) String() string {
	return string(tt)
}

type ExecutorType string

const (
	ExecutorTypeUnknown  ExecutorType = "unknown"
	ExecutorTypeTemporal ExecutorType = "temporal"
)

func (et ExecutorType) IsValid() bool {
	return et != ExecutorTypeUnknown
}

type TaskStatus string

const (
	TaskStatusUnknown    TaskStatus = "unknown"
	TaskStatusPending    TaskStatus = "pending"
	TaskStatusRunning    TaskStatus = "running"
	TaskStatusCompleted  TaskStatus = "completed"
	TaskStatusFailed     TaskStatus = "failed"
	TaskStatusTerminated TaskStatus = "terminated"
	// TaskStatusWaiting means the task is waiting for a pre-execution condition,
	// such as rack availability or target linkage. It is NOT a finished state.
	TaskStatusWaiting TaskStatus = "waiting"
)

func (s TaskStatus) IsFinished() bool {
	return s == TaskStatusCompleted ||
		s == TaskStatusFailed ||
		s == TaskStatusTerminated
}

// NonTerminalTaskStatuses returns every status surfaced by active-only task
// queries and inventory task statistics.
func NonTerminalTaskStatuses() []TaskStatus {
	return []TaskStatus{
		TaskStatusWaiting,
		TaskStatusPending,
		TaskStatusRunning,
	}
}

type TaskListOptions struct {
	TaskType TaskType
	RackID   uuid.UUID
	// ComponentID, when non-zero, restricts results to tasks whose
	// TaskAttributes.ComponentsByType contains this UUID under any
	// component type or the NVOS compute restart scope.
	ComponentID uuid.UUID
	ActiveOnly  bool
	// EventFilter restricts Tasks by captured event provenance when non-nil.
	EventFilter *EventTaskFilter
}

// EventTaskFilter selects event-triggered Tasks. Empty fields include every event.
// PolicyID is the event policy, independently of a Task's operation rule.
type EventTaskFilter struct {
	EventType string
	PolicyID  uuid.UUID
}

type OperationRuleListOptions struct {
	OperationType TaskType
	IsDefault     *bool
}

// BatchDispatchState distinguishes work not yet attempted from work whose
// external acceptance may already have happened.
type BatchDispatchState string

const (
	BatchDispatchReady   BatchDispatchState = "ready"
	BatchDispatchStarted BatchDispatchState = "started"
)

// TaskAttributes holds flexible task metadata stored as a single jsonb
// column. New fields can be added here without requiring a DB migration.
type TaskAttributes struct {
	// BatchDispatch is absent on non-batch tasks. Started work is never
	// automatically replayed solely because its execution handle is missing.
	BatchDispatch BatchDispatchState `json:"batch_dispatch,omitempty"`
	// TargetResolution is absent on tasks created before explicit resolution modes.
	TargetResolution *TargetResolution `json:"target_resolution,omitempty"`
	// FirmwareRestartRequired records the admission-time NVOS restart decision.
	// Nil means no decision was recorded; false is an evaluated non-restart task.
	FirmwareRestartRequired *bool `json:"firmware_restart_required,omitempty"`

	// FirmwareRestartComputeIDs is the admission-time rack compute snapshot for
	// an NVOS update. It participates in conflicts and public task membership,
	// while ComponentsByType retains the firmware selection even for old readers.
	FirmwareRestartComputeIDs []uuid.UUID `json:"firmware_restart_compute_ids,omitempty"`

	// TraceID correlates execution attempts, including after queueing or restart.
	TraceID string `json:"trace_id,omitempty"`
	// ComponentsByType maps each targeted component type to its UUIDs.
	// Nil means the task targets no specific components.
	ComponentsByType map[devicetypes.ComponentType][]uuid.UUID `json:"components_by_type,omitempty"` //nolint:lll
}

// AllComponentUUIDs returns unique targeted and restart-only component UUIDs,
// in no guaranteed order.
func (a TaskAttributes) AllComponentUUIDs() []uuid.UUID {
	total := len(a.FirmwareRestartComputeIDs)
	for _, ids := range a.ComponentsByType {
		total += len(ids)
	}

	if total == 0 {
		return nil
	}

	uuids := make([]uuid.UUID, 0, total)
	for _, ids := range a.ComponentsByType {
		uuids = append(uuids, ids...)
	}

	for _, id := range a.FirmwareRestartComputeIDs {
		if !slices.Contains(uuids, id) {
			uuids = append(uuids, id)
		}
	}
	return uuids //nolint:gocritic
}

type ComponentInfo struct {
	Type        devicetypes.ComponentType
	DeviceInfo  deviceinfo.DeviceInfo
	ComponentID string // Component ID from the component manager service
}

func (ci *ComponentInfo) Validate() error {
	if ci.Type == devicetypes.ComponentTypeUnknown {
		return fmt.Errorf("component type is unknown")
	}

	if !ci.DeviceInfo.VerifyIDOrSerial() {
		return fmt.Errorf("component device info is invalid")
	}

	return nil
}
