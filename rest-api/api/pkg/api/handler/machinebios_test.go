// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	tmocks "go.temporal.io/sdk/mocks"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/types/known/structpb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	"github.com/NVIDIA/infra-controller/rest-api/sdk/standard"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

type machineBiosHandlerFixture struct {
	org            string
	machineID      string
	otherMachineID string
	user           interface{}
	proxiedReq     *grpcproxy.Request
	workflowResult *mock.Call
	router         *echo.Echo
}

func newMachineBiosHandlerFixture(t *testing.T) *machineBiosHandlerFixture {
	t.Helper()

	dbSession := common.TestInitDB(t)
	t.Cleanup(dbSession.Close)
	common.TestSetupSchema(t, dbSession)

	org := "test-org"
	user := common.TestBuildUser(t, dbSession, "test-starfleet-id", org, []string{authz.ProviderAdminRole})
	ip := common.TestBuildInfrastructureProvider(t, dbSession, "Test Infrastructure Provider", org, user)
	site := common.TestBuildSite(t, dbSession, ip, "Test Site", user)
	_, err := cdbm.NewSiteDAO(dbSession).Update(context.Background(), nil, cdbm.SiteUpdateInput{
		SiteID: site.ID,
		Status: cutil.GetPtr(cdbm.SiteStatusRegistered),
	})
	require.NoError(t, err)
	it := common.TestBuildInstanceType(t, dbSession, "test-instance-type", cutil.GetPtr(site.ID), site, nil, user)
	machine := common.TestBuildMachine(t, dbSession, ip, site, &it.ID, cutil.GetPtr("test-controller-machine-type"), cdbm.MachineStatusReady)

	otherOrg := "other-org"
	otherUser := common.TestBuildUser(t, dbSession, "other-starfleet-id", otherOrg, []string{authz.ProviderAdminRole})
	otherProvider := common.TestBuildInfrastructureProvider(t, dbSession, "Other Infrastructure Provider", otherOrg, otherUser)
	otherSite := common.TestBuildSite(t, dbSession, otherProvider, "Other Site", otherUser)
	otherIT := common.TestBuildInstanceType(t, dbSession, "other-instance-type", cutil.GetPtr(otherSite.ID), otherSite, nil, otherUser)
	otherMachine := common.TestBuildMachine(t, dbSession, otherProvider, otherSite, &otherIT.ID, cutil.GetPtr("test-controller-machine-type"), cdbm.MachineStatusReady)

	desiredVersion := "V2-T1764460800000000"
	appliedVersion := "V1-T1764374400000000"
	message := "the BIOS takes it at the next host restart"
	response := &corev1.MachineBiosSettings{
		DesiredVersion: &desiredVersion,
		AppliedVersion: &appliedVersion,
		Settings: []*corev1.MachineBiosSetting{{
			Name:    "LogicalProc",
			Desired: structpb.NewStringValue("Disabled"),
			Current: structpb.NewStringValue("Enabled"),
			State:   corev1.MachineBiosSettingState_MACHINE_BIOS_SETTING_STATE_PENDING,
			Message: &message,
		}, {
			Name:    "Processors_SVMMode",
			Desired: structpb.NewStringValue("Enabled"),
			Current: structpb.NewStringValue("Enabled"),
			State:   corev1.MachineBiosSettingState_MACHINE_BIOS_SETTING_STATE_APPLIED,
			Owned:   true,
		}},
	}
	fixture := &machineBiosHandlerFixture{
		org:            org,
		machineID:      machine.ID,
		otherMachineID: otherMachine.ID,
		user:           user,
		proxiedReq:     &grpcproxy.Request{},
	}
	wrun := &tmocks.WorkflowRun{}
	fixture.workflowResult = wrun.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		out := args.Get(1).(*grpcproxy.Response)
		respJSON, err := protojson.Marshal(response)
		require.NoError(t, err)
		out.ResponseJSON = respJSON
	}).Return(nil)
	tsc := &tmocks.Client{}
	tsc.On(
		"ExecuteWorkflow",
		mock.Anything,
		mock.Anything,
		grpcproxy.Core.WorkflowName,
		mock.MatchedBy(func(req grpcproxy.Request) bool {
			*fixture.proxiedReq = req
			return true
		}),
	).Return(wrun, nil)
	scp := sc.NewClientPool(nil)
	scp.IDClientMap[site.ID.String()] = tsc

	get := NewGetMachineBiosSettingsHandler(dbSession, scp, common.GetTestConfig())
	set := NewCreateOrUpdateMachineBiosSettingsHandler(dbSession, scp, common.GetTestConfig())
	fixture.router = echo.New()
	withUser := func(handle echo.HandlerFunc) echo.HandlerFunc {
		return func(c echo.Context) error {
			c.Set("user", fixture.user)
			return handle(c)
		}
	}
	fixture.router.GET("/v2/org/:orgName/nico/machine/:id/bios", withUser(get.Handle))
	fixture.router.PUT("/v2/org/:orgName/nico/machine/:id/bios", withUser(set.Handle))
	return fixture
}

func (f *machineBiosHandlerFixture) client(t *testing.T) *standard.APIClient {
	t.Helper()
	server := httptest.NewServer(f.router)
	t.Cleanup(server.Close)
	cfg := standard.NewConfiguration()
	cfg.Servers = standard.ServerConfigurations{{URL: server.URL}}
	return standard.NewAPIClient(cfg)
}

func providerViewer(org string) *cdbm.User {
	return &cdbm.User{OrgData: cdbm.OrgData{org: cdbm.Org{
		Name:  org,
		Roles: []string{authz.ProviderViewerRole},
	}}}
}

func assertMachineBiosSettingsResponse(t *testing.T, settings *standard.MachineBiosSettings) {
	t.Helper()
	require.NotNil(t, settings)
	assert.Equal(t, "V2-T1764460800000000", settings.GetDesiredVersion())
	assert.Equal(t, "V1-T1764374400000000", settings.GetAppliedVersion())
	require.Len(t, settings.GetSettings(), 2)
	setting := settings.GetSettings()[0]
	assert.False(t, setting.GetOwned())
	owned := settings.GetSettings()[1]
	assert.Equal(t, "Processors_SVMMode", owned.GetName())
	assert.True(t, owned.GetOwned())
	assert.Equal(t, "LogicalProc", setting.GetName())
	desired := setting.GetDesired()
	current := setting.GetCurrent()
	require.NotNil(t, desired.String)
	require.NotNil(t, current.String)
	assert.Equal(t, "Disabled", *desired.String)
	assert.Equal(t, "Enabled", *current.String)
	assert.Equal(t, string(model.MachineBiosSettingStatePending), setting.GetState())
	assert.Equal(t, "the BIOS takes it at the next host restart", setting.GetMessage())
}

func TestGetMachineBiosSettingsHandler_Handle(t *testing.T) {
	tests := []struct {
		name       string
		machineID  func(f *machineBiosHandlerFixture) string
		user       func(f *machineBiosHandlerFixture) interface{}
		wantStatus int
	}{
		{name: "a provider admin reads the settings through Core", wantStatus: http.StatusOK},
		{
			name:       "a provider viewer is refused",
			user:       func(f *machineBiosHandlerFixture) interface{} { return providerViewer(f.org) },
			wantStatus: http.StatusForbidden,
		},
		{
			name:       "an unknown machine is not found",
			machineID:  func(*machineBiosHandlerFixture) string { return "missing-machine" },
			wantStatus: http.StatusNotFound,
		},
		{
			name:       "another provider's machine is not found",
			machineID:  func(f *machineBiosHandlerFixture) string { return f.otherMachineID },
			wantStatus: http.StatusNotFound,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			fixture := newMachineBiosHandlerFixture(t)
			machineID := fixture.machineID
			if tt.machineID != nil {
				machineID = tt.machineID(fixture)
			}
			if tt.user != nil {
				fixture.user = tt.user(fixture)
			}

			settings, resp, _ := fixture.client(t).MachineAPI.GetMachineBiosSettings(t.Context(), fixture.org, machineID).Execute()
			require.NotNil(t, resp)
			assert.Equal(t, tt.wantStatus, resp.StatusCode)
			if tt.wantStatus != http.StatusOK {
				assert.Empty(t, fixture.proxiedReq.FullMethod)
				return
			}
			assert.Equal(t, corev1.Forge_GetMachineBiosSettings_FullMethodName, fixture.proxiedReq.FullMethod)
			var coreReq corev1.GetMachineBiosSettingsRequest
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReq.RequestJSON, &coreReq))
			assert.Equal(t, fixture.machineID, coreReq.GetMachineId().GetId())
			assertMachineBiosSettingsResponse(t, settings)
		})
	}
}

func TestCreateOrUpdateMachineBiosSettingsHandler_Handle(t *testing.T) {
	text := func(value string) standard.MachineBiosSettingValue {
		return standard.StringAsMachineBiosSettingValue(&value)
	}
	number := func(value float64) standard.MachineBiosSettingValue {
		return standard.Float64AsMachineBiosSettingValue(&value)
	}
	tests := []struct {
		name       string
		body       string
		settings   map[string]standard.MachineBiosSettingValue
		machineID  func(f *machineBiosHandlerFixture) string
		user       func(f *machineBiosHandlerFixture) interface{}
		coreError  error
		wantStatus int
		wantProto  map[string]interface{}
	}{
		{
			name:       "a provider admin sets the settings through Core",
			settings:   map[string]standard.MachineBiosSettingValue{"LogicalProc": text("Disabled"), "NumaNodesPerSocket": number(2)},
			wantStatus: http.StatusOK,
			wantProto:  map[string]interface{}{"LogicalProc": "Disabled", "NumaNodesPerSocket": float64(2)},
		},
		{
			name:       "an empty map clears the settings",
			settings:   map[string]standard.MachineBiosSettingValue{},
			wantStatus: http.StatusOK,
			wantProto:  map[string]interface{}{},
		},
		{
			name:       "Core refuses a setting NICo machine setup owns",
			settings:   map[string]standard.MachineBiosSettingValue{"Processors_SVMMode": text("Disabled")},
			coreError:  status.Error(codes.InvalidArgument, "Processors_SVMMode is set by NICo machine setup and cannot be changed"),
			wantStatus: http.StatusBadRequest,
		},
		{
			name:       "settings are required",
			body:       `{}`,
			wantStatus: http.StatusBadRequest,
		},
		{
			name:       "an object value is refused",
			body:       `{"settings": {"LogicalProc": {"value": "Disabled"}}}`,
			wantStatus: http.StatusBadRequest,
		},
		{
			name:       "a provider viewer is refused",
			settings:   map[string]standard.MachineBiosSettingValue{"LogicalProc": text("Disabled")},
			user:       func(f *machineBiosHandlerFixture) interface{} { return providerViewer(f.org) },
			wantStatus: http.StatusForbidden,
		},
		{
			name:       "an unknown machine is not found",
			settings:   map[string]standard.MachineBiosSettingValue{"LogicalProc": text("Disabled")},
			machineID:  func(*machineBiosHandlerFixture) string { return "missing-machine" },
			wantStatus: http.StatusNotFound,
		},
		{
			name:       "another provider's machine is not found",
			settings:   map[string]standard.MachineBiosSettingValue{"LogicalProc": text("Disabled")},
			machineID:  func(f *machineBiosHandlerFixture) string { return f.otherMachineID },
			wantStatus: http.StatusNotFound,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			fixture := newMachineBiosHandlerFixture(t)
			machineID := fixture.machineID
			if tt.machineID != nil {
				machineID = tt.machineID(fixture)
			}
			if tt.user != nil {
				fixture.user = tt.user(fixture)
			}
			if tt.coreError != nil {
				fixture.workflowResult.Return(swe.WrapErr(tt.coreError))
			}

			var code int
			var body string
			var settings *standard.MachineBiosSettings
			if tt.body != "" {
				req := httptest.NewRequest(http.MethodPut, "/v2/org/"+fixture.org+"/nico/machine/"+machineID+"/bios", strings.NewReader(tt.body))
				req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
				rec := httptest.NewRecorder()
				fixture.router.ServeHTTP(rec, req)
				code = rec.Code
			} else {
				var resp *http.Response
				var err error
				settings, resp, err = fixture.client(t).MachineAPI.SetMachineBiosSettings(t.Context(), fixture.org, machineID).
					MachineBiosSettingsUpdateRequest(standard.MachineBiosSettingsUpdateRequest{Settings: tt.settings}).Execute()
				require.NotNil(t, resp)
				code = resp.StatusCode
				var apiError *standard.GenericOpenAPIError
				if errors.As(err, &apiError) {
					body = string(apiError.Body())
				}
			}
			assert.Equal(t, tt.wantStatus, code)
			if tt.coreError != nil {
				assert.Equal(t, corev1.Forge_SetMachineBiosSettings_FullMethodName, fixture.proxiedReq.FullMethod)
				assert.Contains(t, body, "Processors_SVMMode is set by NICo machine setup and cannot be changed")
				return
			}
			if tt.wantStatus != http.StatusOK {
				assert.Empty(t, fixture.proxiedReq.FullMethod)
				return
			}
			assert.Equal(t, corev1.Forge_SetMachineBiosSettings_FullMethodName, fixture.proxiedReq.FullMethod)
			assert.Empty(t, fixture.proxiedReq.EncryptedSecrets)
			var coreReq corev1.SetMachineBiosSettingsRequest
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReq.RequestJSON, &coreReq))
			assert.Equal(t, fixture.machineID, coreReq.GetMachineId().GetId())
			got := map[string]interface{}{}
			for name, value := range coreReq.GetSettings() {
				got[name] = value.AsInterface()
			}
			assert.Equal(t, tt.wantProto, got)
			assertMachineBiosSettingsResponse(t, settings)
		})
	}
}
