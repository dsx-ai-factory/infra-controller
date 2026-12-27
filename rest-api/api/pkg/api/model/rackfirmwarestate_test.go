// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
	"github.com/NVIDIA/infra-controller/rest-api/sdk/standard"
)

// TestAPIRackFirmwareState_FromProto protects rack composition and its schema/SDK
// boundary. Tray tests own the leaf conversions; Flow owns coverage and membership.
func TestAPIRackFirmwareState_FromProto(t *testing.T) {
	const rackID = "rack-01"
	const privateRackID = "11111111-1111-4111-8111-111111111111"
	const privateComputeID = "22222222-2222-4222-8222-222222222222"
	const privateSwitchID = "33333333-3333-4333-8333-333333333333"
	const privateRemovedID = "44444444-4444-4444-8444-444444444444"
	const taskID = "ffffffff-1111-4111-8111-111111111111"
	const queuedTaskID = "aaaaaaaa-3333-4333-8333-333333333333"
	const removedTaskID = "bbbbbbbb-2222-4222-8222-222222222222"
	actualObserved := time.Date(2026, time.December, 3, 18, 0, 2, 0, time.UTC)
	desiredObserved := actualObserved.Add(time.Second)

	// Three reporting members, an unlinked shelf and an unsupported ToR remain
	// visible. Received inventory with a failed entry still counts as reporting.
	rack := &flowv1.RackFirmwareDetails{
		RackId: &flowv1.UUID{Id: privateRackID}, RackExternalId: rackID,
		Actual:  &flowv1.RackFirmwareCoverage{Total: 5, Reporting: 3, Unavailable: 1, Unsupported: 1},
		Desired: &flowv1.RackFirmwareCoverage{Total: 5, Reporting: 1, Unavailable: 3, Unsupported: 1},
		Operations: &flowv1.RackFirmwareOperations{Tasks: &flowv1.FirmwareTaskDetailsList{Entries: []*flowv1.FirmwareTaskDetails{
			{
				Id: &flowv1.UUID{Id: taskID}, RackId: &flowv1.UUID{Id: privateRackID},
				CreatedAt: timestamppb.New(actualObserved.Add(-3 * time.Minute)),
				Status:    flowv1.TaskStatus_TASK_STATUS_RUNNING, Operation: flowv1.FirmwareControlOperation_FIRMWARE_CONTROL_OPERATION_UPGRADE,
				Targets: &flowv1.ComponentsByType{Groups: []*flowv1.ComponentsForType{
					{Type: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, ComponentIds: []*flowv1.UUID{{Id: privateComputeID}}},
					{Type: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH, ComponentIds: []*flowv1.UUID{{Id: privateSwitchID}}},
				}},
				ExternalTargets: &flowv1.FirmwareTaskExternalTargets{RackId: rackID, Targets: []*flowv1.ExternalRef{
					{Type: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, Id: "compute-01"},
					{Type: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH, Id: "switch-01"},
				}},
			},
			// Root creation order differs from UUID order; this later task selected only compute.
			{Id: &flowv1.UUID{Id: queuedTaskID}, Status: flowv1.TaskStatus_TASK_STATUS_PENDING,
				CreatedAt: timestamppb.New(actualObserved.Add(-2 * time.Minute)),
				Targets: &flowv1.ComponentsByType{Groups: []*flowv1.ComponentsForType{
					{Type: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, ComponentIds: []*flowv1.UUID{{Id: privateComputeID}}},
				}},
				ExternalTargets: &flowv1.FirmwareTaskExternalTargets{RackId: rackID, Targets: []*flowv1.ExternalRef{{Type: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, Id: "compute-01"}}}},
			// Retained inventory still resolves this removed member, although no current member references it.
			{Id: &flowv1.UUID{Id: removedTaskID}, Status: flowv1.TaskStatus_TASK_STATUS_PENDING,
				CreatedAt: timestamppb.New(actualObserved.Add(-time.Minute)),
				Targets: &flowv1.ComponentsByType{Groups: []*flowv1.ComponentsForType{
					{Type: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH, ComponentIds: []*flowv1.UUID{{Id: privateRemovedID}}},
				}},
				ExternalTargets: &flowv1.FirmwareTaskExternalTargets{RackId: rackID, Targets: []*flowv1.ExternalRef{{Type: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH, Id: "removed-switch"}}}},
		}}},
		Components: []*flowv1.RackComponentFirmwareDetails{
			{
				InternalComponentId: &flowv1.UUID{Id: privateComputeID}, ComponentId: cutil.GetPtr("compute-01"), ComponentType: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE,
				Actual: testFirmwareActual(&corev1.ComponentFirmwareInstalled{ObservedAt: timestamppb.New(actualObserved), Result: &corev1.ComponentFirmwareInstalled_Inventory{Inventory: &corev1.ComponentFirmwareInventory{Entries: []*corev1.ComponentFirmwareInventoryEntry{{
					InventoryId: cutil.GetPtr("BMC"), Result: &corev1.ComponentFirmwareInventoryEntry_Component{Component: &corev1.ComponentFirmwareInstalledComponent{Version: cutil.GetPtr("24.09")}},
				}}}}}),
				// Expectations are collected separately, so they must keep their own timestamp.
				Desired: testFirmwareDesired(&corev1.ComponentFirmwareExpected{ObservedAt: timestamppb.New(desiredObserved), Result: &corev1.ComponentFirmwareExpected_Comparisons{Comparisons: &corev1.ComponentFirmwareComparisons{Entries: []*corev1.ComponentFirmwareComparison{{
					Component: cutil.GetPtr("BMC"), ProposedVersion: cutil.GetPtr("24.10"), Status: corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_MISMATCHED,
				}}}}}),
				Operations: &flowv1.RackComponentFirmwareOperations{
					Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Value{Value: &corev1.ComponentFirmwareActions{
						Stored:  &corev1.ComponentStoredFirmwareActions{Current: []*corev1.ComponentCurrentFirmwareWork{{JobId: cutil.GetPtr("current-job")}}},
						Backend: &corev1.ComponentFirmwareBackendWork{},
					}}},
					Tasks: &flowv1.FirmwareTaskReferenceList{Ids: []*flowv1.UUID{{Id: taskID}, {Id: queuedTaskID}}},
				},
			},
			{
				InternalComponentId: &flowv1.UUID{Id: privateSwitchID}, ComponentId: cutil.GetPtr("switch-01"), ComponentType: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH,
				Actual: testFirmwareActual(&corev1.ComponentFirmwareInstalled{Result: &corev1.ComponentFirmwareInstalled_Inventory{Inventory: &corev1.ComponentFirmwareInventory{Entries: []*corev1.ComponentFirmwareInventoryEntry{{
					InventoryId: cutil.GetPtr("CPLD"), Result: &corev1.ComponentFirmwareInventoryEntry_Error{Error: &corev1.ComponentFirmwareError{Code: corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_READ_FAILED}},
				}}}}}),
				Desired: &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_READ_FAILED}},
				Operations: &flowv1.RackComponentFirmwareOperations{
					Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_READ_FAILED}},
					Tasks:   &flowv1.FirmwareTaskReferenceList{Ids: []*flowv1.UUID{{Id: taskID}}},
				},
			},
			{
				// Inventory order within a type is not external-ID order; REST must preserve it.
				ComponentId: cutil.GetPtr("switch-00"), ComponentType: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH,
				Actual:  testFirmwareActual(&corev1.ComponentFirmwareInstalled{Result: &corev1.ComponentFirmwareInstalled_Inventory{Inventory: &corev1.ComponentFirmwareInventory{}}}),
				Desired: &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_READ_FAILED}},
				Operations: &flowv1.RackComponentFirmwareOperations{
					Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Value{Value: &corev1.ComponentFirmwareActions{
						Stored: &corev1.ComponentStoredFirmwareActions{}, Backend: &corev1.ComponentFirmwareBackendWork{},
					}}},
					Tasks: &flowv1.FirmwareTaskReferenceList{},
				},
			},
			{
				ComponentType: flowv1.ComponentType_COMPONENT_TYPE_POWERSHELF,
				Actual:        &flowv1.FirmwareActualDetails{Result: &flowv1.FirmwareActualDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED}},
				Desired:       &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED}},
				Operations: &flowv1.RackComponentFirmwareOperations{
					Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED}},
					Tasks:   &flowv1.FirmwareTaskReferenceList{},
				},
			},
			{
				ComponentId: cutil.GetPtr("tor-01"), ComponentType: flowv1.ComponentType_COMPONENT_TYPE_TORSWITCH,
				Actual:  &flowv1.FirmwareActualDetails{Result: &flowv1.FirmwareActualDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_UNSUPPORTED}},
				Desired: &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_UNSUPPORTED}},
				Operations: &flowv1.RackComponentFirmwareOperations{
					Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_UNSUPPORTED}},
					Tasks:   &flowv1.FirmwareTaskReferenceList{},
				},
			},
		},
	}
	// An unavailable task list must not retain stale task IDs or discard healthy actions.
	failedTasks := proto.Clone(rack).(*flowv1.RackFirmwareDetails)
	failedTasks.Operations.Tasks = &flowv1.FirmwareTaskDetailsList{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_LIMIT_EXCEEDED.Enum()}
	for _, member := range failedTasks.Components {
		member.Operations.Tasks = &flowv1.FirmwareTaskReferenceList{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_LIMIT_EXCEEDED.Enum()}
	}

	cases := []struct {
		name  string
		input *flowv1.RackFirmwareDetails
		check func(*testing.T, APIRackFirmwareState)
	}{
		{
			name: "heterogeneous rack", input: rack,
			check: func(t *testing.T, got APIRackFirmwareState) {
				assert.Equal(t, cutil.GetPtr(rackID), got.ID)
				assert.Equal(t, APIRackFirmwareCoverage{Total: 5, Reporting: 3, Unavailable: 1, Unsupported: 1}, got.Actual)
				assert.Equal(t, APIRackFirmwareCoverage{Total: 5, Reporting: 1, Unavailable: 3, Unsupported: 1}, got.Desired)
				require.Len(t, got.Components, 5)
				assert.Equal(t, []APIRackComponentType{"Compute", "NVSwitch", "NVSwitch", "PowerShelf", "TORSwitch"}, []APIRackComponentType{got.Components[0].Type, got.Components[1].Type, got.Components[2].Type, got.Components[3].Type, got.Components[4].Type})
				assert.Equal(t, []*string{cutil.GetPtr("compute-01"), cutil.GetPtr("switch-01"), cutil.GetPtr("switch-00"), nil, cutil.GetPtr("tor-01")}, []*string{got.Components[0].ID, got.Components[1].ID, got.Components[2].ID, got.Components[3].ID, got.Components[4].ID})
				assert.Equal(t, &actualObserved, got.Components[0].Actual.Observed)
				assert.Equal(t, &desiredObserved, got.Components[0].Desired.Observed)
				require.Len(t, got.Components[0].Actual.Entries, 1)
				require.NotNil(t, got.Components[0].Actual.Entries[0].Component)
				assert.Equal(t, cutil.GetPtr("24.09"), got.Components[0].Actual.Entries[0].Component.Version)
				require.Len(t, got.Components[0].Desired.Comparisons, 1)
				assert.Equal(t, cutil.GetPtr("24.10"), got.Components[0].Desired.Comparisons[0].ProposedVersion)
				require.Len(t, got.Components[0].Operations.Actions, 1)
				assert.Equal(t, APIFirmwareActionKind("Current"), got.Components[0].Operations.Actions[0].Kind)
				require.NotNil(t, got.Components[0].Operations.Actions[0].Current)
				assert.Equal(t, cutil.GetPtr("current-job"), got.Components[0].Operations.Actions[0].Current.JobID)
				require.Len(t, got.Components[1].Actual.Entries, 1)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("ReadFailed"), got.Components[1].Actual.Entries[0].Error)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("ReadFailed"), got.Components[1].Desired.Error)
				assert.Equal(t, []APIFirmwareAction{}, got.Components[1].Operations.Actions)
				assert.Equal(t, &APIFirmwareActionReadErrors{Read: cutil.GetPtr[APIFirmwareReadError]("ReadFailed")}, got.Components[1].Operations.ActionsError)
				assert.Equal(t, []APIFirmwareAction{}, got.Components[2].Operations.Actions)
				assert.Nil(t, got.Components[2].Operations.ActionsError)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("NotLinked"), got.Components[3].Actual.Error)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("Unsupported"), got.Components[4].Actual.Error)
				require.Len(t, got.Operations.Tasks, 3)
				assert.Equal(t, []string{taskID, queuedTaskID, removedTaskID}, []string{got.Operations.Tasks[0].ID, got.Operations.Tasks[1].ID, got.Operations.Tasks[2].ID})
				assert.Equal(t, APITaskStatus("Running"), got.Operations.Tasks[0].Status)
				assert.Equal(t, []APITaskTargetGroup{{Type: "Compute", ComponentIDs: []string{"compute-01"}}, {Type: "NVSwitch", ComponentIDs: []string{"switch-01"}}}, got.Operations.Tasks[0].Targets)
				assert.Equal(t, []APITaskTargetGroup{{Type: "Compute", ComponentIDs: []string{"compute-01"}}}, got.Operations.Tasks[1].Targets)
				assert.Equal(t, []APITaskTargetGroup{{Type: "NVSwitch", ComponentIDs: []string{"removed-switch"}}}, got.Operations.Tasks[2].Targets)
				for _, task := range got.Operations.Tasks {
					assert.Equal(t, cutil.GetPtr(rackID), task.RackID)
					assert.Nil(t, task.TargetsError)
				}
				assert.Nil(t, got.Operations.TasksError)
				assert.Equal(t, []APIFirmwareTaskReference{{ID: taskID}, {ID: queuedTaskID}}, got.Components[0].Operations.Tasks)
				assert.Equal(t, []APIFirmwareTaskReference{{ID: taskID}}, got.Components[1].Operations.Tasks)
				for _, member := range got.Components {
					assert.Nil(t, member.Operations.TasksError)
				}
				for _, member := range got.Components[2:] {
					assert.Equal(t, []APIFirmwareTaskReference{}, member.Operations.Tasks)
				}
			},
		},
		{
			name: "task list unavailable", input: failedTasks,
			check: func(t *testing.T, got APIRackFirmwareState) {
				assert.Equal(t, []APIFirmwareTask{}, got.Operations.Tasks)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("LimitExceeded"), got.Operations.TasksError)
				require.Len(t, got.Components, 5)
				require.Len(t, got.Components[0].Operations.Actions, 1)
				for _, member := range got.Components {
					assert.Equal(t, []APIFirmwareTaskReference{}, member.Operations.Tasks)
					assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("LimitExceeded"), member.Operations.TasksError)
				}
			},
		},
		{
			// Empty inventory is distinct from absent service data.
			name: "empty rack", input: &flowv1.RackFirmwareDetails{RackExternalId: rackID, Actual: &flowv1.RackFirmwareCoverage{}, Desired: &flowv1.RackFirmwareCoverage{}, Operations: &flowv1.RackFirmwareOperations{Tasks: &flowv1.FirmwareTaskDetailsList{}}},
			check: func(t *testing.T, got APIRackFirmwareState) {
				assert.Equal(t, APIRackFirmwareCoverage{}, got.Actual)
				assert.Equal(t, APIRackFirmwareCoverage{}, got.Desired)
				assert.Equal(t, []APIRackComponentFirmwareState{}, got.Components)
				assert.Equal(t, []APIFirmwareTask{}, got.Operations.Tasks)
				assert.Nil(t, got.Operations.TasksError)
			},
		},
		{
			// Missing member sections must not turn an unavailable read into an empty success.
			name: "missing member sections", input: &flowv1.RackFirmwareDetails{Components: []*flowv1.RackComponentFirmwareDetails{
				nil,
				{ComponentId: cutil.GetPtr("known-switch"), ComponentType: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH},
				{ComponentId: cutil.GetPtr("future-kind"), ComponentType: flowv1.ComponentType(99)},
			}},
			check: func(t *testing.T, got APIRackFirmwareState) {
				require.Len(t, got.Components, 3)
				// A future kind displays as Unknown but keeps its service position after known types.
				assert.Equal(t, []APIRackComponentType{"Unknown", "NVSwitch", "Unknown"}, []APIRackComponentType{got.Components[0].Type, got.Components[1].Type, got.Components[2].Type})
				assert.Equal(t, []*string{nil, cutil.GetPtr("known-switch"), cutil.GetPtr("future-kind")}, []*string{got.Components[0].ID, got.Components[1].ID, got.Components[2].ID})
				// All members retain unavailable sections instead of reporting empty successful reads.
				for _, member := range got.Components {
					assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("Unsupported"), member.Actual.Error)
					assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("Unsupported"), member.Desired.Error)
					assert.Equal(t, []APIFirmwareAction{}, member.Operations.Actions)
					assert.Equal(t, &APIFirmwareActionReadErrors{Read: cutil.GetPtr[APIFirmwareReadError]("Unsupported")}, member.Operations.ActionsError)
					assert.Equal(t, []APIFirmwareTaskReference{}, member.Operations.Tasks)
					assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("Unsupported"), member.Operations.TasksError)
				}
			},
		},
		{
			// Reusing a destination with no new data must not keep old identities or work.
			name: "missing data",
			check: func(t *testing.T, got APIRackFirmwareState) {
				assert.Nil(t, got.ID)
				assert.Equal(t, APIRackFirmwareCoverage{}, got.Actual)
				assert.Equal(t, APIRackFirmwareCoverage{}, got.Desired)
				assert.Equal(t, []APIRackComponentFirmwareState{}, got.Components)
				assert.Equal(t, []APIFirmwareTask{}, got.Operations.Tasks)
				assert.Equal(t, cutil.GetPtr[APIFirmwareReadError]("Unsupported"), got.Operations.TasksError)
			},
		},
	}
	schema := testComponentSchema(t, "RackFirmwareState")
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var got APIRackFirmwareState
			got.FromProto(rack)

			got.FromProto(tc.input)

			tc.check(t, got)
			encoded := assertFirmwareSchemaAndSDK[standard.RackFirmwareState](t, schema, got)
			for _, id := range []string{privateRackID, privateComputeID, privateSwitchID, privateRemovedID} {
				assert.NotContains(t, string(encoded), id, "inventory UUIDs are not public component identities")
			}
			var payload map[string]any
			require.NoError(t, json.Unmarshal(encoded, &payload))
			assert.Contains(t, payload, "components")
			assert.NotContains(t, payload, "trays")
			operations, ok := payload["operations"].(map[string]any)
			require.True(t, ok)
			assert.NotContains(t, operations, "actions")
			assert.NotContains(t, operations, "actionsError")
		})
	}
}

// TestRackAPIService_GetRackFirmwareState exercises SDK transport from the API
// suite so requests preserve the selector and callers can inspect returned API errors.
func TestRackAPIService_GetRackFirmwareState(t *testing.T) {
	const rackID = "Rack/A%2F+"
	const siteID = "550e8400-e29b-41d4-a716-446655440000"
	var details APIRackFirmwareState
	details.FromProto(&flowv1.RackFirmwareDetails{RackExternalId: rackID,
		Operations: &flowv1.RackFirmwareOperations{Tasks: &flowv1.FirmwareTaskDetailsList{}},
		Components: []*flowv1.RackComponentFirmwareDetails{{ComponentType: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH}},
	})
	encoded, err := json.Marshal(details)
	require.NoError(t, err)
	for _, tc := range []struct {
		name   string
		siteID string
		status int
	}{
		// The SDK must escape one opaque path segment and decode the composed rack response.
		{name: "escaped selector", siteID: siteID, status: http.StatusOK},
		// Required site selection must fail locally, before any HTTP request.
		{name: "missing site selector", status: http.StatusOK},
		// Rack overflow returns the public error model rather than an untyped response body.
		{name: "typed size error", siteID: siteID, status: http.StatusTooManyRequests},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				assert.Equal(t, http.MethodGet, r.Method)
				assert.Equal(t, "/v2/org/test-org/nico/rack/Rack/A%2F+/firmware", r.URL.Path)
				assert.Equal(t, "/v2/org/test-org/nico/rack/Rack%2FA%252F+/firmware", r.URL.EscapedPath())
				assert.Equal(t, "siteId="+siteID, r.URL.RawQuery)
				assert.Equal(t, "Bearer test-token", r.Header.Get("Authorization"))
				body, readErr := io.ReadAll(r.Body)
				assert.NoError(t, readErr)
				assert.Empty(t, body)
				w.Header().Set("Content-Type", "application/json")
				w.WriteHeader(tc.status)
				payload := encoded
				if tc.status == http.StatusTooManyRequests {
					payload = []byte(`{"source":"nico","message":"rack firmware details exceed the response size limit","data":null}`)
				}
				_, writeErr := w.Write(payload)
				assert.NoError(t, writeErr)
			}))
			t.Cleanup(server.Close)
			config := standard.NewConfiguration()
			config.Servers = standard.ServerConfigurations{{URL: server.URL}}
			ctx := context.WithValue(t.Context(), standard.ContextAccessToken, "test-token")
			request := standard.NewAPIClient(config).RackAPI.GetRackFirmwareState(ctx, "test-org", rackID)
			if tc.siteID != "" {
				request = request.SiteId(tc.siteID)
			}

			decoded, response, requestErr := request.Execute()

			if tc.siteID == "" {
				require.ErrorContains(t, requestErr, "siteId is required")
				assert.Nil(t, response)
				assert.Zero(t, calls.Load())
				return
			}
			require.NotNil(t, response)
			t.Cleanup(func() { _ = response.Body.Close() })
			assert.Equal(t, tc.status, response.StatusCode)
			assert.EqualValues(t, 1, calls.Load())
			if tc.status == http.StatusTooManyRequests {
				var apiErr *standard.GenericOpenAPIError
				require.ErrorAs(t, requestErr, &apiErr)
				payload, ok := apiErr.Model().(standard.NICoAPIError)
				require.True(t, ok)
				assert.Equal(t, "nico", payload.Source)
				assert.Equal(t, "rack firmware details exceed the response size limit", payload.Message)
				assert.Nil(t, decoded)
				return
			}
			require.NoError(t, requestErr)
			roundTrip, marshalErr := json.Marshal(decoded)
			require.NoError(t, marshalErr)
			assert.JSONEq(t, string(encoded), string(roundTrip))
		})
	}
}
