// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
)

func TestAutomationRule_UnmarshalJSON(t *testing.T) {
	for _, tc := range []struct {
		name          string
		spec          string
		ruleID        string
		noAction      *AutomationNoActionResponse
		condition     string
		wantCondition *AutomationActionConditionResponse
		alert         *AutomationSendAlertResponse
		target        AutomationTargetStrategyResponse
		conflict      AutomationConflictBehaviorResponse
		power         *PowerControlResponse
		firmware      *FirmwareControlResponse
	}{
		{name: "captured NUL text", spec: `"submitTask":null,"sendAlert":null,"noAction":{"reason":"A\u0000B"}`, noAction: &AutomationNoActionResponse{Reason: PtrString("A\x00B")}},
		{
			name:     "no action",
			spec:     `"submitTask":null,"sendAlert":null,"noAction":{"reason":""}`,
			noAction: &AutomationNoActionResponse{Reason: PtrString("")},
		},
		{
			name:   "power Task",
			spec:   `"submitTask":{"targetStrategy":"Source","onConflict":"Queue","description":"","operation":{"ruleId":"63f1c140-81c9-4711-8c3a-1664aaed2cd9","powerControl":{"operation":"ForcePowerOff","overrideReadinessCheck":false},"firmwareControl":null}},"sendAlert":null,"noAction":null`,
			ruleID: "63f1c140-81c9-4711-8c3a-1664aaed2cd9",
			target: "Source", conflict: "Queue",
			power: &PowerControlResponse{Operation: "ForcePowerOff", OverrideReadinessCheck: PtrBool(false)},
		},
		{
			name:   "firmware Task",
			spec:   `"submitTask":{"targetStrategy":"Rack","onConflict":"Reject","description":"","operation":{"ruleId":null,"powerControl":null,"firmwareControl":{"operation":"Upgrade","targetVersion":null,"startTime":null,"endTime":null,"subTargets":null,"overrideReadinessCheck":false,"overrideVersionCheck":false}}},"sendAlert":null,"noAction":null`,
			target: "Rack", conflict: "Reject",
			firmware: &FirmwareControlResponse{
				Operation:              "Upgrade",
				TargetVersion:          *NewNullableString(nil),
				StartTime:              *NewNullableTime(nil),
				EndTime:                *NewNullableTime(nil),
				OverrideReadinessCheck: PtrBool(false),
				OverrideVersionCheck:   PtrBool(false),
			},
		},
		{
			name:          "unknown Task enum values",
			condition:     `{"severities":["Unknown"],"componentTypes":["Unknown"]}`,
			wantCondition: &AutomationActionConditionResponse{Severities: []AutomationSeverityResponse{"Unknown"}, ComponentTypes: []AutomationComponentTypeResponse{"Unknown"}},
			spec:          `"submitTask":{"targetStrategy":"Unknown","onConflict":"Unknown","description":"","operation":{"ruleId":null,"powerControl":{"operation":"Unknown","overrideReadinessCheck":false},"firmwareControl":null}},"sendAlert":null,"noAction":null`,
			target:        "Unknown", conflict: "Unknown", power: &PowerControlResponse{Operation: "Unknown", OverrideReadinessCheck: PtrBool(false)},
		},
		{
			name:  "unknown alert severity",
			spec:  `"submitTask":null,"sendAlert":{"severity":"Unknown","message":"Observed condition"},"noAction":null`,
			alert: &AutomationSendAlertResponse{Severity: "Unknown", Message: PtrString("Observed condition")},
		},
		{
			name:   "unknown firmware operation",
			spec:   `"submitTask":{"targetStrategy":"Rack","onConflict":"Queue","description":"","operation":{"ruleId":null,"powerControl":null,"firmwareControl":{"operation":"Unknown","targetVersion":null,"startTime":null,"endTime":null,"subTargets":null,"overrideReadinessCheck":false,"overrideVersionCheck":true}}},"sendAlert":null,"noAction":null`,
			target: "Rack", conflict: "Queue",
			firmware: &FirmwareControlResponse{Operation: "Unknown", TargetVersion: *NewNullableString(nil), StartTime: *NewNullableTime(nil), EndTime: *NewNullableTime(nil), OverrideReadinessCheck: PtrBool(false), OverrideVersionCheck: PtrBool(true)},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			condition := tc.condition
			if condition == "" {
				condition = "null"
			}
			input := `{"id":"550e8400-e29b-41d4-a716-446655440000","name":"Example","description":"","trigger":"HardwareLeak","enabled":true,"readOnly":false,"actions":[{"name":"handle","condition":` + condition + `,` + tc.spec + `}],"created":null,"updated":null}`
			var policy AutomationRule
			err := json.Unmarshal([]byte(input), &policy)
			require.NoError(t, err)
			raw, err := json.Marshal(policy)
			require.NoError(t, err)
			var roundtrip AutomationRule
			err = json.Unmarshal(raw, &roundtrip)
			require.NoError(t, err)
			require.Len(t, roundtrip.Actions, 1)
			action := roundtrip.Actions[0]
			require.Equal(t, "handle", action.Name)
			require.Equal(t, tc.wantCondition, action.Condition.Get())
			require.Equal(t, tc.alert, action.SendAlert.Get())
			require.Equal(t, tc.noAction, action.NoAction.Get())
			if tc.noAction != nil || tc.alert != nil {
				require.Nil(t, action.SubmitTask.Get())
				return
			}
			submit := action.SubmitTask.Get()
			require.NotNil(t, submit)
			require.Equal(t, tc.target, submit.TargetStrategy)
			require.Equal(t, tc.conflict, submit.OnConflict)
			require.Equal(t, PtrString(""), submit.Description)
			operation := submit.GetOperation()
			require.Equal(t, tc.ruleID, operation.GetRuleId())
			require.Equal(t, tc.power, operation.PowerControl.Get())
			require.Equal(t, tc.firmware, operation.FirmwareControl.Get())
		})
	}
}

func TestAutomationExecution_UnmarshalJSON(t *testing.T) {
	const handlingID = "b9a73216-8b7a-4c89-9e6d-391e3dd15012"
	malformedPayload := "{\"alerts\":\n\"unfinished\\"
	for _, tc := range []struct {
		name            string
		unknown         bool
		unknownResource bool
		payload         string
		rawPayload      *string
	}{
		{name: "preserves opaque execution identity"},
		{name: "embedded object payload", payload: `{"alerts":[]}`},
		{name: "embedded array payload", payload: `[{"id":"alert-1"}]`},
		{name: "string payload", payload: `"observation-1"`},
		{name: "empty JSON string payload", payload: `""`},
		{name: "number payload", payload: `42`},
		{name: "boolean payload", payload: `false`},
		{name: "malformed payload text", rawPayload: &malformedPayload},
		{name: "unknown resource kind", unknownResource: true},
		{name: "unknown captured condition enums", unknown: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			input := `{"id":"b9a73216-8b7a-4c89-9e6d-391e3dd15012","trigger":{"type":"HardwareLeak","firstObservedAt":null,"sourceName":"collector","sourceKey":"observation-1","resourceId":"component-17","resourceType":"Component","payload":null,"rawPayload":null},"appliedRule":{"id":"c3e4990d-b63f-42f3-93ec-a778c4975044","actions":[{"name":"record","condition":null,"submitTask":null,"sendAlert":null,"noAction":{"reason":"Observe only"}}]},"reason":null,"message":"No action was requested.","status":"NoAction","tasks":[],"handledAt":"2026-10-26T16:00:00Z"}`
			if tc.unknown {
				input = strings.Replace(input, `"condition":null`, `"condition":{"severities":["Unknown"],"componentTypes":["Unknown"]}`, 1)
			}
			if tc.unknownResource {
				input = strings.Replace(input, `"resourceType":"Component"`, `"resourceType":"Unknown"`, 1)
			}
			if tc.payload != "" {
				input = strings.Replace(input, `"payload":null`, `"payload":`+tc.payload, 1)
			}
			if tc.rawPayload != nil {
				raw, err := json.Marshal(*tc.rawPayload)
				require.NoError(t, err)
				input = strings.Replace(input, `"rawPayload":null`, `"rawPayload":`+string(raw), 1)
			}
			var handling AutomationExecution
			err := json.Unmarshal([]byte(input), &handling)
			require.NoError(t, err)
			require.Equal(t, handlingID, handling.GetId())
			require.Equal(t, "collector", handling.GetTrigger().SourceName)
			require.Equal(t, "observation-1", handling.GetTrigger().SourceKey)
			if tc.unknownResource {
				require.Equal(t, AUTOMATIONRESOURCEKINDRESPONSE_UNKNOWN, handling.GetTrigger().ResourceType)
			}
			require.Equal(t, AUTOMATIONEXECUTIONSTATUS_NO_ACTION, handling.GetStatus())
			raw, err := json.Marshal(handling)
			require.NoError(t, err)
			require.JSONEq(t, input, string(raw))
		})
	}
}

func TestAutomationRuleBinding_UnmarshalJSON(t *testing.T) {
	const revision = "9223372036854775807"
	input := `{"trigger":"HardwareLeak","ruleId":"63f1c140-81c9-4711-8c3a-1664aaed2cd9","scopeType":"Site","rackId":null,"revision":"9223372036854775807"}`
	var binding AutomationRuleBinding
	require.NoError(t, json.Unmarshal([]byte(input), &binding))
	require.Equal(t, revision, binding.GetRevision())
	raw, err := json.Marshal(binding)
	require.NoError(t, err)
	require.JSONEq(t, input, string(raw))
}

func TestAutomationRuleCreateRequest_UnmarshalJSON(t *testing.T) {
	for _, test := range []struct {
		name          string
		action        string
		unknownTarget bool
	}{
		{name: "supported action", action: `{"name":"record","noAction":{}}`},
		{name: "unknown target preserved but invalid for writes", action: `{"name":"shutdown","submitTask":{"targetStrategy":"Unknown","onConflict":"Queue","operation":{"powerControl":{"operation":"ForcePowerOff"}}}}`, unknownTarget: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			input := `{"siteId":"550e8400-e29b-41d4-a716-446655440000","name":"Example","trigger":"HardwareLeak","actions":[` + test.action + `]}`
			var request AutomationRuleCreateRequest
			err := json.Unmarshal([]byte(input), &request)
			// SDK JSON decoding is tolerant; the API validates submitted requests.
			require.NoError(t, err)
			if test.unknownTarget {
				target := request.GetActions()[0].GetSubmitTask().TargetStrategy
				require.Equal(t, AutomationTargetStrategy("Unknown"), target)
				require.False(t, target.IsValid())
				_, err := NewAutomationTargetStrategyFromValue(string(target))
				require.Error(t, err)
			}
		})
	}
}

func TestAutomationRuleUpdateRequest_MarshalJSON(t *testing.T) {
	for _, tc := range []struct {
		name string
		set  func(*AutomationRuleUpdateRequest)
		want string
	}{
		{name: "explicit false", set: func(r *AutomationRuleUpdateRequest) { r.SetEnabled(false) }, want: `{"siteId":"550e8400-e29b-41d4-a716-446655440000","enabled":false}`},
		{name: "clear description", set: func(r *AutomationRuleUpdateRequest) {
			properties := NewAutomationRuleUpdateProperties()
			require.False(t, properties.HasDescription())
			properties.SetDescription("")
			r.SetProperties(*properties)
		}, want: `{"siteId":"550e8400-e29b-41d4-a716-446655440000","properties":{"description":""}}`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			request := NewAutomationRuleUpdateRequest("550e8400-e29b-41d4-a716-446655440000")
			tc.set(request)
			raw, err := json.Marshal(request)
			require.NoError(t, err)
			require.JSONEq(t, tc.want, string(raw))
			if request.HasProperties() {
				var decoded AutomationRuleUpdateRequest
				require.NoError(t, json.Unmarshal(raw, &decoded))
				properties := decoded.GetProperties()
				require.True(t, properties.HasDescription())
				require.Empty(t, properties.GetDescription())
			}
		})
	}
}

func TestAutomationAPIService_GetAllAutomationExecution(t *testing.T) {
	for _, tc := range []struct {
		name    string
		partial bool
	}{
		{name: "default strict mode"},
		{name: "explicit partial mode", partial: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				require.Equal(t, "550e8400-e29b-41d4-a716-446655440000", r.URL.Query().Get("siteId"))
				w.Header().Set("Content-Type", "application/json")
				w.Header().Set("X-Pagination", `{"pageNumber":1,"pageSize":20,"total":2}`)
				body := `[{"id":"550e8400-e29b-41d4-a716-446655440000","status":"Failed"},{"id":"63f1c140-81c9-4711-8c3a-1664aaed2cd9","status":"Failed"}]`
				if tc.partial {
					require.Equal(t, "true", r.URL.Query().Get("allowPartial"))
					w.Header().Set("X-Skipped-Count", "1")
					body = `[{"id":"550e8400-e29b-41d4-a716-446655440000","status":"Failed"}]`
				} else {
					require.Equal(t, "false", r.URL.Query().Get("allowPartial"))
				}
				_, err := w.Write([]byte(body))
				require.NoError(t, err)
			}))
			t.Cleanup(server.Close)

			config := NewConfiguration()
			config.Servers = ServerConfigurations{{URL: server.URL}}
			config.HTTPClient = server.Client()
			request := NewAPIClient(config).AutomationAPI.GetAllAutomationExecution(context.Background(), "test-org").SiteId("550e8400-e29b-41d4-a716-446655440000")
			if tc.partial {
				request = request.AllowPartial(true)
			}
			rows, response, err := request.Execute()
			require.NoError(t, err)
			if tc.partial {
				require.Len(t, rows, 1)
				require.Equal(t, "1", response.Header.Get("X-Skipped-Count"))
			} else {
				require.Len(t, rows, 2)
				require.Empty(t, response.Header.Get("X-Skipped-Count"))
			}
			require.Equal(t, "Failed", string(rows[0].Status))
			page, err := GetPaginationResponse(context.Background(), response)
			require.NoError(t, err)
			require.Equal(t, 2, page.Total)
		})
	}
}

func TestAutomationAPIService_CreateAutomationRuleBinding(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		require.Equal(t, http.MethodPost, r.Method)
		require.Equal(t, "/v2/org/test-org/nico/task/automation/rule/binding", r.URL.Path)
		var body json.RawMessage
		require.NoError(t, json.NewDecoder(r.Body).Decode(&body))
		require.JSONEq(t, `{"siteId":"550e8400-e29b-41d4-a716-446655440000","trigger":"HardwareLeak","ruleId":"63f1c140-81c9-4711-8c3a-1664aaed2cd9","scopeType":"Site"}`, string(body))
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusCreated)
		_, err := w.Write([]byte(`{"trigger":"HardwareLeak","ruleId":"63f1c140-81c9-4711-8c3a-1664aaed2cd9","scopeType":"Site","rackId":null,"revision":"9223372036854775807"}`))
		require.NoError(t, err)
	}))
	t.Cleanup(server.Close)

	config := NewConfiguration()
	config.Servers = ServerConfigurations{{URL: server.URL}}
	config.HTTPClient = server.Client()
	body := NewAutomationRuleBindingCreateRequest("550e8400-e29b-41d4-a716-446655440000", AUTOMATIONTRIGGERTYPE_HARDWARE_LEAK, "63f1c140-81c9-4711-8c3a-1664aaed2cd9", "Site")
	binding, response, err := NewAPIClient(config).AutomationAPI.CreateAutomationRuleBinding(context.Background(), "test-org").AutomationRuleBindingCreateRequest(*body).Execute()
	require.NoError(t, err)
	require.Equal(t, http.StatusCreated, response.StatusCode)
	require.Equal(t, "9223372036854775807", binding.GetRevision())
}

func TestAutomationAPIService_UpdateAutomationRuleBinding(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		require.Equal(t, http.MethodPatch, r.Method)
		require.Equal(t, "/v2/org/test-org/nico/task/automation/rule/binding", r.URL.Path)
		var body json.RawMessage
		require.NoError(t, json.NewDecoder(r.Body).Decode(&body))
		require.JSONEq(t, `{"expectedRevision":"9223372036854775807","siteId":"550e8400-e29b-41d4-a716-446655440000","trigger":"HardwareLeak","ruleId":"63f1c140-81c9-4711-8c3a-1664aaed2cd9","scopeType":"Site"}`, string(body))
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusOK)
		_, err := w.Write([]byte(`{"trigger":"HardwareLeak","ruleId":"63f1c140-81c9-4711-8c3a-1664aaed2cd9","scopeType":"Site","rackId":null,"revision":"9223372036854775807"}`))
		require.NoError(t, err)
	}))
	t.Cleanup(server.Close)

	config := NewConfiguration()
	config.Servers = ServerConfigurations{{URL: server.URL}}
	config.HTTPClient = server.Client()
	body := NewAutomationRuleBindingUpdateRequest("550e8400-e29b-41d4-a716-446655440000", AUTOMATIONTRIGGERTYPE_HARDWARE_LEAK, "Site", "9223372036854775807", "63f1c140-81c9-4711-8c3a-1664aaed2cd9")
	binding, response, err := NewAPIClient(config).AutomationAPI.UpdateAutomationRuleBinding(context.Background(), "test-org").AutomationRuleBindingUpdateRequest(*body).Execute()
	require.NoError(t, err)
	require.Equal(t, http.StatusOK, response.StatusCode)
	require.Equal(t, "9223372036854775807", binding.GetRevision())
}
