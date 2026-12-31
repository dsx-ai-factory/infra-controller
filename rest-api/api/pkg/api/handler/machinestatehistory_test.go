// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	tmocks "go.temporal.io/sdk/mocks"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

func TestGetMachineStateHistoryHandler_Handle(t *testing.T) {
	const controllerMachineID = "fm100ht-state-history"
	older := time.Date(2026, 12, 17, 11, 25, 54, 0, time.UTC)
	newer := older.Add(8 * time.Second)
	history := func(machineID string) *corev1.MachineStateHistories {
		return &corev1.MachineStateHistories{Histories: map[string]*corev1.MachineStateHistoryRecords{
			machineID: {Records: []*corev1.MachineEvent{
				{Event: `{"state": "created"}`, Version: "V1", Time: timestamppb.New(older)},
				{Event: `{"state": "ready"}`, Version: "V2", Time: timestamppb.New(newer)},
			}},
		}}
	}

	tests := []struct {
		name string
		// machine selects the Machine: "own", "other-provider" or "missing".
		machine    string
		roles      []string
		noUser     bool
		unregister bool
		response   *corev1.MachineStateHistories
		proxyError error
		wantStatus int
		wantCalls  int
		want       []model.APIMachineStateHistoryRecord
	}{
		{
			name:       "returns the newest state first",
			machine:    "own",
			response:   history(controllerMachineID),
			wantStatus: http.StatusOK,
			wantCalls:  1,
			want: []model.APIMachineStateHistoryRecord{
				{State: `{"state": "ready"}`, Version: "V2", Entered: &newer},
				{State: `{"state": "created"}`, Version: "V1", Entered: &older},
			},
		},
		{
			name:       "no record is an empty list",
			machine:    "own",
			response:   &corev1.MachineStateHistories{},
			wantStatus: http.StatusOK,
			wantCalls:  1,
			want:       []model.APIMachineStateHistoryRecord{},
		},
		{
			name:       "records of another Machine are not returned",
			machine:    "own",
			response:   history("fm100ht-other"),
			wantStatus: http.StatusOK,
			wantCalls:  1,
			want:       []model.APIMachineStateHistoryRecord{},
		},
		{
			name:       "core error is translated",
			machine:    "own",
			proxyError: swe.WrapErr(status.Error(codes.Internal, "query failed")),
			wantStatus: http.StatusInternalServerError,
			wantCalls:  1,
		},
		{name: "missing Machine", machine: "missing", wantStatus: http.StatusNotFound},
		{name: "Machine of another Provider", machine: "other-provider", wantStatus: http.StatusNotFound},
		{name: "Site is not registered", machine: "own", unregister: true, wantStatus: http.StatusBadRequest},
		{name: "tenant admin is forbidden", machine: "own", roles: []string{authz.TenantAdminRole}, wantStatus: http.StatusForbidden},
		{name: "user missing from request context", machine: "own", noUser: true, wantStatus: http.StatusInternalServerError},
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
			switch tt.machine {
			case "own":
				machineID = common.TestBuildMachine(t, dbSession, ip, site, nil, nil, cdbm.MachineStatusReady).ID
				controllerID := controllerMachineID
				_, err = cdbm.NewMachineDAO(dbSession).Update(ctx, nil, cdbm.MachineUpdateInput{
					MachineID:           machineID,
					ControllerMachineID: &controllerID,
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

			rec := httptest.NewRecorder()
			ec := echo.New().NewContext(httptest.NewRequest(http.MethodGet, "/", nil), rec)
			ec.SetParamNames("orgName", "id")
			ec.SetParamValues(org, machineID)
			if !tt.noUser {
				ec.Set("user", user)
			}

			h := NewGetMachineStateHistoryHandler(dbSession, scp)
			require.NoError(t, h.Handle(ec))

			require.Equal(t, tt.wantStatus, rec.Code)
			require.Len(t, proxiedReqs, tt.wantCalls)
			if tt.wantCalls == 0 {
				return
			}

			assert.Equal(t, corev1.Forge_FindMachineStateHistories_FullMethodName, proxiedReqs[0].FullMethod)
			var req corev1.MachineStateHistoriesRequest
			require.NoError(t, protojson.Unmarshal(proxiedReqs[0].RequestJSON, &req))
			require.Len(t, req.GetMachineIds(), 1)
			assert.Equal(t, controllerMachineID, req.GetMachineIds()[0].GetId())

			if tt.wantStatus == http.StatusOK {
				got := []model.APIMachineStateHistoryRecord(nil)
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &got))
				assert.Equal(t, tt.want, got)
			}
		})
	}
}
