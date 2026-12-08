// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/santhosh-tekuri/jsonschema/v6"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/proto"
	"gopkg.in/yaml.v3"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
	"github.com/NVIDIA/infra-controller/rest-api/openapi"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
)

func TestAPIEventActionCondition_Validate(t *testing.T) {
	for _, tc := range []struct {
		name string
		raw  string
		bad  bool
	}{
		{name: "Rack-only source", raw: `{"resourceKinds":["Rack"]}`},
		{name: "Component source and type", raw: `{"resourceKinds":["Component"],"componentTypes":["Compute"]}`},
		{name: "both kinds with component type", raw: `{"resourceKinds":["Rack","Component"],"componentTypes":["Compute"]}`},
		{name: "Rack-only kind conflicts with component type", raw: `{"resourceKinds":["Rack"],"componentTypes":["Compute"]}`, bad: true},
		{name: "empty resource kinds", raw: `{"resourceKinds":[]}`, bad: true},
		{name: "empty resource kind element", raw: `{"resourceKinds":[""]}`, bad: true},
		{name: "unsupported resource kind", raw: `{"resourceKinds":["Unknown"]}`, bad: true},
		{name: "null resource kinds", raw: `{"resourceKinds":null}`},
		{name: "omitted lists", raw: `{}`},
		{name: "null lists", raw: `{"severities":null,"componentTypes":null}`},
		{name: "supported enums", raw: `{"severities":["Info","Warning","Critical"],"componentTypes":["Compute","NVSwitch","PowerShelf","TORSwitch","UMS","CDU"]}`},
		{name: "empty severity element", raw: `{"severities":[""]}`, bad: true},
		{name: "empty component type element", raw: `{"componentTypes":[""]}`, bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var condition APIEventActionCondition
			require.NoError(t, json.Unmarshal([]byte(tc.raw), &condition))
			err := condition.Validate()
			if tc.bad {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestAPIEventPolicyCreateRequest_Validate(t *testing.T) {
	asciiName := strings.Repeat("a", flowvalidation.MaxEventRuleNameBytes)
	unicodeName := strings.Repeat("é", flowvalidation.MaxEventRuleNameBytes/len("é")) + strings.Repeat("a", flowvalidation.MaxEventRuleNameBytes%len("é"))
	asciiDescription := strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes)
	unicodeDescription := strings.Repeat("é", flowvalidation.MaxEventRuleDescriptionBytes/len("é")) + strings.Repeat("a", flowvalidation.MaxEventRuleDescriptionBytes%len("é"))
	for _, tc := range []struct {
		name   string
		change func(*APIEventPolicyCreateRequest)
		bad    bool
	}{
		{name: "enabled by default"},
		{name: "name at byte limit", change: func(r *APIEventPolicyCreateRequest) { r.Name = asciiName }},
		{name: "name one byte over limit", change: func(r *APIEventPolicyCreateRequest) { r.Name = asciiName + "a" }, bad: true},
		{name: "multibyte name at byte limit", change: func(r *APIEventPolicyCreateRequest) { r.Name = unicodeName }},
		{name: "multibyte name one byte over limit", change: func(r *APIEventPolicyCreateRequest) { r.Name = unicodeName + "a" }, bad: true},
		{name: "description at byte limit", change: func(r *APIEventPolicyCreateRequest) { r.Description = asciiDescription }},
		{name: "description one byte over limit", change: func(r *APIEventPolicyCreateRequest) { r.Description = asciiDescription + "a" }, bad: true},
		{name: "multibyte description at byte limit", change: func(r *APIEventPolicyCreateRequest) { r.Description = unicodeDescription }},
		{name: "multibyte description one byte over limit", change: func(r *APIEventPolicyCreateRequest) { r.Description = unicodeDescription + "a" }, bad: true},
		{name: "explicit staging", change: func(r *APIEventPolicyCreateRequest) { v := false; r.Enabled = &v }},
		{name: "padded name", change: func(r *APIEventPolicyCreateRequest) { r.Name = "Policy " }, bad: true},
		{name: "padded description", change: func(r *APIEventPolicyCreateRequest) { r.Description = "Record leakage " }, bad: true},
		{name: "text with internal spaces", change: func(r *APIEventPolicyCreateRequest) {
			r.Name = "Leakage policy"
			r.Description = "Record leakage events"
		}},
		{name: "unknown type", change: func(r *APIEventPolicyCreateRequest) { r.EventType = "hardware.temperature.high" }, bad: true},
		{name: "missing site", change: func(r *APIEventPolicyCreateRequest) { r.SiteID = "" }, bad: true},
		{name: "duplicate action names", change: func(r *APIEventPolicyCreateRequest) { r.Actions = append(r.Actions, r.Actions[0]) }, bad: true},
		{name: "empty actions", change: func(r *APIEventPolicyCreateRequest) { r.Actions = APIEventActions{} }, bad: true},
		{name: "multiple specifications", change: func(r *APIEventPolicyCreateRequest) {
			r.Actions[0].SendAlert = &APIEventSendAlert{Severity: "Critical"}
		}, bad: true},
		{name: "empty condition list", change: func(r *APIEventPolicyCreateRequest) {
			r.Actions[0].Condition = &APIEventActionCondition{Severities: []string{}}
		}, bad: true},
		{name: "unknown component type", change: func(r *APIEventPolicyCreateRequest) {
			r.Actions[0].Condition = &APIEventActionCondition{ComponentTypes: []string{"Anything"}}
		}, bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := APIEventPolicyCreateRequest{SiteID: uuid.NewString(), Name: "Policy", EventType: EventTypeHardwareLeakDetected, Actions: APIEventActions{{Name: "record", NoAction: &APIEventNoAction{}}}}
			if tc.change != nil {
				tc.change(&r)
			}
			err := r.Validate()
			if tc.bad {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)
			converted := r.ToProto()
			require.Equal(t, r.EventType, converted.GetEventType())
			require.Equal(t, r.Enabled == nil || *r.Enabled, converted.GetEnabled())
		})
	}
}

func TestAPIEventPolicyCreateRequest_OpenAPISchema(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	definition := document["components"].(map[string]any)["schemas"].(map[string]any)["EventPolicyCreateRequest"].(map[string]any)
	properties := definition["properties"].(map[string]any)
	require.EqualValues(t, flowvalidation.MaxEventRuleNameBytes, properties["name"].(map[string]any)["maxLength"])
	require.EqualValues(t, flowvalidation.MaxEventRuleDescriptionBytes, properties["description"].(map[string]any)["maxLength"])

	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("event-policy-limits.json", document))
	schema, err := compiler.Compile("event-policy-limits.json#/components/schemas/EventPolicyCreateRequest")
	require.NoError(t, err)
	for _, test := range []struct {
		name, field, value string
		bad                bool
	}{
		{name: "NUL description rejected", field: "description", value: "A\x00B", bad: true},
		{name: "description at limit", field: "description", value: strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes)},
		{name: "description over limit", field: "description", value: strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1), bad: true},
		{name: "ordinary exact name", field: "name", value: "AB"},
		{name: "valid multibyte name", field: "name", value: "Café"},
		{name: "NUL name rejected", field: "name", value: "A\x00B", bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			request := make(map[string]any)
			for key, value := range definition["example"].(map[string]any) {
				request[key] = value
			}
			request[test.field] = test.value
			err := schema.Validate(request)
			if test.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIEventSubmitTask_Validate(t *testing.T) {
	for _, tc := range []struct {
		name        string
		description string
		bad         bool
	}{
		{name: "NUL description", description: "A\x00B", bad: true},
		{name: "padded description", description: "Power off ", bad: true},
		{name: "internal whitespace", description: "Power\toff\nsource"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			action := APIEventSubmitTask{TargetStrategy: "Source", OnConflict: "Queue", Description: tc.description,
				Operation: APITaskOperation{PowerControl: &APIPowerControl{Operation: PowerTaskOperationForcePowerOff}}}
			err := action.Validate()
			if tc.bad {
				require.ErrorContains(t, err, "description")
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestAPIEventSendAlert_Validate(t *testing.T) {
	for _, tc := range []struct {
		name    string
		message string
		bad     bool
	}{
		{name: "NUL message", message: "A\x00B", bad: true},
		{name: "empty optional message"},
		{name: "padded message", message: "Leak detected ", bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			action := APIEventSendAlert{Severity: "Warning", Message: tc.message}
			err := action.Validate()
			if tc.bad {
				require.ErrorContains(t, err, "message")
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestAPIEventNoAction_Validate(t *testing.T) {
	for _, tc := range []struct {
		name   string
		reason string
		bad    bool
	}{
		{name: "NUL reason", reason: "A\x00B", bad: true},
		{name: "internal whitespace", reason: "record\tthis\nleakage"},
		{name: "leading space", reason: " record", bad: true},
		{name: "trailing space", reason: "record ", bad: true},
		{name: "leading Unicode whitespace", reason: "\u00a0record", bad: true},
		{name: "trailing Unicode whitespace", reason: "record\u2003", bad: true},
		{name: "whitespace only", reason: " \t\n", bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			action := APIEventNoAction{Reason: tc.reason}
			err := action.Validate()
			if tc.bad {
				require.ErrorContains(t, err, "reason")
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestAPIEventAction_FromProto(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("event-conversion.json", document))
	schemas := make(map[string]*jsonschema.Schema)
	for _, name := range []string{"EventPolicy", "EventHandling", "EventPolicyCreateRequest"} {
		schema, err := compiler.Compile("event-conversion.json#/components/schemas/" + name)
		require.NoError(t, err)
		schemas[name] = schema
	}
	for _, tc := range []struct {
		name         string
		action       APIEventAction
		wire         *flowv1.EventRuleAction
		bad          bool
		wantTarget   flowv1.EventRuleTargetStrategy
		wantConflict flowv1.EventRuleConflictStrategy
	}{
		{name: "captured NUL text remains readable", action: APIEventAction{Name: "record", NoAction: &APIEventNoAction{Reason: "A\x00B"}}, wire: &flowv1.EventRuleAction{Name: "record", Spec: &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{Reason: "A\x00B"}}}},
		{name: "Rack-only no-op", action: APIEventAction{Name: "record", Condition: &APIEventActionCondition{ResourceKinds: []string{"Rack"}}, NoAction: &APIEventNoAction{}}},
		{name: "unknown resource kind remains readable", action: APIEventAction{Name: "record", Condition: &APIEventActionCondition{ResourceKinds: []string{"Unknown"}}, NoAction: &APIEventNoAction{}}, wire: &flowv1.EventRuleAction{Name: "record", Condition: &flowv1.EventRuleActionCondition{ResourceKinds: []flowv1.EventResourceType{999}}, Spec: &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{}}}},
		{name: "no-op", action: APIEventAction{Name: "record", NoAction: &APIEventNoAction{}}},
		{
			name: "conditional power action", action: APIEventAction{Name: "shutdown", Condition: &APIEventActionCondition{ResourceKinds: []string{"Component"}, Severities: []string{"Critical"}, ComponentTypes: []string{"Compute", "CDU"}}, SubmitTask: &APIEventSubmitTask{TargetStrategy: "Source", OnConflict: "Queue", Operation: APITaskOperation{PowerControl: &APIPowerControl{Operation: PowerTaskOperationForcePowerOff}}}},
			wantTarget:   flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_SOURCE,
			wantConflict: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
		},
		{
			name: "firmware operation", action: APIEventAction{Name: "upgrade", SubmitTask: &APIEventSubmitTask{TargetStrategy: "Rack", OnConflict: "Reject", Operation: APITaskOperation{FirmwareControl: &APIFirmwareControl{Operation: FirmwareTaskOperationUpgrade, SubTargets: []string{"bmc"}, OverrideVersionCheck: true}}}},
			wantTarget:   flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_RACK,
			wantConflict: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_REJECT,
		},
		{name: "alert", action: APIEventAction{Name: "alert", SendAlert: &APIEventSendAlert{Severity: "Warning", Message: "Observed condition"}}},
		{
			name:   "unknown target remains readable",
			action: APIEventAction{Name: "shutdown", SubmitTask: &APIEventSubmitTask{TargetStrategy: "Unknown", OnConflict: "Queue", Operation: APITaskOperation{PowerControl: &APIPowerControl{Operation: PowerTaskOperationForcePowerOff}}}},
			wire: &flowv1.EventRuleAction{Name: "shutdown", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
				TargetStrategy: flowv1.EventRuleTargetStrategy(999), ConflictStrategy: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
				Operation: &flowv1.TaskOperation{Operation: &flowv1.TaskOperation_PowerControl{PowerControl: &flowv1.PowerControlTaskOperation{Operation: flowv1.PowerControlOperation_POWER_CONTROL_OPERATION_FORCE_POWER_OFF}}},
			}}},
		},
		{
			name:   "unknown conflict strategy remains readable",
			action: APIEventAction{Name: "shutdown", SubmitTask: &APIEventSubmitTask{TargetStrategy: "Source", OnConflict: "Unknown", Operation: APITaskOperation{PowerControl: &APIPowerControl{Operation: PowerTaskOperationForcePowerOff}}}},
			wire: &flowv1.EventRuleAction{Name: "shutdown", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
				TargetStrategy: flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_SOURCE, ConflictStrategy: flowv1.EventRuleConflictStrategy(999),
				Operation: &flowv1.TaskOperation{Operation: &flowv1.TaskOperation_PowerControl{PowerControl: &flowv1.PowerControlTaskOperation{Operation: flowv1.PowerControlOperation_POWER_CONTROL_OPERATION_FORCE_POWER_OFF}}},
			}}},
		},
		{
			name:   "unknown alert severity remains readable",
			action: APIEventAction{Name: "alert", SendAlert: &APIEventSendAlert{Severity: "Unknown", Message: "Observed condition"}},
			wire:   &flowv1.EventRuleAction{Name: "alert", Spec: &flowv1.EventRuleAction_SendAlert{SendAlert: &flowv1.EventRuleSendAlertAction{Severity: flowv1.EventRuleSeverity(999), Message: "Observed condition"}}},
		},
		{
			name:   "unknown condition severity remains readable",
			action: APIEventAction{Name: "record", Condition: &APIEventActionCondition{Severities: []string{"Unknown"}}, NoAction: &APIEventNoAction{}},
			wire:   &flowv1.EventRuleAction{Name: "record", Condition: &flowv1.EventRuleActionCondition{Severities: []flowv1.EventRuleSeverity{999}}, Spec: &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{}}},
		},
		{
			name:   "unknown condition component type remains readable",
			action: APIEventAction{Name: "record", Condition: &APIEventActionCondition{ComponentTypes: []string{"Unknown"}}, NoAction: &APIEventNoAction{}},
			wire:   &flowv1.EventRuleAction{Name: "record", Condition: &flowv1.EventRuleActionCondition{ComponentTypes: []flowv1.ComponentType{999}}, Spec: &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{}}},
		},
		{
			name:   "unknown power operation remains readable",
			action: APIEventAction{Name: "shutdown", SubmitTask: &APIEventSubmitTask{TargetStrategy: "Source", OnConflict: "Queue", Operation: APITaskOperation{PowerControl: &APIPowerControl{Operation: "Unknown"}}}},
			wire: &flowv1.EventRuleAction{Name: "shutdown", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
				TargetStrategy: flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_SOURCE, ConflictStrategy: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
				Operation: &flowv1.TaskOperation{Operation: &flowv1.TaskOperation_PowerControl{PowerControl: &flowv1.PowerControlTaskOperation{Operation: 999}}},
			}}},
		},
		{
			name:   "unknown firmware operation remains readable",
			action: APIEventAction{Name: "upgrade", SubmitTask: &APIEventSubmitTask{TargetStrategy: "Rack", OnConflict: "Queue", Operation: APITaskOperation{FirmwareControl: &APIFirmwareControl{Operation: "Unknown"}}}},
			wire: &flowv1.EventRuleAction{Name: "upgrade", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
				TargetStrategy: flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_RACK, ConflictStrategy: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
				Operation: &flowv1.TaskOperation{Operation: &flowv1.TaskOperation_FirmwareControl{FirmwareControl: &flowv1.FirmwareControlTaskOperation{Operation: 999}}},
			}}},
		},
		{name: "missing specification", bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			wire := tc.wire
			if wire == nil && !tc.bad {
				require.NoError(t, tc.action.Validate())
				wire = tc.action.ToProto()
				if tc.action.Condition != nil && len(tc.action.Condition.ResourceKinds) > 0 {
					expected := flowv1.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT
					if tc.action.Condition.ResourceKinds[0] == "Rack" {
						expected = flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK
					}
					require.Equal(t, []flowv1.EventResourceType{expected}, wire.GetCondition().GetResourceKinds())
				}
				if tc.action.SubmitTask != nil {
					task := wire.GetSubmitTask()
					require.NotNil(t, task)
					require.Equal(t, tc.wantTarget, task.GetTargetStrategy())
					require.Equal(t, tc.wantConflict, task.GetConflictStrategy())
				}
			}
			var got APIEventAction
			err := got.FromProto(wire)
			if tc.bad {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)
			require.Equal(t, tc.action, got)
			if tc.wire == nil {
				require.True(t, proto.Equal(wire, got.ToProto()))
			} else {
				require.Error(t, got.Validate(), "read compatibility must not relax request validation")
			}
			raw, err := json.Marshal(got)
			require.NoError(t, err)
			var fields map[string]any
			require.NoError(t, json.Unmarshal(raw, &fields))
			require.Len(t, fields, 5)
			const policyID = "550e8400-e29b-41d4-a716-446655440000"
			var policy APIEventPolicy
			require.NoError(t, policy.FromProto(&flowv1.EventRule{Id: &flowv1.UUID{Id: policyID}, Name: "Example", EventType: EventTypeHardwareLeakDetected, Actions: []*flowv1.EventRuleAction{wire}}))
			now := time.Date(2026, 12, 2, 12, 0, 0, 0, time.UTC)
			var handling APIEventHandling
			require.NoError(t, handling.FromProto(&flowv1.EventHandling{
				Id:        &flowv1.UUID{Id: "b9a73216-8b7a-4c89-9e6d-391e3dd15012"},
				EventType: EventTypeHardwareLeakDetected, ResourceId: "rack-17", ResourceType: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK,
				AppliedRuleId: &flowv1.UUID{Id: policyID}, AppliedPolicy: &flowv1.EventRulePolicy{Actions: []*flowv1.EventRuleAction{wire}},
				HandlingStatus: flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_STARTING, HandledAt: timePtrToProto(&now),
			}))
			request := APIEventPolicyCreateRequest{SiteID: policyID, Name: "Example", EventType: EventTypeHardwareLeakDetected, Enabled: proto.Bool(true), Actions: APIEventActions{got}}
			for _, contract := range []struct {
				name  string
				value any
			}{
				{name: "EventPolicy", value: policy},
				{name: "EventHandling", value: handling},
				{name: "EventPolicyCreateRequest", value: request},
			} {
				raw, err := json.Marshal(contract.value)
				require.NoError(t, err)
				var value any
				require.NoError(t, json.Unmarshal(raw, &value))
				err = schemas[contract.name].Validate(value)
				if contract.name == "EventPolicyCreateRequest" && tc.wire != nil {
					require.Error(t, err, "request schema must reject response-only fallback: %s", raw)
					require.Error(t, request.Validate())
				} else {
					require.NoError(t, err, "%s: %s", contract.name, raw)
				}
			}
		})
	}
}

func TestAPISiteEventPolicyBindingRequest_Validate(t *testing.T) {
	for _, test := range []struct {
		name   string
		change func(*APISiteEventPolicyBindingRequest)
		bad    bool
	}{
		{name: "valid Site assignment"},
		{name: "missing Site", change: func(r *APISiteEventPolicyBindingRequest) { r.SiteID = "" }, bad: true},
		{name: "unsupported event type", change: func(r *APISiteEventPolicyBindingRequest) { r.EventType = "other.type" }, bad: true},
		{name: "zero policy UUID", change: func(r *APISiteEventPolicyBindingRequest) { r.PolicyID = uuid.Nil.String() }, bad: true},
		{name: "invalid policy UUID", change: func(r *APISiteEventPolicyBindingRequest) { r.PolicyID = "bad" }, bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			request := APISiteEventPolicyBindingRequest{SiteID: uuid.NewString(), EventType: EventTypeHardwareLeakDetected, PolicyID: uuid.NewString()}
			if test.change != nil {
				test.change(&request)
			}
			err := request.Validate()
			if test.bad {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestAPISiteEventPolicyBindingRequest_ToProto(t *testing.T) {
	revision := APIEventBindingRevision("7")
	for _, test := range []struct {
		name     string
		revision *APIEventBindingRevision
		want     *int64
	}{{name: "unconditional"}, {name: "conditional", revision: &revision, want: proto.Int64(7)}} {
		t.Run(test.name, func(t *testing.T) {
			request := APISiteEventPolicyBindingRequest{ExpectedRevision: test.revision, SiteID: uuid.NewString(), EventType: EventTypeHardwareLeakDetected, PolicyID: uuid.NewString()}
			require.NoError(t, request.Validate())
			result := request.ToProto()
			require.Equal(t, request.EventType, result.GetEventType())
			require.Equal(t, request.PolicyID, result.GetRuleId().GetId())
			require.Equal(t, flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE, result.GetScope().GetType())
			require.Nil(t, result.GetScope().GetId())
			require.Nil(t, result.GetScope().RackExternalId)
			require.Equal(t, test.want, result.ExpectedRevision)
		})
	}
}

func TestAPIRackEventPolicyBindingRequest_Validate(t *testing.T) {
	for _, test := range []struct {
		name   string
		change func(*APIRackEventPolicyBindingRequest)
		bad    bool
	}{
		{name: "NUL Rack rejected", change: func(r *APIRackEventPolicyBindingRequest) { r.RackID = "rack-\x0017" }, bad: true},
		{name: "valid Rack assignment"},
		{name: "missing path Rack", change: func(r *APIRackEventPolicyBindingRequest) { r.RackID = "" }, bad: true},
		{name: "missing Site", change: func(r *APIRackEventPolicyBindingRequest) { r.SiteID = "" }, bad: true},
		{name: "unsupported event type", change: func(r *APIRackEventPolicyBindingRequest) { r.EventType = "other.type" }, bad: true},
		{name: "zero policy UUID", change: func(r *APIRackEventPolicyBindingRequest) { r.PolicyID = uuid.Nil.String() }, bad: true},
		{name: "invalid policy UUID", change: func(r *APIRackEventPolicyBindingRequest) { r.PolicyID = "bad" }, bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			request := APIRackEventPolicyBindingRequest{RackID: "rack-17", SiteID: uuid.NewString(), EventType: EventTypeHardwareLeakDetected, PolicyID: uuid.NewString()}
			if test.change != nil {
				test.change(&request)
			}
			err := request.Validate()
			if test.bad {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestAPIRackEventPolicyBindingRequest_ToProto(t *testing.T) {
	for _, test := range []struct {
		name   string
		rackID string
	}{
		{name: "public Rack", rackID: "rack-17"},
		{name: "UUID-shaped external Rack ID", rackID: uuid.NewString()},
	} {
		t.Run(test.name, func(t *testing.T) {
			revision := APIEventBindingRevision("7")
			request := APIRackEventPolicyBindingRequest{ExpectedRevision: &revision, RackID: test.rackID, SiteID: uuid.NewString(), EventType: EventTypeHardwareLeakDetected, PolicyID: uuid.NewString()}
			require.NoError(t, request.Validate())
			result := request.ToProto()
			require.EqualValues(t, 7, result.GetExpectedRevision())
			require.Equal(t, request.EventType, result.GetEventType())
			require.Equal(t, request.PolicyID, result.GetRuleId().GetId())
			require.Equal(t, flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, result.GetScope().GetType())
			require.Equal(t, test.rackID, result.GetScope().GetRackExternalId())
			require.Nil(t, result.GetScope().GetId())
			raw, err := json.Marshal(request)
			require.NoError(t, err)
			var body map[string]any
			require.NoError(t, json.Unmarshal(raw, &body))
			require.NotContains(t, body, "rackId")
		})
	}
}

func TestAPIEventPolicyBinding_FromProto(t *testing.T) {
	externalID := uuid.NewString()
	for _, test := range []struct {
		name       string
		scopeType  flowv1.EventRuleScopeType
		externalID string
		wantRackID *string
	}{
		{name: "Site binding", scopeType: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE},
		{name: "UUID-shaped external Rack ID", scopeType: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, externalID: externalID, wantRackID: &externalID},
		{name: "unavailable external Rack ID", scopeType: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK},
	} {
		t.Run(test.name, func(t *testing.T) {
			binding := APIEventPolicyBinding{SiteID: uuid.NewString(), RackID: &externalID}
			source := &flowv1.EventRuleBinding{Revision: 7,
				RuleId: &flowv1.UUID{Id: uuid.NewString()}, EventType: EventTypeHardwareLeakDetected,
				Scope: &flowv1.EventRuleScope{Type: test.scopeType},
			}
			if test.scopeType == flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK {
				source.Scope.Id = &flowv1.UUID{Id: uuid.NewString()}
			}
			if test.externalID != "" {
				source.RackExternalId = &test.externalID
			}
			require.NoError(t, binding.FromProto(source))
			require.Equal(t, test.wantRackID, binding.RackID)
			require.Equal(t, APIEventBindingRevision("7"), binding.Revision)
			raw, err := json.Marshal(binding)
			require.NoError(t, err)
			var body map[string]any
			require.NoError(t, json.Unmarshal(raw, &body))
			require.Contains(t, body, "rackId")
			if test.wantRackID == nil {
				require.Nil(t, body["rackId"])
			} else {
				require.Equal(t, *test.wantRackID, body["rackId"])
			}
		})
	}
}

func TestAPIEventPolicyUpdateRequest_Validate(t *testing.T) {
	enabled, disabled := true, false
	for _, tc := range []struct {
		name  string
		value *bool
		bad   bool
	}{{"enable", &enabled, false}, {"disable", &disabled, false}, {"missing desired state", nil, true}} {
		t.Run(tc.name, func(t *testing.T) {
			err := (APIEventPolicyUpdateRequest{SiteID: uuid.NewString(), Enabled: tc.value}).Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIEventPolicyGetRequest_Validate(t *testing.T) {
	for _, tc := range []struct {
		name   string
		siteID string
		bad    bool
	}{
		{name: "valid Site", siteID: uuid.NewString()},
		{name: "missing Site", bad: true},
		{name: "invalid Site", siteID: "not-a-uuid", bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := (APIEventPolicyGetRequest{SiteID: tc.siteID}).Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIEventPolicyDeleteRequest_Validate(t *testing.T) {
	for _, tc := range []struct {
		name   string
		siteID string
		bad    bool
	}{
		{name: "valid Site", siteID: uuid.NewString()},
		{name: "missing Site", bad: true},
		{name: "invalid Site", siteID: "not-a-uuid", bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := (APIEventPolicyDeleteRequest{SiteID: tc.siteID}).Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIEventPolicyQuery_Validate(t *testing.T) {
	for _, tc := range []struct {
		name  string
		query APIEventPolicyQuery
		bad   bool
	}{
		{name: "all policies"},
		{name: "exact name", query: APIEventPolicyQuery{Name: proto.String("Example")}},
		{name: "empty name", query: APIEventPolicyQuery{Name: proto.String("")}, bad: true},
		{name: "padded name", query: APIEventPolicyQuery{Name: proto.String("Example ")}, bad: true},
		{name: "selected type", query: APIEventPolicyQuery{EventType: proto.String(EventTypeHardwareLeakDetected)}},
		{name: "explicit false filters", query: APIEventPolicyQuery{Enabled: proto.Bool(false), Bound: proto.Bool(false)}},
		{name: "empty type", query: APIEventPolicyQuery{EventType: proto.String("")}, bad: true},
		{name: "unsupported type", query: APIEventPolicyQuery{EventType: proto.String("other.event")}, bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			q := tc.query
			q.SiteID = uuid.NewString()
			err := q.Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIEventPolicyQuery_OpenAPISchema(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	operation := document["paths"].(map[string]any)["/v2/org/{org}/nico/event/policy"].(map[string]any)["get"].(map[string]any)
	var definition any
	for _, parameter := range operation["parameters"].([]any) {
		field := parameter.(map[string]any)
		if field["name"] == "name" {
			definition = field["schema"]
			break
		}
	}
	require.NotNil(t, definition)
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	require.NoError(t, compiler.AddResource("event-name-query.json", definition))
	schema, err := compiler.Compile("event-name-query.json")
	require.NoError(t, err)
	for _, test := range []struct {
		name, value string
		bad         bool
	}{
		{name: "ordinary exact name", value: "AB"},
		{name: "valid multibyte name", value: "Café"},
		{name: "NUL name rejected", value: "A\x00B", bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			err := schema.Validate(test.value)
			if test.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIEventPolicyQuery_ToProto(t *testing.T) {
	page := eventPageForTest(t)
	for _, test := range []struct {
		name  string
		query APIEventPolicyQuery
		page  *pagination.PageRequest
		want  *flowv1.QueryEventRulesRequest
	}{
		{name: "omitted filters", want: &flowv1.QueryEventRulesRequest{}},
		{name: "exact name", query: APIEventPolicyQuery{Name: proto.String("Example")}, want: &flowv1.QueryEventRulesRequest{Name: proto.String("Example")}},
		{name: "disabled bound policies", query: APIEventPolicyQuery{Enabled: proto.Bool(false), Bound: proto.Bool(true)}, want: &flowv1.QueryEventRulesRequest{Enabled: proto.Bool(false), Bound: proto.Bool(true)}},
		{name: "selected enabled unbound policies", query: APIEventPolicyQuery{EventType: proto.String(EventTypeHardwareLeakDetected), Enabled: proto.Bool(true), Bound: proto.Bool(false)}, want: &flowv1.QueryEventRulesRequest{EventType: proto.String(EventTypeHardwareLeakDetected), Enabled: proto.Bool(true), Bound: proto.Bool(false)}},
		{name: "paginated catalog", query: APIEventPolicyQuery{Bound: proto.Bool(false)}, page: page, want: &flowv1.QueryEventRulesRequest{Bound: proto.Bool(false), Pagination: &flowv1.Pagination{Offset: 20, Limit: 10}}},
	} {
		t.Run(test.name, func(t *testing.T) {
			query := test.query
			query.SiteID = uuid.NewString()
			require.NoError(t, query.Validate())
			require.True(t, proto.Equal(test.want, query.ToProto(test.page)))
		})
	}
}

func TestAPIEventPolicyBindingListRequest_Validate(t *testing.T) {
	for _, test := range []struct {
		name      string
		query     APIEventPolicyBindingListRequest
		bad       bool
		wantScope flowv1.EventRuleScopeType
	}{
		{name: "NUL Rack rejected", query: APIEventPolicyBindingListRequest{RackID: proto.String("rack-\x0017")}, bad: true},
		{name: "all assignments"},
		{name: "Site scopes", query: APIEventPolicyBindingListRequest{ScopeType: proto.String("Site")}, wantScope: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE},
		{name: "all Rack scopes", query: APIEventPolicyBindingListRequest{ScopeType: proto.String("Rack")}, wantScope: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK},
		{name: "combined filters", query: APIEventPolicyBindingListRequest{EventType: proto.String(EventTypeHardwareLeakDetected), ScopeType: proto.String("Rack"), RackID: proto.String("rack-17"), PolicyID: proto.String(uuid.NewString())}, wantScope: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK},
		{name: "unknown type", query: APIEventPolicyBindingListRequest{EventType: proto.String("other.type")}, bad: true},
		{name: "empty event type", query: APIEventPolicyBindingListRequest{EventType: proto.String("")}, bad: true},
		{name: "unknown scope", query: APIEventPolicyBindingListRequest{ScopeType: proto.String("Component")}, bad: true},
		{name: "invalid policy UUID", query: APIEventPolicyBindingListRequest{PolicyID: proto.String("bad")}, bad: true},
		{name: "zero policy UUID", query: APIEventPolicyBindingListRequest{PolicyID: proto.String(uuid.Nil.String())}, bad: true},
		{name: "empty Rack", query: APIEventPolicyBindingListRequest{RackID: proto.String("")}, bad: true},
		{name: "Site with Rack", query: APIEventPolicyBindingListRequest{ScopeType: proto.String("Site"), RackID: proto.String("rack-17")}, bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			query := test.query
			query.SiteID = uuid.NewString()
			err := query.Validate()
			if test.bad {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)
			request := query.ToProto(nil)
			require.Equal(t, query.EventType, request.EventType)
			require.Equal(t, query.RackID, request.RackId)
			if query.PolicyID != nil {
				require.Equal(t, *query.PolicyID, request.GetRuleId().GetId())
			}
			require.Equal(t, test.wantScope, request.GetScopeType())
		})
	}
}

func TestEventPolicyRequestUUIDs_OpenAPISchema(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("event-policy-ids.json", document))
	for _, location := range []struct {
		name, path, method, component string
		required                      bool
	}{
		{name: "policy resource path", path: "/v2/org/{org}/nico/event/policy/{policyId}", required: true},
		{name: "Site binding deletion", path: "/v2/org/{org}/nico/event/policy/binding/site", method: "delete", required: true},
		{name: "Rack binding deletion", path: "/v2/org/{org}/nico/event/policy/binding/rack/{rackId}", method: "delete", required: true},
		{name: "binding list", path: "/v2/org/{org}/nico/event/policy/binding", method: "get"},
		{name: "handling list", path: "/v2/org/{org}/nico/event/handling", method: "get"},
		{name: "Site binding write", component: "SiteEventPolicyBindingRequest", required: true},
		{name: "Rack binding write", component: "RackEventPolicyBindingRequest", required: true},
	} {
		t.Run(location.name, func(t *testing.T) {
			var pointer string
			if location.component != "" {
				component := document["components"].(map[string]any)["schemas"].(map[string]any)[location.component].(map[string]any)
				require.Contains(t, component["required"], "policyId")
				pointer = "/components/schemas/" + location.component + "/properties/policyId"
			} else {
				path := document["paths"].(map[string]any)[location.path].(map[string]any)
				escapedPath := strings.NewReplacer("~", "~0", "/", "~1").Replace(location.path)
				pointer = "/paths/" + escapedPath
				if location.method != "" {
					path = path[location.method].(map[string]any)
					pointer += "/" + location.method
				}
				parameters := path["parameters"].([]any)
				parameterPointer := ""
				for i, raw := range parameters {
					parameter := raw.(map[string]any)
					if parameter["name"] == "policyId" {
						required, _ := parameter["required"].(bool)
						require.Equal(t, location.required, required)
						parameterPointer = fmt.Sprintf("%s/parameters/%d/schema", pointer, i)
						break
					}
				}
				require.NotEmpty(t, parameterPointer, "policyId must be documented")
				pointer = parameterPointer
			}
			schema, err := compiler.Compile("event-policy-ids.json#" + pointer)
			require.NoError(t, err)
			for _, value := range []struct {
				name, value string
				bad         bool
			}{
				{name: "valid nonzero UUID", value: "22222222-2222-4222-8222-222222222222"},
				{name: "zero UUID", value: "00000000-0000-0000-0000-000000000000", bad: true},
				{name: "malformed UUID", value: "bad", bad: true},
			} {
				t.Run(value.name, func(t *testing.T) {
					err := schema.Validate(value.value)
					if value.bad {
						require.Error(t, err)
					} else {
						require.NoError(t, err)
					}
				})
			}
		})
	}
}

func TestAPIEventPolicyBindingListRequest_ToProto(t *testing.T) {
	page := eventPageForTest(t)
	for _, test := range []struct {
		name     string
		page     *pagination.PageRequest
		wantPage *flowv1.Pagination
	}{
		{name: "without pagination"},
		{name: "with pagination", page: page, wantPage: &flowv1.Pagination{Offset: 20, Limit: 10}},
	} {
		t.Run(test.name, func(t *testing.T) {
			query := APIEventPolicyBindingListRequest{SiteID: uuid.NewString(), EventType: proto.String(EventTypeHardwareLeakDetected), ScopeType: proto.String("Rack"), RackID: proto.String("rack-17"), PolicyID: proto.String(uuid.NewString())}
			require.NoError(t, query.Validate())
			want := &flowv1.ListEventRuleBindingsRequest{EventType: query.EventType, ScopeType: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackId: query.RackID, RuleId: &flowv1.UUID{Id: *query.PolicyID}, Pagination: test.wantPage}
			require.True(t, proto.Equal(want, query.ToProto(test.page)))
		})
	}
}

func TestAPIEventPolicyBindingQuery_Validate(t *testing.T) {
	for _, tc := range []struct {
		name      string
		eventType string
		bad       bool
	}{
		{name: "explicit event type", eventType: EventTypeHardwareLeakDetected},
		{name: "missing event type", bad: true},
		{name: "unsupported type", eventType: "other.event", bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := (APIEventPolicyBindingQuery{SiteID: uuid.NewString(), EventType: tc.eventType}).Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIEventPolicyBindingDeleteRequest_Validate(t *testing.T) {
	for _, tc := range []struct {
		name   string
		change func(*APIEventPolicyBindingDeleteRequest)
		bad    bool
	}{
		{name: "expected policy"},
		{name: "missing revision", change: func(q *APIEventPolicyBindingDeleteRequest) { q.ExpectedRevision = "" }, bad: true},
		{name: "zero revision", change: func(q *APIEventPolicyBindingDeleteRequest) { q.ExpectedRevision = "0" }, bad: true},
		{name: "missing Site", change: func(q *APIEventPolicyBindingDeleteRequest) { q.SiteID = "" }, bad: true},
		{name: "missing event type", change: func(q *APIEventPolicyBindingDeleteRequest) { q.EventType = "" }, bad: true},
		{name: "unsupported event type", change: func(q *APIEventPolicyBindingDeleteRequest) { q.EventType = "other.event" }, bad: true},
		{name: "missing expected policy", change: func(q *APIEventPolicyBindingDeleteRequest) { q.PolicyID = "" }, bad: true},
		{name: "zero expected policy", change: func(q *APIEventPolicyBindingDeleteRequest) { q.PolicyID = uuid.Nil.String() }, bad: true},
		{name: "malformed expected policy", change: func(q *APIEventPolicyBindingDeleteRequest) { q.PolicyID = "invalid" }, bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			q := APIEventPolicyBindingDeleteRequest{ExpectedRevision: "7", SiteID: uuid.NewString(), EventType: EventTypeHardwareLeakDetected, PolicyID: uuid.NewString()}
			if tc.change != nil {
				tc.change(&q)
			}
			err := q.Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIEventPolicyBindingDeleteRequest_ToProto(t *testing.T) {
	for _, tc := range []struct {
		name   string
		rackID string
		scope  flowv1.EventRuleScopeType
	}{
		{name: "Site", scope: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE},
		{name: "Rack", rackID: "rack-17", scope: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK},
	} {
		t.Run(tc.name, func(t *testing.T) {
			q := APIEventPolicyBindingDeleteRequest{ExpectedRevision: "7", SiteID: uuid.NewString(), EventType: EventTypeHardwareLeakDetected, PolicyID: uuid.NewString()}
			request := q.ToProto(tc.rackID)
			require.Equal(t, q.EventType, request.GetEventType())
			require.Equal(t, q.PolicyID, request.GetExpectedRuleId().GetId())
			require.EqualValues(t, 7, request.GetExpectedRevision())
			require.Equal(t, tc.scope, request.GetScope().GetType())
			require.Equal(t, tc.rackID, request.GetScope().GetRackExternalId())
			require.Nil(t, request.GetScope().GetId())
			if tc.rackID == "" {
				require.Nil(t, request.GetScope().RackExternalId)
			}
		})
	}
}

func TestAPIEventHandlingQuery_Validate(t *testing.T) {
	for _, tc := range []struct {
		name  string
		query APIEventHandlingQuery
		bad   bool
	}{
		{name: "NUL Rack filter", query: APIEventHandlingQuery{RackID: proto.String("rack-\x0017")}, bad: true},
		{name: "NUL source selector", query: APIEventHandlingQuery{SourceType: proto.String("Rack"), SourceID: proto.String("rack-\x0017")}, bad: true},
		{name: "all handlings"},
		{name: "nonzero policy filter", query: APIEventHandlingQuery{PolicyID: proto.String("22222222-2222-4222-8222-222222222222")}},
		{name: "zero policy filter", query: APIEventHandlingQuery{PolicyID: proto.String(uuid.Nil.String())}, bad: true},
		{name: "source pair", query: APIEventHandlingQuery{SourceType: proto.String("Rack"), SourceID: proto.String("rack-17")}},
		{name: "unpaired source", query: APIEventHandlingQuery{SourceID: proto.String("rack-17")}, bad: true},
		{name: "unpaired source type", query: APIEventHandlingQuery{SourceType: proto.String("Component")}, bad: true},
		{name: "empty source", query: APIEventHandlingQuery{SourceType: proto.String("Rack"), SourceID: proto.String("")}, bad: true},
		{name: "unknown source type", query: APIEventHandlingQuery{SourceType: proto.String("Unknown"), SourceID: proto.String("source-17")}, bad: true},
		{name: "empty policy filter", query: APIEventHandlingQuery{PolicyID: proto.String("")}, bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			q := tc.query
			q.SiteID = uuid.NewString()
			err := q.Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIEventHandlingQuery_ToProto(t *testing.T) {
	page := eventPageForTest(t)
	for _, tc := range []struct {
		name       string
		sourceType *string
		wantType   flowv1.EventResourceType
		page       *pagination.PageRequest
		wantPage   *flowv1.Pagination
	}{
		{name: "no exact source"},
		{name: "paginated component source", sourceType: proto.String("Component"), wantType: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, page: page, wantPage: &flowv1.Pagination{Offset: 20, Limit: 10}},
		{name: "Rack source", sourceType: proto.String("Rack"), wantType: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK},
	} {
		t.Run(tc.name, func(t *testing.T) {
			query := APIEventHandlingQuery{SiteID: uuid.NewString(), EventType: proto.String(EventTypeHardwareLeakDetected), PolicyID: proto.String(uuid.NewString()), RackID: proto.String("rack-17"), SourceType: tc.sourceType}
			if tc.sourceType != nil {
				query.SourceID = proto.String("source-17")
			}
			require.NoError(t, query.Validate())
			want := &flowv1.ListEventHandlingsRequest{Filter: &flowv1.EventHandlingFilter{EventType: query.EventType, PolicyId: &flowv1.UUID{Id: *query.PolicyID}, RackId: query.RackID, ResourceType: tc.wantType, ResourceId: query.SourceID}, Pagination: tc.wantPage}
			require.True(t, proto.Equal(want, query.ToProto(tc.page)))
		})
	}
}

func eventPageForTest(t *testing.T) *pagination.PageRequest {
	t.Helper()
	number, size := 3, 10
	page := &pagination.PageRequest{PageNumber: &number, PageSize: &size}
	require.NoError(t, page.Validate(nil))
	return page
}

func TestAPIEventHandling_FromProto(t *testing.T) {
	now := time.Now().UTC()
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("handling-response.json", document))
	schema, err := compiler.Compile("handling-response.json#/components/schemas/EventHandling")
	require.NoError(t, err)
	for _, tc := range []struct {
		name           string
		status         flowv1.EventHandlingStatus
		want           APIEventHandlingStatus
		sourceType     flowv1.EventResourceType
		wantSourceType string
		missing        bool
	}{
		{name: "Rack source", sourceType: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK, wantSourceType: "Rack", want: APIEventHandlingStatusUnknown},
		{name: "unknown source kind", sourceType: 999, wantSourceType: unknownEnumValue, want: APIEventHandlingStatusUnknown},
		{name: "unspecified source kind", wantSourceType: unknownEnumValue, want: APIEventHandlingStatusUnknown},
		{name: "running", status: flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_RUNNING, want: APIEventHandlingStatusRunning},
		{name: "failed without Tasks", status: flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_FAILED, want: APIEventHandlingStatusFailed},
		{name: "unknown", status: flowv1.EventHandlingStatus(1234), want: APIEventHandlingStatusUnknown},
		{name: "missing captured policy", missing: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			handlingID := uuid.NewString()
			wire := &flowv1.EventHandling{Id: &flowv1.UUID{Id: handlingID}, EventType: EventTypeHardwareLeakDetected, ResourceId: "source", ResourceType: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, HandlingStatus: tc.status, AppliedPolicy: &flowv1.EventRulePolicy{}, HandledAt: timePtrToProto(&now)}
			if tc.missing {
				wire.AppliedPolicy = nil
			}
			wantSource := tc.wantSourceType
			if wantSource == "" {
				wantSource = "Component"
			} else {
				wire.ResourceType = tc.sourceType
			}
			wire.AppliedRuleId = &flowv1.UUID{Id: uuid.NewString()}
			var got APIEventHandling
			err := got.FromProto(wire)
			if tc.missing {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)
			require.Equal(t, handlingID, got.ID)
			require.Equal(t, tc.want, got.Status)
			require.Equal(t, EventTypeHardwareLeakDetected, got.Event.EventType)
			require.Equal(t, wantSource, got.Event.SourceType)
			raw, err := json.Marshal(got)
			require.NoError(t, err)
			var value any
			require.NoError(t, json.Unmarshal(raw, &value))
			require.NoError(t, schema.Validate(value))
			require.NotNil(t, got.Tasks)
			require.Empty(t, got.Tasks)
			require.Nil(t, got.Event.DetectedAt)
			require.NotNil(t, got.AppliedPolicy.Actions)
		})
	}
}

func TestAPIEventAction_OpenAPISchema(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("event-schema.json", document))
	schema, err := compiler.Compile("event-schema.json#/components/schemas/EventAction")
	require.NoError(t, err)
	for _, tc := range []struct {
		name string
		raw  string
		bad  bool
	}{
		{name: "NUL Task description rejected", raw: `{"name":"shutdown","submitTask":{"description":"A\u0000B","targetStrategy":"Source","onConflict":"Queue","operation":{"powerControl":{"operation":"ForcePowerOff"}}}}`, bad: true},
		{name: "NUL alert message rejected", raw: `{"name":"alert","sendAlert":{"severity":"Warning","message":"A\u0000B"}}`, bad: true},
		{name: "NUL firmware version rejected", raw: `{"name":"upgrade","submitTask":{"targetStrategy":"Source","onConflict":"Queue","operation":{"firmwareControl":{"operation":"Upgrade","targetVersion":"A\u0000B"}}}}`, bad: true},
		{name: "NUL firmware sub-target rejected", raw: `{"name":"upgrade","submitTask":{"targetStrategy":"Source","onConflict":"Queue","operation":{"firmwareControl":{"operation":"Upgrade","subTargets":["bmc","A\u0000B"]}}}}`, bad: true},
		{name: "Rack-only condition", raw: `{"name":"record","noAction":{},"condition":{"resourceKinds":["Rack"]}}`},
		{name: "contradictory condition", raw: `{"name":"record","noAction":{},"condition":{"resourceKinds":["Rack"],"componentTypes":["Compute"]}}`, bad: true},
		{name: "unknown kind rejected", raw: `{"name":"record","noAction":{},"condition":{"resourceKinds":["Unknown"]}}`, bad: true},
		{name: "null kind accepted", raw: `{"name":"record","noAction":{},"condition":{"resourceKinds":null}}`},
		{name: "empty kind list rejected", raw: `{"name":"record","noAction":{},"condition":{"resourceKinds":[]}}`, bad: true},
		{name: "minimal no-op", raw: `{"name":"record","noAction":{}}`},
		{name: "nullable response fields", raw: `{"name":"record","condition":null,"noAction":{},"submitTask":null,"sendAlert":null}`},
		{name: "conditional Task", raw: `{"name":"shutdown","condition":{"severities":["Critical"]},"submitTask":{"targetStrategy":"Source","onConflict":"Queue","operation":{"powerControl":{"operation":"ForcePowerOff"},"firmwareControl":null}},"noAction":null,"sendAlert":null}`},
		{name: "missing action", raw: `{"name":"record"}`, bad: true},
		{name: "all specifications null", raw: `{"name":"record","noAction":null,"sendAlert":null,"submitTask":null}`, bad: true},
		{name: "multiple actions", raw: `{"name":"record","noAction":{},"sendAlert":{"severity":"Info"}}`, bad: true},
		{name: "empty condition", raw: `{"name":"record","noAction":{},"condition":{"severities":[]}}`, bad: true},
		{name: "two Task operations", raw: `{"name":"do_work","submitTask":{"targetStrategy":"Rack","onConflict":"Reject","operation":{"powerControl":{"operation":"PowerOn"},"firmwareControl":{"operation":"Upgrade"}}}}`, bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var value any
			require.NoError(t, json.Unmarshal([]byte(tc.raw), &value))
			err := schema.Validate(value)
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestEventObjectExamples(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("event-examples.json", document))
	schemas := document["components"].(map[string]any)["schemas"].(map[string]any)
	for _, name := range []string{
		"EventActionCondition", "PowerControl", "FirmwareControl", "TaskOperation",
		"EventSubmitTask", "EventSendAlert", "EventNoAction", "EventAction",
		"EventActionConditionResponse", "PowerControlResponse", "FirmwareControlResponse", "TaskOperationResponse",
		"EventSubmitTaskResponse", "EventSendAlertResponse", "EventNoActionResponse", "EventActionResponse",
		"EventPolicy", "EventPolicyCreateRequest", "EventPolicyUpdateRequest",
		"SiteEventPolicyBindingRequest", "RackEventPolicyBindingRequest", "EventPolicyBinding",
		"Event", "EventAppliedPolicy", "EventHandlingTask", "EventHandling",
	} {
		t.Run(name, func(t *testing.T) {
			definition := schemas[name].(map[string]any)
			example, exists := definition["example"]
			require.True(t, exists, "new object schemas require a realistic example")
			schema, err := compiler.Compile("event-examples.json#/components/schemas/" + name)
			require.NoError(t, err)
			require.NoError(t, schema.Validate(example))
			raw, err := json.Marshal(example)
			require.NoError(t, err)

			switch name {
			case "EventPolicyCreateRequest":
				var request APIEventPolicyCreateRequest
				require.NoError(t, json.Unmarshal(raw, &request))
				require.NoError(t, request.Validate())
				require.NotNil(t, request.Enabled)
				require.False(t, *request.Enabled, "the staging example must create a disabled policy")
				require.Len(t, request.Actions, 1)
				require.NotNil(t, request.Actions[0].NoAction)
			case "EventHandling":
				observedAt := time.Date(2026, 10, 26, 15, 59, 0, 0, time.UTC)
				handledAt := observedAt.Add(time.Minute)
				// Extend the failed-without-Tasks fixture with the captured action
				// and curated failure diagnostic exposed by Flow.
				wire := &flowv1.EventHandling{
					Id:        &flowv1.UUID{Id: "b9a73216-8b7a-4c89-9e6d-391e3dd15012"},
					EventType: EventTypeHardwareLeakDetected, EventFirstObservedAt: timePtrToProto(&observedAt),
					EventSummary: "Leak detected", ResourceId: "component-17", ResourceType: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT,
					AppliedRuleId: &flowv1.UUID{Id: "c3e4990d-b63f-42f3-93ec-a778c4975044"},
					AppliedPolicy: &flowv1.EventRulePolicy{Actions: []*flowv1.EventRuleAction{{
						Name: "shutdown", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
							TargetStrategy:   flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_SOURCE,
							ConflictStrategy: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
							Description:      "Power off the leaking source",
							Operation: &flowv1.TaskOperation{Operation: &flowv1.TaskOperation_PowerControl{PowerControl: &flowv1.PowerControlTaskOperation{
								Operation: flowv1.PowerControlOperation_POWER_CONTROL_OPERATION_FORCE_POWER_OFF,
							}}},
						}},
					}}},
					HandlingStatus: flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_FAILED,
					Reason:         flowv1.EventHandlingReason_EVENT_HANDLING_REASON_ACTION_FAILED,
					Message:        "One or more handling actions could not be completed.",
					HandledAt:      timePtrToProto(&handledAt),
				}
				var response APIEventHandling
				require.NoError(t, response.FromProto(wire))
				require.Empty(t, response.Tasks)
				converted, err := json.Marshal(response)
				require.NoError(t, err)
				require.JSONEq(t, string(raw), string(converted))
			}
		})
	}
}

func TestAPIEventBindingRevision_Validate(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	require.NoError(t, compiler.AddResource("binding-revision.json", document))
	schema, err := compiler.Compile("binding-revision.json#/components/schemas/EventBindingRevision")
	require.NoError(t, err)
	for _, test := range []struct {
		name, value string
		bad         bool
	}{
		{name: "positive", value: "1"}, {name: "maximum", value: "9223372036854775807"},
		{name: "zero", value: "0", bad: true}, {name: "negative", value: "-1", bad: true},
		{name: "overflow", value: "9223372036854775808", bad: true}, {name: "leading zero", value: "01", bad: true},
		{name: "sign", value: "+1", bad: true}, {name: "fraction", value: "1.5", bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			err := APIEventBindingRevision(test.value).Validate()
			schemaErr := schema.Validate(test.value)
			require.Equal(t, err != nil, schemaErr != nil, "REST and schema revision bounds must match")
			if test.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIEventBindingRevision_ToProto(t *testing.T) {
	for _, test := range []struct {
		name  string
		value *APIEventBindingRevision
		want  *int64
	}{
		{name: "omitted"}, {name: "maximum", value: func() *APIEventBindingRevision { v := APIEventBindingRevision("9223372036854775807"); return &v }(), want: proto.Int64(9223372036854775807)},
	} {
		t.Run(test.name, func(t *testing.T) { require.Equal(t, test.want, test.value.ToProto()) })
	}
}

func TestEventSelectorOpenAPISchemas(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	require.NoError(t, compiler.AddResource("event-selectors.json", document))
	paths := document["paths"].(map[string]any)
	for _, test := range []struct{ path, operation, param string }{
		{path: "/v2/org/{org}/nico/event/policy/binding/rack/{rackId}", param: "rackId"},
		{path: "/v2/org/{org}/nico/event/policy/binding", operation: "get", param: "rackId"},
		{path: "/v2/org/{org}/nico/event/handling", operation: "get", param: "rackId"},
		{path: "/v2/org/{org}/nico/event/handling", operation: "get", param: "sourceId"},
	} {
		t.Run(test.path+"/"+test.param, func(t *testing.T) {
			node := paths[test.path].(map[string]any)
			pointer := "event-selectors.json#/paths/" + strings.NewReplacer("~", "~0", "/", "~1").Replace(test.path)
			if test.operation != "" {
				node = node[test.operation].(map[string]any)
				pointer += "/" + test.operation
			}
			found := false
			for i, p := range node["parameters"].([]any) {
				parameter := p.(map[string]any)
				if parameter["name"] != test.param {
					continue
				}
				found = true
				schema, err := compiler.Compile(fmt.Sprintf("%s/parameters/%d/schema", pointer, i))
				require.NoError(t, err)
				require.NoError(t, schema.Validate("rack-17"))
				require.NoError(t, schema.Validate("rack-%0017"))
				require.Error(t, schema.Validate("rack-\x0017"))
			}
			require.True(t, found, "selector must be documented")
		})
	}
}
