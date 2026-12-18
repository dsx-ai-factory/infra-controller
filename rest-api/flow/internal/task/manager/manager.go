// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package manager

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/google/uuid"
	"github.com/rs/zerolog/log"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/common/logcorrelation"
	inventoryresolver "github.com/NVIDIA/infra-controller/rest-api/flow/internal/inventory/resolver"
	inventorystore "github.com/NVIDIA/infra-controller/rest-api/flow/internal/inventory/store"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/operation"
	taskcommon "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/common"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/conflict"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/executor"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/message"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operationrules"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	taskstore "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/store"
	taskdef "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/task"
	identifier "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/Identifier"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	flowerrors "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/errors"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/component"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/rack"
)

const (
	defaultMaxWaitingPerRack     = 5
	defaultQueueTimeout          = time.Hour
	schedulingCleanupTimeout     = 5 * time.Second
	schedulingPersistenceFailure = "Task scheduling metadata could not be persisted"
)

var (
	errRecordedTargetsChanged = errors.New("recorded task targets are no longer present")

	// ErrRackConflict marks a rejected task submission caused by an active
	// conflicting task on the target rack.
	ErrRackConflict = errors.New("rack conflict")

	// ErrQueueFull marks a submission rejected by the per-rack waiting limit.
	ErrQueueFull = errors.New("rack waiting queue is full")

	// ErrTaskNotCancellable marks a cancellation rejected because the task has
	// already reached a terminal state other than Terminated.
	ErrTaskNotCancellable = errors.New("task cannot be cancelled")
)

// Config holds the configuration for the task manager.
type Config struct {
	InventoryStore inventorystore.Store // For rack/component lookups (read-only)
	TaskStore      taskstore.Store      // For task persistence
	ExecutorConfig executor.ExecutorConfig
	// Note: RuleResolver is created internally from TaskStore

	// NVLinkDomains reads Core NVLink Domains to resolve Domain targets. Nil
	// rejects Domain targets as unavailable.
	NVLinkDomains inventoryresolver.NVLinkDomainReader

	// MaxWaitingTasksPerRack is the maximum number of queued tasks allowed per
	// rack. Zero uses the default (5).
	MaxWaitingTasksPerRack int
	// DefaultQueueTimeout is the expiry duration for tasks that do not supply
	// their own QueueTimeout. Zero uses the default (1 hour).
	DefaultQueueTimeout time.Duration
	// PromoterConfig tunes the Promoter's sweep interval and channel size.
	// Zero values use the Promoter's own defaults.
	PromoterConfig conflict.PromoterConfig
}

func (c *Config) applyDefaults() {
	if c.MaxWaitingTasksPerRack <= 0 {
		c.MaxWaitingTasksPerRack = defaultMaxWaitingPerRack
	}

	if c.DefaultQueueTimeout <= 0 {
		c.DefaultQueueTimeout = defaultQueueTimeout
	}
}

// Validate returns an error if the Config is missing required fields.
func (c *Config) Validate() error {
	if c == nil {
		return fmt.Errorf("configuration is nil")
	}

	if c.InventoryStore == nil {
		return fmt.Errorf("inventory store is required")
	}

	if c.TaskStore == nil {
		return fmt.Errorf("task store is required")
	}

	if c.ExecutorConfig == nil {
		return fmt.Errorf("executor config is required")
	}

	return c.ExecutorConfig.Validate()
}

// Manager defines the public interface for task lifecycle management.
type Manager interface {
	Start(ctx context.Context) error
	Stop(ctx context.Context)
	SubmitTask(ctx context.Context, req *operation.Request) ([]uuid.UUID, error)
	// PreviewTask reports the tasks SubmitTask would create without creating,
	// locking, or dispatching anything.
	PreviewTask(ctx context.Context, req *operation.Request) ([]TaskPreview, error)
	CancelTask(ctx context.Context, taskID uuid.UUID) error
}

// ManagerImpl maintains unfinished tasks, schedules them via temporal workflows,
// and monitors their progress.
type ManagerImpl struct {
	inventoryStore   inventorystore.Store // For rack/component lookups
	taskStore        taskstore.Store      // For task persistence
	executor         executor.Executor
	ruleResolver     *operationrules.Resolver // Resolves operation rules (created internally)
	conflictResolver *conflict.Resolver
	promoter         *conflict.Promoter
	nvLinkDomains    inventoryresolver.NVLinkDomainReader

	maxWaitingPerRack   int
	defaultQueueTimeout time.Duration

	ctx         context.Context
	cancel      context.CancelFunc
	startOnce   sync.Once
	stopOnce    sync.Once
	reconcileWG sync.WaitGroup
}

// New creates a new task manager.
func New(ctx context.Context, conf *Config) (*ManagerImpl, error) {
	if err := conf.Validate(); err != nil {
		return nil, err
	}
	conf.applyDefaults()

	// Skeleton manager first — promoteTask is a bound method, m must exist.
	m := &ManagerImpl{
		inventoryStore:      conf.InventoryStore,
		nvLinkDomains:       conf.NVLinkDomains,
		maxWaitingPerRack:   conf.MaxWaitingTasksPerRack,
		defaultQueueTimeout: conf.DefaultQueueTimeout,
	}

	// Promoter needs m.promoteTask.
	promoter := conflict.NewPromoter(
		conf.TaskStore, m.promoteTask, conf.PromoterConfig,
	)

	// wrappedStore must exist before executor.New so it can be passed as the
	// updater. Activities use it so completions fire Promoter notifications.
	wrappedStore := newNotifyingTaskStore(conf.TaskStore, promoter)

	// Build executor — updater is passed explicitly, no global involved at this layer.
	exec, err := executor.New(ctx, conf.ExecutorConfig, wrappedStore, wrappedStore)
	if err != nil {
		return nil, err
	}

	m.executor = exec
	m.taskStore = wrappedStore
	m.promoter = promoter
	m.ruleResolver = operationrules.NewResolver(wrappedStore)
	m.conflictResolver = conflict.NewResolver(wrappedStore)

	return m, nil
}

// Start starts the task manager to make it ready to accept tasks.
func (m *ManagerImpl) Start(ctx context.Context) error {
	var startErr error

	m.startOnce.Do(func() {
		if m.executor == nil {
			startErr = fmt.Errorf("executor is required")
			return
		}

		if err := m.executor.Start(ctx); err != nil {
			startErr = fmt.Errorf("failed to start executor: %w", err)
			return
		}

		startCtx, cancel := context.WithCancel(ctx)
		m.ctx = startCtx
		m.cancel = cancel

		m.promoter.Start(startCtx)
		m.reconcileWG.Add(1)
		go m.runBatchDispatchRecovery(startCtx)
		m.reconcileWG.Add(1)
		go m.reconcileLoop(startCtx)
	})

	return startErr
}

// Stop shuts down the manager and waits for all routines to finish.
func (m *ManagerImpl) Stop(ctx context.Context) {
	m.stopOnce.Do(func() {
		if m.cancel != nil {
			m.cancel()
		}

		m.reconcileWG.Wait()
		if m.executor != nil {
			if err := m.executor.Stop(ctx); err != nil {
				log.Warn().Err(err).Msg("failed to stop executor")
			}
		}
	})
}

// SubmitTask submits a task to the task manager.
// The TargetSpec is resolved to racks via inventory; one Task is created per
// rack. ConflictStrategy selects rejection, queueing, or trusted internal
// preemption with runtime SubmitOptions. Returns the admitted task IDs.
func (m *ManagerImpl) SubmitTask(
	ctx context.Context,
	req *operation.Request,
) ([]uuid.UUID, error) {
	err := validateTaskRequest(req)
	if err != nil {
		return nil, err
	}
	ctx = logcorrelation.Restore(ctx, req.TraceID)
	ctx = logcorrelation.Restore(ctx, logcorrelation.Capture(ctx))

	preempt := req.ConflictStrategy == operation.ConflictStrategyPreempt
	var accepted *taskdef.Task

	// A caller may retry after task submission succeeded but persisting the
	// returned task ID failed. Once the task is scheduled, its idempotency key
	// owns the outcome; mutable inventory and rule state must not turn that
	// retry into a failure.
	if req.HasIdempotencyKey() {
		existing, err := m.taskStore.GetTaskByIdempotencyKey(ctx, req.IdempotencyKey)
		if err != nil {
			return nil, fmt.Errorf("look up idempotent task: %w", err)
		}
		if err := validateIdempotentTaskRack(req, existing); err != nil {
			return nil, err
		}
		if existing != nil && (existing.IsScheduled() ||
			existing.Status.IsFinished() || (!preempt && existing.Status == taskcommon.TaskStatusWaiting)) {
			return []uuid.UUID{existing.ID}, nil
		}
		if existing != nil && existing.Attributes.TargetResolution != nil && !preempt {
			id, err := m.createAndExecuteIdempotentTask(ctx, req, nil, nil, existing.Attributes.TargetResolution)
			if err != nil {
				return nil, err
			}
			return []uuid.UUID{id}, nil
		}
		accepted = existing
	}

	if accepted != nil && accepted.Status == taskcommon.TaskStatusPending && accepted.Operation.Type != taskcommon.TaskTypeComponentReset {
		// Resume accepted work from its saved operation and membership. New-request
		// preflight must not strand it before execution can record a rule failure.
		targetRack, err := m.loadRackForTask(ctx, accepted)
		if err != nil {
			return nil, err
		}
		var taskID uuid.UUID
		if preempt {
			taskID, err = m.createAndExecutePreemptingTask(ctx, req, targetRack)
		} else {
			taskID, err = m.createAndExecuteIdempotentTask(ctx, req, targetRack, nil)
		}
		if err != nil {
			return nil, err
		}
		return []uuid.UUID{taskID}, nil
	}

	targets, err := m.validateTask(ctx, req, accepted)
	if err != nil {
		return nil, err
	}

	if req.Operation.Type == taskcommon.TaskTypeComponentReset {
		return m.createResetTasks(ctx, req, targets.racks)
	}

	// Admit multi-rack requests atomically before starting any external work.
	if len(targets.racks) > 1 && !preempt {
		return m.submitRackBatch(ctx, req, targets.racks, targets.resolutions, targets.firmware)
	}

	// Create and execute task for each rack.
	var taskIDs []uuid.UUID
	var submissionErrors []error
	for _, targetRack := range targets.racks {
		var taskID uuid.UUID
		var err error
		if preempt {
			taskID, err = m.createAndExecutePreemptingTask(ctx, req, targetRack, targets.resolutions[targetRack.Info.ID])
		} else {
			taskID, err = m.createAndExecuteTask(ctx, req, targetRack, targets.firmware[targetRack.Info.ID], targets.resolutions[targetRack.Info.ID])
		}
		if err != nil {
			log.Error().
				Err(err).
				Str("rack_id", targetRack.Info.ID.String()).
				Msg("failed to create task for rack")

			// RequiredRackID callers (e.g. the schedule dispatcher) depend on
			// exactly one task ID being returned. Fail fast rather than
			// returning nil error with zero IDs, which the dispatcher would
			// misinterpret as a successful no-op.
			if req.RequiredRackID != uuid.Nil {
				return nil, fmt.Errorf(
					"failed to create task for required rack %s: %w",
					targetRack.Info.ID, err,
				)
			}
			submissionErrors = append(submissionErrors, fmt.Errorf("rack %s: %w", targetRack.Info.ID, err))
			continue
		}
		taskIDs = append(taskIDs, taskID)
	}

	if len(taskIDs) == 0 && len(submissionErrors) > 0 {
		return nil, errors.Join(submissionErrors...)
	}
	return taskIDs, nil
}

// ValidateTask verifies that a new task request can be admitted without
// creating or dispatching a task.
func (m *ManagerImpl) ValidateTask(
	ctx context.Context,
	req *operation.Request,
) error {
	err := validateTaskRequest(req)
	if err != nil {
		return err
	}

	_, err = m.validateTask(ctx, req, nil)
	return err
}

func validateTaskRequest(req *operation.Request) error {
	if req == nil {
		return fmt.Errorf("request is nil")
	}
	err := req.Validate()
	if err != nil {
		return err
	}
	if req.Operation.Type == taskcommon.TaskTypeFirmwareControl && req.ConflictStrategy == operation.ConflictStrategyPreempt {
		return flowerrors.GRPCErrorInvalidArgument("firmware tasks do not support preemption")
	}
	return nil
}

type submissionTargets struct {
	racks       map[uuid.UUID]*rack.Rack
	firmware    map[uuid.UUID]*preparedFirmwareTask
	resolutions map[uuid.UUID]*taskcommon.TargetResolution
}

// validateTask resolves and validates a new task request and returns its rack
// targets for submission. Callers must validate the request shape first.
func (m *ManagerImpl) validateTask(
	ctx context.Context,
	req *operation.Request,
	accepted *taskdef.Task,
) (*submissionTargets, error) {
	// Fail-fast: verify the requested rule exists before creating any tasks.
	// The resolver will check again at execution time (defense-in-depth for
	// queued tasks whose rule may be deleted while waiting).
	if req.RuleID != nil && *req.RuleID != uuid.Nil {
		rule, err := m.taskStore.GetRule(ctx, *req.RuleID)
		if err != nil {
			return nil, fmt.Errorf("requested rule_id %s: %w", req.RuleID, err)
		}
		if rule == nil {
			return nil, fmt.Errorf("requested rule_id %s not found", req.RuleID)
		}
	}

	// Resolve targets to racks with components.
	rackMap, err := resolveTargetSpecToRacks(ctx, m.inventoryStore, m.nvLinkDomains, &req.TargetSpec)
	if err != nil {
		return nil, err
	}

	if len(rackMap) == 0 {
		if req.Operation.Type == taskcommon.TaskTypeComponentReset {
			return nil, flowerrors.GRPCErrorInvalidArgument("no valid racks found for request")
		}
		return nil, fmt.Errorf("no valid racks found for request")
	}

	if req.RequiredRackID != uuid.Nil {
		if len(rackMap) != 1 {
			return nil, fmt.Errorf(
				"RequiredRackID: components resolved to %d racks, expected exactly rack %s",
				len(rackMap), req.RequiredRackID,
			)
		}
		if _, ok := rackMap[req.RequiredRackID]; !ok {
			var actualID uuid.UUID
			for id := range rackMap {
				actualID = id
			}
			return nil, fmt.Errorf(
				"RequiredRackID: components resolved to rack %s, expected %s",
				actualID, req.RequiredRackID,
			)
		}
	}

	resolutions, err := m.resolveSubmissionTargets(ctx, req, rackMap)
	if err != nil {
		return nil, err
	}
	firmware, err := m.validateSubmissionRackTargets(ctx, req, rackMap, accepted, resolutions)
	if err != nil {
		return nil, err
	}
	return &submissionTargets{racks: rackMap, firmware: firmware, resolutions: resolutions}, nil
}

// validateSubmissionRackTargets resolves the effective rule for each rack and
// verifies both inventory safety and target applicability before task rows are
// created.
func (m *ManagerImpl) validateSubmissionRackTargets(
	ctx context.Context,
	req *operation.Request,
	rackMap map[uuid.UUID]*rack.Rack,
	accepted *taskdef.Task,
	resolutions map[uuid.UUID]*taskcommon.TargetResolution,
) (map[uuid.UUID]*preparedFirmwareTask, error) {
	op := req.Operation
	prepared := make(map[uuid.UUID]*preparedFirmwareTask)
	if !requiresRuleTargetApplicability(op.Type) {
		if err := validateResolvedRackTargets(op, nil, rackMap); err != nil {
			return nil, fmt.Errorf("operation cannot be submitted: %w", err)
		}
		return prepared, nil
	}

	rackIDs := make([]uuid.UUID, 0, len(rackMap))
	for rackID := range rackMap {
		rackIDs = append(rackIDs, rackID)
	}
	slices.SortFunc(rackIDs, func(a, b uuid.UUID) int {
		return bytes.Compare(a[:], b[:])
	})

	for _, rackID := range rackIDs {
		rule, err := m.resolveOperationRule(ctx, op, rackID)
		if err != nil {
			return nil, err
		}
		if rule == nil {
			return nil, fmt.Errorf("resolver returned nil rule (should never happen)")
		}

		ruleDef := &rule.RuleDefinition
		if op.Type != taskcommon.TaskTypeBringUp || op.Code != taskcommon.OpCodeIngest {
			ruleDef = nil
		}
		if err := validateResolvedRackTargets(
			op,
			ruleDef,
			map[uuid.UUID]*rack.Rack{rackID: rackMap[rackID]},
		); err != nil {
			return nil, fmt.Errorf("operation cannot be submitted: %w", err)
		}
		if err := validateRuleTargetApplicability(rule, rackMap[rackID]); err != nil {
			return nil, err
		}
		var additionalSteps []taskdef.ExecutionStep
		// Retries of accepted work must retain its persisted snapshot. The
		// execution path validates that scope again before dispatch.
		if op.Type == taskcommon.TaskTypeFirmwareControl && accepted == nil {
			task, err := m.newFirmwareTaskForRack(ctx, req, rackMap[rackID], rule, resolutions[rackID])
			if err != nil {
				var unlinked *unlinkedTargetsError
				if errors.As(err, &unlinked) {
					return nil, &firmwarePreflightError{rackID: rackID, cause: err}
				}
				return nil, fmt.Errorf("rack %s firmware preflight: %w", rackID, err)
			}
			prepared[rackID] = task
			additionalSteps = task.additionalSteps
		}
		if m.executor != nil {
			execReq := &taskdef.ExecutionRequest{
				Info: taskdef.ExecutionInfo{
					TaskID:          uuid.New(),
					Components:      workflowComponentsFrom(rackMap[rackID]),
					AdditionalSteps: additionalSteps,
					RuleDefinition:  &rule.RuleDefinition,
					OperationType:   op.Type,
					OperationInfo:   op.Info,
				},
				Async: true,
			}
			if err := m.executor.Validate(execReq); err != nil {
				return nil, flowerrors.GRPCErrorPreconditionFailed(fmt.Sprintf(
					"operation cannot be submitted for rack %s: %v",
					rackID, err,
				))
			}
		}
	}

	return prepared, nil
}

func validateRuleTargetApplicability(
	rule *operationrules.OperationRule,
	targetRack *rack.Rack,
) error {
	if rule == nil {
		return fmt.Errorf("operation rule is nil")
	}

	seen := make(map[devicetypes.ComponentType]struct{})
	if targetRack != nil {
		for _, component := range targetRack.Components {
			seen[component.Type] = struct{}{}
		}
	}

	if rule.RuleDefinition.HasApplicableStep(seen) {
		return nil
	}

	targetTypes := make([]devicetypes.ComponentType, 0, len(seen))
	for componentType := range seen {
		targetTypes = append(targetTypes, componentType)
	}
	slices.SortFunc(targetTypes, func(a, b devicetypes.ComponentType) int {
		return strings.Compare(
			devicetypes.ComponentTypeToString(a),
			devicetypes.ComponentTypeToString(b),
		)
	})

	typeNames := make([]string, len(targetTypes))
	for i, componentType := range targetTypes {
		typeNames[i] = devicetypes.ComponentTypeToString(componentType)
	}
	ruleIdentity := strconv.Quote(rule.Name)
	if rule.ID != uuid.Nil {
		ruleIdentity = fmt.Sprintf("%q (%s)", rule.Name, rule.ID)
	}

	return flowerrors.GRPCErrorPreconditionFailed(fmt.Sprintf(
		"operation rule %s has no step applicable to targeted component types [%s]",
		ruleIdentity,
		strings.Join(typeNames, ", "),
	))
}

// requiresRuleTargetApplicability reports whether the resolved operation rule
// must contain a step for at least one targeted component type. The
// InjectExpectation and ComponentReset execute directly without consuming rule steps.
func requiresRuleTargetApplicability(taskType taskcommon.TaskType) bool {
	switch taskType {
	case taskcommon.TaskTypeInjectExpectation, taskcommon.TaskTypeComponentReset:
		return false
	default:
		return true
	}
}

// validateResolvedRackTargets enforces the boundary between expected
// inventory and actionable actual devices. Expectation-only operations are
// the exception: they intentionally operate on expected components that may
// not have an external ID yet.
func validateResolvedRackTargets(
	op operation.Wrapper,
	ruleDef *operationrules.RuleDefinition,
	rackMap map[uuid.UUID]*rack.Rack,
) error {
	var emptyRacks []string
	var unlinkedComponents []string
	expectationOnly := (op.Type == taskcommon.TaskTypeInjectExpectation &&
		op.Code == taskcommon.OpCodeInjectExpectation) ||
		(op.Type == taskcommon.TaskTypeBringUp &&
			op.Code == taskcommon.OpCodeIngest &&
			ruleUsesOnlyExpectedInventory(ruleDef))
	macTargetSupported := op.Type == taskcommon.TaskTypePowerControl ||
		op.Type == taskcommon.TaskTypeFirmwareControl

	for rackID, resolvedRack := range rackMap {
		if resolvedRack == nil || len(resolvedRack.Components) == 0 {
			emptyRacks = append(emptyRacks, rackID.String())
			continue
		}
		if expectationOnly {
			continue
		}
		for _, comp := range resolvedRack.Components {
			if op.Type == taskcommon.TaskTypeComponentReset && comp.Type != devicetypes.ComponentTypeNVSwitch {
				return flowerrors.GRPCErrorInvalidArgument("factory reset requires switch targets")
			}
			if !targetAddressable(&comp, expectationOnly, macTargetSupported) {
				unlinkedComponents = append(
					unlinkedComponents,
					fmt.Sprintf(
						"rack %s %s/%s",
						rackID,
						devicetypes.ComponentTypeToString(comp.Type),
						comp.Info.ID,
					),
				)
			}
		}
	}

	if len(emptyRacks) > 0 {
		slices.Sort(emptyRacks)
		if op.Type == taskcommon.TaskTypeComponentReset {
			return flowerrors.GRPCErrorInvalidArgument("racks have no selected components: " + strings.Join(emptyRacks, ", "))
		}
		return fmt.Errorf(
			"racks have no selected components: %s",
			strings.Join(emptyRacks, ", "),
		)
	}
	if len(unlinkedComponents) > 0 {
		slices.Sort(unlinkedComponents)
		err := &unlinkedTargetsError{components: unlinkedComponents}
		if op.Type == taskcommon.TaskTypeComponentReset {
			// Keep the typed cause available to deferred-task relinking.
			return fmt.Errorf("%w: %w", flowerrors.GRPCErrorPreconditionFailed("reset requires ingested switches"), err)
		}
		return err
	}

	return nil
}

func targetAddressable(c *component.Component, expectationOnly, macSupported bool) bool {
	return expectationOnly || c.ComponentID != "" || (macSupported && c.ManagementMAC() != "")
}

// firmwarePreflightError keeps one classified admission failure distinct from
// a batch of independent failures while retaining its diagnostic cause.
type firmwarePreflightError struct {
	rackID uuid.UUID
	cause  error
}

func (e *firmwarePreflightError) Error() string {
	return fmt.Sprintf("rack %s firmware preflight failed: %v", e.rackID, e.cause)
}

func (e *firmwarePreflightError) Unwrap() error { return e.cause }

func (e *firmwarePreflightError) GRPCStatus() *status.Status {
	return status.New(codes.FailedPrecondition, e.Error())
}

type unlinkedTargetsError struct {
	components []string
}

func (e *unlinkedTargetsError) Error() string {
	return fmt.Sprintf(
		"selected components not linked to actual inventory (%d): %s",
		len(e.components),
		strings.Join(e.components, ", "),
	)
}

func ruleUsesOnlyExpectedInventory(ruleDef *operationrules.RuleDefinition) bool {
	if ruleDef == nil {
		return false
	}

	foundInjectExpectation := false
	for _, step := range ruleDef.Steps {
		for _, action := range step.OrderedActions() {
			switch action.Name {
			case operationrules.ActionInjectExpectation:
				foundInjectExpectation = true
			case operationrules.ActionSleep:
				// Sleep has no inventory target side effect.
			default:
				return false
			}
		}
	}

	return foundInjectExpectation
}

// createAndExecuteTask creates a task for a single rack and executes it.
func (m *ManagerImpl) createAndExecuteTask(
	ctx context.Context,
	req *operation.Request,
	targetRack *rack.Rack,
	prepared *preparedFirmwareTask,
	resolutions ...*taskcommon.TargetResolution,
) (uuid.UUID, error) {
	if req.HasIdempotencyKey() {
		return m.createAndExecuteIdempotentTask(ctx, req, targetRack, prepared, resolutions...)
	}

	task, initializeErr := newSubmissionTask(ctx, req, targetRack, prepared, resolutions...)
	if initializeErr != nil {
		return uuid.Nil, initializeErr
	}

	// Check for conflicts inside a transaction to avoid a race between the
	// check and the creation.
	txErr := m.taskStore.RunInTransaction(
		ctx,
		func(txCtx context.Context) error {
			err := m.lockRackAndResolveConflict(txCtx, req, targetRack, &task)
			if err != nil {
				return err
			}

			return m.taskStore.CreateTask(txCtx, &task)
		},
	)

	if txErr != nil {
		return uuid.Nil, txErr
	}

	if task.Status == taskcommon.TaskStatusWaiting {
		log.Info().
			Str("task_id", task.ID.String()).
			Str("rack_id", targetRack.Info.ID.String()).
			Msg("task queued: waiting for rack to become available")
		return task.ID, nil
	}

	// Task executes immediately — resolve rule and run.
	if err := m.resolveAndExecuteTask(ctx, &task, targetRack); err != nil {
		return uuid.Nil, err
	}

	return task.ID, nil
}

func (m *ManagerImpl) createAndExecuteIdempotentTask(
	ctx context.Context,
	req *operation.Request,
	targetRack *rack.Rack,
	prepared *preparedFirmwareTask,
	resolutions ...*taskcommon.TargetResolution,
) (uuid.UUID, error) {
	var task taskdef.Task
	taskAlreadyPersisted := false
	executionStarted := false
	var membershipErr error
	membershipFailed := false
	var resolutionErr error
	txErr := m.taskStore.RunInTransaction(
		ctx,
		func(txCtx context.Context) error {
			if err := m.taskStore.LockIdempotencyKey(txCtx, req.IdempotencyKey); err != nil {
				return err
			}

			persistedTask, err := m.taskStore.GetTaskByIdempotencyKey(
				txCtx,
				req.IdempotencyKey,
			)
			if err != nil {
				return err
			}

			if persistedTask != nil {
				taskAlreadyPersisted = true
				if err := validateIdempotentTaskRack(req, persistedTask); err != nil {
					return err
				}
				// There are existing tasks with this idempotency key, reuse it.
				task = *persistedTask

			} else {
				// A recovery call must not recreate a concurrently removed task.
				if targetRack == nil {
					return fmt.Errorf("idempotent task no longer exists")
				}
				// No existing tasks with this idempotency key, create a new one.
				var initializeErr error
				task, initializeErr = newSubmissionTask(txCtx, req, targetRack, prepared, resolutions...)
				if initializeErr != nil {
					return initializeErr
				}
				if err := m.lockRackAndResolveConflict(txCtx, req, targetRack, &task); err != nil {
					return err
				}

				if err := m.taskStore.CreateTask(txCtx, &task); err != nil {
					return err
				}
			}

			if task.Status.IsFinished() {
				return nil
			}
			if task.IsScheduled() {
				log.Info().
					Str("task_id", task.ID.String()).
					Str("idempotency_key", task.IdempotencyKey).
					Msg("idempotent duplicate: returning existing scheduled task")
				return nil
			}
			if task.Status == taskcommon.TaskStatusWaiting {
				log.Info().
					Str("task_id", task.ID.String()).
					Str("rack_id", task.RackID.String()).
					Msg("task queued: waiting for rack to become available")
				return nil
			}

			// An unscheduled task may be recovered after a process restart.
			// Use its persisted membership even if the retry resolves more devices.
			if task.Attributes.TargetResolution != nil {
				targetRack, err = m.loadRackForTask(txCtx, &task)
				if errors.Is(err, errRecordedTargetsChanged) {
					membershipErr = err
					membershipFailed, err = m.taskStore.UpdateTaskStatus(txCtx, &taskdef.TaskStatusUpdate{
						ID: task.ID, Status: taskcommon.TaskStatusFailed,
						Message: message.ForFailure(membershipErr), OnlyIfPendingUnscheduled: true,
					})
					// Commit the terminal update before returning the membership error.
					return err
				}
				if err != nil {
					return err
				}
			}

			// Keep the idempotency lock until the execution ID or deferred
			// status is persisted so a concurrent retry cannot execute the
			// same pending task.
			err = m.resolveAndExecuteTaskInTransaction(txCtx, &task, targetRack)
			var ruleErr *ruleResolutionError
			if taskAlreadyPersisted && errors.As(err, &ruleErr) {
				// Commit the existing task's terminal state while retaining the
				// idempotency lock; returning err here would roll it back.
				if statusErr := m.failUnscheduledTask(txCtx, task.ID, err); statusErr != nil {
					return errors.Join(err, statusErr)
				}
				resolutionErr = err
				return nil
			}
			if err == nil {
				executionStarted = true
			}
			return err
		},
	)

	if txErr != nil {
		var persistErr *scheduledTaskPersistenceError
		if executionStarted && !errors.As(txErr, &persistErr) {
			txErr = &scheduledTaskPersistenceError{
				taskID:      task.ID,
				executionID: task.ExecutionID,
				cause:       txErr,
			}
		}
		return uuid.Nil, m.handleSchedulingPersistenceFailure(
			ctx,
			txErr,
			taskAlreadyPersisted,
		)
	}
	if membershipErr != nil {
		if membershipFailed && m.promoter != nil {
			// The notifying store may notify inside the transaction; notify again
			// after commit so the promoter observes the released conflict.
			m.promoter.Notify(task.RackID)
		}
		return uuid.Nil, membershipErr
	}
	if resolutionErr != nil {
		return uuid.Nil, resolutionErr
	}
	return task.ID, nil
}

// newSubmissionTask returns the prepared firmware task when admission built
// one; otherwise it builds the task and its initial target report.
func newSubmissionTask(
	ctx context.Context,
	req *operation.Request,
	targetRack *rack.Rack,
	prepared *preparedFirmwareTask,
	resolutions ...*taskcommon.TargetResolution,
) (taskdef.Task, error) {
	if prepared != nil {
		return prepared.task, nil
	}
	if req.Operation.Type == taskcommon.TaskTypeFirmwareControl {
		return taskdef.Task{}, fmt.Errorf("firmware task requires preflight preparation")
	}
	task := newTaskForRack(ctx, req, targetRack, resolutions...)
	return task, initializeTargetReport(&task)
}

func validateIdempotentTaskRack(req *operation.Request, existing *taskdef.Task) error {
	if existing == nil || existing.RackID == req.RequiredRackID {
		return nil
	}
	return fmt.Errorf(
		"idempotency key %q belongs to rack %s, not requested rack %s",
		req.IdempotencyKey,
		existing.RackID,
		req.RequiredRackID,
	)
}

func newTaskForRack(ctx context.Context, req *operation.Request, targetRack *rack.Rack, resolutions ...*taskcommon.TargetResolution) taskdef.Task {
	var resolution *taskcommon.TargetResolution
	if len(resolutions) > 0 {
		resolution = resolutions[0]
	}
	compsByType := make(
		map[devicetypes.ComponentType][]uuid.UUID,
		len(targetRack.Components),
	)
	for _, c := range targetRack.Components {
		compsByType[c.Type] = append(compsByType[c.Type], c.Info.ID)
	}

	return taskdef.Task{
		ID:        uuid.New(),
		Operation: req.Operation,
		RackID:    targetRack.Info.ID,
		Attributes: taskcommon.TaskAttributes{
			TraceID:          logcorrelation.Capture(ctx),
			ComponentsByType: compsByType,
			TargetResolution: resolution,
		},
		Description:    req.Description,
		ExecutorType:   taskcommon.ExecutorTypeUnknown,
		ExecutionID:    "",
		IdempotencyKey: req.IdempotencyKey,
		TriggerType:    req.TriggerType,
		TriggerID:      req.TriggerID,
	}
}

// lockRackAndResolveConflict must be called inside RunInTransaction.
func (m *ManagerImpl) lockRackAndResolveConflict(
	ctx context.Context,
	req *operation.Request,
	targetRack *rack.Rack,
	task *taskdef.Task,
) error {
	// Serialize rack-level admission so concurrent submissions cannot both
	// observe an empty active set and create conflicting pending tasks.
	if err := m.taskStore.LockRack(ctx, targetRack.Info.ID); err != nil {
		return err
	}

	hasConflict, err := m.conflictResolver.HasConflict(ctx, task)
	if err != nil {
		return err
	}

	if !hasConflict {
		// No active task blocks this operation, so it can be scheduled
		// immediately after the transaction commits.
		task.Status = taskcommon.TaskStatusPending
		task.Message = message.ForStatus(taskcommon.TaskStatusPending)
		return nil
	}

	if req.ConflictStrategy != operation.ConflictStrategyQueue {
		// The caller chose rejection over queueing, so surface the conflict
		// without creating a task row.
		return fmt.Errorf(
			"rack %s already has a conflicting task: %w",
			targetRack.Info.ID, ErrRackConflict,
		)
	}

	count, err := m.taskStore.CountWaitingTasksForRack(ctx, targetRack.Info.ID)
	if err != nil {
		return err
	}

	if count >= m.maxWaitingPerRack {
		// Preserve a bounded per-rack queue; otherwise a stuck rack could
		// accumulate unbounded waiting work.
		return fmt.Errorf(
			"rack %s waiting queue is full (%d/%d tasks): %w",
			targetRack.Info.ID, count, m.maxWaitingPerRack, ErrQueueFull,
		)
	}

	// Queue the task behind the currently active rack work. The promoter will
	// move it to pending once the rack no longer has a conflicting active task.
	task.Status = taskcommon.TaskStatusWaiting
	task.Message = message.ForStatus(taskcommon.TaskStatusWaiting)
	task.QueueExpiresAt = m.getReqExpiresAt(req)

	return nil
}

// promoteTask is invoked by the Promoter to execute a previously waiting task
// that has been promoted to pending.
func (m *ManagerImpl) promoteTask(ctx context.Context, taskID uuid.UUID) error {
	task, err := m.taskStore.GetTask(ctx, taskID)
	if err != nil {
		requeueErr := m.requeuePendingDispatch(ctx, taskID, nil, err)
		return fmt.Errorf("promoteTask: failed to load task %s: %w", taskID, errors.Join(err, requeueErr))
	}

	if task.Attributes.BatchDispatch != "" && task.Attributes.BatchDispatch != taskcommon.BatchDispatchReady {
		return nil
	}

	targetRack, err := m.loadRackForTask(ctx, task)
	if err != nil {
		if errors.Is(err, errRecordedTargetsChanged) {
			_, updateErr := m.taskStore.UpdateTaskStatus(ctx, &taskdef.TaskStatusUpdate{ID: task.ID, Status: taskcommon.TaskStatusFailed, Message: message.ForFailure(err), OnlyIfPendingUnscheduled: true})
			if updateErr != nil {
				return fmt.Errorf("record target snapshot failure: %w", errors.Join(err, updateErr))
			}
		} else {
			requeueErr := m.requeuePendingDispatch(ctx, taskID, nil, err)
			err = errors.Join(err, requeueErr)
		}
		return fmt.Errorf("promoteTask: failed to load rack: %w", err)
	}

	if task.Attributes.BatchDispatch == taskcommon.BatchDispatchReady {
		return m.resolveAndExecuteBatchTask(ctx, task, targetRack)
	}

	return m.resolveAndExecuteTask(ctx, task, targetRack)
}

// resolveAndExecuteTask resolves the operation rule for a task, executes it,
// and updates the task record with the execution result. It is shared by the
// immediate-execution path in createAndExecuteTask and the promotion path in
// promoteTask.
func (m *ManagerImpl) resolveAndExecuteTask(
	ctx context.Context,
	task *taskdef.Task,
	targetRack *rack.Rack,
) error {
	err := m.resolveAndExecuteTaskWithTransaction(ctx, task, targetRack, false)
	var ruleErr *ruleResolutionError
	if errors.As(err, &ruleErr) {
		statusCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), schedulingCleanupTimeout)
		defer cancel()
		return errors.Join(err, m.failUnscheduledTask(statusCtx, task.ID, err))
	}
	return m.handleSchedulingPersistenceFailure(ctx, err, true)
}

func (m *ManagerImpl) resolveAndExecuteTaskInTransaction(
	ctx context.Context,
	task *taskdef.Task,
	targetRack *rack.Rack,
) error {
	return m.resolveAndExecuteTaskWithTransaction(ctx, task, targetRack, true)
}

func (m *ManagerImpl) resolveAndExecuteTaskWithTransaction(
	ctx context.Context,
	task *taskdef.Task,
	targetRack *rack.Rack,
	transactionActive bool,
) error {
	rule, err := m.resolveOperationRule(ctx, task.Operation, task.RackID)
	if err != nil {
		return &ruleResolutionError{cause: fmt.Errorf("failed to resolve operation rule: %w", err)}
	}
	if rule == nil {
		return &ruleResolutionError{cause: fmt.Errorf("resolver returned nil rule (should never happen)")}
	}

	return m.executeResolvedTask(ctx, task, targetRack, rule, transactionActive)
}

func (m *ManagerImpl) executeResolvedTask(ctx context.Context, task *taskdef.Task, targetRack *rack.Rack, rule *operationrules.OperationRule, transactionActive bool) error {
	logger := logcorrelation.LoggerWithTrace(ctx, log.Logger)
	if rule == nil {
		return fmt.Errorf("operation rule is nil")
	}

	if rule.ID != uuid.Nil {
		task.AppliedRuleID = &rule.ID
		logger.Info().
			Str("rule_name", rule.Name).
			Str("rule_id", rule.ID.String()).
			Str("operation_type", string(task.Operation.Type)).
			Str("operation", task.Operation.Code).
			Str("rack_id", task.RackID.String()).
			Msg("Resolved operation rule for task")
	} else {
		task.AppliedRuleID = nil
		logger.Info().
			Str("rule_name", rule.Name).
			Str("operation_type", string(task.Operation.Type)).
			Str("operation", task.Operation.Code).
			Str("rack_id", task.RackID.String()).
			Msg("Using hardcoded default rule for task")
	}

	resp, err := m.executeTask(ctx, task, targetRack, rule)
	if err != nil {
		deferred, deferErr := m.deferUnlinkedTask(ctx, task, err, transactionActive)
		if deferred {
			return deferErr
		}
		statusCtx := ctx
		if !transactionActive {
			// A dispatch timeout must not also prevent recording its failure.
			// Transactional callers retain their transaction-owned context.
			var cancel context.CancelFunc
			statusCtx, cancel = context.WithTimeout(context.WithoutCancel(ctx), schedulingCleanupTimeout)
			defer cancel()
		}
		if _, uerr := m.taskStore.UpdateTaskStatus(statusCtx, &taskdef.TaskStatusUpdate{
			ID:      task.ID,
			Status:  taskcommon.TaskStatusFailed,
			Message: message.ForFailure(err),
		}); uerr != nil {
			log.Error().Err(uerr).
				Msgf("failed to mark task %s failed", task.ID)
		}
		return err
	}

	task.ExecutionID = resp.ExecutionID
	task.ExecutorType = m.executor.Type()
	if err := m.taskStore.UpdateScheduledTask(ctx, task); err != nil {
		return &scheduledTaskPersistenceError{
			taskID:      task.ID,
			executionID: resp.ExecutionID,
			cause:       err,
		}
	}
	return nil
}

type ruleResolutionError struct {
	cause error
}

func (e *ruleResolutionError) Error() string { return e.cause.Error() }

func (e *ruleResolutionError) Unwrap() error { return e.cause }

func (m *ManagerImpl) failUnscheduledTask(ctx context.Context, taskID uuid.UUID, cause error) error {
	_, err := m.taskStore.UpdateTaskStatus(ctx, &taskdef.TaskStatusUpdate{
		ID:                       taskID,
		Status:                   taskcommon.TaskStatusFailed,
		Message:                  message.ForFailure(cause),
		OnlyIfPendingUnscheduled: true,
	})
	return err
}

type scheduledTaskPersistenceError struct {
	taskID      uuid.UUID
	executionID string
	cause       error
}

func (e *scheduledTaskPersistenceError) Error() string {
	return fmt.Sprintf("failed to persist scheduled task %s: %v", e.taskID, e.cause)
}

func (e *scheduledTaskPersistenceError) Unwrap() error {
	return e.cause
}

// handleSchedulingPersistenceFailure compensates for an execution whose
// scheduling metadata could not be made durable. Callers invoke it only after
// any surrounding database transaction has unwound.
func (m *ManagerImpl) handleSchedulingPersistenceFailure(
	ctx context.Context,
	executionErr error,
	taskAlreadyPersisted bool,
) error {
	var persistErr *scheduledTaskPersistenceError
	if !errors.As(executionErr, &persistErr) {
		return executionErr
	}

	terminateCtx, cancelTerminate := context.WithTimeout(
		context.WithoutCancel(ctx),
		schedulingCleanupTimeout,
	)
	terminateErr := m.executor.TerminateTask(
		terminateCtx,
		persistErr.executionID,
		schedulingPersistenceFailure,
	)
	cancelTerminate()
	if terminateErr != nil {
		log.Error().Err(terminateErr).
			Str("task_id", persistErr.taskID.String()).
			Str("execution_id", persistErr.executionID).
			Msg("failed to terminate execution after scheduling metadata persistence failed")
		return executionErr
	}

	if !taskAlreadyPersisted {
		return executionErr
	}

	statusCtx, cancelStatus := context.WithTimeout(
		context.WithoutCancel(ctx),
		schedulingCleanupTimeout,
	)
	_, statusErr := m.taskStore.UpdateTaskStatus(statusCtx, &taskdef.TaskStatusUpdate{
		ID:      persistErr.taskID,
		Status:  taskcommon.TaskStatusFailed,
		Message: message.ForFailure(persistErr),
	})
	cancelStatus()
	if statusErr != nil {
		log.Error().Err(statusErr).
			Str("task_id", persistErr.taskID.String()).
			Msg("failed to mark task failed after terminating unpersisted execution")
	}

	return executionErr
}

func (m *ManagerImpl) deferUnlinkedTask(
	ctx context.Context,
	task *taskdef.Task,
	executionErr error,
	transactionActive bool,
) (bool, error) {
	var unlinkedErr *unlinkedTargetsError
	if !errors.As(executionErr, &unlinkedErr) {
		return false, nil
	}

	deadline := task.QueueExpiresAt
	if deadline == nil {
		timeout := m.defaultQueueTimeout
		if timeout <= 0 {
			timeout = defaultQueueTimeout
		}
		fallback := time.Now().Add(timeout)
		deadline = &fallback
	}

	status := taskcommon.TaskStatusWaiting
	statusMessage := fmt.Sprintf("Waiting for target linkage: %v", unlinkedErr)
	if !time.Now().Before(*deadline) {
		status = taskcommon.TaskStatusTerminated
		statusMessage = fmt.Sprintf(
			"Expired: target linkage unavailable before queue timeout: %v",
			unlinkedErr,
		)
		if _, err := m.taskStore.UpdateTaskStatus(ctx, &taskdef.TaskStatusUpdate{
			ID:      task.ID,
			Status:  status,
			Message: statusMessage,
		}); err != nil {
			return true, fmt.Errorf("expire task awaiting target linkage: %w", err)
		}
	} else {
		limit := m.maxWaitingPerRack
		if limit <= 0 {
			limit = defaultMaxWaitingPerRack
		}
		persistWaiting := func(txCtx context.Context) error {
			if err := m.taskStore.LockRack(txCtx, task.RackID); err != nil {
				return err
			}
			count, err := m.taskStore.CountWaitingTasksForRack(txCtx, task.RackID)
			if err != nil {
				return err
			}
			if count >= limit {
				status = taskcommon.TaskStatusTerminated
				statusMessage = fmt.Sprintf(
					"Terminated: rack waiting queue is full while target linkage is unavailable (%d/%d tasks): %v",
					count,
					limit,
					unlinkedErr,
				)
			}

			update := &taskdef.TaskStatusUpdate{
				ID:      task.ID,
				Status:  status,
				Message: statusMessage,
			}
			if status == taskcommon.TaskStatusWaiting {
				update.QueueExpiresAt = deadline
				update.RetryBatchDispatch = task.Attributes.BatchDispatch == taskcommon.BatchDispatchStarted
			}
			_, err = m.taskStore.UpdateTaskStatus(txCtx, update)
			return err
		}

		var err error
		if transactionActive {
			err = persistWaiting(ctx)
		} else {
			err = m.taskStore.RunInTransaction(ctx, persistWaiting)
		}
		if err != nil {
			return true, fmt.Errorf("defer task awaiting target linkage: %w", err)
		}
	}

	task.Status = status
	task.Message = statusMessage
	if status == taskcommon.TaskStatusWaiting {
		task.QueueExpiresAt = deadline
	} else {
		task.QueueExpiresAt = nil
	}
	return true, nil
}

func (m *ManagerImpl) resolveOperationRule(
	ctx context.Context,
	op operation.Wrapper,
	rackID uuid.UUID,
) (*operationrules.OperationRule, error) {
	// Reset has fixed execution semantics; user rules must not add retries or
	// unrelated actions around this destructive operation.
	if op.Type == taskcommon.TaskTypeComponentReset {
		return &operationrules.OperationRule{Name: "Fixed factory reset", OperationType: op.Type, OperationCode: op.Code, RuleDefinition: operationrules.RuleDefinition{Version: operationrules.CurrentRuleDefinitionVersion}}, nil
	}
	ruleID, err := operations.ExtractRuleID(op.Info)
	if err != nil {
		return nil, fmt.Errorf("extract operation rule ID: %w", err)
	}
	return m.ruleResolver.ResolveRule(ctx, op.Type, op.Code, rackID, ruleID)
}

// CancelTask cancels a task by its ID.
// Waiting tasks are terminated immediately (no workflow to stop).
// Pending/running tasks have their Temporal workflow terminated.
// Already-terminated tasks return nil (idempotent).
// Completed or failed tasks return an error.
func (m *ManagerImpl) CancelTask(ctx context.Context, taskID uuid.UUID) error {
	task, err := m.taskStore.GetTask(ctx, taskID)
	if err != nil {
		return fmt.Errorf("failed to get task %s: %w", taskID, err)
	}

	if task.Status == taskcommon.TaskStatusTerminated {
		return nil // already cancelled — idempotent
	}

	if task.Status.IsFinished() {
		return fmt.Errorf(
			"%w: task %s has status %s", ErrTaskNotCancellable, taskID, task.Status,
		)
	}

	// Terminate the Temporal workflow if one was scheduled (pending/running).
	// Waiting tasks have no workflow (ExecutionID is empty) so this is skipped.
	if task.IsScheduled() {
		if err := m.executor.TerminateTask(
			ctx, task.ExecutionID, "Cancelled by user",
		); err != nil {
			return fmt.Errorf(
				"failed to terminate workflow for task %s: %w", taskID, err,
			)
		}
	}

	_, err = m.taskStore.UpdateTaskStatus(
		ctx,
		&taskdef.TaskStatusUpdate{
			ID:      taskID,
			Status:  taskcommon.TaskStatusTerminated,
			Message: "Cancelled by user",
		},
	)
	return err
}

// loadRackForTask re-fetches the rack for a task and filters its component
// list to only those tracked in task.Attributes.
func (m *ManagerImpl) loadRackForTask(
	ctx context.Context,
	task *taskdef.Task,
) (*rack.Rack, error) {
	rackObj, err := m.inventoryStore.GetRackByIdentifier(
		ctx,
		identifier.Identifier{ID: task.RackID},
		true,
	)
	if err != nil {
		return nil, fmt.Errorf("rack %s not found: %w", task.RackID, err)
	}

	// Filter to the components originally targeted by the task.
	allUUIDs := task.Attributes.AllComponentUUIDs()
	uuidSet := make(map[uuid.UUID]struct{}, len(allUUIDs))
	for _, id := range allUUIDs {
		uuidSet[id] = struct{}{}
	}

	r := rack.New(rackObj.Info, rackObj.Loc)
	for _, comp := range rackObj.Components {
		if _, ok := uuidSet[comp.Info.ID]; ok {
			r.AddComponent(comp)
		}
	}
	if task.Attributes.TargetResolution != nil {
		// Restart-only compute is re-checked by executeTask against the current
		// rule; only the selected targets must still be present here.
		selected := make(map[uuid.UUID]struct{})
		for _, ids := range task.Attributes.ComponentsByType {
			for _, id := range ids {
				selected[id] = struct{}{}
			}
		}
		present := 0
		for _, comp := range r.Components {
			if _, ok := selected[comp.Info.ID]; ok {
				present++
			}
		}
		if present != len(selected) {
			return nil, fmt.Errorf("%w on rack %s", errRecordedTargetsChanged, task.RackID)
		}
	}
	return r, nil
}

func workflowComponentsFrom(
	r *rack.Rack,
) []taskdef.WorkflowComponent {
	if r == nil {
		return nil
	}

	comps := make([]taskdef.WorkflowComponent, len(r.Components))
	for i, c := range r.Components {
		comps[i] = taskdef.WorkflowComponent{
			Type:        c.Type,
			ComponentID: c.ComponentID,
			MACAddress:  c.ManagementMAC(),
		}
	}

	return comps
}

func (m *ManagerImpl) executeTask(
	ctx context.Context,
	task *taskdef.Task,
	targetRack *rack.Rack,
	rule *operationrules.OperationRule,
) (*taskdef.ExecutionResponse, error) {
	if task == nil {
		return nil, fmt.Errorf("task is nil")
	}
	if rule == nil {
		return nil, fmt.Errorf("operation rule is nil")
	}

	var restartComponents []taskdef.WorkflowComponent
	if task.Attributes.FirmwareRestartRequired != nil || len(task.Attributes.FirmwareRestartComputeIDs) > 0 {
		var firmware operations.FirmwareControlTaskInfo
		err := json.Unmarshal(task.Operation.Info, &firmware)
		if err != nil {
			return nil, fmt.Errorf("decode firmware operation: %w", err)
		}
		restartRequired := rule.RuleDefinition.RequiresNVOSComputeRestart(&firmware)
		if restartRequired && task.Attributes.FirmwareRestartRequired != nil && !*task.Attributes.FirmwareRestartRequired {
			// Never expand a queued task to compute that admission did not reserve.
			return nil, fmt.Errorf("NVOS restart requirements changed after admission; submit a new task")
		}
		if restartRequired {
			// Reload the durable union, never add devices that arrived after admission.
			targetRack, err = m.loadRackForTask(ctx, task)
			if err != nil {
				return nil, err
			}
			if len(targetRack.Components) != len(task.Attributes.AllComponentUUIDs()) {
				return nil, fmt.Errorf("NVOS task inventory changed: a reserved component is missing")
			}
			err = validateResolvedRackTargets(task.Operation, &rule.RuleDefinition,
				map[uuid.UUID]*rack.Rack{task.RackID: targetRack})
			if err != nil {
				return nil, fmt.Errorf("NVOS restart targets: %w", err)
			}
		}
		// A queued task's rule can change. Retain its original firmware targets
		// even when the new rule no longer needs the saved restart-only devices.
		firmwareRack := rack.New(targetRack.Info, targetRack.Loc)
		for _, comp := range targetRack.Components {
			if slices.Contains(task.Attributes.ComponentsByType[comp.Type], comp.Info.ID) {
				firmwareRack.AddComponent(comp)
			}
			if restartRequired && slices.Contains(task.Attributes.FirmwareRestartComputeIDs, comp.Info.ID) {
				restartComponents = append(restartComponents, taskdef.WorkflowComponent{
					Type: comp.Type, ComponentID: comp.ComponentID, MACAddress: comp.ManagementMAC(),
				})
			}
		}
		targetRack = firmwareRack
	}

	err := validateResolvedRackTargets(
		task.Operation,
		&rule.RuleDefinition,
		map[uuid.UUID]*rack.Rack{task.RackID: targetRack},
	)
	if err != nil {
		return nil, fmt.Errorf("operation cannot be executed: %w", err)
	}
	if requiresRuleTargetApplicability(task.Operation.Type) {
		if err := validateRuleTargetApplicability(rule, targetRack); err != nil {
			return nil, err
		}
	}

	req := taskdef.ExecutionRequest{
		Info: taskdef.ExecutionInfo{
			TaskID:           task.ID,
			TraceID:          task.Attributes.TraceID,
			Components:       workflowComponentsFrom(targetRack),
			TargetResolution: task.Attributes.TargetResolution,
			RuleDefinition:   &rule.RuleDefinition,
			OperationType:    task.Operation.Type,
			OperationInfo:    task.Operation.Info, // already json.RawMessage from the DB
		},
		Async: true,
	}

	req.Info.AdditionalSteps, err = buildRestartSteps(&rule.RuleDefinition, restartComponents)
	if err != nil {
		return nil, err
	}

	return m.executor.Execute(ctx, &req)
}

func (m *ManagerImpl) getReqExpiresAt(req *operation.Request) *time.Time {
	timeout := req.QueueTimeout
	if timeout <= 0 {
		timeout = m.defaultQueueTimeout
	}

	expiresAt := time.Now().Add(timeout)
	return &expiresAt
}
