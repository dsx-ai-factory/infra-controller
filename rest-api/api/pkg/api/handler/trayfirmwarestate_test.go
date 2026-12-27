// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	temporalEnums "go.temporal.io/api/enums/v1"
	tmocks "go.temporal.io/sdk/mocks"
	tp "go.temporal.io/sdk/temporal"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

// TestGetTrayFirmwareStateHandler_Handle proves authorization precedes dispatch,
// and that GET preserves proxy errors and independently available data.
func TestGetTrayFirmwareStateHandler_Handle(t *testing.T) {
	dbSession := testTrayInitDB(t)
	defer dbSession.Close()
	org := "firmware-state-org"
	_, site, _ := testTraySetupTestData(t, dbSession, org)

	// The ownership check only needs another provider and site. Reusing the
	// full tray fixture would also create a second, irrelevant tenant account.
	otherProvider := &cdbm.InfrastructureProvider{ID: uuid.New(), Name: "other-firmware-provider", Org: "other-firmware-org"}
	_, err := dbSession.DB.NewInsert().Model(otherProvider).Exec(context.Background())
	require.NoError(t, err)
	otherSite := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "other-firmware-site",
		Org:                      otherProvider.Org,
		InfrastructureProviderID: otherProvider.ID,
		Status:                   cdbm.SiteStatusRegistered,
		Config:                   &cdbm.SiteConfig{Flow: true},
	}
	_, err = dbSession.DB.NewInsert().Model(otherSite).Exec(context.Background())
	require.NoError(t, err)
	provider := testTrayBuildUser(t, dbSession, "firmware-state-provider", org, []string{authz.ProviderAdminRole})
	tenant := testTrayBuildUser(t, dbSession, "firmware-state-tenant", org, []string{authz.TenantAdminRole})
	viewer := testTrayBuildUser(t, dbSession, "firmware-state-viewer", org, []string{authz.ProviderViewerRole})
	noProvider := testTrayBuildUser(t, dbSession, "firmware-state-no-provider", "no-provider", []string{authz.ProviderAdminRole})

	// Same ownership, but no Flow service: this must fail before obtaining a client.
	noFlow := &cdbm.Site{ID: uuid.New(), Name: "no-flow", Org: org, InfrastructureProviderID: site.InfrastructureProviderID, Status: cdbm.SiteStatusRegistered, Config: &cdbm.SiteConfig{Flow: false}}
	_, err = dbSession.DB.NewInsert().Model(noFlow).Exec(context.Background())
	require.NoError(t, err)

	componentID, rackID := "managed-compute", "inventory-rack"
	taskID := uuid.NewString()
	// Actual can fail independently while comparisons, saved requests and Flow
	// tasks remain available. The diagnostic and artifact URL must stay private.
	partial := &flowv1.GetTrayFirmwareDetailsResponse{Details: &flowv1.TrayFirmwareDetails{
		ComponentId: &componentID, RackExternalId: &rackID, ComponentType: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE,
		Actual: &flowv1.FirmwareActualDetails{Result: &flowv1.FirmwareActualDetails_Value{Value: &corev1.ComponentFirmwareInstalled{
			Result: &corev1.ComponentFirmwareInstalled_Error{Error: &corev1.ComponentFirmwareError{Code: corev1.ComponentFirmwareErrorCode_COMPONENT_FIRMWARE_ERROR_CODE_READ_FAILED, Message: "private-diagnostic"}},
		}}},
		Desired: &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Value{Value: &corev1.ComponentFirmwareExpected{
			Result: &corev1.ComponentFirmwareExpected_Comparisons{Comparisons: &corev1.ComponentFirmwareComparisons{Entries: []*corev1.ComponentFirmwareComparison{{
				Component: cutil.GetPtr("BMC"), ProposedVersion: cutil.GetPtr("24.10"), Status: corev1.ComponentFirmwareComparisonStatus_COMPONENT_FIRMWARE_COMPARISON_STATUS_MISMATCHED,
			}}}},
		}}},
		Operations: &flowv1.FirmwareOperations{
			Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Value{Value: &corev1.ComponentFirmwareActions{
				Backend: &corev1.ComponentFirmwareBackendWork{},
				Stored: &corev1.ComponentStoredFirmwareActions{OutstandingRequests: []*corev1.ComponentFirmwareRequest{{
					Target: &corev1.ComponentFirmwareWorkTarget{Target: &corev1.ComponentFirmwareWorkTarget_FirmwareObject{FirmwareObject: &corev1.ComponentFirmwareObjectTarget{ObjectId: cutil.GetPtr("https://user:private-diagnostic@artifact/image")}}},
				}}},
			}}},
			Tasks: &flowv1.FirmwareTaskDetailsList{Entries: []*flowv1.FirmwareTaskDetails{{
				Id: &flowv1.UUID{Id: taskID}, Status: flowv1.TaskStatus_TASK_STATUS_RUNNING,
				ExternalTargets: &flowv1.FirmwareTaskExternalTargets{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED.Enum()},
			}}},
		},
	}}
	// A successful installed collection proves the top-level conversion does not
	// discard inventory while the other sections remain independently available.
	populated := proto.Clone(partial).(*flowv1.GetTrayFirmwareDetailsResponse)
	populated.Details.Actual = &flowv1.FirmwareActualDetails{Result: &flowv1.FirmwareActualDetails_Value{Value: &corev1.ComponentFirmwareInstalled{
		Source: cutil.GetPtr(corev1.ComponentFirmwareSource_COMPONENT_FIRMWARE_SOURCE_REDFISH),
		Result: &corev1.ComponentFirmwareInstalled_Inventory{Inventory: &corev1.ComponentFirmwareInventory{Entries: []*corev1.ComponentFirmwareInventoryEntry{{
			Result: &corev1.ComponentFirmwareInventoryEntry_Component{Component: &corev1.ComponentFirmwareInstalledComponent{Version: cutil.GetPtr("installed-24.09")}},
		}}}},
	}}}
	// Include a requested bound to prove the handler preserves its timestamp conversion.
	populated.Details.Operations.Tasks.Entries[0].StartTime = cutil.GetPtr(int64(400))

	// Flow can resolve a MAC and its rack before Core has a managed component ID.
	unlinked := &flowv1.GetTrayFirmwareDetailsResponse{Details: &flowv1.TrayFirmwareDetails{
		ComponentType: flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH, RackExternalId: &rackID,
		Actual:  &flowv1.FirmwareActualDetails{Result: &flowv1.FirmwareActualDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED}},
		Desired: &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED}},
		Operations: &flowv1.FirmwareOperations{
			Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED}},
			Tasks:   &flowv1.FirmwareTaskDetailsList{},
		},
	}}
	cases := []struct {
		name             string
		user             *cdbm.User
		org              string
		siteID           string
		selector         string
		expectedSelector string
		missingPool      bool
		rawPath          bool
		decodedPath      bool
		check            func(*testing.T, model.APITrayFirmwareState)
		dispatch         bool
		response         *flowv1.GetTrayFirmwareDetailsResponse
		proxyError       error
		status           int
		message          string
	}{
		// Hardware and target identity failures still leave task metadata available
		// through the proxy JSON response.
		{name: "partial details", user: provider, org: org, siteID: site.ID.String(), selector: "managed-compute", dispatch: true, response: partial, status: http.StatusOK, check: func(t *testing.T, response model.APITrayFirmwareState) {
			assert.Equal(t, &componentID, response.ID)
			assert.Equal(t, &rackID, response.RackID)
			require.NotNil(t, response.Actual.Error)
			assert.Equal(t, model.APIFirmwareReadError("ReadFailed"), *response.Actual.Error)
			assert.Nil(t, response.Desired.Error)
			require.Len(t, response.Desired.Comparisons, 1)
			assert.Equal(t, cutil.GetPtr("24.10"), response.Desired.Comparisons[0].ProposedVersion)
			require.Len(t, response.Operations.Actions, 1)
			require.NotNil(t, response.Operations.Actions[0].Request)
			require.NotNil(t, response.Operations.Actions[0].Request.Target.FirmwareObject)
			assert.Nil(t, response.Operations.Actions[0].Request.Target.FirmwareObject.ObjectID)
			assert.Nil(t, response.Operations.ActionsError)
			assert.Nil(t, response.Operations.TasksError)
			require.Len(t, response.Operations.Tasks, 1)
			task := response.Operations.Tasks[0]
			assert.Equal(t, taskID, task.ID)
			assert.Equal(t, model.APITaskStatus("Running"), task.Status)
			assert.Nil(t, task.RackID)
			assert.Nil(t, task.Targets)
			require.NotNil(t, task.TargetsError)
			assert.Equal(t, model.APIFirmwareReadError("NotLinked"), *task.TargetsError)
		}},
		// Installed evidence must survive composition, not just its leaf converter.
		{name: "populated inventory", user: provider, org: org, siteID: site.ID.String(), dispatch: true, response: populated, status: http.StatusOK, check: func(t *testing.T, response model.APITrayFirmwareState) {
			assert.Nil(t, response.Actual.Error)
			assert.Equal(t, cutil.GetPtr[model.APIFirmwareSource]("Redfish"), response.Actual.Source)
			require.Len(t, response.Actual.Entries, 1)
			require.NotNil(t, response.Actual.Entries[0].Component)
			assert.Equal(t, cutil.GetPtr("installed-24.09"), response.Actual.Entries[0].Component.Version)
			require.Len(t, response.Operations.Tasks, 1)
			assert.Equal(t, cutil.GetPtr(time.Unix(400, 0).UTC()), response.Operations.Tasks[0].RequestedWindowStart)
		}},
		// Echo preserves escaped colons in RawPath; Flow needs the decoded MAC.
		{name: "encoded MAC selector", user: provider, org: org, siteID: site.ID.String(), selector: "d8%3Aab%3Acd%3Aef%3A00%3A01", expectedSelector: "d8:ab:cd:ef:00:01", dispatch: true, response: unlinked, status: http.StatusOK, check: func(t *testing.T, response model.APITrayFirmwareState) {
			assert.Nil(t, response.ID, "the MAC selector must not become a public component ID")
			assert.Equal(t, &rackID, response.RackID)
			assert.Equal(t, cutil.GetPtr[model.APIFirmwareReadError]("NotLinked"), response.Actual.Error)
		}},
		// net/http already decodes a literal percent sign when RawPath is empty.
		{name: "literal percent selector", user: provider, org: org, siteID: site.ID.String(), selector: "unit%25label", expectedSelector: "unit%label", dispatch: true, response: partial, status: http.StatusOK},
		// Canonical escaping leaves RawPath empty; the remaining %2F is identifier text.
		{name: "canonical selector decoded once", user: provider, org: org, siteID: site.ID.String(), selector: "unit%252Flabel", decodedPath: true, expectedSelector: "unit%2Flabel", dispatch: true, response: partial, status: http.StatusOK},
		// Noncanonical escaping forces RawPath; a second decode would turn the
		// identifier's remaining literal %2F into a slash.
		{name: "selector decoded once", user: provider, org: org, siteID: site.ID.String(), selector: "unit%252F%6Cabel", rawPath: true, expectedSelector: "unit%2Flabel", dispatch: true, response: partial, status: http.StatusOK},
		// A missing authenticated user must never reach the site proxy.
		{name: "missing user", org: org, siteID: site.ID.String(), status: http.StatusInternalServerError},
		// A provider role in one org does not authorize reading another org.
		{name: "different org", user: provider, org: "unrelated-org", siteID: site.ID.String(), status: http.StatusForbidden, message: "Failed to validate membership for org"},
		// A Tenant Admin in the same org lacks the required Provider Admin role.
		{name: "tenant role", user: tenant, org: org, siteID: site.ID.String(), status: http.StatusForbidden},
		// Reading live firmware state requires Provider Admin, not just a provider role.
		{name: "provider viewer", user: viewer, org: org, siteID: site.ID.String(), status: http.StatusForbidden},
		// A provider role must resolve to an actual provider record.
		{name: "missing provider", user: noProvider, org: "no-provider", siteID: site.ID.String(), status: http.StatusBadRequest, message: "Current org does not have Infrastructure Provider initialized"},
		// An omitted siteId must not become a default site.
		{name: "missing site", user: provider, org: org, status: http.StatusBadRequest, message: "siteId query parameter is required"},
		// Reject UUID syntax before the database or proxy interprets it.
		{name: "malformed site", user: provider, org: org, siteID: "not-a-uuid", status: http.StatusBadRequest},
		// A valid UUID is not evidence that the site exists.
		{name: "unknown site", user: provider, org: org, siteID: uuid.NewString(), status: http.StatusBadRequest},
		// A valid foreign site still belongs to another provider.
		{name: "other provider site", user: provider, org: org, siteID: otherSite.ID.String(), status: http.StatusForbidden},
		// Site ownership does not enable a service that is disabled.
		{name: "Flow disabled", user: provider, org: org, siteID: noFlow.ID.String(), status: http.StatusPreconditionFailed},
		// Older services remain distinguishable from a successful response with no work.
		{name: "older Flow", user: provider, org: org, siteID: site.ID.String(), dispatch: true, proxyError: tp.NewNonRetryableApplicationError("method unavailable", swe.ErrTypeNICoUnimplemented, nil), status: http.StatusNotImplemented},
		// Missing inventory retains the proxy's HTTP classification.
		{name: "tray absent", user: provider, org: org, siteID: site.ID.String(), dispatch: true, proxyError: tp.NewNonRetryableApplicationError("component not found", swe.ErrTypeNICoObjectNotFound, nil), status: http.StatusNotFound},
		// A timeout's private diagnostic must not replace the shared public message.
		{name: "proxy deadline", user: provider, org: org, siteID: site.ID.String(), dispatch: true, proxyError: tp.NewTimeoutError(temporalEnums.TIMEOUT_TYPE_START_TO_CLOSE, errors.New("private-diagnostic")), status: http.StatusGatewayTimeout, message: "Flow proxy request timed out"},
		// Malformed decoded text is a caller error, not a protobuf serialization failure.
		{name: "invalid UTF-8 selector", user: provider, org: org, siteID: site.ID.String(), selector: "%FF", status: http.StatusBadRequest, message: "Tray identifier in URL is invalid"},
		// Reject NUL before dispatch so SQL formatting cannot change the selected tray.
		{name: "NUL in selector", user: provider, org: org, siteID: site.ID.String(), selector: "tray%00abc", status: http.StatusBadRequest, message: "Tray identifier in URL is invalid"},
		// A missing pool fails locally with a fixed message and no workflow start.
		{name: "client unavailable", user: provider, org: org, siteID: site.ID.String(), missingPool: true, status: http.StatusInternalServerError, message: "Failed to retrieve client for Site"},
		// An empty successful envelope contains no evidence that the tray was found.
		{name: "missing details", user: provider, org: org, siteID: site.ID.String(), dispatch: true, response: &flowv1.GetTrayFirmwareDetailsResponse{}, status: http.StatusBadGateway, message: "Flow returned no tray firmware state"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			selector := tc.selector
			if selector == "" {
				selector = componentID
			}
			expectedSelector := tc.expectedSelector
			if expectedSelector == "" {
				expectedSelector = selector
			}

			// The cached mock handles every dispatched request; no live Temporal
			// connection or local client certificate belongs in this test.
			pool := sc.NewClientPool(nil)
			client := &tmocks.Client{}
			pool.IDClientMap[site.ID.String()] = client
			if tc.dispatch {
				run := &tmocks.WorkflowRun{}
				if tc.proxyError != nil {
					testFlowProxyFailure(run, tc.proxyError)
				} else {
					testFlowProxyReply(t, run, tc.response)
				}
				started := testFlowProxyMethodDispatch(t, client, run, flowv1.Flow_GetTrayFirmwareDetails_FullMethodName, func(args mock.Arguments) {
					request := &flowv1.GetTrayFirmwareDetailsRequest{}
					testFlowProxyRequest(t, args, request)
					assert.Equal(t, expectedSelector, request.GetId())
				})
				t.Cleanup(func() {
					request := &flowv1.GetTrayFirmwareDetailsRequest{Id: expectedSelector}
					assert.Equal(t, "tray-firmware-state-"+common.RequestHash(request), started.ID)
					assert.Equal(t, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING, started.WorkflowIDConflictPolicy)
				})
			}

			path := fmt.Sprintf("/v2/org/%s/nico/tray/%s/firmware", tc.org, selector)
			if tc.siteID != "" {
				path += "?siteId=" + tc.siteID
			}
			request := httptest.NewRequest(http.MethodGet, path, nil)
			if tc.decodedPath {
				require.Empty(t, request.URL.RawPath, "this case must exercise net/http decoding without RawPath")
			}
			if tc.rawPath {
				require.NotEmpty(t, request.URL.RawPath, "this case must exercise Echo's RawPath branch")
			}
			recorder := httptest.NewRecorder()
			if tc.missingPool {
				pool = nil
			}
			handler := NewGetTrayFirmwareStateHandler(dbSession, pool)
			e := echo.New()
			e.Use(func(next echo.HandlerFunc) echo.HandlerFunc {
				return func(c echo.Context) error {
					c.Set("user", tc.user)
					return next(c)
				}
			})
			e.GET("/v2/org/:orgName/nico/tray/:id/firmware", handler.Handle)
			e.ServeHTTP(recorder, request)
			require.Equal(t, tc.status, recorder.Code, recorder.Body.String())
			calls := 0
			if tc.dispatch {
				calls = 1
			}
			client.AssertNumberOfCalls(t, "ExecuteWorkflow", calls)
			if tc.status != http.StatusOK {
				var response map[string]any
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &response))
				assert.Contains(t, response, "message")
				if tc.message != "" {
					assert.Equal(t, tc.message, response["message"])
				}
				assert.Contains(t, response, "data")
				assert.Nil(t, response["data"])
				assert.NotContains(t, recorder.Body.String(), "private-diagnostic")
				assert.NotContains(t, response, "actual")
				return
			}

			var response model.APITrayFirmwareState
			require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &response))
			assert.NotContains(t, recorder.Body.String(), "private-diagnostic")
			if tc.check != nil {
				tc.check(t, response)
			}
		})
	}
}
