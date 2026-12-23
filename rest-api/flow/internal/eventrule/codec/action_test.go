// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package codec_test

import (
	"encoding/json"
	"errors"
	"fmt"
	"testing"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/codec"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	flowtypes "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/types"
	"github.com/stretchr/testify/require"
)

func TestMarshalAction(t *testing.T) {
	tests := map[string]eventrule.Action{
		"submit task": {
			Name: "submit",
			Condition: eventrule.ActionCondition{
				Severities:     []eventrule.Severity{eventrule.SeverityCritical},
				ComponentTypes: []flowtypes.ComponentType{flowtypes.ComponentTypeCompute},
			},
			Spec: &eventrule.SubmitTask{
				Operation: &operations.FirmwareControlTaskInfo{
					Operation:              operations.FirmwareOperationUpgrade,
					RuleID:                 "550e8400-e29b-41d4-a716-446655440000",
					TargetVersion:          "1.2.3",
					StartTime:              123,
					EndTime:                456,
					SubTargets:             []string{"bmc", "bios"},
					OverrideReadinessCheck: true,
				},
				TargetStrategy:   eventrule.TargetStrategySource,
				ConflictStrategy: eventrule.ConflictStrategyQueue,
				Description:      "power off",
			},
		},
		"Rack-only noop": {Name: "record_rack", Condition: eventrule.ActionCondition{ResourceKinds: []eventrule.ResourceKind{eventrule.ResourceKindRack}}, Spec: &eventrule.Noop{Reason: "Rack observation"}},
		"send alert": {
			Name: "alert",
			Spec: &eventrule.SendAlert{
				Severity: eventrule.SeverityWarning,
				Message:  "leak detected",
			},
		},
		"noop": {Name: "noop", Spec: &eventrule.Noop{Reason: "audit only"}},
	}

	for name, action := range tests {
		t.Run(name, func(t *testing.T) {
			encoded, err := codec.MarshalAction(action)
			require.NoError(t, err)
			var stored struct {
				Version   int `json:"version"`
				Condition struct {
					ResourceKinds []string `json:"resourceKinds"`
				} `json:"condition"`
			}
			require.NoError(t, json.Unmarshal(encoded, &stored))
			require.Equal(t, 2, stored.Version)
			if name == "Rack-only noop" {
				require.Equal(t, []string{"rack"}, stored.Condition.ResourceKinds)
			}

			roundTripped, err := codec.UnmarshalAction(encoded)
			require.NoError(t, err)
			require.Equal(t, action, roundTripped)
		})
	}
	t.Run("invalid action", func(t *testing.T) {
		_, err := codec.MarshalAction(eventrule.Action{})
		require.Error(t, err)
	})
}

func TestUnmarshalAction(t *testing.T) {
	t.Run("target strategies survive snapshot encoding", func(t *testing.T) {
		for _, tc := range []struct {
			name    string
			version int
			token   string
			want    eventrule.TargetStrategy
		}{
			{name: "v1 Component", version: 1, token: "component", want: eventrule.TargetStrategyComponent},
			{name: "v2 Component", version: 2, token: "component", want: eventrule.TargetStrategyComponent},
			{name: "v2 Source", version: 2, token: "source", want: eventrule.TargetStrategySource},
		} {
			t.Run(tc.name, func(t *testing.T) {
				data := fmt.Sprintf(`{"version":%d,"name":"shutdown","type":"submit_task","condition":{},"spec":{"operation":{"type":"power_control","code":"force_power_off","payload":{"operation":4}},"targetStrategy":%q,"conflictStrategy":"queue"}}`, tc.version, tc.token)
				action, err := codec.UnmarshalAction([]byte(data))
				require.NoError(t, err)
				require.Equal(t, tc.want, action.Spec.(*eventrule.SubmitTask).TargetStrategy)
				require.Nil(t, action.Condition.ResourceKinds, "decoding must not change condition matching")
				encoded, err := codec.MarshalAction(action)
				require.NoError(t, err)
				var snapshot struct {
					Version int `json:"version"`
					Spec    struct {
						TargetStrategy string `json:"targetStrategy"`
					} `json:"spec"`
				}
				require.NoError(t, json.Unmarshal(encoded, &snapshot))
				require.Equal(t, 2, snapshot.Version)
				require.Equal(t, tc.token, snapshot.Spec.TargetStrategy)
				decoded, err := codec.UnmarshalAction(encoded)
				require.NoError(t, err)
				require.Equal(t, action, decoded)
			})
		}
	})
	t.Run("stored partial firmware windows survive decoding and capture", func(t *testing.T) {
		for _, tc := range []struct {
			name    string
			version int
			field   string
			start   int64
			end     int64
		}{
			{name: "v1 start only", version: 1, field: "start_time", start: 123},
			{name: "v1 end only", version: 1, field: "end_time", end: 123},
			{name: "v2 start only", version: 2, field: "start_time", start: 123},
			{name: "v2 end only", version: 2, field: "end_time", end: 123},
		} {
			t.Run(tc.name, func(t *testing.T) {
				data := fmt.Sprintf(`{"version":%d,"name":"upgrade","type":"submit_task","condition":{},"spec":{"operation":{"type":"firmware_control","code":"upgrade","payload":{"operation":1,%q:123}},"targetStrategy":"rack","conflictStrategy":"queue"}}`, tc.version, tc.field)
				action, err := codec.UnmarshalAction([]byte(data))
				require.NoError(t, err)
				submit, ok := action.Spec.(*eventrule.SubmitTask)
				require.True(t, ok)
				require.Equal(t, &operations.FirmwareControlTaskInfo{Operation: operations.FirmwareOperationUpgrade, StartTime: tc.start, EndTime: tc.end}, submit.Operation)
				encoded, err := codec.MarshalAction(action)
				require.NoError(t, err)
				decoded, err := codec.UnmarshalAction(encoded)
				require.NoError(t, err)
				require.Equal(t, action, decoded)
			})
		}
	})
	tests := map[string]string{
		"unknown version": `{
			"version":3,
            "futureField":true,
			"name":"noop",
			"type":"noop",
			"condition":{},
			"spec":{}
		}`,
		"v1 rejects the v2 condition": `{"version":1,"name":"noop","type":"noop","condition":{"resourceKinds":["rack"]},"spec":{}}`,
		"unknown v2 resource kind":    `{"version":2,"name":"noop","type":"noop","condition":{"resourceKinds":["tray"]},"spec":{}}`,
		"empty v2 kinds":              `{"version":2,"name":"noop","type":"noop","condition":{"resourceKinds":[]},"spec":{}}`,
		"contradictory v2 condition":  `{"version":2,"name":"noop","type":"noop","condition":{"resourceKinds":["rack"],"componentTypes":["compute"]},"spec":{}}`,
		"unknown v2 condition field":  `{"version":2,"name":"noop","type":"noop","condition":{"future":true},"spec":{}}`,
		"unknown action field": `{
			"version":1,
			"name":"noop",
			"type":"noop",
			"condition":{},
			"spec":{},
			"unknown":true
		}`,
		"invalid condition severity": `{
			"version":1,
			"name":"noop",
			"type":"noop",
			"condition":{"severities":["urgent"]},
			"spec":{}
		}`,
		"invalid condition component type": `{
			"version":1,
			"name":"noop",
			"type":"noop",
			"condition":{"componentTypes":["GPU"]},
			"spec":{}
		}`,
		"invalid send alert severity": `{
			"version":1,
			"name":"alert",
			"type":"send_alert",
			"condition":{},
			"spec":{"severity":"urgent"}
		}`,
		"unspecified send alert severity": `{
			"version":1,
			"name":"alert",
			"type":"send_alert",
			"condition":{},
			"spec":{"severity":""}
		}`,
		"unknown action type": `{
			"version":1,
			"name":"unknown",
			"type":"unknown",
			"condition":{},
			"spec":{}
		}`,
		"operation code does not match payload": `{
			"version":1,
			"name":"submit",
			"type":"submit_task",
			"condition":{},
			"spec":{
				"operation":{
					"type":"power_control",
					"code":"power_on",
					"payload":{"operation":4,"forced":true}
				},
				"targetStrategy":"rack",
				"conflictStrategy":"queue"
			}
		}`,
		"invalid operation payload enum": `{
			"version":1,
			"name":"submit",
			"type":"submit_task",
			"condition":{},
			"spec":{
				"operation":{
					"type":"power_control",
					"code":"power_on",
					"payload":{"operation":100}
				},
				"targetStrategy":"rack",
				"conflictStrategy":"queue"
			}
		}`,
	}

	for name, data := range tests {
		t.Run(name, func(t *testing.T) {
			_, err := codec.UnmarshalAction([]byte(data))
			require.Error(t, err)
			var unsupported *codec.UnsupportedVersionError
			require.Equal(t, name == "unknown version", errors.As(err, &unsupported))
			if unsupported != nil {
				require.Equal(t, "event action", unsupported.Format)
				require.Equal(t, 3, unsupported.Version)
				require.EqualError(t, err, "unsupported event action version 3")
			}
		})
	}
	t.Run("v1 condition is unrestricted by resource kind", func(t *testing.T) {
		action, err := codec.UnmarshalAction([]byte(`{"version":1,"name":"record","type":"noop","condition":{"severities":["critical"]},"spec":{"reason":"legacy"}}`))
		require.NoError(t, err)
		require.Nil(t, action.Condition.ResourceKinds)
		require.Equal(t, []eventrule.Severity{eventrule.SeverityCritical}, action.Condition.Severities)
	})
}
