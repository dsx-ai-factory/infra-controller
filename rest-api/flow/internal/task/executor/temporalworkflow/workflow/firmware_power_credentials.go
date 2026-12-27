// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package workflow

import (
	"encoding/json"
	"fmt"
	"slices"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/secret"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/executor/temporalworkflow/common"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operationrules"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
)

const firmwareTargetPowerChangeID = "firmware-target-power-credentials"

type firmwareTargetPowerInfo struct {
	*operations.FirmwareControlTaskInfo
	PowerTarget common.Target `json:"firmware_power_target"`
}

// firmwareTargetPowerRule marks only Power actions ordered after firmware on the
// same component type. The existing stage/action dependencies gate execution
// on success for the eligible target. Additional restart steps keep their own rule.
func firmwareTargetPowerRule(rule *operationrules.RuleDefinition, componentType devicetypes.ComponentType) *operationrules.RuleDefinition {
	if rule == nil {
		return nil
	}
	result := *rule
	result.Steps = make([]operationrules.SequenceStep, 0, len(rule.Steps))
	afterFirmware := false
	mark := func(action *operationrules.ActionConfig) {
		action.UseTargetFirmwareCredentials = afterFirmware && action.Name == operationrules.ActionPowerControl
		if action.Name == operationrules.ActionFirmwareControl {
			afterFirmware = true
		}
	}
	iter := operationrules.NewStageIterator(rule)
	for stage := iter.Next(); stage != nil; stage = iter.Next() {
		for _, step := range stage.Steps {
			if step.ComponentType == componentType {
				step.PreOperation = slices.Clone(step.PreOperation)
				step.PostOperation = slices.Clone(step.PostOperation)
				for i := range step.PreOperation {
					mark(&step.PreOperation[i])
				}
				mark(&step.MainOperation)
				for i := range step.PostOperation {
					mark(&step.PostOperation[i])
				}
			}
			result.Steps = append(result.Steps, step)
		}
	}
	return &result
}

func scopedFirmwarePowerCredentials(info any, target common.Target) (*secret.EncryptedData, error) {
	payload, err := json.Marshal(info)
	if err != nil {
		return nil, fmt.Errorf("encode scoped firmware action input: %w", err)
	}
	var scoped firmwareTargetPowerInfo
	err = json.Unmarshal(payload, &scoped)
	if err != nil {
		return nil, fmt.Errorf("decode scoped firmware action input: %w", err)
	}
	if scoped.FirmwareControlTaskInfo == nil || scoped.PowerTarget.Len() != 1 ||
		target.Type != scoped.PowerTarget.Type || target.IdentifierType != scoped.PowerTarget.IdentifierType ||
		!slices.Equal(target.Identifiers, scoped.PowerTarget.Identifiers) {
		return nil, nil
	}
	return scoped.PostFirmwarePowerCredentials, nil
}
