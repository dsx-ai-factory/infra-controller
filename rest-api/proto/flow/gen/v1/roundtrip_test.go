// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package flow_test

import (
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"

	flow "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
)

// TestDecommissionRackRequest_MarshalRoundTrip verifies that a populated
// DecommissionRackRequest can be marshaled to protobuf bytes and unmarshaled
// back without data loss or a panic (the manually-patched version used a
// wrong msgTypes slot that caused a SIGSEGV during marshal).
func TestDecommissionRackRequest_MarshalRoundTrip(t *testing.T) {
	original := &flow.DecommissionRackRequest{
		TargetSpec: &flow.OperationTargetSpec{
			Targets: &flow.OperationTargetSpec_Racks{
				Racks: &flow.RackTargets{
					Targets: []*flow.RackTarget{
						{Identifier: &flow.RackTarget_Id{Id: &flow.UUID{Id: "rack-uuid-1234"}}},
					},
				},
			},
		},
		Description: "test decommission",
		QueueOptions: &flow.QueueOptions{
			ConflictStrategy: flow.ConflictStrategy_CONFLICT_STRATEGY_REJECT,
		},
		RuleId: &flow.UUID{Id: "rule-uuid-5678"},
	}

	b, err := proto.Marshal(original)
	require.NoError(t, err, "marshal must not error or panic")
	require.NotEmpty(t, b, "marshal must produce non-empty bytes for a populated message")

	roundTripped := &flow.DecommissionRackRequest{}
	require.NoError(t, proto.Unmarshal(b, roundTripped))

	assert.True(t, proto.Equal(original, roundTripped), "round-tripped message must equal the original")
	assert.Equal(t, "rack-uuid-1234", roundTripped.GetTargetSpec().GetRacks().GetTargets()[0].GetId().GetId())
	assert.Equal(t, "test decommission", roundTripped.GetDescription())
	assert.Equal(t, flow.ConflictStrategy_CONFLICT_STRATEGY_REJECT, roundTripped.GetQueueOptions().GetConflictStrategy())
	assert.Equal(t, "rule-uuid-5678", roundTripped.GetRuleId().GetId())
}

func TestGetEffectiveEventRuleRequest_MarshalRoundTrip(t *testing.T) {
	for _, tc := range []struct {
		name       string
		request    *flow.GetEffectiveEventRuleRequest
		externalID string
	}{
		{
			name: "canonical Rack UUID",
			request: &flow.GetEffectiveEventRuleRequest{
				Target: &flow.GetEffectiveEventRuleRequest_RackId{RackId: &flow.UUID{Id: "11111111-1111-4111-8111-111111111111"}},
			},
		},
		{
			name: "external Rack ID", externalID: "rack-17",
			request: &flow.GetEffectiveEventRuleRequest{
				Target: &flow.GetEffectiveEventRuleRequest_RackExternalId{RackExternalId: "rack-17"},
			},
		},
		{
			name: "UUID-shaped external ID", externalID: "22222222-2222-4222-8222-222222222222",
			request: &flow.GetEffectiveEventRuleRequest{
				Target: &flow.GetEffectiveEventRuleRequest_RackExternalId{RackExternalId: "22222222-2222-4222-8222-222222222222"},
			},
		},
		{
			name: "empty external ID retains target presence",
			request: &flow.GetEffectiveEventRuleRequest{
				Target: &flow.GetEffectiveEventRuleRequest_RackExternalId{},
			},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			tc.request.EventType = "hardware.leak.detected"
			wire, err := proto.Marshal(tc.request)
			require.NoError(t, err)
			var decoded flow.GetEffectiveEventRuleRequest
			require.NoError(t, proto.Unmarshal(wire, &decoded))
			require.True(t, proto.Equal(tc.request, &decoded))
			require.IsType(t, tc.request.GetTarget(), decoded.GetTarget())
			require.Equal(t, tc.externalID, decoded.GetRackExternalId())
		})
	}
}

func TestEventHandling_MarshalRoundTrip(t *testing.T) {
	for _, test := range []struct {
		name    string
		payload *string
	}{
		{name: "unavailable payload"},
		{name: "empty object", payload: new("{}")},
		{name: "JSON null", payload: new("null")},
		{name: "source JSON", payload: new(`{"value":9223372036854775807}`)},
	} {
		t.Run(test.name, func(t *testing.T) {
			original := &flow.EventHandling{SourceName: "collector", SourceKey: "resource/occurrence", PayloadJson: test.payload}
			for _, encoding := range []struct {
				name      string
				marshal   func(proto.Message) ([]byte, error)
				unmarshal func([]byte, proto.Message) error
			}{
				{name: "binary", marshal: proto.Marshal, unmarshal: proto.Unmarshal},
				{name: "Temporal JSON", marshal: protojson.Marshal, unmarshal: protojson.Unmarshal},
			} {
				t.Run(encoding.name, func(t *testing.T) {
					wire, err := encoding.marshal(original)
					require.NoError(t, err)
					var decoded flow.EventHandling
					require.NoError(t, encoding.unmarshal(wire, &decoded))
					require.True(t, proto.Equal(original, &decoded))
					require.Equal(t, test.payload, decoded.PayloadJson)
				})
			}
		})
	}
}
