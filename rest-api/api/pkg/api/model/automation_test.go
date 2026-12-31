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

func TestAPIAutomationActionCondition_Validate(t *testing.T) {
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
			var condition APIAutomationActionCondition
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

func TestAPIAutomationRuleCreateRequest_Validate(t *testing.T) {
	asciiName := strings.Repeat("a", flowvalidation.MaxEventRuleNameBytes)
	unicodeName := strings.Repeat("é", flowvalidation.MaxEventRuleNameBytes/len("é")) + strings.Repeat("a", flowvalidation.MaxEventRuleNameBytes%len("é"))
	asciiDescription := strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes)
	unicodeDescription := strings.Repeat("é", flowvalidation.MaxEventRuleDescriptionBytes/len("é")) + strings.Repeat("a", flowvalidation.MaxEventRuleDescriptionBytes%len("é"))
	for _, tc := range []struct {
		name   string
		change func(*APIAutomationRuleCreateRequest)
		bad    bool
	}{
		{name: "enabled by default"},
		{name: "name at byte limit", change: func(r *APIAutomationRuleCreateRequest) { r.Name = asciiName }},
		{name: "name one byte over limit", change: func(r *APIAutomationRuleCreateRequest) { r.Name = asciiName + "a" }, bad: true},
		{name: "multibyte name at byte limit", change: func(r *APIAutomationRuleCreateRequest) { r.Name = unicodeName }},
		{name: "multibyte name one byte over limit", change: func(r *APIAutomationRuleCreateRequest) { r.Name = unicodeName + "a" }, bad: true},
		{name: "description at byte limit", change: func(r *APIAutomationRuleCreateRequest) { r.Description = asciiDescription }},
		{name: "description one byte over limit", change: func(r *APIAutomationRuleCreateRequest) { r.Description = asciiDescription + "a" }, bad: true},
		{name: "multibyte description at byte limit", change: func(r *APIAutomationRuleCreateRequest) { r.Description = unicodeDescription }},
		{name: "multibyte description one byte over limit", change: func(r *APIAutomationRuleCreateRequest) { r.Description = unicodeDescription + "a" }, bad: true},
		{name: "explicit staging", change: func(r *APIAutomationRuleCreateRequest) { v := false; r.Enabled = &v }},
		{name: "padded name", change: func(r *APIAutomationRuleCreateRequest) { r.Name = "Policy " }, bad: true},
		{name: "padded description", change: func(r *APIAutomationRuleCreateRequest) { r.Description = "Record leakage " }, bad: true},
		{name: "invalid UTF-8 description", change: func(r *APIAutomationRuleCreateRequest) { r.Description = "A\xffB" }, bad: true},
		{name: "text with internal spaces", change: func(r *APIAutomationRuleCreateRequest) {
			r.Name = "Leakage policy"
			r.Description = "Record leakage events"
		}},
		{name: "unknown type", change: func(r *APIAutomationRuleCreateRequest) { r.Trigger = "hardware.temperature.high" }, bad: true},
		{name: "missing site", change: func(r *APIAutomationRuleCreateRequest) { r.SiteID = "" }, bad: true},
		{name: "duplicate action names", change: func(r *APIAutomationRuleCreateRequest) { r.Actions = append(r.Actions, r.Actions[0]) }, bad: true},
		{name: "empty actions", change: func(r *APIAutomationRuleCreateRequest) { r.Actions = APIAutomationActions{} }, bad: true},
		{name: "multiple specifications", change: func(r *APIAutomationRuleCreateRequest) {
			r.Actions[0].SendAlert = &APIAutomationSendAlert{Severity: "Critical"}
		}, bad: true},
		{name: "empty condition list", change: func(r *APIAutomationRuleCreateRequest) {
			r.Actions[0].Condition = &APIAutomationActionCondition{Severities: []string{}}
		}, bad: true},
		{name: "unknown component type", change: func(r *APIAutomationRuleCreateRequest) {
			r.Actions[0].Condition = &APIAutomationActionCondition{ComponentTypes: []string{"Anything"}}
		}, bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := APIAutomationRuleCreateRequest{SiteID: uuid.NewString(), Name: "Policy", Trigger: AutomationTriggerHardwareLeak, Actions: APIAutomationActions{{Name: "record", NoAction: &APIAutomationNoAction{}}}}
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
			require.Equal(t, AutomationTrigger(r.Trigger).ToProto(), converted.GetEventType())
			require.Equal(t, r.Enabled == nil || *r.Enabled, converted.GetEnabled())
		})
	}
}

func TestAPIAutomationRuleCreateRequest_OpenAPISchema(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	definition := document["components"].(map[string]any)["schemas"].(map[string]any)["AutomationRuleCreateRequest"].(map[string]any)
	properties := definition["properties"].(map[string]any)
	require.EqualValues(t, flowvalidation.MaxEventRuleNameBytes, properties["name"].(map[string]any)["maxLength"])
	require.EqualValues(t, flowvalidation.MaxEventRuleDescriptionBytes, properties["description"].(map[string]any)["maxLength"])

	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("automation-rule-limits.json", document))
	schema, err := compiler.Compile("automation-rule-limits.json#/components/schemas/AutomationRuleCreateRequest")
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

func TestAPIAutomationSubmitTask_Validate(t *testing.T) {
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
			action := APIAutomationSubmitTask{TargetStrategy: "Source", OnConflict: "Queue", Description: tc.description,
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

func TestAPIAutomationSendAlert_Validate(t *testing.T) {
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
			action := APIAutomationSendAlert{Severity: "Warning", Message: tc.message}
			err := action.Validate()
			if tc.bad {
				require.ErrorContains(t, err, "message")
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestAPIAutomationNoAction_Validate(t *testing.T) {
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
			action := APIAutomationNoAction{Reason: tc.reason}
			err := action.Validate()
			if tc.bad {
				require.ErrorContains(t, err, "reason")
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestAPIAutomationAction_FromProto(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("automation-conversion.json", document))
	schemas := make(map[string]*jsonschema.Schema)
	for _, name := range []string{"AutomationRule", "AutomationExecution", "AutomationRuleCreateRequest"} {
		schema, err := compiler.Compile("automation-conversion.json#/components/schemas/" + name)
		require.NoError(t, err)
		schemas[name] = schema
	}
	for _, tc := range []struct {
		name         string
		action       APIAutomationAction
		wire         *flowv1.EventRuleAction
		bad          bool
		wantTarget   flowv1.EventRuleTargetStrategy
		wantConflict flowv1.EventRuleConflictStrategy
	}{
		{name: "captured NUL text remains readable", action: APIAutomationAction{Name: "record", NoAction: &APIAutomationNoAction{Reason: "A\x00B"}}, wire: &flowv1.EventRuleAction{Name: "record", Spec: &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{Reason: "A\x00B"}}}},
		{name: "component target preserves the distinct Flow strategy", action: APIAutomationAction{Name: "shutdown", SubmitTask: &APIAutomationSubmitTask{TargetStrategy: "Component", OnConflict: "Queue", Operation: APITaskOperation{PowerControl: &APIPowerControl{Operation: PowerTaskOperationForcePowerOff}}}}, wantTarget: flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_COMPONENT, wantConflict: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE},
		{name: "Rack-only no-op", action: APIAutomationAction{Name: "record", Condition: &APIAutomationActionCondition{ResourceKinds: []string{"Rack"}}, NoAction: &APIAutomationNoAction{}}},
		{name: "unknown resource kind remains readable", action: APIAutomationAction{Name: "record", Condition: &APIAutomationActionCondition{ResourceKinds: []string{"Unknown"}}, NoAction: &APIAutomationNoAction{}}, wire: &flowv1.EventRuleAction{Name: "record", Condition: &flowv1.EventRuleActionCondition{ResourceKinds: []flowv1.EventResourceType{999}}, Spec: &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{}}}},
		{name: "no-op", action: APIAutomationAction{Name: "record", NoAction: &APIAutomationNoAction{}}},
		{
			name: "conditional power action", action: APIAutomationAction{Name: "shutdown", Condition: &APIAutomationActionCondition{ResourceKinds: []string{"Component"}, Severities: []string{"Critical"}, ComponentTypes: []string{"Compute", "CDU"}}, SubmitTask: &APIAutomationSubmitTask{TargetStrategy: "Source", OnConflict: "Queue", Operation: APITaskOperation{PowerControl: &APIPowerControl{Operation: PowerTaskOperationForcePowerOff}}}},
			wantTarget:   flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_SOURCE,
			wantConflict: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
		},
		{
			name: "firmware operation", action: APIAutomationAction{Name: "upgrade", SubmitTask: &APIAutomationSubmitTask{TargetStrategy: "Rack", OnConflict: "Reject", Operation: APITaskOperation{FirmwareControl: &APIFirmwareControl{Operation: FirmwareTaskOperationUpgrade, SubTargets: []string{"bmc"}, OverrideVersionCheck: true}}}},
			wantTarget:   flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_RACK,
			wantConflict: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_REJECT,
		},
		{name: "alert", action: APIAutomationAction{Name: "alert", SendAlert: &APIAutomationSendAlert{Severity: "Warning", Message: "Observed condition"}}},
		{
			name:   "unknown target remains readable",
			action: APIAutomationAction{Name: "shutdown", SubmitTask: &APIAutomationSubmitTask{TargetStrategy: "Unknown", OnConflict: "Queue", Operation: APITaskOperation{PowerControl: &APIPowerControl{Operation: PowerTaskOperationForcePowerOff}}}},
			wire: &flowv1.EventRuleAction{Name: "shutdown", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
				TargetStrategy: flowv1.EventRuleTargetStrategy(999), ConflictStrategy: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
				Operation: &flowv1.TaskOperation{Operation: &flowv1.TaskOperation_PowerControl{PowerControl: &flowv1.PowerControlTaskOperation{Operation: flowv1.PowerControlOperation_POWER_CONTROL_OPERATION_FORCE_POWER_OFF}}},
			}}},
		},
		{
			name:   "unknown conflict strategy remains readable",
			action: APIAutomationAction{Name: "shutdown", SubmitTask: &APIAutomationSubmitTask{TargetStrategy: "Source", OnConflict: "Unknown", Operation: APITaskOperation{PowerControl: &APIPowerControl{Operation: PowerTaskOperationForcePowerOff}}}},
			wire: &flowv1.EventRuleAction{Name: "shutdown", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
				TargetStrategy: flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_SOURCE, ConflictStrategy: flowv1.EventRuleConflictStrategy(999),
				Operation: &flowv1.TaskOperation{Operation: &flowv1.TaskOperation_PowerControl{PowerControl: &flowv1.PowerControlTaskOperation{Operation: flowv1.PowerControlOperation_POWER_CONTROL_OPERATION_FORCE_POWER_OFF}}},
			}}},
		},
		{
			name:   "unknown alert severity remains readable",
			action: APIAutomationAction{Name: "alert", SendAlert: &APIAutomationSendAlert{Severity: "Unknown", Message: "Observed condition"}},
			wire:   &flowv1.EventRuleAction{Name: "alert", Spec: &flowv1.EventRuleAction_SendAlert{SendAlert: &flowv1.EventRuleSendAlertAction{Severity: flowv1.EventRuleSeverity(999), Message: "Observed condition"}}},
		},
		{
			name:   "unknown condition severity remains readable",
			action: APIAutomationAction{Name: "record", Condition: &APIAutomationActionCondition{Severities: []string{"Unknown"}}, NoAction: &APIAutomationNoAction{}},
			wire:   &flowv1.EventRuleAction{Name: "record", Condition: &flowv1.EventRuleActionCondition{Severities: []flowv1.EventRuleSeverity{999}}, Spec: &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{}}},
		},
		{
			name:   "unknown condition component type remains readable",
			action: APIAutomationAction{Name: "record", Condition: &APIAutomationActionCondition{ComponentTypes: []string{"Unknown"}}, NoAction: &APIAutomationNoAction{}},
			wire:   &flowv1.EventRuleAction{Name: "record", Condition: &flowv1.EventRuleActionCondition{ComponentTypes: []flowv1.ComponentType{999}}, Spec: &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{}}},
		},
		{
			name:   "unknown power operation remains readable",
			action: APIAutomationAction{Name: "shutdown", SubmitTask: &APIAutomationSubmitTask{TargetStrategy: "Source", OnConflict: "Queue", Operation: APITaskOperation{PowerControl: &APIPowerControl{Operation: "Unknown"}}}},
			wire: &flowv1.EventRuleAction{Name: "shutdown", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
				TargetStrategy: flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_SOURCE, ConflictStrategy: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
				Operation: &flowv1.TaskOperation{Operation: &flowv1.TaskOperation_PowerControl{PowerControl: &flowv1.PowerControlTaskOperation{Operation: 999}}},
			}}},
		},
		{
			name:   "unknown firmware operation remains readable",
			action: APIAutomationAction{Name: "upgrade", SubmitTask: &APIAutomationSubmitTask{TargetStrategy: "Rack", OnConflict: "Queue", Operation: APITaskOperation{FirmwareControl: &APIFirmwareControl{Operation: "Unknown"}}}},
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
			var got APIAutomationAction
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
			var policy APIAutomationRule
			require.NoError(t, policy.FromProto(&flowv1.EventRule{Id: &flowv1.UUID{Id: policyID}, Name: "Example", EventType: "hardware.leak.detected", Actions: []*flowv1.EventRuleAction{wire}}))
			now := time.Date(2026, 12, 2, 12, 0, 0, 0, time.UTC)
			var handling APIAutomationExecution
			require.NoError(t, handling.FromProto(&flowv1.EventHandling{
				Id:        &flowv1.UUID{Id: "b9a73216-8b7a-4c89-9e6d-391e3dd15012"},
				EventType: "hardware.leak.detected", ResourceId: "rack-17", ResourceType: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK,
				AppliedRuleId: &flowv1.UUID{Id: policyID}, AppliedPolicy: &flowv1.EventRulePolicy{Actions: []*flowv1.EventRuleAction{wire}},
				HandlingStatus: flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_STARTING, HandledAt: timePtrToProto(&now),
			}))
			request := APIAutomationRuleCreateRequest{SiteID: policyID, Name: "Example", Trigger: AutomationTriggerHardwareLeak, Enabled: proto.Bool(true), Actions: APIAutomationActions{got}}
			for _, contract := range []struct {
				name  string
				value any
			}{
				{name: "AutomationRule", value: policy},
				{name: "AutomationExecution", value: handling},
				{name: "AutomationRuleCreateRequest", value: request},
			} {
				raw, err := json.Marshal(contract.value)
				require.NoError(t, err)
				var value any
				require.NoError(t, json.Unmarshal(raw, &value))
				err = schemas[contract.name].Validate(value)
				if contract.name == "AutomationRuleCreateRequest" && tc.wire != nil {
					require.Error(t, err, "request schema must reject response-only fallback: %s", raw)
					require.Error(t, request.Validate())
				} else {
					require.NoError(t, err, "%s: %s", contract.name, raw)
				}
			}
		})
	}
}

func testSiteAutomationRuleBindingCreateRequest_Validate(t *testing.T) {
	for _, test := range []struct {
		name   string
		change func(*APIAutomationRuleBindingCreateRequest)
		bad    bool
	}{
		{name: "missing scope", change: func(r *APIAutomationRuleBindingCreateRequest) { r.ScopeType = "" }, bad: true},
		{name: "unsupported scope", change: func(r *APIAutomationRuleBindingCreateRequest) { r.ScopeType = "Tray" }, bad: true},
		{name: "valid Site assignment"},
		{name: "missing Site", change: func(r *APIAutomationRuleBindingCreateRequest) { r.SiteID = "" }, bad: true},
		{name: "unsupported trigger", change: func(r *APIAutomationRuleBindingCreateRequest) { r.Trigger = "other.type" }, bad: true},
		{name: "zero rule UUID", change: func(r *APIAutomationRuleBindingCreateRequest) { r.RuleID = uuid.Nil.String() }, bad: true},
		{name: "invalid rule UUID", change: func(r *APIAutomationRuleBindingCreateRequest) { r.RuleID = "bad" }, bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			request := APIAutomationRuleBindingCreateRequest{ScopeType: "Site", SiteID: uuid.NewString(), Trigger: AutomationTriggerHardwareLeak, RuleID: uuid.NewString()}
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

func testSiteAutomationRuleBindingUpdateRequest_ToProto(t *testing.T) {
	revision := APIAutomationBindingRevision("7")
	for _, test := range []struct {
		name     string
		revision APIAutomationBindingRevision
		want     *int64
	}{{name: "conditional", revision: revision, want: proto.Int64(7)}} {
		t.Run(test.name, func(t *testing.T) {
			request := APIAutomationRuleBindingUpdateRequest{ScopeType: "Site", ExpectedRevision: test.revision, SiteID: uuid.NewString(), Trigger: AutomationTriggerHardwareLeak, RuleID: uuid.NewString()}
			require.NoError(t, request.Validate())
			result := request.ToProto()
			require.Equal(t, AutomationTrigger(request.Trigger).ToProto(), result.GetEventType())
			require.Equal(t, request.RuleID, result.GetRuleId().GetId())
			require.Equal(t, flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE, result.GetScope().GetType())
			require.Nil(t, result.GetScope().GetId())
			require.Nil(t, result.GetScope().RackExternalId)
			require.Equal(t, test.want, result.ExpectedRevision)
		})
	}
}

func testRackAutomationRuleBindingCreateRequest_Validate(t *testing.T) {
	for _, test := range []struct {
		name   string
		change func(*APIAutomationRuleBindingCreateRequest)
		bad    bool
	}{
		{name: "NUL Rack rejected", change: func(r *APIAutomationRuleBindingCreateRequest) { r.RackID = "rack-\x0017" }, bad: true},
		{name: "valid Rack assignment"},
		{name: "missing path Rack", change: func(r *APIAutomationRuleBindingCreateRequest) { r.RackID = "" }, bad: true},
		{name: "missing Site", change: func(r *APIAutomationRuleBindingCreateRequest) { r.SiteID = "" }, bad: true},
		{name: "unsupported trigger", change: func(r *APIAutomationRuleBindingCreateRequest) { r.Trigger = "other.type" }, bad: true},
		{name: "zero rule UUID", change: func(r *APIAutomationRuleBindingCreateRequest) { r.RuleID = uuid.Nil.String() }, bad: true},
		{name: "invalid rule UUID", change: func(r *APIAutomationRuleBindingCreateRequest) { r.RuleID = "bad" }, bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			request := APIAutomationRuleBindingCreateRequest{ScopeType: "Rack", RackID: "rack-17", SiteID: uuid.NewString(), Trigger: AutomationTriggerHardwareLeak, RuleID: uuid.NewString()}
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

func testRackAutomationRuleBindingUpdateRequest_ToProto(t *testing.T) {
	for _, test := range []struct {
		name   string
		rackID string
	}{
		{name: "public Rack", rackID: "rack-17"},
		{name: "UUID-shaped external Rack ID", rackID: uuid.NewString()},
	} {
		t.Run(test.name, func(t *testing.T) {
			revision := APIAutomationBindingRevision("7")
			request := APIAutomationRuleBindingUpdateRequest{ScopeType: "Rack", ExpectedRevision: revision, RackID: test.rackID, SiteID: uuid.NewString(), Trigger: AutomationTriggerHardwareLeak, RuleID: uuid.NewString()}
			require.NoError(t, request.Validate())
			result := request.ToProto()
			require.EqualValues(t, 7, result.GetExpectedRevision())
			require.Equal(t, AutomationTrigger(request.Trigger).ToProto(), result.GetEventType())
			require.Equal(t, request.RuleID, result.GetRuleId().GetId())
			require.Equal(t, flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, result.GetScope().GetType())
			require.Equal(t, test.rackID, result.GetScope().GetRackExternalId())
			require.Nil(t, result.GetScope().GetId())
			raw, err := json.Marshal(request)
			require.NoError(t, err)
			var body map[string]any
			require.NoError(t, json.Unmarshal(raw, &body))
			require.Equal(t, test.rackID, body["rackId"])
		})
	}
}

func TestAPIAutomationRuleBinding_FromProto(t *testing.T) {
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
			binding := APIAutomationRuleBinding{RackID: &externalID}
			source := &flowv1.EventRuleBinding{Revision: 7,
				RuleId: &flowv1.UUID{Id: uuid.NewString()}, EventType: "hardware.leak.detected",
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
			require.Equal(t, APIAutomationBindingRevision("7"), binding.Revision)
			raw, err := json.Marshal(binding)
			require.NoError(t, err)
			var body map[string]any
			require.NoError(t, json.Unmarshal(raw, &body))
			require.NotContains(t, body, "siteId")
			require.Contains(t, body, "rackId")
			if test.wantRackID == nil {
				require.Nil(t, body["rackId"])
			} else {
				require.Equal(t, *test.wantRackID, body["rackId"])
			}
		})
	}
}

func TestAPIAutomationRuleUpdateProperties_Validate(t *testing.T) {
	for _, tc := range []struct {
		name        string
		description *string
		bad         bool
	}{
		{name: "missing property", bad: true},
		{name: "description", description: proto.String("Updated")},
		{name: "clear description", description: proto.String("")},
		{name: "NUL description", description: proto.String("A\x00B"), bad: true},
		{name: "oversized description", description: proto.String(strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)), bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			properties := APIAutomationRuleUpdateProperties{Description: tc.description}
			err := properties.Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIAutomationRuleUpdateRequest_Validate(t *testing.T) {
	for _, tc := range []struct {
		name    string
		request APIAutomationRuleUpdateRequest
		bad     bool
	}{
		{name: "enable", request: APIAutomationRuleUpdateRequest{Enabled: proto.Bool(true)}},
		{name: "disable", request: APIAutomationRuleUpdateRequest{Enabled: proto.Bool(false)}},
		{name: "properties", request: APIAutomationRuleUpdateRequest{Properties: &APIAutomationRuleUpdateProperties{Description: proto.String("Updated")}}},
		{name: "empty properties", request: APIAutomationRuleUpdateRequest{Properties: &APIAutomationRuleUpdateProperties{}}, bad: true},
		{name: "missing update", bad: true},
		{name: "multiple updates", request: APIAutomationRuleUpdateRequest{Properties: &APIAutomationRuleUpdateProperties{Description: proto.String("Updated")}, Enabled: proto.Bool(true)}, bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			tc.request.SiteID = uuid.NewString()
			err := tc.request.Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIAutomationRuleUpdateRequest_OpenAPISchema(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("automation-rule-update.json", document))
	schema, err := compiler.Compile("automation-rule-update.json#/components/schemas/AutomationRuleUpdateRequest")
	require.NoError(t, err)

	for _, tc := range []struct {
		name string
		raw  string
		bad  bool
	}{
		{name: "enable with null properties", raw: `{"enabled":true,"properties":null}`},
		{name: "properties with null enabled", raw: `{"properties":{"description":"Updated"},"enabled":null}`},
		{name: "clear description", raw: `{"properties":{"description":""}}`},
		{name: "empty properties", raw: `{"properties":{}}`, bad: true},
		{name: "null description is not an update", raw: `{"properties":{"description":null}}`, bad: true},
		{name: "null properties is not an update", raw: `{"properties":null}`, bad: true},
		{name: "multiple updates", raw: `{"properties":{"description":"Updated"},"enabled":false}`, bad: true},
		{name: "flat description rejected", raw: `{"enabled":true,"description":"Updated"}`, bad: true},
		{name: "unknown nested property", raw: `{"properties":{"description":"Updated","name":"changed"}}`, bad: true},
		{name: "NUL description", raw: `{"properties":{"description":"A\u0000B"}}`, bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var value map[string]any
			require.NoError(t, json.Unmarshal([]byte(tc.raw), &value))
			value["siteId"] = "550e8400-e29b-41d4-a716-446655440000"
			err := schema.Validate(value)
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIAutomationRuleGetRequest_Validate(t *testing.T) {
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
			err := (APIAutomationRuleGetRequest{SiteID: tc.siteID}).Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIAutomationRuleDeleteRequest_Validate(t *testing.T) {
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
			err := (APIAutomationRuleDeleteRequest{SiteID: tc.siteID}).Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIAutomationRuleQuery_Validate(t *testing.T) {
	for _, tc := range []struct {
		name  string
		query APIAutomationRuleQuery
		bad   bool
	}{
		{name: "all rules"},
		{name: "exact name", query: APIAutomationRuleQuery{Name: proto.String("Example")}},
		{name: "empty name", query: APIAutomationRuleQuery{Name: proto.String("")}, bad: true},
		{name: "padded name", query: APIAutomationRuleQuery{Name: proto.String("Example ")}, bad: true},
		{name: "selected type", query: APIAutomationRuleQuery{Trigger: proto.String(AutomationTriggerHardwareLeak)}},
		{name: "explicit false filters", query: APIAutomationRuleQuery{Enabled: proto.Bool(false), Bound: proto.Bool(false)}},
		{name: "empty type", query: APIAutomationRuleQuery{Trigger: proto.String("")}, bad: true},
		{name: "unsupported type", query: APIAutomationRuleQuery{Trigger: proto.String("other.event")}, bad: true},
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

func TestAPIAutomationRuleQuery_OpenAPISchema(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	operation := document["paths"].(map[string]any)["/v2/org/{org}/nico/task/automation/rule"].(map[string]any)["get"].(map[string]any)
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
	require.NoError(t, compiler.AddResource("automation-name-query.json", definition))
	schema, err := compiler.Compile("automation-name-query.json")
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

func TestAPIAutomationRuleQuery_ToProto(t *testing.T) {
	page := automationPageForTest(t)
	for _, test := range []struct {
		name  string
		query APIAutomationRuleQuery
		page  *pagination.PageRequest
		want  *flowv1.ListEventRulesRequest
	}{
		{name: "omitted filters", want: &flowv1.ListEventRulesRequest{}},
		{name: "exact name", query: APIAutomationRuleQuery{Name: proto.String("Example")}, want: &flowv1.ListEventRulesRequest{Name: proto.String("Example")}},
		{name: "disabled bound rules", query: APIAutomationRuleQuery{Enabled: proto.Bool(false), Bound: proto.Bool(true)}, want: &flowv1.ListEventRulesRequest{Enabled: proto.Bool(false), Bound: proto.Bool(true)}},
		{name: "selected enabled unbound rules", query: APIAutomationRuleQuery{Trigger: proto.String(AutomationTriggerHardwareLeak), Enabled: proto.Bool(true), Bound: proto.Bool(false)}, want: &flowv1.ListEventRulesRequest{EventType: proto.String("hardware.leak.detected"), Enabled: proto.Bool(true), Bound: proto.Bool(false)}},
		{name: "paginated catalog", query: APIAutomationRuleQuery{Bound: proto.Bool(false)}, page: page, want: &flowv1.ListEventRulesRequest{Bound: proto.Bool(false), Pagination: &flowv1.Pagination{Offset: 20, Limit: 10}}},
	} {
		t.Run(test.name, func(t *testing.T) {
			query := test.query
			query.SiteID = uuid.NewString()
			require.NoError(t, query.Validate())
			require.True(t, proto.Equal(test.want, query.ToProto(test.page)))
		})
	}
}

func TestAPIAutomationRuleBindingListRequest_Validate(t *testing.T) {
	for _, test := range []struct {
		name      string
		query     APIAutomationRuleBindingListRequest
		bad       bool
		wantScope flowv1.EventRuleScopeType
	}{
		{name: "NUL Rack rejected", query: APIAutomationRuleBindingListRequest{RackID: proto.String("rack-\x0017")}, bad: true},
		{name: "all assignments"},
		{name: "Site scopes", query: APIAutomationRuleBindingListRequest{ScopeType: proto.String("Site")}, wantScope: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE},
		{name: "all Rack scopes", query: APIAutomationRuleBindingListRequest{ScopeType: proto.String("Rack")}, wantScope: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK},
		{name: "combined filters", query: APIAutomationRuleBindingListRequest{Trigger: proto.String(AutomationTriggerHardwareLeak), ScopeType: proto.String("Rack"), RackID: proto.String("rack-17"), RuleID: proto.String(uuid.NewString())}, wantScope: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK},
		{name: "unknown type", query: APIAutomationRuleBindingListRequest{Trigger: proto.String("other.type")}, bad: true},
		{name: "empty trigger", query: APIAutomationRuleBindingListRequest{Trigger: proto.String("")}, bad: true},
		{name: "unknown scope", query: APIAutomationRuleBindingListRequest{ScopeType: proto.String("Component")}, bad: true},
		{name: "invalid rule UUID", query: APIAutomationRuleBindingListRequest{RuleID: proto.String("bad")}, bad: true},
		{name: "zero rule UUID", query: APIAutomationRuleBindingListRequest{RuleID: proto.String(uuid.Nil.String())}, bad: true},
		{name: "empty Rack", query: APIAutomationRuleBindingListRequest{RackID: proto.String("")}, bad: true},
		{name: "Site with Rack", query: APIAutomationRuleBindingListRequest{ScopeType: proto.String("Site"), RackID: proto.String("rack-17")}, bad: true},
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
			require.Equal(t, automationTriggerFilter(query.Trigger), request.EventType)
			require.Equal(t, query.RackID, request.RackId)
			if query.RuleID != nil {
				require.Equal(t, *query.RuleID, request.GetRuleId().GetId())
			}
			require.Equal(t, test.wantScope, request.GetScopeType())
		})
	}
}

func TestAutomationRuleRequestUUIDs_OpenAPISchema(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("automation-rule-ids.json", document))
	for _, location := range []struct {
		name, path, method, component string
		required                      bool
	}{
		{name: "rule resource path", path: "/v2/org/{org}/nico/task/automation/rule/{ruleId}", required: true},
		{name: "binding deletion", component: "AutomationRuleBindingDeleteRequest", required: true},
		{name: "binding list", path: "/v2/org/{org}/nico/task/automation/rule/binding", method: "get"},
		{name: "handling list", path: "/v2/org/{org}/nico/task/automation/execution", method: "get"},
		{name: "binding creation", component: "AutomationRuleBindingCreateRequest", required: true},
		{name: "binding update", component: "AutomationRuleBindingUpdateRequest", required: true},
	} {
		t.Run(location.name, func(t *testing.T) {
			var pointer string
			if location.component != "" {
				component := document["components"].(map[string]any)["schemas"].(map[string]any)[location.component].(map[string]any)
				require.Contains(t, component["required"], "ruleId")
				pointer = "/components/schemas/" + location.component + "/properties/ruleId"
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
					if parameter["name"] == "ruleId" {
						required, _ := parameter["required"].(bool)
						require.Equal(t, location.required, required)
						parameterPointer = fmt.Sprintf("%s/parameters/%d/schema", pointer, i)
						break
					}
				}
				require.NotEmpty(t, parameterPointer, "ruleId must be documented")
				pointer = parameterPointer
			}
			schema, err := compiler.Compile("automation-rule-ids.json#" + pointer)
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

func TestAPIAutomationRuleBindingListRequest_ToProto(t *testing.T) {
	page := automationPageForTest(t)
	for _, test := range []struct {
		name     string
		page     *pagination.PageRequest
		wantPage *flowv1.Pagination
	}{
		{name: "without pagination"},
		{name: "with pagination", page: page, wantPage: &flowv1.Pagination{Offset: 20, Limit: 10}},
	} {
		t.Run(test.name, func(t *testing.T) {
			query := APIAutomationRuleBindingListRequest{SiteID: uuid.NewString(), Trigger: proto.String(AutomationTriggerHardwareLeak), ScopeType: proto.String("Rack"), RackID: proto.String("rack-17"), RuleID: proto.String(uuid.NewString())}
			require.NoError(t, query.Validate())
			want := &flowv1.ListEventRuleBindingsRequest{EventType: automationTriggerFilter(query.Trigger), ScopeType: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackId: query.RackID, RuleId: &flowv1.UUID{Id: *query.RuleID}, Pagination: test.wantPage}
			require.True(t, proto.Equal(want, query.ToProto(test.page)))
		})
	}
}

func TestAPIRackAutomationRuleQuery_Validate(t *testing.T) {
	for _, tc := range []struct {
		name    string
		trigger string
		bad     bool
	}{
		{name: "explicit trigger", trigger: AutomationTriggerHardwareLeak},
		{name: "missing trigger", bad: true},
		{name: "unsupported type", trigger: "other.event", bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := (APIRackAutomationRuleQuery{SiteID: uuid.NewString(), Trigger: tc.trigger}).Validate()
			if tc.bad {
				require.Error(t, err)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIAutomationRuleBindingDeleteRequest_Validate(t *testing.T) {
	for _, tc := range []struct {
		name   string
		change func(*APIAutomationRuleBindingDeleteRequest)
		bad    bool
	}{
		{name: "expected rule"},
		{name: "missing revision", change: func(q *APIAutomationRuleBindingDeleteRequest) { q.ExpectedRevision = "" }, bad: true},
		{name: "zero revision", change: func(q *APIAutomationRuleBindingDeleteRequest) { q.ExpectedRevision = "0" }, bad: true},
		{name: "missing Site", change: func(q *APIAutomationRuleBindingDeleteRequest) { q.SiteID = "" }, bad: true},
		{name: "missing trigger", change: func(q *APIAutomationRuleBindingDeleteRequest) { q.Trigger = "" }, bad: true},
		{name: "unsupported trigger", change: func(q *APIAutomationRuleBindingDeleteRequest) { q.Trigger = "other.event" }, bad: true},
		{name: "missing expected rule", change: func(q *APIAutomationRuleBindingDeleteRequest) { q.RuleID = "" }, bad: true},
		{name: "zero expected rule", change: func(q *APIAutomationRuleBindingDeleteRequest) { q.RuleID = uuid.Nil.String() }, bad: true},
		{name: "malformed expected rule", change: func(q *APIAutomationRuleBindingDeleteRequest) { q.RuleID = "invalid" }, bad: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			q := APIAutomationRuleBindingDeleteRequest{ScopeType: "Site", ExpectedRevision: "7", SiteID: uuid.NewString(), Trigger: AutomationTriggerHardwareLeak, RuleID: uuid.NewString()}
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

func TestAPIAutomationRuleBindingDeleteRequest_ToProto(t *testing.T) {
	for _, tc := range []struct {
		name   string
		rackID string
		scope  flowv1.EventRuleScopeType
	}{
		{name: "Site", scope: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE},
		{name: "Rack", rackID: "rack-17", scope: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK},
	} {
		t.Run(tc.name, func(t *testing.T) {
			q := APIAutomationRuleBindingDeleteRequest{ScopeType: "Site", ExpectedRevision: "7", SiteID: uuid.NewString(), Trigger: AutomationTriggerHardwareLeak, RuleID: uuid.NewString()}
			q.RackID = tc.rackID
			if tc.rackID != "" {
				q.ScopeType = "Rack"
			}
			request := q.ToProto()
			require.Equal(t, AutomationTrigger(q.Trigger).ToProto(), request.GetEventType())
			require.Equal(t, q.RuleID, request.GetExpectedRuleId().GetId())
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

func TestAPIAutomationExecutionQuery_Validate(t *testing.T) {
	for _, tc := range []struct {
		name  string
		query APIAutomationExecutionQuery
		bad   bool
	}{
		{name: "NUL Rack filter", query: APIAutomationExecutionQuery{RackID: proto.String("rack-\x0017")}, bad: true},
		{name: "NUL source selector", query: APIAutomationExecutionQuery{SourceType: proto.String("Rack"), SourceID: proto.String("rack-\x0017")}, bad: true},
		{name: "all handlings"},
		{name: "nonzero rule filter", query: APIAutomationExecutionQuery{RuleID: proto.String("22222222-2222-4222-8222-222222222222")}},
		{name: "zero rule filter", query: APIAutomationExecutionQuery{RuleID: proto.String(uuid.Nil.String())}, bad: true},
		{name: "source pair", query: APIAutomationExecutionQuery{SourceType: proto.String("Rack"), SourceID: proto.String("rack-17")}},
		{name: "unpaired source", query: APIAutomationExecutionQuery{SourceID: proto.String("rack-17")}, bad: true},
		{name: "unpaired source type", query: APIAutomationExecutionQuery{SourceType: proto.String("Component")}, bad: true},
		{name: "empty source", query: APIAutomationExecutionQuery{SourceType: proto.String("Rack"), SourceID: proto.String("")}, bad: true},
		{name: "unknown source type", query: APIAutomationExecutionQuery{SourceType: proto.String("Unknown"), SourceID: proto.String("source-17")}, bad: true},
		{name: "empty rule filter", query: APIAutomationExecutionQuery{RuleID: proto.String("")}, bad: true},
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

func TestAPIAutomationExecutionQuery_ToProto(t *testing.T) {
	page := automationPageForTest(t)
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
			query := APIAutomationExecutionQuery{SiteID: uuid.NewString(), Trigger: proto.String(AutomationTriggerHardwareLeak), RuleID: proto.String(uuid.NewString()), RackID: proto.String("rack-17"), SourceType: tc.sourceType}
			if tc.sourceType != nil {
				query.SourceID = proto.String("source-17")
			}
			require.NoError(t, query.Validate())
			want := &flowv1.ListEventHandlingsRequest{Filter: &flowv1.EventHandlingFilter{EventType: automationTriggerFilter(query.Trigger), PolicyId: &flowv1.UUID{Id: *query.RuleID}, RackId: query.RackID}, Pagination: tc.wantPage}
			if tc.sourceType != nil {
				want.Filter.Source = &flowv1.EventHandlingSourceFilter{Type: tc.wantType, Id: *query.SourceID}
			}
			require.True(t, proto.Equal(want, query.ToProto(tc.page)))
			query.AllowPartial = true
			require.True(t, proto.Equal(want, query.ToProto(tc.page)), "partial conversion does not change the Flow request or workflow hash")
		})
	}
}

func automationPageForTest(t *testing.T) *pagination.PageRequest {
	t.Helper()
	number, size := 3, 10
	page := &pagination.PageRequest{PageNumber: &number, PageSize: &size}
	require.NoError(t, page.Validate(nil))
	return page
}

func TestAPIAutomationExecution_FromProto(t *testing.T) {
	now := time.Now().UTC()
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("handling-response.json", document))
	schema, err := compiler.Compile("handling-response.json#/components/schemas/AutomationExecution")
	require.NoError(t, err)
	for _, tc := range []struct {
		name             string
		status           flowv1.EventHandlingStatus
		want             APIAutomationExecutionStatus
		resourceType     flowv1.EventResourceType
		wantResourceType string
		observedAt       *time.Time
		sourceName       string
		sourceKey        string
		payload          *string
		badPayload       bool
		missing          bool
	}{
		{name: "Rack resource", resourceType: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK, wantResourceType: "Rack", want: APIAutomationExecutionStatusUnknown},
		{name: "unknown resource kind", resourceType: 999, wantResourceType: unknownEnumValue, want: APIAutomationExecutionStatusUnknown},
		{name: "unspecified resource kind", wantResourceType: unknownEnumValue, want: APIAutomationExecutionStatusUnknown},
		{name: "source observation timestamp", observedAt: &now, want: APIAutomationExecutionStatusUnknown},
		{name: "captured source identity", sourceName: "collector", sourceKey: "observation-1", want: APIAutomationExecutionStatusUnknown},
		{name: "object payload preserves large numbers", payload: proto.String(`{"observation":9007199254740993,"alerts":[]}`), want: APIAutomationExecutionStatusUnknown},
		{name: "array payload", payload: proto.String(`[{"id":"alert-1"}]`), want: APIAutomationExecutionStatusUnknown},
		{name: "string payload", payload: proto.String(`"observation-1"`), want: APIAutomationExecutionStatusUnknown},
		{name: "empty JSON string payload", payload: proto.String(`""`), want: APIAutomationExecutionStatusUnknown},
		{name: "number payload", payload: proto.String(`42`), want: APIAutomationExecutionStatusUnknown},
		{name: "boolean payload", payload: proto.String(`false`), want: APIAutomationExecutionStatusUnknown},
		{name: "explicit null payload", payload: proto.String(`null`), want: APIAutomationExecutionStatusUnknown},
		{name: "malformed payload", payload: proto.String(`{"alerts":`), badPayload: true, want: APIAutomationExecutionStatusUnknown},
		{name: "zero-length payload is unavailable", payload: proto.String(""), want: APIAutomationExecutionStatusUnknown},
		{name: "running", status: flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_RUNNING, want: APIAutomationExecutionStatusRunning},
		{name: "failed without Tasks", status: flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_FAILED, want: APIAutomationExecutionStatusFailed},
		{name: "unknown", status: flowv1.EventHandlingStatus(1234), want: APIAutomationExecutionStatusUnknown},
		{name: "missing captured rule", missing: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			handlingID := uuid.NewString()
			wire := &flowv1.EventHandling{Id: &flowv1.UUID{Id: handlingID}, EventType: "hardware.leak.detected", ResourceId: "source", ResourceType: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, HandlingStatus: tc.status, EventFirstObservedAt: timePtrToProto(tc.observedAt), EventSummary: "Internal event summary", AppliedPolicy: &flowv1.EventRulePolicy{}, HandledAt: timePtrToProto(&now)}
			wire.SourceName = tc.sourceName
			wire.SourceKey = tc.sourceKey
			wire.PayloadJson = tc.payload
			if tc.missing {
				wire.AppliedPolicy = nil
			}
			wantResource := tc.wantResourceType
			if wantResource == "" {
				wantResource = "Component"
			} else {
				wire.ResourceType = tc.resourceType
			}
			wire.AppliedRuleId = &flowv1.UUID{Id: uuid.NewString()}
			got := APIAutomationExecution{Trigger: APIAutomationTrigger{SourceName: "previous-source", SourceKey: "previous-key", Payload: json.RawMessage(`{"previous":true}`), RawPayload: proto.String("previous invalid JSON")}}
			err := got.FromProto(wire)
			if tc.missing {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)
			require.Equal(t, handlingID, got.ID)
			require.Equal(t, tc.want, got.Status)
			require.Equal(t, AutomationTriggerHardwareLeak, got.Trigger.Type)
			require.Equal(t, wantResource, got.Trigger.ResourceType)
			require.Equal(t, wire.GetResourceId(), got.Trigger.ResourceID)
			require.Equal(t, tc.sourceName, got.Trigger.SourceName)
			require.Equal(t, tc.sourceKey, got.Trigger.SourceKey)
			if tc.payload == nil || *tc.payload == "" || tc.badPayload {
				require.Nil(t, got.Trigger.Payload)
			} else {
				require.Equal(t, *tc.payload, string(got.Trigger.Payload))
			}
			if tc.badPayload {
				require.Equal(t, tc.payload, got.Trigger.RawPayload)
			} else {
				require.Nil(t, got.Trigger.RawPayload)
			}
			raw, err := json.Marshal(got)
			require.NoError(t, err)
			var value any
			require.NoError(t, json.Unmarshal(raw, &value))
			require.NoError(t, schema.Validate(value))
			require.NotNil(t, got.Tasks)
			require.Empty(t, got.Tasks)
			require.Equal(t, tc.observedAt, got.Trigger.FirstObservedAt)
			require.NotNil(t, got.AppliedRule.Actions)
		})
	}
}

func TestAPIAutomationAction_OpenAPISchema(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("automation-schema.json", document))
	schema, err := compiler.Compile("automation-schema.json#/components/schemas/AutomationAction")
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

func TestAutomationObjectExamples(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("automation-examples.json", document))
	schemas := document["components"].(map[string]any)["schemas"].(map[string]any)
	for _, name := range []string{
		"AutomationActionCondition", "PowerControl", "FirmwareControl", "TaskOperation",
		"AutomationSubmitTask", "AutomationSendAlert", "AutomationNoAction", "AutomationAction",
		"AutomationActionConditionResponse", "PowerControlResponse", "FirmwareControlResponse", "TaskOperationResponse",
		"AutomationSubmitTaskResponse", "AutomationSendAlertResponse", "AutomationNoActionResponse", "AutomationActionResponse",
		"AutomationRule", "AutomationRuleCreateRequest", "AutomationRuleUpdateRequest", "AutomationRuleUpdateProperties",
		"AutomationRuleBindingCreateRequest", "AutomationRuleBindingUpdateRequest", "AutomationRuleBindingDeleteRequest", "AutomationRuleBinding",
		"AutomationTrigger", "AutomationAppliedRule", "AutomationExecutionTask", "AutomationExecution",
	} {
		t.Run(name, func(t *testing.T) {
			definition := schemas[name].(map[string]any)
			example, exists := definition["example"]
			require.True(t, exists, "new object schemas require a realistic example")
			schema, err := compiler.Compile("automation-examples.json#/components/schemas/" + name)
			require.NoError(t, err)
			require.NoError(t, schema.Validate(example))
			raw, err := json.Marshal(example)
			require.NoError(t, err)

			switch name {
			case "AutomationRuleCreateRequest":
				var request APIAutomationRuleCreateRequest
				require.NoError(t, json.Unmarshal(raw, &request))
				require.NoError(t, request.Validate())
				require.NotNil(t, request.Enabled)
				require.False(t, *request.Enabled, "the staging example must create a disabled policy")
				require.Len(t, request.Actions, 1)
				require.NotNil(t, request.Actions[0].NoAction)
			case "AutomationExecution":
				// SDK decoding tolerates missing fields; the public response schema requires identity.
				var missingIdentity map[string]any
				require.NoError(t, json.Unmarshal(raw, &missingIdentity))
				delete(missingIdentity, "id")
				require.Error(t, schema.Validate(missingIdentity))
				observedAt := time.Date(2026, 10, 26, 15, 59, 0, 0, time.UTC)
				handledAt := observedAt.Add(time.Minute)
				// Extend the failed-without-Tasks fixture with the captured action
				// and curated failure diagnostic exposed by Flow.
				wire := &flowv1.EventHandling{
					Id:        &flowv1.UUID{Id: "b9a73216-8b7a-4c89-9e6d-391e3dd15012"},
					EventType: "hardware.leak.detected", EventFirstObservedAt: timePtrToProto(&observedAt),
					EventSummary: "Leak detected", ResourceId: "component-17", ResourceType: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT,
					SourceName: "nico_core_leakage", SourceKey: "machine/component-17/9a0452db-b71b-4444-960a-0c9a243c1ae4",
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
				var response APIAutomationExecution
				require.NoError(t, response.FromProto(wire))
				require.Empty(t, response.Tasks)
				converted, err := json.Marshal(response)
				require.NoError(t, err)
				require.JSONEq(t, string(raw), string(converted))
			}
		})
	}
}

func TestAPIAutomationBindingRevision_Validate(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	require.NoError(t, compiler.AddResource("binding-revision.json", document))
	schema, err := compiler.Compile("binding-revision.json#/components/schemas/AutomationBindingRevision")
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
			err := APIAutomationBindingRevision(test.value).Validate()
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

func TestAPIAutomationBindingRevision_ToProto(t *testing.T) {
	for _, test := range []struct {
		name  string
		value *APIAutomationBindingRevision
		want  *int64
	}{
		{name: "omitted"}, {name: "maximum", value: func() *APIAutomationBindingRevision {
			v := APIAutomationBindingRevision("9223372036854775807")
			return &v
		}(), want: proto.Int64(9223372036854775807)},
	} {
		t.Run(test.name, func(t *testing.T) { require.Equal(t, test.want, test.value.ToProto()) })
	}
}

func TestAutomationSelectorOpenAPISchemas(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	require.NoError(t, compiler.AddResource("automation-selectors.json", document))
	paths := document["paths"].(map[string]any)
	for _, test := range []struct{ path, operation, param string }{
		{path: "/v2/org/{org}/nico/task/automation/rule/rack/{rackId}", param: "rackId"},
		{path: "/v2/org/{org}/nico/task/automation/rule/binding", operation: "get", param: "rackId"},
		{path: "/v2/org/{org}/nico/task/automation/execution", operation: "get", param: "rackId"},
		{path: "/v2/org/{org}/nico/task/automation/execution", operation: "get", param: "sourceId"},
	} {
		t.Run(test.path+"/"+test.param, func(t *testing.T) {
			node := paths[test.path].(map[string]any)
			pointer := "automation-selectors.json#/paths/" + strings.NewReplacer("~", "~0", "/", "~1").Replace(test.path)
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

func testSiteAutomationRuleBindingCreateRequest_ToProto(t *testing.T) {
	for _, rackID := range []string{""} {
		t.Run("external Rack "+rackID, func(t *testing.T) {
			request := APIAutomationRuleBindingCreateRequest{ScopeType: "Site", SiteID: uuid.NewString(), Trigger: AutomationTriggerHardwareLeak, RuleID: uuid.NewString()}
			require.NoError(t, request.Validate())
			want := &flowv1.CreateEventRuleBindingRequest{RuleId: &flowv1.UUID{Id: request.RuleID}, EventType: automationTriggerFilter(&request.Trigger), Scope: AutomationScope(rackID)}
			require.True(t, proto.Equal(want, request.ToProto()))
		})
	}
}

func testRackAutomationRuleBindingCreateRequest_ToProto(t *testing.T) {
	for _, rackID := range []string{"rack-17", uuid.NewString()} {
		t.Run("external Rack "+rackID, func(t *testing.T) {
			request := APIAutomationRuleBindingCreateRequest{ScopeType: "Rack", SiteID: uuid.NewString(), Trigger: AutomationTriggerHardwareLeak, RuleID: uuid.NewString(), RackID: rackID}
			require.NoError(t, request.Validate())
			want := &flowv1.CreateEventRuleBindingRequest{RuleId: &flowv1.UUID{Id: request.RuleID}, EventType: automationTriggerFilter(&request.Trigger), Scope: AutomationScope(rackID)}
			require.True(t, proto.Equal(want, request.ToProto()))
		})
	}
}

func TestAPIAutomationRuleBindingCreateRequest_Validate(t *testing.T) {
	for _, tc := range []struct {
		name string
		run  func(*testing.T)
	}{{"Site", testSiteAutomationRuleBindingCreateRequest_Validate}, {"Rack", testRackAutomationRuleBindingCreateRequest_Validate}} {
		t.Run(tc.name, tc.run)
	}
}

func TestAPIAutomationRuleBindingCreateRequest_ToProto(t *testing.T) {
	for _, tc := range []struct {
		name string
		run  func(*testing.T)
	}{{"Site", testSiteAutomationRuleBindingCreateRequest_ToProto}, {"Rack", testRackAutomationRuleBindingCreateRequest_ToProto}} {
		t.Run(tc.name, tc.run)
	}
}

func TestAPIAutomationRuleBindingUpdateRequest_ToProto(t *testing.T) {
	for _, tc := range []struct {
		name string
		run  func(*testing.T)
	}{{"Site", testSiteAutomationRuleBindingUpdateRequest_ToProto}, {"Rack", testRackAutomationRuleBindingUpdateRequest_ToProto}} {
		t.Run(tc.name, tc.run)
	}
}

func TestAPIAutomationRuleBindingUpdateRequest_Validate(t *testing.T) {
	var document map[string]any
	require.NoError(t, yaml.Unmarshal(openapi.Spec, &document))
	compiler := jsonschema.NewCompiler()
	compiler.DefaultDraft(jsonschema.Draft2020)
	compiler.AssertFormat()
	require.NoError(t, compiler.AddResource("binding-update.json", document))
	schema, err := compiler.Compile("binding-update.json#/components/schemas/AutomationRuleBindingUpdateRequest")
	require.NoError(t, err)

	for _, test := range []struct {
		name     string
		revision string
		scope    string
		rackID   string
		bad      bool
	}{
		{name: "Site update", revision: `"7"`, scope: "Site"},
		{name: "Rack update", revision: `"7"`, scope: "Rack", rackID: "rack-17"},
		{name: "missing revision", scope: "Site", bad: true},
		{name: "null revision", revision: "null", scope: "Site", bad: true},
		{name: "empty revision", revision: `""`, scope: "Site", bad: true},
		{name: "zero revision", revision: `"0"`, scope: "Site", bad: true},
		{name: "missing Rack selector", revision: `"7"`, scope: "Rack", bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			body := map[string]any{"siteId": uuid.NewString(), "trigger": AutomationTriggerHardwareLeak, "ruleId": uuid.NewString(), "scopeType": test.scope, "rackId": test.rackID}
			if test.revision != "" {
				var revision any
				require.NoError(t, json.Unmarshal([]byte(test.revision), &revision))
				body["expectedRevision"] = revision
			}
			raw, err := json.Marshal(body)
			require.NoError(t, err)
			var request APIAutomationRuleBindingUpdateRequest
			require.NoError(t, json.Unmarshal(raw, &request))
			if test.bad {
				require.Error(t, request.Validate())
				require.Error(t, schema.Validate(body))
				return
			}
			require.NoError(t, request.Validate())
			require.NoError(t, schema.Validate(body))
		})
	}
}
