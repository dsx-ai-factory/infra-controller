// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/url"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestRepeatableGetQuerySerialization(t *testing.T) {
	ctx := context.Background()
	tests := []struct {
		name    string
		path    string
		execute func(*APIClient) error
		query   url.Values
	}{
		{
			name: "automation rule exact name", path: "/v2/org/test-org/nico/task/automation/rule",
			execute: func(client *APIClient) error {
				_, _, err := client.AutomationAPI.GetAllAutomationRule(ctx, "test-org").SiteId("550e8400-e29b-41d4-a716-446655440000").Name("Leakage policy é").Execute()
				return err
			},
			query: url.Values{"siteId": {"550e8400-e29b-41d4-a716-446655440000"}, "name": {"Leakage policy é"}, "pageNumber": {"1"}, "pageSize": {"20"}, "orderBy": {"ID_ASC"}},
		},
		{
			name: "verify repeatable query parameters are serialized correctly",
			path: "/v2/org/test-org/nico/allocation",
			execute: func(client *APIClient) error {
				_, _, err := client.AllocationAPI.GetAllAllocation(ctx, "test-org").
					ConstraintType([]string{}).
					ConstraintValue([]int32{10, 20}).
					Id(nil).
					IncludeRelation([]string{"InfrastructureProvider", "Tenant"}).
					ResourceType([]string{"InstanceType", "IPBlock"}).
					ResourceTypeId([]string{"f97df110-f4de-492e-8849-4a6af68026b0", "60189e9c-7d12-438c-b9ca-6998d9c364b1"}).
					SiteId([]string{"f97df110-f4de-492e-8849-4a6af68026b0", "60189e9c-7d12-438c-b9ca-6998d9c364b1"}).
					Status([]string{"Ready"}).
					Execute()
				return err
			},
			query: url.Values{
				"constraintValue": {"10", "20"},
				"includeRelation": {"InfrastructureProvider", "Tenant"},
				"pageNumber":      {"1"},
				"resourceType":    {"InstanceType", "IPBlock"},
				"resourceTypeId":  {"f97df110-f4de-492e-8849-4a6af68026b0", "60189e9c-7d12-438c-b9ca-6998d9c364b1"},
				"siteId":          {"f97df110-f4de-492e-8849-4a6af68026b0", "60189e9c-7d12-438c-b9ca-6998d9c364b1"},
				"status":          {"Ready"},
			},
		},
		{
			name: "NVLink partition names use repeated query parameters",
			path: "/v2/org/test-org/nico/nvlink-logical-partition",
			execute: func(client *APIClient) error {
				_, _, err := client.NVLinkLogicalPartitionAPI.GetAllNvlinkLogicalPartition(ctx, "test-org").
					Name([]string{"partition-a", "partition-b"}).
					Execute()
				return err
			},
			query: url.Values{
				"name":       {"partition-a", "partition-b"},
				"pageNumber": {"1"},
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			captureErr := errors.New("request captured")
			transport := &queryCaptureTransport{
				err: captureErr,
			}
			cfg := NewConfiguration()
			cfg.HTTPClient = &http.Client{
				Transport: transport,
			}

			err := tt.execute(NewAPIClient(cfg))

			require.ErrorIs(t, err, captureErr)
			require.NotNil(t, transport.request)
			assert.Equal(t, http.MethodGet, transport.request.Method)
			assert.Equal(t, tt.path, transport.request.URL.Path)
			assert.Equal(t, tt.query, transport.request.URL.Query())
		})
	}
}

type queryCaptureTransport struct {
	request *http.Request
	err     error
}

func (t *queryCaptureTransport) RoundTrip(request *http.Request) (*http.Response, error) {
	t.request = request.Clone(request.Context())
	return nil, t.err
}

const taskListTestSiteID = "550e8400-e29b-41d4-a716-446655440000"
const taskListTestRuleID = "63f1c140-81c9-4711-8c3a-1664aaed2cd9"

func TestTaskAPIService_GetAllTasks(t *testing.T) {
	testTaskListSDKRequest(t, "/task", func(ctx context.Context, client *APIClient, filtered bool) error {
		request := client.TaskAPI.GetAllTasks(ctx, "test-org").SiteId(taskListTestSiteID)
		if filtered {
			request = request.AutomationRuleId(taskListTestRuleID).Trigger(AUTOMATIONTRIGGERTYPE_HARDWARE_LEAK).
				AutomationTriggeredOnly(true).ActiveOnly(true).IncludeReport(true).PageNumber(2).PageSize(1)
		}
		_, _, err := request.Execute()
		return err
	})
}

func TestRackAPIService_GetRackTasks(t *testing.T) {
	testTaskListSDKRequest(t, "/rack/rack-17/task", func(ctx context.Context, client *APIClient, filtered bool) error {
		request := client.RackAPI.GetRackTasks(ctx, "test-org", "rack-17").SiteId(taskListTestSiteID)
		if filtered {
			request = request.AutomationRuleId(taskListTestRuleID).Trigger(AUTOMATIONTRIGGERTYPE_HARDWARE_LEAK).
				AutomationTriggeredOnly(true).ActiveOnly(true).IncludeReport(true).PageNumber(2).PageSize(1)
		}
		_, _, err := request.Execute()
		return err
	})
}

func TestTrayAPIService_GetTrayTasks(t *testing.T) {
	testTaskListSDKRequest(t, "/tray/tray-17/task", func(ctx context.Context, client *APIClient, filtered bool) error {
		request := client.TrayAPI.GetTrayTasks(ctx, "test-org", "tray-17").SiteId(taskListTestSiteID)
		if filtered {
			request = request.AutomationRuleId(taskListTestRuleID).Trigger(AUTOMATIONTRIGGERTYPE_HARDWARE_LEAK).
				AutomationTriggeredOnly(true).ActiveOnly(true).IncludeReport(true).PageNumber(2).PageSize(1)
		}
		_, _, err := request.Execute()
		return err
	})
}

func testTaskListSDKRequest(t *testing.T, path string, execute func(context.Context, *APIClient, bool) error) {
	t.Helper()
	for _, tc := range []struct {
		name     string
		filtered bool
		query    url.Values
	}{
		{
			name:  "ordinary lists omit automation selectors",
			query: url.Values{"siteId": {taskListTestSiteID}, "activeOnly": {"false"}, "includeReport": {"false"}, "pageNumber": {"1"}},
		},
		{
			name:     "automation filters combine with target and report options",
			filtered: true,
			query:    url.Values{"siteId": {taskListTestSiteID}, "automationRuleId": {taskListTestRuleID}, "trigger": {"HardwareLeak"}, "automationTriggeredOnly": {"true"}, "activeOnly": {"true"}, "includeReport": {"true"}, "pageNumber": {"2"}, "pageSize": {"1"}},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			// Only the site-wide list sends a default pageSize; Rack and Tray omit it.
			if !tc.filtered && path == "/task" {
				tc.query.Set("pageSize", "20")
			}
			captureErr := errors.New("request captured")
			transport := &queryCaptureTransport{err: captureErr}
			cfg := NewConfiguration()
			cfg.HTTPClient = &http.Client{Transport: transport}
			err := execute(t.Context(), NewAPIClient(cfg), tc.filtered)
			require.ErrorIs(t, err, captureErr)
			require.NotNil(t, transport.request)
			assert.Equal(t, http.MethodGet, transport.request.Method)
			assert.Equal(t, "/v2/org/test-org/nico"+path, transport.request.URL.Path)
			assert.Equal(t, tc.query, transport.request.URL.Query())
		})
	}
}

func TestAutomationAPIService_DeleteAutomationRuleBinding(t *testing.T) {
	for _, tc := range []struct {
		name, scope, rackID string
		missingBody         bool
	}{
		{name: "Site body preserves full revision", scope: "Site"},
		{name: "Rack selector in body", scope: "Rack", rackID: "rack-17"},
		{name: "missing body rejected", missingBody: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			captured := errors.New("request captured")
			transport := &queryCaptureTransport{err: captured}
			config := NewConfiguration()
			config.HTTPClient = &http.Client{Transport: transport}
			request := NewAPIClient(config).AutomationAPI.DeleteAutomationRuleBinding(context.Background(), "test-org")
			if !tc.missingBody {
				body := AutomationRuleBindingDeleteRequest{SiteId: taskListTestSiteID, Trigger: AUTOMATIONTRIGGERTYPE_HARDWARE_LEAK, RuleId: taskListTestRuleID, ScopeType: tc.scope, ExpectedRevision: "9223372036854775807"}
				if tc.rackID != "" {
					body.RackId = PtrString(tc.rackID)
				}
				request = request.AutomationRuleBindingDeleteRequest(body)
			}
			_, err := request.Execute()
			if tc.missingBody {
				require.Error(t, err)
				require.Nil(t, transport.request)
				return
			}
			require.ErrorIs(t, err, captured)
			require.Equal(t, http.MethodDelete, transport.request.Method)
			require.Equal(t, "/v2/org/test-org/nico/task/automation/rule/binding", transport.request.URL.Path)
			require.Empty(t, transport.request.URL.RawQuery)
			var body map[string]any
			require.NoError(t, json.NewDecoder(transport.request.Body).Decode(&body))
			require.Equal(t, "9223372036854775807", body["expectedRevision"])
			require.Equal(t, taskListTestRuleID, body["ruleId"])
			require.Equal(t, "HardwareLeak", body["trigger"])
			require.Equal(t, tc.scope, body["scopeType"])
			if tc.rackID != "" {
				require.Equal(t, tc.rackID, body["rackId"])
			}
		})
	}
}
