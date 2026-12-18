// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
	"github.com/uptrace/bun/dialect/pgdialect"
	temporalEnums "go.temporal.io/api/enums/v1"
	tmocks "go.temporal.io/sdk/mocks"
	tp "go.temporal.io/sdk/temporal"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

// TestGetRackFirmwareStateHandler_Handle proves rack reads enforce ownership before
// one Flow dispatch and preserve partial results and request failures.
func TestGetRackFirmwareStateHandler_Handle(t *testing.T) {
	dbSession := testTrayInitDB(t)
	defer dbSession.Close()
	org := "rack-firmware-state-org"
	_, site, _ := testTraySetupTestData(t, dbSession, org)
	provider := testTrayBuildUser(t, dbSession, "rack-firmware-admin", org, []string{authz.ProviderAdminRole})
	viewer := testTrayBuildUser(t, dbSession, "rack-firmware-viewer", org, []string{authz.ProviderViewerRole})
	noProvider := testTrayBuildUser(t, dbSession, "rack-firmware-no-provider", "rack-no-provider", []string{authz.ProviderAdminRole})
	// Only provider/site ownership matters here; no foreign rack inventory is needed.
	otherSite := &cdbm.Site{ID: uuid.New(), Name: "foreign-rack-firmware-site", Org: "foreign-org",
		InfrastructureProviderID: uuid.New(), Status: cdbm.SiteStatusRegistered, Config: &cdbm.SiteConfig{Flow: true}}
	otherProvider := &cdbm.InfrastructureProvider{ID: otherSite.InfrastructureProviderID, Name: "foreign-rack-firmware-provider", Org: "foreign-org"}
	_, err := dbSession.DB.NewInsert().Model(otherProvider).Exec(context.Background())
	require.NoError(t, err)
	_, err = dbSession.DB.NewInsert().Model(otherSite).Exec(context.Background())
	require.NoError(t, err)
	// The provider owns this site, but ownership does not enable Flow.
	noFlow := &cdbm.Site{ID: uuid.New(), Name: "rack-firmware-no-flow", Org: org,
		InfrastructureProviderID: site.InfrastructureProviderID, Status: cdbm.SiteStatusRegistered}
	_, err = dbSession.DB.NewInsert().Model(noFlow).Exec(context.Background())
	require.NoError(t, err)
	// An explicit disabled capability must fail even when configuration exists.
	disabledFlow := &cdbm.Site{ID: uuid.New(), Name: "rack-firmware-disabled-flow", Org: org,
		InfrastructureProviderID: site.InfrastructureProviderID, Status: cdbm.SiteStatusRegistered, Config: &cdbm.SiteConfig{Flow: false}}
	_, err = dbSession.DB.NewInsert().Model(disabledFlow).Exec(context.Background())
	require.NoError(t, err)

	rackID := "inventory-rack"
	// A failed member and task read must not erase the rack or its membership.
	partial := &flowv1.GetRackFirmwareDetailsResponse{Details: &flowv1.RackFirmwareDetails{
		RackExternalId: rackID,
		Actual:         &flowv1.RackFirmwareCoverage{Total: 1, Unavailable: 1},
		Desired:        &flowv1.RackFirmwareCoverage{Total: 1, Unavailable: 1},
		Operations: &flowv1.RackFirmwareOperations{
			Tasks: &flowv1.FirmwareTaskDetailsList{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_READ_FAILED.Enum()},
		},
		Components: []*flowv1.RackComponentFirmwareDetails{{
			ComponentType: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE,
			Actual:        &flowv1.FirmwareActualDetails{Result: &flowv1.FirmwareActualDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED}},
			Desired:       &flowv1.FirmwareDesiredDetails{Result: &flowv1.FirmwareDesiredDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED}},
			Operations: &flowv1.RackComponentFirmwareOperations{
				Actions: &flowv1.FirmwareActionDetails{Result: &flowv1.FirmwareActionDetails_Error{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_NOT_LINKED}},
				Tasks:   &flowv1.FirmwareTaskReferenceList{Error: flowv1.FirmwareDetailsReadError_FIRMWARE_DETAILS_READ_ERROR_READ_FAILED.Enum()},
			},
		}},
	}}
	cases := []struct {
		name         string
		user         *cdbm.User
		org          string
		siteID       string
		selector     string
		wantSelector string
		boundRackID  string
		emptyRackID  bool
		missingPool  bool
		failSiteRead bool
		wantRawPath  bool
		dispatch     bool
		response     *flowv1.GetRackFirmwareDetailsResponse
		proxyError   error
		status       int
		message      string
	}{
		// Failed live and task reads must not discard the rack or its inventory members.
		{name: "partial rack", user: provider, org: org, siteID: site.ID.String(), dispatch: true, response: partial, status: http.StatusOK},
		// A second decode would change the inventory ID's literal percent escape.
		{name: "external selector decoded once", user: provider, org: org, siteID: site.ID.String(), selector: "rack%252Flabel",
			wantSelector: "rack%2Flabel", dispatch: true, response: partial, status: http.StatusOK},
		// RawPath needs one path decode: literal %2F and + must not be decoded again as query text.
		{name: "escaped selector from RawPath", user: provider, org: org, siteID: site.ID.String(), selector: "rack%252F%6Cabel+",
			wantSelector: "rack%2Flabel+", wantRawPath: true, dispatch: true, response: partial, status: http.StatusOK},
		// The literal route supplies this external ID without an :id parameter.
		{name: "bound task rack selector", user: provider, org: org, siteID: site.ID.String(), selector: "task",
			boundRackID: "task", dispatch: true, response: partial, status: http.StatusOK},
		// Invalid decoded text is a caller error, not a protobuf serialization failure.
		{name: "invalid UTF-8 selector", user: provider, org: org, siteID: site.ID.String(), selector: "%FF",
			status: http.StatusBadRequest, message: "Rack identifier in URL is invalid"},
		// Bun strips NUL from selectors, so reject it before it can select another rack.
		{name: "NUL in selector", user: provider, org: org, siteID: site.ID.String(), selector: "rack%00abc",
			status: http.StatusBadRequest, message: "Rack identifier in URL is invalid"},
		// An empty decoded selector must fail before obtaining a site client or dispatching.
		{name: "empty rack selector", user: provider, org: org, siteID: site.ID.String(), emptyRackID: true,
			status: http.StatusBadRequest, message: "Rack identifier is required"},
		// A missing authenticated identity cannot reach the site proxy.
		{name: "missing user", org: org, siteID: site.ID.String(), status: http.StatusInternalServerError},
		// A role in one organization does not authorize another organization's rack.
		{name: "different org", user: provider, org: "unrelated-org", siteID: site.ID.String(), status: http.StatusForbidden},
		// Live hardware reads require Provider Admin rather than Provider Viewer.
		{name: "provider viewer", user: viewer, org: org, siteID: site.ID.String(), status: http.StatusForbidden},
		// Provider authorization alone does not create the required provider entity.
		{name: "missing provider", user: noProvider, org: "rack-no-provider", siteID: site.ID.String(),
			status: http.StatusBadRequest, message: "Current org does not have Infrastructure Provider initialized"},
		// An omitted site selector must not choose an implicit site.
		{name: "missing site", user: provider, org: org, status: http.StatusBadRequest, message: "siteId query parameter is required"},
		// Reject invalid UUID syntax before site lookup or dispatch.
		{name: "malformed site", user: provider, org: org, siteID: "not-a-uuid", status: http.StatusBadRequest, message: "Invalid siteId"},
		// Valid UUID syntax does not establish that a site exists.
		{name: "unknown site", user: provider, org: org, siteID: uuid.NewString(), status: http.StatusBadRequest, message: "Site specified in request does not exist"},
		// An existing site can still belong to a different infrastructure provider.
		{name: "foreign provider site", user: provider, org: org, siteID: otherSite.ID.String(), status: http.StatusForbidden},
		// Service configuration is checked before obtaining a Temporal client.
		{name: "Flow configuration absent", user: provider, org: org, siteID: noFlow.ID.String(), status: http.StatusPreconditionFailed},
		// A present config must not be mistaken for the enabled capability.
		{name: "Flow explicitly disabled", user: provider, org: org, siteID: disabledFlow.ID.String(), status: http.StatusPreconditionFailed},
		// Site lookup failures must not expose database diagnostics or dispatch hardware reads.
		{name: "site database failure", user: provider, org: org, siteID: site.ID.String(), failSiteRead: true,
			status: http.StatusInternalServerError, message: "Failed to retrieve Site due to DB error"},
		// A size failure for the whole response remains an HTTP error, unlike a partial task error.
		{name: "whole rack exceeds size allowance", user: provider, org: org, siteID: site.ID.String(), dispatch: true,
			proxyError: tp.NewNonRetryableApplicationError("rack firmware details exceed the response size limit", swe.ErrTypeNICoResourceExhausted, nil), status: http.StatusTooManyRequests},
		// A missing client fails locally without attempting a workflow.
		{name: "client unavailable", user: provider, org: org, siteID: site.ID.String(), missingPool: true,
			status: http.StatusInternalServerError, message: "Failed to retrieve client for Site"},
		// A missing required payload must not become a rack containing default values.
		{name: "missing rack details", user: provider, org: org, siteID: site.ID.String(), dispatch: true,
			response: &flowv1.GetRackFirmwareDetailsResponse{}, status: http.StatusBadGateway},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			selector := tc.selector
			if selector == "" && !tc.emptyRackID {
				selector = rackID
			}
			wantSelector := tc.wantSelector
			if wantSelector == "" {
				wantSelector = selector
			}
			pool := sc.NewClientPool(nil)
			client := &tmocks.Client{}
			pool.IDClientMap[site.ID.String()] = client
			// A missing capability check must reach the mock, not fail because the pool lacks this site.
			pool.IDClientMap[disabledFlow.ID.String()] = client
			if tc.dispatch {
				run := &tmocks.WorkflowRun{}
				if tc.proxyError != nil {
					testFlowProxyFailure(run, tc.proxyError)
				} else {
					testFlowProxyReply(t, run, tc.response)
				}
				started := testFlowProxyMethodDispatch(t, client, run, flowv1.Flow_GetRackFirmwareDetails_FullMethodName, func(args mock.Arguments) {
					request := &flowv1.GetRackFirmwareDetailsRequest{}
					testFlowProxyRequest(t, args, request)
					assert.Equal(t, wantSelector, request.GetId())
				})
				t.Cleanup(func() {
					request := &flowv1.GetRackFirmwareDetailsRequest{Id: wantSelector}
					assert.Equal(t, "rack-firmware-state-"+common.RequestHash(request), started.ID)
					assert.Equal(t, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING, started.WorkflowIDConflictPolicy)
				})
			}

			// Echo chooses between Path and RawPath before the handler sees the selector.
			e := echo.New()
			e.Use(func(next echo.HandlerFunc) echo.HandlerFunc {
				return func(c echo.Context) error {
					c.Set("user", tc.user)
					return next(c)
				}
			})
			if tc.missingPool {
				pool = nil
			}
			handlerSession := dbSession
			var siteFailure *siteUpdateBudgetHook
			if tc.failSiteRead {
				// A separate Bun wrapper confines the hook to this request. The shared
				// fixture still owns the SQL pool, so this wrapper must not close it.
				localSession := *dbSession
				localSession.DB = bun.NewDB(dbSession.DB.DB, pgdialect.New())
				siteFailure = &siteUpdateBudgetHook{enabled: true, failLookup: true}
				localSession.DB.AddQueryHook(siteFailure)
				handlerSession = &localSession
			}
			handler := NewGetRackFirmwareStateHandler(handlerSession, pool)
			if tc.boundRackID != "" {
				handler = handler.ForRack(tc.boundRackID)
				e.GET("/v2/org/:orgName/nico/rack/task/firmware", handler.Handle)
			} else {
				e.GET("/v2/org/:orgName/nico/rack/:id/firmware", handler.Handle)
			}
			request := httptest.NewRequest(http.MethodGet,
				fmt.Sprintf("/v2/org/%s/nico/rack/%s/firmware?siteId=%s", tc.org, selector, tc.siteID), nil)
			recorder := httptest.NewRecorder()
			assert.Equal(t, tc.wantRawPath, request.URL.RawPath != "", "the selector fixture must exercise its intended URL branch")

			e.ServeHTTP(recorder, request)

			if siteFailure != nil {
				assert.Len(t, siteFailure.deadlines, 1, "the site lookup must reach the injected query failure")
				assert.NotContains(t, recorder.Body.String(), context.Canceled.Error())
			}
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
				message := tc.message
				if message == "" && tc.proxyError != nil {
					message = tc.proxyError.Error()
				}
				if message != "" {
					assert.Equal(t, message, response["message"])
				}
				assert.Contains(t, response, "data")
				assert.Nil(t, response["data"])
				assert.NotContains(t, response, "actual")
				return
			}
			var response model.APIRackFirmwareState
			require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &response))
			assert.Equal(t, &rackID, response.ID)
			assert.Equal(t, model.APIRackFirmwareCoverage{Total: 1, Unavailable: 1}, response.Actual)
			assert.Equal(t, model.APIRackFirmwareCoverage{Total: 1, Unavailable: 1}, response.Desired)
			require.Len(t, response.Components, 1)
			member := response.Components[0]
			assert.Equal(t, model.APIRackComponentType("Compute"), member.Type)
			assert.Nil(t, member.ID)
			assert.Equal(t, cutil.GetPtr[model.APIFirmwareReadError]("NotLinked"), member.Actual.Error)
			assert.Equal(t, []model.APIFirmwareAction{}, member.Operations.Actions)
			assert.Equal(t, &model.APIFirmwareActionReadErrors{Read: cutil.GetPtr[model.APIFirmwareReadError]("NotLinked")}, member.Operations.ActionsError)
			assert.Equal(t, cutil.GetPtr[model.APIFirmwareReadError]("ReadFailed"), response.Operations.TasksError)
			assert.Equal(t, cutil.GetPtr[model.APIFirmwareReadError]("ReadFailed"), member.Operations.TasksError)
		})
	}
}
