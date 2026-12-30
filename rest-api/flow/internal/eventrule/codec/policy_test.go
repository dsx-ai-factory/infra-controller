// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package codec_test

import (
	"bytes"
	"encoding/json"
	"os"
	"testing"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/codec"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	flowtypes "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/types"
	"github.com/stretchr/testify/require"
)

func TestUnmarshalPolicy(t *testing.T) {
	t.Run("v1 action fixture", func(t *testing.T) {
		data, err := os.ReadFile("testdata/policy_v1_all_actions.json")
		require.NoError(t, err)
		tests := []struct {
			name     string
			data     []byte
			strategy eventrule.TargetStrategy
		}{
			{name: "component token", data: data, strategy: eventrule.TargetStrategyComponent},
			{name: "source token", data: bytes.ReplaceAll(data, []byte(`"targetStrategy": "component"`), []byte(`"targetStrategy": "source"`)), strategy: eventrule.TargetStrategySource},
		}
		for _, test := range tests {
			t.Run(test.name, func(t *testing.T) {
				policy, err := codec.UnmarshalPolicy(test.data)
				require.NoError(t, err)
				want := fullPolicy()
				want.Actions[0].Spec.(*eventrule.SubmitTask).TargetStrategy = test.strategy
				require.Equal(t, want, policy)
			})
		}

	})
	t.Run("v1 no-op fixture", func(t *testing.T) {
		data, err := os.ReadFile("testdata/policy_v1_without_dedupe.json")
		require.NoError(t, err)

		policy, err := codec.UnmarshalPolicy(data)
		require.NoError(t, err)
		require.Len(t, policy.Actions, 1)
		require.Equal(t, "noop", policy.Actions[0].Name)

	})
	t.Run("invalid data", testUnmarshalPolicyInvalidData)
}

func TestMarshalPolicy(t *testing.T) {
	tests := map[string]eventrule.Policy{
		"empty":        {},
		"with actions": fullPolicy(),
	}
	for name, policy := range tests {
		t.Run(name, func(t *testing.T) {
			encoded, err := codec.MarshalPolicy(policy)
			require.NoError(t, err)
			var stored struct {
				Version int `json:"version"`
				Actions []struct {
					Version int `json:"version"`
				} `json:"actions"`
			}
			require.NoError(t, json.Unmarshal(encoded, &stored))
			require.Equal(t, 1, stored.Version)
			for _, action := range stored.Actions {
				require.Equal(t, 2, action.Version)
			}
			if len(policy.Actions) > 0 {
				require.Contains(t, string(encoded), `"targetStrategy":"component"`)
			}
			roundTripped, err := codec.UnmarshalPolicy(encoded)
			require.NoError(t, err)
			require.Equal(t, policy, roundTripped)
		})
	}
}

func testUnmarshalPolicyInvalidData(t *testing.T) {
	tests := map[string]string{
		"policy version": `{"version":2,"actions":[]}`,
		"removed dedupe field": `{
			"version":1,
			"dedupe":{"version":2,"window":1},
			"actions":[]
		}`,
		"action version": `{
			"version":1,
			"actions":[
				{"version":3,"name":"noop","type":"noop","condition":{},"spec":{}}
			]
		}`,
		"policy field": `{"version":1,"actions":[],"unknown":true}`,
	}

	for name, data := range tests {
		t.Run(name, func(t *testing.T) {
			_, err := codec.UnmarshalPolicy([]byte(data))
			require.Error(t, err)
			if name == "action version" || name == "policy version" {
				var unsupported *codec.UnsupportedVersionError
				require.ErrorAs(t, err, &unsupported)
				if name == "action version" {
					require.Equal(t, "event action", unsupported.Format)
					require.Equal(t, 3, unsupported.Version)
				} else {
					require.Equal(t, "event policy", unsupported.Format)
					require.Equal(t, 2, unsupported.Version)
				}
			}
		})
	}
}

func fullPolicy() eventrule.Policy {
	return eventrule.Policy{
		Actions: []eventrule.Action{
			{
				Name: "submit",
				Condition: eventrule.ActionCondition{
					Severities:     []eventrule.Severity{eventrule.SeverityCritical},
					ComponentTypes: []flowtypes.ComponentType{flowtypes.ComponentTypeCompute},
				},
				Spec: &eventrule.SubmitTask{
					Operation: &operations.PowerControlTaskInfo{
						Operation: operations.PowerOperationForcePowerOff,
					},
					TargetStrategy:   eventrule.TargetStrategyComponent,
					ConflictStrategy: eventrule.ConflictStrategyQueue,
					Description:      "power off",
				},
			},
			{
				Name: "alert",
				Spec: &eventrule.SendAlert{
					Severity: eventrule.SeverityWarning,
					Message:  "leak detected",
				},
			},
			{Name: "noop", Spec: &eventrule.Noop{Reason: "audit only"}},
		},
	}
}
