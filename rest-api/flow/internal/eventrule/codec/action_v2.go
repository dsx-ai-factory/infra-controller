// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package codec

import (
	"encoding/json"
	"fmt"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
)

const actionVersionV2 = 2

type actionV2 struct {
	Version   int               `json:"version"`
	Name      string            `json:"name"`
	Type      string            `json:"type"`
	Condition actionConditionV2 `json:"condition"`
	Spec      json.RawMessage   `json:"spec"`
}

type actionConditionV2 struct {
	actionConditionV1
	ResourceKinds []string `json:"resourceKinds,omitempty"`
}

func marshalActionV2(action eventrule.Action) (json.RawMessage, error) {
	persisted := actionV2{
		Version: actionVersionV2,
		Name:    action.Name,
		Type:    string(action.Spec.Type()),
		Condition: actionConditionV2{
			actionConditionV1: actionConditionToV1(action.Condition),
		},
	}
	if action.Condition.ResourceKinds != nil {
		persisted.Condition.ResourceKinds = make([]string, len(action.Condition.ResourceKinds))
		for i, kind := range action.Condition.ResourceKinds {
			persisted.Condition.ResourceKinds[i] = string(kind)
		}
	}
	// The action specifications retain their v1 shape; only the condition changed.
	spec, err := marshalActionSpecV1(action.Spec)
	if err != nil {
		return nil, err
	}
	persisted.Spec = spec
	encoded, err := json.Marshal(persisted)
	if err != nil {
		return nil, fmt.Errorf("encode event policy action v2: %w", err)
	}
	return encoded, nil
}

func unmarshalActionV2(data json.RawMessage) (eventrule.Action, error) {
	var persisted actionV2
	err := decodeStrict(data, &persisted)
	if err != nil {
		return eventrule.Action{}, fmt.Errorf("decode event policy action v2: %w", err)
	}
	condition, err := actionConditionFromV1(persisted.Condition.actionConditionV1)
	if err != nil {
		return eventrule.Action{}, err
	}
	if persisted.Condition.ResourceKinds != nil {
		condition.ResourceKinds = make([]eventrule.ResourceKind, len(persisted.Condition.ResourceKinds))
		for i, value := range persisted.Condition.ResourceKinds {
			kind := eventrule.ResourceKind(value)
			err = kind.Validate()
			if err != nil {
				return eventrule.Action{}, fmt.Errorf("condition resourceKinds[%d]: %w", i, err)
			}
			condition.ResourceKinds[i] = kind
		}
	}
	spec, err := unmarshalActionSpecV1(eventrule.ActionType(persisted.Type), persisted.Spec)
	if err != nil {
		return eventrule.Action{}, err
	}
	return eventrule.Action{Name: persisted.Name, Condition: condition, Spec: spec}, nil
}
