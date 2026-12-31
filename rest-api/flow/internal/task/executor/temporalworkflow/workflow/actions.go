// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package workflow

import (
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strings"
	"time"

	"github.com/rs/zerolog/log"
	"go.temporal.io/sdk/temporal"
	"go.temporal.io/sdk/workflow"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/executor/temporalworkflow/activity"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/executor/temporalworkflow/common"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operationrules"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/firmwareversion"
)

// actionExecutionContext holds the context needed for action execution
type actionExecutionContext struct {
	workflowContext workflow.Context
	config          operationrules.ActionConfig
	target          common.Target
	allTargets      map[devicetypes.ComponentType]common.Target
	operationInfo   any
	maxParallel     int
}

// actionExecutor defines the signature for action execution functions
type actionExecutor func(actx actionExecutionContext) error

type actionExecutorDefinition struct {
	execute            actionExecutor
	batchByMaxParallel bool
}

const firmwareStatusTargetReconciliationChangeID = "firmware-status-target-reconciliation"

// actionExecutorRegistry maps action names to their executor and dispatch
// scope. Component operations are partitioned by max_parallel; step-wide
// coordination and group validation actions execute once with their full
// context.
var actionExecutorRegistry = map[string]actionExecutorDefinition{
	operationrules.ActionSleep:                     {execute: executeSleepAction},
	operationrules.ActionPowerControl:              {execute: executePowerControlAction, batchByMaxParallel: true},
	operationrules.ActionVerifyPowerStatus:         {execute: executeVerifyPowerStatusAction, batchByMaxParallel: true},
	operationrules.ActionVerifyReachability:        {execute: executeVerifyReachabilityAction},
	operationrules.ActionGetPowerStatus:            {execute: executeGetPowerStatusAction, batchByMaxParallel: true},
	operationrules.ActionFirmwareControl:           {execute: executeFirmwareControlAction, batchByMaxParallel: true},
	operationrules.ActionBringUpControl:            {execute: executeBringUpControlAction, batchByMaxParallel: true},
	operationrules.ActionWaitBringUp:               {execute: executeWaitBringUpAction, batchByMaxParallel: true},
	operationrules.ActionInjectExpectation:         {execute: executeInjectExpectationAction, batchByMaxParallel: true},
	operationrules.ActionVerifyFirmwareConsistency: {execute: executeVerifyFirmwareConsistencyAction},
	operationrules.ActionDecommissionControl:       {execute: executeDecommissionControlAction, batchByMaxParallel: true},
	operationrules.ActionWaitDecommissioned:        {execute: executeWaitDecommissionedAction, batchByMaxParallel: true},
}

// executeActionList executes a list of actions sequentially
func executeActionList(
	ctx workflow.Context,
	actions []operationrules.ActionConfig,
	target common.Target,
	allTargets map[devicetypes.ComponentType]common.Target,
	operationInfo any,
	maxParallel int,
) error {
	for i, action := range actions {
		if err := executeActionBatches(
			ctx, action, target, allTargets, operationInfo, maxParallel,
		); err != nil {
			return fmt.Errorf("action %d (%s) failed: %w", i, action.Name, err)
		}
	}
	return nil
}

// executeAction executes a single action using the registry
func executeAction(
	ctx workflow.Context,
	config operationrules.ActionConfig,
	target common.Target,
	allTargets map[devicetypes.ComponentType]common.Target,
	operationInfo any,
	maxParallel int,
) error {
	definition, ok := actionExecutorRegistry[config.Name]
	if !ok {
		return fmt.Errorf("unknown action: %s", config.Name)
	}

	actx := actionExecutionContext{
		workflowContext: ctx,
		config:          config,
		target:          target,
		allTargets:      allTargets,
		operationInfo:   operationInfo,
		maxParallel:     maxParallel,
	}

	return definition.execute(actx)
}

// actionBatchCount returns how many sequential dispatches an action requires.
// Step-wide actions and max_parallel=0 always execute once.
func actionBatchCount(
	action operationrules.ActionConfig,
	maxParallel int,
	componentCount int,
) int {
	definition, ok := actionExecutorRegistry[action.Name]
	if !ok || !definition.batchByMaxParallel || maxParallel <= 0 || componentCount <= maxParallel {
		return 1
	}

	return (componentCount + maxParallel - 1) / maxParallel
}

// executeActionBatches limits each component-scoped action dispatch to
// max_parallel targets. Batches run sequentially; step-wide actions execute
// once with their complete context.
func executeActionBatches(
	ctx workflow.Context,
	action operationrules.ActionConfig,
	target common.Target,
	allTargets map[devicetypes.ComponentType]common.Target,
	operationInfo any,
	maxParallel int,
) error {
	batchCount := actionBatchCount(action, maxParallel, target.Len())
	if batchCount == 1 {
		return executeAction(
			ctx, action, target, allTargets, operationInfo, maxParallel,
		)
	}

	for batchIndex := range batchCount {
		start := batchIndex * maxParallel
		end := min(start+maxParallel, target.Len())
		batchTarget := target
		batchTarget.Identifiers = target.Identifiers[start:end]

		log.Debug().
			Str("action", action.Name).
			Int("batch_number", batchIndex+1).
			Int("batch_count", batchCount).
			Int("batch_size", batchTarget.Len()).
			Msg("Executing component action batch")

		if err := executeAction(
			ctx, action, batchTarget, allTargets, operationInfo, maxParallel,
		); err != nil {
			return fmt.Errorf("batch %d of %d failed: %w", batchIndex+1, batchCount, err)
		}
	}

	return nil
}

// executeSleepAction handles Sleep action
func executeSleepAction(actx actionExecutionContext) error {
	duration := parseDurationParam(
		actx.config.Parameters[operationrules.ParamDuration],
	)
	log.Debug().
		Dur("duration", duration).
		Msg("Sleeping")
	return workflow.Sleep(actx.workflowContext, duration)
}

// executePowerControlAction handles PowerControl action.
// When called from a non-power workflow (firmware, bring-up), ParamOperation
// must be set in the action config to specify the desired power operation.
// When called from the power workflow, operationInfo is passed through
// directly (Temporal handles deserialization at the activity boundary).
//
// In the synthesised path, the readiness override flag is read from the
// parent task's operationInfo so that a BringUp / Firmware operator who set
// override_readiness_check at the API does not have it silently dropped by
// the sub-action's fresh PowerControlTaskInfo.
func executePowerControlAction(actx actionExecutionContext) error {
	info := actx.operationInfo
	activityName := activity.NamePowerControl
	var powerInfo *operations.PowerControlTaskInfo
	switch value := info.(type) {
	case *operations.PowerControlTaskInfo:
		powerInfo = value
	case operations.PowerControlTaskInfo:
		powerInfo = &value
	case map[string]any:
		// A child workflow receives the operation as untyped JSON.
		_, hasCredentials := value["power_device_credentials"]
		if hasCredentials {
			data, err := json.Marshal(value)
			if err != nil {
				return fmt.Errorf("encode power task payload: %w", err)
			}
			powerInfo = &operations.PowerControlTaskInfo{}
			err = json.Unmarshal(data, powerInfo)
			if err != nil {
				return fmt.Errorf("decode power task payload: %w", err)
			}
		}
	}
	if powerInfo != nil && powerInfo.DeviceCredentials != nil {
		activityName = activity.NamePowerControlWithCredentials
	}
	opParam, hasOperation := actx.config.Parameters[operationrules.ParamOperation]
	if !hasOperation && actx.config.UseTargetFirmwareCredentials &&
		workflow.GetVersion(actx.workflowContext, "scoped-power-requires-operation", workflow.DefaultVersion, 1) != workflow.DefaultVersion {
		return fmt.Errorf("firmware PowerControl requires parameters.operation")
	}
	if hasOperation {
		opStr, _ := opParam.(string)
		op := operations.PowerOperationFromString(opStr)
		if op == operations.PowerOperationUnknown {
			return fmt.Errorf("PowerControl action: unrecognized operation %q", opStr)
		}
		override := operations.PowerControlTaskInfo{
			Operation:              op,
			OverrideReadinessCheck: extractOverrideReadinessCheck(actx.operationInfo),
		}
		if powerInfo != nil {
			override.DeviceCredentials = powerInfo.DeviceCredentials
		}
		if actx.config.UseTargetFirmwareCredentials {
			credentials, err := scopedFirmwarePowerCredentials(actx.operationInfo, actx.target)
			if err != nil {
				return err
			}
			if credentials != nil {
				override.DeviceCredentials = credentials
				activityName = activity.NamePowerControlWithCredentials
			}
		}
		info = override
	}

	return executeGenericActivity(actx.workflowContext, activityName, actx.target, info)
}

// executeVerifyPowerStatusAction handles VerifyPowerStatus action
func executeVerifyPowerStatusAction(actx actionExecutionContext) error {
	expectedStatus := actx.config.Parameters[operationrules.ParamExpectedStatus].(string)
	return verifyPowerStatus(
		actx.workflowContext,
		actx.target,
		expectedStatus,
		actx.config.Timeout,
		actx.config.PollInterval,
	)
}

// executeVerifyReachabilityAction handles VerifyReachability action
func executeVerifyReachabilityAction(actx actionExecutionContext) error {
	var componentTypes []string
	switch v := actx.config.Parameters[operationrules.ParamComponentTypes].(type) {
	case []string:
		componentTypes = v
	case []any:
		componentTypes = make([]string, len(v))
		for i, item := range v {
			componentTypes[i] = item.(string)
		}
	}

	requireAll, _ := actx.config.Parameters[operationrules.ParamRequireAll].(bool)

	return verifyReachability(
		actx.workflowContext,
		actx.allTargets,
		componentTypes,
		actx.config.Timeout,
		actx.config.PollInterval,
		requireAll,
		actx.maxParallel,
	)
}

// executeGetPowerStatusAction handles GetPowerStatus action
func executeGetPowerStatusAction(actx actionExecutionContext) error {
	return executeGenericActivity(
		actx.workflowContext,
		activity.NameGetPowerStatus,
		actx.target,
		nil,
	)
}

// executeFirmwareControlAction handles FirmwareControl action by starting a
// firmware update and polling for completion. Poll parameters are read from
// the action config (poll_interval, poll_timeout) with sensible defaults.
//
// operationInfo may arrive as *FirmwareControlTaskInfo (same-process call),
// FirmwareControlTaskInfo (value copy), or map[string]interface{} (after
// Temporal child-workflow JSON round-trip where the parameter type is `any`).
// We attempt recovery in that order; if none succeeds (e.g. BringUp context
// where operationInfo is BringUpTaskInfo), we fall back to a default upgrade
// with empty TargetVersion so the component manager auto-resolves.
func executeFirmwareControlAction(actx actionExecutionContext) error {
	ctx := actx.workflowContext
	target := actx.target

	var fwInfo operations.FirmwareControlTaskInfo
	switch v := actx.operationInfo.(type) {
	case *operations.FirmwareControlTaskInfo:
		fwInfo = *v
	case operations.FirmwareControlTaskInfo:
		fwInfo = v
	default:
		// After Temporal child-workflow serialization the concrete Go type is
		// lost and becomes map[string]interface{}. JSON round-trip recovers
		// the original FirmwareControlTaskInfo fields (including TargetVersion).
		if data, err := json.Marshal(actx.operationInfo); err == nil {
			_ = json.Unmarshal(data, &fwInfo)
		}
	}
	if fwInfo.Operation == operations.FirmwareOperationUnknown {
		fwInfo.Operation = operations.FirmwareOperationUpgrade
	}
	// When the firmware action is fired by a BringUp parent, fwInfo is
	// synthesised here and does not inherit the parent's
	// OverrideReadinessCheck through the type assertions above. Read it
	// directly from the parent task info so the readiness-gate decision is
	// preserved across the parent / sub-action boundary.
	if !fwInfo.OverrideReadinessCheck {
		fwInfo.OverrideReadinessCheck = extractOverrideReadinessCheck(actx.operationInfo)
	}

	// Legacy child histories must still schedule firmware and status activities.
	// Component selection belongs to the versioned firmware parent.
	fwInfo.TargetVersion, _ = firmwareversion.Extract(fwInfo.TargetVersion, target.Type)

	controlActivity := activity.NameFirmwareControl
	if fwInfo.DeviceCredentials != nil {
		controlActivity = activity.NameFirmwareControlWithCredentials
	}
	if err := workflow.ExecuteActivity(
		ctx, controlActivity, target, fwInfo,
	).Get(ctx, nil); err != nil {
		return fmt.Errorf("failed to start firmware update: %w", err)
	}

	// Determine poll parameters from action config
	pollInterval := 2 * time.Minute
	pollTimeout := firmwarePollTimeout(actx.config)

	if v, ok := actx.config.Parameters[operationrules.ParamPollInterval]; ok {
		if d := parseDurationParam(v); d > 0 {
			pollInterval = d
		}
	}
	boundedPolling := firmwareTimeoutBudgetEnabled(ctx)

	componentStr := devicetypes.ComponentTypeToString(target.Type)
	startTime := workflow.Now(ctx)
	deadline := startTime.Add(pollTimeout)
	reconcileTargets := workflow.GetVersion(
		ctx,
		firmwareStatusTargetReconciliationChangeID,
		workflow.DefaultVersion,
		workflow.Version(1),
	) != workflow.DefaultVersion

	// New executions reconcile every poll against the requested identifiers.
	// Existing histories retain the previous per-response completion decision.
	expected := make(map[string]struct{}, target.Len())
	targetIDs := make([]string, 0, target.Len())
	for _, componentID := range target.Identifiers {
		if _, present := expected[componentID]; present {
			continue
		}
		expected[componentID] = struct{}{}
		targetIDs = append(targetIDs, componentID)
	}
	latestStatuses := make(map[string]operations.FirmwareUpdateStatus, len(expected))
	var lastObservationError error

	log.Debug().
		Str("component_type", componentStr).
		Dur("poll_interval", pollInterval).
		Dur("poll_timeout", pollTimeout).
		Msg("Polling firmware update status")

	for {
		if workflow.Now(ctx).After(deadline) || (boundedPolling && !workflow.Now(ctx).Before(deadline)) {
			if reconcileTargets {
				failedComponents := make([]string, 0)
				unresolvedComponents := make([]string, 0)
				for _, componentID := range targetIDs {
					status, present := latestStatuses[componentID]
					if !present || !status.State.IsTerminal() {
						unresolvedComponents = append(unresolvedComponents, componentID)
						continue
					}
					if status.State == operations.FirmwareUpdateStateFailed {
						failedComponents = append(failedComponents, componentID)
					}
				}
				summary := fmt.Sprintf("%s firmware update timed out after %v; failed components: %v; unresolved components: %v",
					componentStr, pollTimeout, failedComponents, unresolvedComponents)
				if len(failedComponents) > 0 {
					summary += "; " + firmwareFailureDetails(failedComponents, latestStatuses)
				}
				if lastObservationError != nil {
					return unknownOutcomeError(fmt.Errorf("%s; last status query failed: %w", summary, singleLineError{lastObservationError}))
				}
				return unknownOutcomeError(errors.New(summary))
			}
			if lastObservationError != nil {
				return unknownOutcomeError(fmt.Errorf("%s firmware update timed out after %v; last status query failed: %w", componentStr, pollTimeout, singleLineError{lastObservationError}))
			}
			return unknownOutcomeError(fmt.Errorf("%s firmware update timed out after %v", componentStr, pollTimeout))
		}

		var result activity.GetFirmwareStatusResult
		var err error
		statusActivity := activity.NameGetFirmwareStatus
		statusArgs := []any{target}
		if fwInfo.DeviceCredentials != nil {
			statusActivity = activity.NameGetFirmwareStatusWithCredentials
			statusArgs = append(statusArgs, fwInfo.DeviceCredentials)
		}
		if boundedPolling {
			err = executeActivityBeforeDeadline(ctx, deadline, &result, statusActivity, statusArgs...)
			if ctx.Err() != nil {
				return ctx.Err()
			}
		} else {
			err = workflow.ExecuteActivity(
				ctx, statusActivity, statusArgs...,
			).Get(ctx, &result)
		}
		lastObservationError = err
		if err != nil {
			log.Warn().Err(err).
				Str("target", target.String()).
				Msg("Failed to get firmware update status, will retry")
		} else if !reconcileTargets {
			allCompleted := true
			var failedComponents []string
			for componentID, status := range result.Statuses {
				if status.State == operations.FirmwareUpdateStateFailed {
					failedComponents = append(failedComponents, componentID)
				}
				if status.State != operations.FirmwareUpdateStateCompleted {
					allCompleted = false
				}
			}

			if len(failedComponents) > 0 {
				sort.Strings(failedComponents)
				return fmt.Errorf(
					"firmware update failed for components: %v; %s", failedComponents, firmwareFailureDetails(failedComponents, result.Statuses),
				)
			}

			if allCompleted {
				log.Info().
					Str("target", target.String()).
					Dur("duration", workflow.Now(ctx).Sub(startTime)).
					Msg("Firmware update completed")
				return nil
			}
		} else {
			unexpectedComponents := make([]string, 0)
			for componentID := range result.Statuses {
				if _, requested := expected[componentID]; !requested {
					unexpectedComponents = append(unexpectedComponents, componentID)
				}
			}
			if len(unexpectedComponents) > 0 {
				sort.Strings(unexpectedComponents)
				log.Warn().
					Strs("component_ids", unexpectedComponents).
					Msg("Ignoring firmware statuses for components outside the requested target")
			}

			latestStatuses = result.Statuses
			reportFirmwareProgress(ctx, target, result.Statuses)
			allTerminal := true
			failedComponents := make([]string, 0)
			for _, componentID := range targetIDs {
				status, present := result.Statuses[componentID]
				if !present || !status.State.IsTerminal() {
					allTerminal = false
					continue
				}
				if status.State == operations.FirmwareUpdateStateFailed {
					failedComponents = append(failedComponents, componentID)
				}
			}

			if allTerminal {
				if len(failedComponents) > 0 {
					sort.Strings(failedComponents)
					return fmt.Errorf(
						"firmware update failed for components: %v; %s", failedComponents, firmwareFailureDetails(failedComponents, result.Statuses),
					)
				}

				log.Info().
					Str("target", target.String()).
					Dur("duration", workflow.Now(ctx).Sub(startTime)).
					Msg("Firmware update completed")
				return nil
			}
		}

		if boundedPolling {
			err = sleepBeforeDeadline(ctx, deadline, pollInterval)
		} else {
			err = workflow.Sleep(ctx, pollInterval)
		}
		if err != nil {
			return fmt.Errorf("workflow sleep interrupted: %w", err)
		}
	}
}

// executeGenericActivity executes a Temporal activity identified by its assigned name.
func executeGenericActivity(
	ctx workflow.Context,
	name string,
	target common.Target,
	activityInfo any,
) error {
	var args []any
	args = append(args, target)
	if activityInfo != nil {
		args = append(args, activityInfo)
	}
	return workflow.ExecuteActivity(ctx, name, args...).Get(ctx, nil)
}

// verifyPowerStatus polls GetPowerStatus until expected status is reached
func verifyPowerStatus(
	ctx workflow.Context,
	target common.Target,
	expectedStatus string,
	timeout time.Duration,
	pollInterval time.Duration,
) error {
	// Convert string to PowerStatus
	var expected operations.PowerStatus
	switch expectedStatus {
	case "on":
		expected = operations.PowerStatusOn
	case "off":
		expected = operations.PowerStatusOff
	default:
		return fmt.Errorf(
			"invalid expected_status '%s', must be 'on' or 'off'",
			expectedStatus,
		)
	}

	log.Debug().
		Str("component_type", devicetypes.ComponentTypeToString(target.Type)).
		Strs("component_identifiers", target.Identifiers).
		Str("expected_status", expectedStatus).
		Dur("timeout", timeout).
		Dur("poll_interval", pollInterval).
		Msg("Starting power status verification")

	deadline := workflow.Now(ctx).Add(timeout)
	attempt := 0
	// Existing histories retain their original completion decision on replay.
	checkRequested := workflow.GetVersion(ctx, "power-status-response-presence", workflow.DefaultVersion, 1) != workflow.DefaultVersion
	boundedPolling := workflow.GetVersion(ctx, "power-status-poll-deadline", workflow.DefaultVersion, 1) != workflow.DefaultVersion
	observationKnown := false
	var lastObservationError error
	timeoutError := func() error {
		summary := fmt.Sprintf("timeout after %v waiting for power status %s for components %v (attempts: %d)", timeout, expected, target.Identifiers, attempt)
		if lastObservationError != nil {
			err := fmt.Errorf("%s; last status query failed: %w", summary, singleLineError{lastObservationError})
			if !observationKnown {
				return unknownOutcomeError(err)
			}
			return err
		}
		if !observationKnown {
			return unknownOutcomeError(errors.New(summary))
		}
		return errors.New(summary)
	}

	for {
		if boundedPolling && !workflow.Now(ctx).Before(deadline) {
			return timeoutError()
		}
		attempt++

		// Call GetPowerStatus activity
		var statusMap map[string]operations.PowerStatus
		var actErr error
		if boundedPolling {
			actErr = executeActivityBeforeDeadline(ctx, deadline, &statusMap, activity.NameGetPowerStatus, target)
			if ctx.Err() != nil {
				return ctx.Err()
			}
		} else {
			actErr = workflow.ExecuteActivity(ctx, activity.NameGetPowerStatus, target).Get(ctx, &statusMap)
		}

		lastObservationError = actErr
		observationKnown = actErr == nil && target.Len() > 0
		for _, id := range target.Identifiers {
			status, present := statusMap[id]
			observationKnown = observationKnown && present && (status == operations.PowerStatusOn || status == operations.PowerStatusOff)
		}
		if actErr == nil {
			identifiers := target.Identifiers
			allMatch := target.Len() > 0
			if !checkRequested {
				identifiers = make([]string, 0, len(statusMap))
				for id := range statusMap {
					identifiers = append(identifiers, id)
				}
				allMatch = true
			}
			mismatched := make(map[string]string, len(statusMap))
			for _, componentID := range identifiers {
				status, present := statusMap[componentID]
				if !present || status != expected {
					mismatched[componentID] = string(status)
					allMatch = false
				}
			}

			if allMatch {
				log.Info().
					Int("attempts", attempt).
					Int("component_count", len(statusMap)).
					Str("expected_status", string(expected)).
					Msg("All components reached expected power status")
				return nil
			}

			log.Info().
				Int("attempt", attempt).
				Str("expected_status", string(expected)).
				Int("mismatch_count", len(mismatched)).
				Interface("mismatched", mismatched).
				Msg("Power status mismatch, will retry")
		} else {
			log.Info().
				Err(actErr).
				Int("attempt", attempt).
				Str("expected_status", string(expected)).
				Msg("GetPowerStatus failed, will retry")
		}

		// Check timeout
		if workflow.Now(ctx).After(deadline) {
			return timeoutError()
		}

		// Sleep before next poll (durable sleep in workflow)
		if boundedPolling {
			if err := sleepBeforeDeadline(ctx, deadline, pollInterval); err != nil {
				return err
			}
		} else {
			_ = workflow.Sleep(ctx, pollInterval)
		}
	}
}

// executeBringUpControlAction opens the power-on gate for the target
// components. The BringUp parent task info is forwarded to the activity so
// that operator-set fields (currently OverrideReadinessCheck) are honoured
// at the component-manager readiness gate.
func executeBringUpControlAction(actx actionExecutionContext) error {
	info := operations.BringUpTaskInfo{
		OverrideReadinessCheck: extractOverrideReadinessCheck(actx.operationInfo),
	}
	if parent, ok := actx.operationInfo.(*operations.BringUpTaskInfo); ok && parent != nil {
		info.RuleID = parent.RuleID
		info.OpCode = parent.OpCode
	}
	return workflow.ExecuteActivity(
		actx.workflowContext, activity.NameBringUpControl, actx.target, info,
	).Get(actx.workflowContext, nil)
}

// executeWaitBringUpAction polls GetBringUpStatus until all components reach
// the MachineBringUpStateMachineCreated state. Uses config.Timeout and
// config.PollInterval.
func executeWaitBringUpAction(actx actionExecutionContext) error {
	ctx := actx.workflowContext
	target := actx.target

	timeout := actx.config.Timeout
	if timeout == 0 {
		timeout = 15 * time.Minute
	}
	pollInterval := actx.config.PollInterval
	if pollInterval == 0 {
		pollInterval = 30 * time.Second
	}

	log.Debug().
		Dur("timeout", timeout).
		Dur("poll_interval", pollInterval).
		Msg("Waiting for compute bring-up")

	deadline := workflow.Now(ctx).Add(timeout)
	var lastObservationError error

	for {
		if workflow.Now(ctx).After(deadline) {
			if lastObservationError != nil {
				return unknownOutcomeError(fmt.Errorf("timed out waiting for compute bring-up for components %v (timeout %v); last status query failed: %w", target.Identifiers, timeout, singleLineError{lastObservationError}))
			}
			return unknownOutcomeError(fmt.Errorf("timed out waiting for compute bring-up for components %v (timeout %v)", target.Identifiers, timeout))
		}

		if err := workflow.Sleep(ctx, pollInterval); err != nil {
			return fmt.Errorf("workflow sleep interrupted: %w", err)
		}

		var result activity.GetBringUpStatusResult
		err := workflow.ExecuteActivity(
			ctx, activity.NameGetBringUpStatus, target,
		).Get(ctx, &result)
		lastObservationError = err
		if err != nil {
			log.Warn().Err(err).Msg("Failed to get bring-up state, will retry")
			continue
		}

		allReady := true
		for componentID, state := range result.States {
			if !state.IsBroughtUp() {
				allReady = false
				log.Debug().
					Str("component_id", componentID).
					Str("state", state.String()).
					Msg("Compute not yet brought up")
			}
		}

		if allReady {
			log.Info().
				Int("count", len(result.States)).
				Msg("All compute components brought up")
			return nil
		}
	}
}

// verifyReachability polls GetPowerStatus for multiple component types until
// all are reachable. When requireAll is true, every individual component
// within a type must respond (not just the API call succeeding).
func verifyReachability(
	ctx workflow.Context,
	allTargets map[devicetypes.ComponentType]common.Target,
	componentTypes []string,
	timeout time.Duration,
	pollInterval time.Duration,
	requireAll bool,
	maxParallel int,
) error {
	typesToCheck := make([]devicetypes.ComponentType, 0, len(componentTypes))
	for _, ctStr := range componentTypes {
		ct := devicetypes.ComponentTypeFromString(ctStr)
		if ct == devicetypes.ComponentTypeUnknown {
			return fmt.Errorf("invalid component type: %s", ctStr)
		}
		typesToCheck = append(typesToCheck, ct)
	}

	log.Debug().
		Strs("component_types", componentTypes).
		Bool("require_all", requireAll).
		Dur("timeout", timeout).
		Dur("poll_interval", pollInterval).
		Msg("Starting reachability verification")

	deadline := workflow.Now(ctx).Add(timeout)
	reachable := make(map[devicetypes.ComponentType]bool)
	checkRequested := workflow.GetVersion(ctx, "reachability-response-presence", workflow.DefaultVersion, 1) != workflow.DefaultVersion

	for {
		for _, ct := range typesToCheck {
			if reachable[ct] {
				continue
			}

			target, ok := allTargets[ct]
			if !ok {
				log.Debug().
					Str("component_type", devicetypes.ComponentTypeToString(ct)).
					Msg("Component type not in target map, skipping")
				reachable[ct] = true
				continue
			}

			responding := 0
			activityFailed := false
			batchSize := target.Len()
			if maxParallel > 0 && maxParallel < batchSize {
				batchSize = maxParallel
			}
			for start := 0; start < target.Len(); start += batchSize {
				if workflow.Now(ctx).After(deadline) {
					break
				}

				end := min(start+batchSize, target.Len())
				batchTarget := target
				batchTarget.Identifiers = target.Identifiers[start:end]

				var statusMap map[string]operations.PowerStatus
				err := workflow.ExecuteActivity(
					ctx,
					activity.NameGetPowerStatus,
					batchTarget,
				).Get(ctx, &statusMap)
				if err != nil {
					log.Debug().
						Str("component_type", devicetypes.ComponentTypeToString(ct)).
						Err(err).
						Msg("Component type not yet reachable")
					activityFailed = true
					break
				}

				if workflow.Now(ctx).After(deadline) {
					break
				}

				if !checkRequested {
					responding += len(statusMap)
					continue
				}
				for _, identifier := range batchTarget.Identifiers {
					if _, present := statusMap[identifier]; present {
						responding++
					}
				}
			}
			if workflow.Now(ctx).After(deadline) {
				break
			}
			if activityFailed {
				continue
			}
			notReady := responding == 0 || (requireAll && responding < target.Len())
			if !checkRequested {
				notReady = requireAll && responding < target.Len()
			}
			if notReady {
				log.Debug().
					Str("component_type", devicetypes.ComponentTypeToString(ct)).
					Int("responding", responding).
					Int("expected", target.Len()).
					Msg("Not all components responding yet")
				continue
			}

			log.Debug().
				Str("component_type", devicetypes.ComponentTypeToString(ct)).
				Msg("Component type is reachable")
			reachable[ct] = true
		}

		allReachable := true
		for _, ct := range typesToCheck {
			if !reachable[ct] {
				allReachable = false
				break
			}
		}

		if allReachable {
			log.Debug().
				Strs("component_types", componentTypes).
				Msg("All component types are reachable")
			return nil
		}

		if workflow.Now(ctx).After(deadline) {
			unreachable := []string{}
			for _, ct := range typesToCheck {
				if !reachable[ct] {
					unreachable = append(
						unreachable,
						devicetypes.ComponentTypeToString(ct),
					)
				}
			}
			return unknownOutcomeError(fmt.Errorf(
				"timeout after %v waiting for components to become reachable: %v", timeout, unreachable,
			))
		}

		_ = workflow.Sleep(ctx, pollInterval)
	}
}

// executeInjectExpectationAction calls the InjectExpectation activity to register
// expected component configurations with their respective component manager services.
func executeInjectExpectationAction(actx actionExecutionContext) error {
	ctx := actx.workflowContext
	info := operations.InjectExpectationTaskInfo{}

	log.Debug().
		Str("component_type", devicetypes.ComponentTypeToString(actx.target.Type)).
		Int("component_count", actx.target.Len()).
		Msg("Executing InjectExpectation action")

	return workflow.ExecuteActivity(
		ctx, activity.NameInjectExpectation, actx.target, info,
	).Get(ctx, nil)
}

// executeVerifyFirmwareConsistencyAction checks that all target components
// have the same firmware version. Fails if versions are heterogeneous.
func executeVerifyFirmwareConsistencyAction(actx actionExecutionContext) error {
	return workflow.ExecuteActivity(
		actx.workflowContext,
		activity.NameVerifyFirmwareConsistency,
		actx.target,
	).Get(actx.workflowContext, nil)
}

// executeDecommissionControlAction initiates decommissioning of the target
// components via the DecommissionControl activity.
//
// A fire-once retry policy (MaximumAttempts: 1) is applied so Temporal does
// not resend the decommission command on transient failures. Retry logic for
// the overall decommission sequence is owned by the step's WaitDecommissioned
// post-operation, which polls until the terminal state is reached.
func executeDecommissionControlAction(actx actionExecutionContext) error {
	var info operations.DecommissionTaskInfo
	if parent, ok := actx.operationInfo.(*operations.DecommissionTaskInfo); ok && parent != nil {
		info = *parent
	}
	ctx := workflow.WithActivityOptions(actx.workflowContext, workflow.ActivityOptions{
		StartToCloseTimeout: 5 * time.Minute,
		RetryPolicy: &temporal.RetryPolicy{
			MaximumAttempts: 1,
		},
	})
	return workflow.ExecuteActivity(
		ctx, activity.NameDecommissionControl, actx.target, info,
	).Get(ctx, nil)
}

// maxConsecutiveFailureDuration is the time span over which consecutive
// GetDecommissionStatus errors must occur before the wait loop aborts.
// A time-based budget scales with the configured poll interval rather than
// being coupled to a fixed attempt count: a Core outage that outlasts this
// window is treated as unrecoverable and the workflow returns an error.
const maxConsecutiveFailureDuration = 5 * time.Minute

// executeWaitDecommissionedAction polls GetDecommissionStatus until all
// components reach terminal state. The terminal value is "Decommissioning/Decommissioned".
// Ready, managed-host maintenance and NIC firmware states are pending because
// Core records the request before its controller can safely transition the host;
// states beginning with "Decommissioning/" are also in progress. Any other
// non-terminal state is a hard failure.
//
// Consecutive GetDecommissionStatus errors are tracked by elapsed time; after
// maxConsecutiveFailureDuration the loop aborts rather than spinning until the
// deadline. The initial status call uses the same failure budget as subsequent
// polls. Uses config.Timeout and config.PollInterval.
func executeWaitDecommissionedAction(actx actionExecutionContext) error {
	ctx := actx.workflowContext
	target := actx.target

	timeout := actx.config.Timeout
	if timeout == 0 {
		timeout = 4 * time.Hour
	}
	pollInterval := actx.config.PollInterval
	if pollInterval == 0 {
		pollInterval = 30 * time.Second
	}

	// Establish the deadline before any activity so initial status time is charged
	// against config.Timeout and cannot extend the total action duration.
	deadline := workflow.Now(ctx).Add(timeout)

	log.Debug().
		Dur("timeout", timeout).
		Dur("poll_interval", pollInterval).
		Str("target", target.String()).
		Msg("Waiting for decommission to complete")

	// activityOpts returns options bounded by the remaining action time so no
	// single activity can run past the configured deadline.
	activityOpts := func() workflow.ActivityOptions {
		remaining := deadline.Sub(workflow.Now(ctx))
		bound := 30 * time.Second
		if remaining < bound {
			bound = remaining
		}
		return workflow.ActivityOptions{
			ScheduleToCloseTimeout: bound,
			StartToCloseTimeout:    bound,
			RetryPolicy: &temporal.RetryPolicy{
				MaximumAttempts: 1,
			},
		}
	}

	var firstFailureAt time.Time
	firstPoll := true

	for {
		if workflow.Now(ctx).After(deadline) {
			return unknownOutcomeError(fmt.Errorf(
				"timed out waiting for decommission to complete (timeout %v)", timeout,
			))
		}

		if firstPoll {
			firstPoll = false
		} else {
			// Cap the sleep to the remaining deadline so a large PollInterval
			// cannot push the actual timeout past the configured bound.
			sleep := pollInterval
			if remaining := deadline.Sub(workflow.Now(ctx)); sleep > remaining {
				sleep = remaining
			}
			if err := workflow.Sleep(ctx, sleep); err != nil {
				return fmt.Errorf("workflow sleep interrupted: %w", err)
			}

			// Recheck after sleep using >= so that a capped sleep that lands exactly
			// on the deadline also terminates rather than firing one more activity.
			if !workflow.Now(ctx).Before(deadline) {
				return unknownOutcomeError(fmt.Errorf(
					"timed out waiting for decommission to complete (timeout %v)", timeout,
				))
			}
		}

		// Use a short fire-once policy so a hung status call fails quickly
		// and the poll loop's time-based failure budget controls retries.
		statusCtx := workflow.WithActivityOptions(ctx, activityOpts())
		var result activity.GetDecommissionStatusResult
		err := workflow.ExecuteActivity(
			statusCtx, activity.NameGetDecommissionStatus, target,
		).Get(statusCtx, &result)
		if err != nil {
			now := workflow.Now(ctx)
			if firstFailureAt.IsZero() {
				firstFailureAt = now
			}
			elapsed := now.Sub(firstFailureAt)
			log.Warn().
				Err(err).
				Dur("consecutive_failure_duration", elapsed).
				Dur("limit", maxConsecutiveFailureDuration).
				Msg("Failed to get decommission status")
			if elapsed >= maxConsecutiveFailureDuration {
				return unknownOutcomeError(fmt.Errorf(
					"aborting: GetDecommissionStatus has been failing for %v: %w", elapsed, err,
				))
			}
			continue
		}
		firstFailureAt = time.Time{} // reset on success

		done, err := evaluateDecommissionResult(&result)
		if err != nil {
			return err
		}
		if done {
			log.Info().
				Int("states_count", len(result.States)).
				Msg("All components decommissioned")
			return nil
		}
	}
}

// evaluateDecommissionResult inspects a GetDecommissionStatusResult and
// returns (true, nil) when every component is terminal, (false, nil) when
// polling should continue, and (false, err) on a hard failure state.
// NotFound entries are ambiguous and fail closed rather than being inferred as
// terminal success.
//
// All entries are inspected before returning so that a hard-failure state is
// never masked by an in-progress state that happened to be iterated first
// (Go map iteration is unordered).
func evaluateDecommissionResult(result *activity.GetDecommissionStatusResult) (bool, error) {
	if len(result.States) == 0 && len(result.NotFound) == 0 {
		return false, unknownOutcomeError(errors.New("decommission status result is empty"))
	}
	if len(result.NotFound) > 0 {
		return false, unknownOutcomeError(fmt.Errorf(
			"decommission status unavailable for component IDs: %v", result.NotFound,
		))
	}

	inProgress := false
	for componentID, state := range result.States {
		switch {
		case state == "Decommissioned", state == "Decommissioning/Decommissioned":
			// Terminal success — keep scanning.
		case state == "Ready", strings.HasPrefix(state, "Maintenance("), strings.HasPrefix(state, "NicFirmwareUpdating/"):
			// Core commits decommission_requested before its asynchronous
			// controller transitions the managed host out of Ready. A pending
			// maintenance request or active NIC firmware recovery delays that
			// transition without clearing the request.
			log.Debug().
				Str("component_id", componentID).
				Str("state", state).
				Msg("Component has an accepted decommission request that is pending")
			inProgress = true
		case strings.HasPrefix(state, "Decommissioning/"):
			log.Debug().
				Str("component_id", componentID).
				Str("state", state).
				Msg("Component still decommissioning")
			inProgress = true
		default:
			return false, fmt.Errorf(
				"decommission failed for component %s: reached unexpected state %q",
				componentID, state,
			)
		}
	}
	return !inProgress, nil
}

// extractOverrideReadinessCheck reads the OverrideReadinessCheck flag from
// a parent task's operationInfo regardless of which TaskInfo type it is.
// The same JSON tag (override_readiness_check) is used by every TaskInfo
// that opts in, so a JSON round-trip is a type-agnostic fallback that also
// covers the map[string]interface{} form produced by Temporal's child-
// workflow argument serialisation.
//
// Returning false on any error or unrecognised shape is the safe default:
// the readiness gate stays in effect when intent is ambiguous.
func extractOverrideReadinessCheck(operationInfo any) bool {
	switch v := operationInfo.(type) {
	case nil:
		return false
	case *operations.PowerControlTaskInfo:
		if v == nil {
			return false
		}
		return v.OverrideReadinessCheck
	case operations.PowerControlTaskInfo:
		return v.OverrideReadinessCheck
	case *operations.FirmwareControlTaskInfo:
		if v == nil {
			return false
		}
		return v.OverrideReadinessCheck
	case operations.FirmwareControlTaskInfo:
		return v.OverrideReadinessCheck
	case *operations.BringUpTaskInfo:
		if v == nil {
			return false
		}
		return v.OverrideReadinessCheck
	case operations.BringUpTaskInfo:
		return v.OverrideReadinessCheck
	}
	var probe struct {
		OverrideReadinessCheck bool `json:"override_readiness_check"`
	}
	data, err := json.Marshal(operationInfo)
	if err != nil {
		return false
	}
	if err := json.Unmarshal(data, &probe); err != nil {
		return false
	}
	return probe.OverrideReadinessCheck
}

// unknownOutcomeError identifies observation timeouts across child-workflow serialization.
func unknownOutcomeError(err error) error {
	return temporal.NewApplicationErrorWithCause(err.Error(), "UnknownOutcome", err)
}

// firmwareFailureDetails retains each failed component's cause in deterministic order.
// A backend without diagnostics still produces an attributable failure.
func firmwareFailureDetails(componentIDs []string, statuses map[string]operations.FirmwareUpdateStatus) string {
	ids := append([]string(nil), componentIDs...)
	sort.Strings(ids)
	details := make([]string, 0, len(ids))
	for _, id := range ids {
		reason := strings.Join(strings.Fields(statuses[id].Error), " ")
		if reason == "" {
			reason = "no failure reason reported"
		}
		details = append(details, id+": "+reason)
	}
	return strings.Join(details, "; ")
}

// singleLineError preserves the cause while keeping diagnostics in first-line task summaries.
type singleLineError struct {
	cause error
}

func (e singleLineError) Error() string {
	return strings.Join(strings.Fields(e.cause.Error()), " ")
}

func (e singleLineError) Unwrap() error {
	return e.cause
}
