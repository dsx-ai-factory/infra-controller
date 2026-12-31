// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	tmocks "go.temporal.io/sdk/mocks"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

func TestGetMachinePowerStateHandler_Handle(t *testing.T) {
	off := &corev1.ComponentPowerDetails{
		Actual: &corev1.ComponentPowerObservation{
			Outcome: &corev1.ComponentPowerObservation_State{State: corev1.ComponentPowerState_COMPONENT_POWER_STATE_OFF},
			Source:  corev1.ComponentPowerSource_COMPONENT_POWER_SOURCE_REDFISH.Enum(),
		},
		Desired: &corev1.ComponentPowerPolicy{
			Status: corev1.ComponentPowerPolicyStatus_COMPONENT_POWER_POLICY_STATUS_AVAILABLE,
			State:  corev1.PowerState_Off.Enum(),
		},
	}

	tests := []struct {
		name string
		// machine selects the Machine: "own", "other-provider" or "missing".
		machine    string
		roles      []string
		noUser     bool
		otherOrg   bool
		unregister bool
		response   *corev1.GetComponentPowerDetailsResponse
		proxyError error
		wantStatus int
		wantCalls  int
	}{
		{
			name:       "reads the power state by the controller Machine ID",
			machine:    "own",
			response:   &corev1.GetComponentPowerDetailsResponse{Entries: []*corev1.ComponentPowerDetails{off}},
			wantStatus: http.StatusOK,
			wantCalls:  1,
		},
		{
			name:       "core error is translated",
			machine:    "own",
			proxyError: swe.WrapErr(status.Error(codes.Internal, "snapshot failed")),
			wantStatus: http.StatusInternalServerError,
			wantCalls:  1,
		},
		{
			name:       "core returns no entry",
			machine:    "own",
			response:   &corev1.GetComponentPowerDetailsResponse{},
			wantStatus: http.StatusBadGateway,
			wantCalls:  1,
		},
		{name: "missing Machine", machine: "missing", wantStatus: http.StatusNotFound},
		{name: "Machine of another Provider", machine: "other-provider", wantStatus: http.StatusNotFound},
		{name: "Site is not registered", machine: "own", unregister: true, wantStatus: http.StatusBadRequest},
		{name: "tenant admin is forbidden", machine: "own", roles: []string{authz.TenantAdminRole}, wantStatus: http.StatusForbidden},
		{name: "user missing from request context", machine: "own", noUser: true, wantStatus: http.StatusInternalServerError},
		{name: "user is not a member of the org", machine: "own", otherOrg: true, wantStatus: http.StatusForbidden},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			roles := tt.roles
			if roles == nil {
				roles = []string{authz.ProviderAdminRole}
			}

			dbSession := common.TestInitDB(t)
			t.Cleanup(dbSession.Close)
			common.TestSetupSchema(t, dbSession)
			ctx := context.Background()

			org := "test-org-" + uuid.NewString()
			user := common.TestBuildUser(t, dbSession, "test-starfleet-id-"+uuid.NewString(), org, roles)
			ip := common.TestBuildInfrastructureProvider(t, dbSession, "Test Infrastructure Provider", org, user)
			site := common.TestBuildSite(t, dbSession, ip, "Test Site", user)
			siteStatus := cdbm.SiteStatusRegistered
			if tt.unregister {
				siteStatus = cdbm.SiteStatusPending
			}
			_, err := cdbm.NewSiteDAO(dbSession).Update(ctx, nil, cdbm.SiteUpdateInput{SiteID: site.ID, Status: &siteStatus})
			require.NoError(t, err)

			machineID := uuid.NewString()
			controllerMachineID := "fm100ht-" + uuid.NewString()
			switch tt.machine {
			case "own":
				machineID = common.TestBuildMachine(t, dbSession, ip, site, nil, nil, cdbm.MachineStatusReady).ID
				_, err = cdbm.NewMachineDAO(dbSession).Update(ctx, nil, cdbm.MachineUpdateInput{
					MachineID:           machineID,
					ControllerMachineID: &controllerMachineID,
				})
				require.NoError(t, err)
			case "other-provider":
				otherOrg := "other-org-" + uuid.NewString()
				otherUser := common.TestBuildUser(t, dbSession, "other-starfleet-"+uuid.NewString(), otherOrg, []string{authz.ProviderAdminRole})
				otherIP := common.TestBuildInfrastructureProvider(t, dbSession, "Other Provider", otherOrg, otherUser)
				otherSite := common.TestBuildSite(t, dbSession, otherIP, "Other Site", otherUser)
				machineID = common.TestBuildMachine(t, dbSession, otherIP, otherSite, nil, nil, cdbm.MachineStatusReady).ID
			}

			tsc := &tmocks.Client{}
			scp := sc.NewClientPool(nil)
			scp.IDClientMap[site.ID.String()] = tsc
			var proxiedReqs []grpcproxy.Request
			if tt.wantCalls > 0 {
				expectCoreProxyResponse(t, tsc, tt.response, tt.proxyError, &proxiedReqs)
			}

			reqOrg, reqUser := org, user
			if tt.noUser {
				reqUser = nil
			}
			if tt.otherOrg {
				reqOrg = "other-org-" + uuid.NewString()
			}
			rec := httptest.NewRecorder()
			ec := echo.New().NewContext(httptest.NewRequest(http.MethodGet, "/", nil), rec)
			ec.SetParamNames("orgName", "id")
			ec.SetParamValues(reqOrg, machineID)
			if reqUser != nil {
				ec.Set("user", reqUser)
			}

			h := NewGetMachinePowerStateHandler(dbSession, scp)
			require.NoError(t, h.Handle(ec))

			require.Equal(t, tt.wantStatus, rec.Code)
			require.Len(t, proxiedReqs, tt.wantCalls)
			if tt.wantCalls == 0 {
				return
			}

			assert.Equal(t, corev1.Forge_GetComponentPowerDetails_FullMethodName, proxiedReqs[0].FullMethod)
			var req corev1.GetComponentPowerDetailsRequest
			require.NoError(t, protojson.Unmarshal(proxiedReqs[0].RequestJSON, &req))
			ids := req.GetMachineIds().GetMachineIds()
			require.Len(t, ids, 1)
			assert.Equal(t, controllerMachineID, ids[0].GetId())

			if tt.wantStatus == http.StatusOK {
				var got model.APIMachinePowerState
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &got))
				assert.Equal(t, cutil.GetPtr[model.APIPowerState]("Off"), got.Actual.State)
				assert.Equal(t, cutil.GetPtr[model.APIPowerSource]("Redfish"), got.Actual.Source)
				assert.Nil(t, got.Actual.Error)
				assert.Equal(t, model.APIPowerPolicyStatus("Available"), got.Desired.Status)
				assert.Equal(t, cutil.GetPtr[model.APIPowerPolicyState]("Off"), got.Desired.State)
			}
		})
	}
}

// expectCoreProxyResponse queues one proxied Core call that returns resp or proxyError
// and records the proxied request.
func expectCoreProxyResponse(t *testing.T, tsc *tmocks.Client, resp proto.Message, proxyError error, reqs *[]grpcproxy.Request) {
	t.Helper()
	wrun := &tmocks.WorkflowRun{}
	wrun.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		if proxyError != nil {
			return
		}
		out := args.Get(1).(*grpcproxy.Response)
		responseJSON, err := protojson.Marshal(resp)
		require.NoError(t, err)
		out.ResponseJSON = responseJSON
	}).Return(proxyError).Once()
	tsc.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
		Run(func(args mock.Arguments) {
			*reqs = append(*reqs, args.Get(3).(grpcproxy.Request))
		}).Return(wrun, nil).Once()
}
