// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"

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
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	testMachineValidationPluginTestID  = "forge_dcgm-diag"
	testMachineValidationPluginVersion = "V2-T1764547200000000"
)

type machineValidationTestRevisionFixture struct {
	dbSession   *cdb.Session
	org         string
	admin       *cdbm.User
	viewer      *cdbm.User
	siteID      string
	otherSiteID string
	scp         *sc.ClientPool
}

func newMachineValidationTestRevisionFixture(t *testing.T) machineValidationTestRevisionFixture {
	t.Helper()

	dbSession := common.TestInitDB(t)
	t.Cleanup(dbSession.Close)
	common.TestSetupSchema(t, dbSession)

	org := "test-org"
	admin := common.TestBuildUser(t, dbSession, "admin-starfleet-id", org, []string{authz.ProviderAdminRole})
	viewer := common.TestBuildUser(t, dbSession, "viewer-starfleet-id", org, []string{authz.ProviderViewerRole})
	provider := common.TestBuildInfrastructureProvider(t, dbSession, "Test Infrastructure Provider", org, admin)
	site := common.TestBuildSite(t, dbSession, provider, "Test Site", admin)

	otherOrg := "other-org"
	otherAdmin := common.TestBuildUser(t, dbSession, "other-starfleet-id", otherOrg, []string{authz.ProviderAdminRole})
	otherProvider := common.TestBuildInfrastructureProvider(t, dbSession, "Other Infrastructure Provider", otherOrg, otherAdmin)
	otherSite := common.TestBuildSite(t, dbSession, otherProvider, "Other Site", otherAdmin)

	return machineValidationTestRevisionFixture{
		dbSession:   dbSession,
		org:         org,
		admin:       admin,
		viewer:      viewer,
		siteID:      site.ID.String(),
		otherSiteID: otherSite.ID.String(),
		scp:         sc.NewClientPool(nil),
	}
}

type machineValidationTestRevisionCalls struct {
	proxied *grpcproxy.Request
	reread  *corev1.MachineValidationTestsGetRequest
}

func (f machineValidationTestRevisionFixture) mockSite(t *testing.T, coreErr error, revision *corev1.MachineValidationTest) *machineValidationTestRevisionCalls {
	t.Helper()

	calls := &machineValidationTestRevisionCalls{proxied: &grpcproxy.Request{}}

	proxyRun := &tmocks.WorkflowRun{}
	proxyRun.On("Get", mock.Anything, mock.Anything).Return(coreErr)

	rereadRun := &tmocks.WorkflowRun{}
	rereadRun.On("GetID").Return("machine-validation-test-get")
	rereadRun.On("Get", mock.Anything, mock.Anything).Return(func(_ context.Context, value interface{}) error {
		response := value.(**corev1.MachineValidationTestsGetResponse)
		*response = &corev1.MachineValidationTestsGetResponse{Tests: []*corev1.MachineValidationTest{revision}}
		return nil
	})

	siteClient := &tmocks.Client{}
	siteClient.On(
		"ExecuteWorkflow",
		mock.Anything,
		mock.Anything,
		grpcproxy.Core.WorkflowName,
		mock.MatchedBy(func(request grpcproxy.Request) bool {
			*calls.proxied = request
			return true
		}),
	).Return(proxyRun, nil)
	siteClient.On(
		"ExecuteWorkflow",
		mock.Anything,
		mock.Anything,
		"GetMachineValidationTests",
		mock.MatchedBy(func(request *corev1.MachineValidationTestsGetRequest) bool {
			calls.reread = request
			return true
		}),
	).Return(rereadRun, nil)

	f.scp.IDClientMap[f.siteID] = siteClient
	return calls
}

type machineValidationTestRevisionCase struct {
	name        string
	viewer      bool
	foreignSite bool
	coreErr     error
	wantStatus  int
	wantMessage string
}

func runMachineValidationTestRevisionAction(t *testing.T, newHandler func(*cdb.Session, *sc.ClientPool) echo.HandlerFunc, wantMethod string, wantRequest proto.Message) {
	t.Helper()

	fixture := newMachineValidationTestRevisionFixture(t)
	revision := &corev1.MachineValidationTest{
		TestId:           testMachineValidationPluginTestID,
		Version:          testMachineValidationPluginVersion,
		Name:             "dcgm-diag",
		Verified:         true,
		IsEnabled:        true,
		FullHostApproved: true,
		Plugin: &corev1.MachineValidationPlugin{
			Image:          "nvcr.io/nvidia/dcgm:4.2.3",
			Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
			ParametersJson: `{"level":3}`,
			HostAccessFull: true,
		},
	}

	tests := []machineValidationTestRevisionCase{
		{name: "success proxies the Core method and returns the revision", wantStatus: http.StatusOK},
		{name: "Provider Viewer role is denied", viewer: true, wantStatus: http.StatusForbidden, wantMessage: "Provider Admin role"},
		{name: "Site of another Provider is rejected", foreignSite: true, wantStatus: http.StatusBadRequest, wantMessage: "doesn't belong to current org's Provider"},
		{name: "Core error passes through", coreErr: testMachineCoreFailure(status.Error(codes.NotFound, "machine validation test forge_dcgm-diag revision V2-T1764547200000000 was not found")), wantStatus: http.StatusNotFound, wantMessage: "was not found"},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			calls := fixture.mockSite(t, tc.coreErr, revision)

			user := fixture.admin
			if tc.viewer {
				user = fixture.viewer
			}
			siteID := fixture.siteID
			if tc.foreignSite {
				siteID = fixture.otherSiteID
			}

			e := echo.New()
			request := httptest.NewRequest(http.MethodPost, "/", nil)
			recorder := httptest.NewRecorder()
			ec := e.NewContext(request, recorder)
			ec.SetParamNames("orgName", "siteID", "id", "version")
			ec.SetParamValues(fixture.org, siteID, testMachineValidationPluginTestID, testMachineValidationPluginVersion)
			ec.Set("user", user)

			require.NoError(t, newHandler(fixture.dbSession, fixture.scp)(ec))
			assert.Equal(t, tc.wantStatus, recorder.Code)
			if tc.wantMessage != "" {
				assert.Contains(t, recorder.Body.String(), tc.wantMessage)
			}

			if tc.viewer || tc.foreignSite {
				assert.Empty(t, calls.proxied.FullMethod)
				return
			}

			assert.Equal(t, wantMethod, calls.proxied.FullMethod)
			assert.Empty(t, calls.proxied.EncryptedSecrets)
			gotRequest := wantRequest.ProtoReflect().New().Interface()
			require.NoError(t, protojson.Unmarshal(calls.proxied.RequestJSON, gotRequest))
			assert.True(t, proto.Equal(wantRequest, gotRequest), "got %v", gotRequest)

			if tc.coreErr != nil {
				return
			}

			assert.Equal(t, testMachineValidationPluginTestID, calls.reread.GetTestId())
			assert.Equal(t, testMachineValidationPluginVersion, calls.reread.GetVersion())

			var apiResponse model.APIMachineValidationTest
			require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &apiResponse))
			assert.Equal(t, testMachineValidationPluginTestID, apiResponse.TestID)
			assert.Equal(t, testMachineValidationPluginVersion, apiResponse.Version)
			assert.True(t, apiResponse.IsVerified)
			assert.True(t, apiResponse.IsEnabled)
			assert.True(t, apiResponse.FullHostApproved)
			require.NotNil(t, apiResponse.Plugin)
			assert.Equal(t, "nvcr.io/nvidia/dcgm:4.2.3", apiResponse.Plugin.Image)
			assert.Equal(t, []string{"/usr/bin/dcgmi", "diag"}, apiResponse.Plugin.Entrypoint)
			assert.Equal(t, map[string]interface{}{"level": float64(3)}, apiResponse.Plugin.Parameters)
			assert.True(t, apiResponse.Plugin.HostAccessFull)
		})
	}
}

func TestVerifyMachineValidationTestHandler_Handle(t *testing.T) {
	runMachineValidationTestRevisionAction(t,
		func(dbSession *cdb.Session, scp *sc.ClientPool) echo.HandlerFunc {
			return NewVerifyMachineValidationTestHandler(dbSession, scp).Handle
		},
		corev1.Forge_MachineValidationTestVerfied_FullMethodName,
		&corev1.MachineValidationTestVerfiedRequest{TestId: testMachineValidationPluginTestID, Version: testMachineValidationPluginVersion},
	)
}

func TestApproveFullHostMachineValidationTestHandler_Handle(t *testing.T) {
	runMachineValidationTestRevisionAction(t,
		func(dbSession *cdb.Session, scp *sc.ClientPool) echo.HandlerFunc {
			return NewApproveFullHostMachineValidationTestHandler(dbSession, scp).Handle
		},
		corev1.Forge_MachineValidationTestApproveFullHost_FullMethodName,
		&corev1.MachineValidationTestFullHostApprovalRequest{TestId: testMachineValidationPluginTestID, Version: testMachineValidationPluginVersion},
	)
}

func TestEnableMachineValidationTestHandler_Handle(t *testing.T) {
	runMachineValidationTestRevisionAction(t,
		func(dbSession *cdb.Session, scp *sc.ClientPool) echo.HandlerFunc {
			return NewEnableMachineValidationTestHandler(dbSession, scp).Handle
		},
		corev1.Forge_MachineValidationTestEnableDisableTest_FullMethodName,
		&corev1.MachineValidationTestEnableDisableTestRequest{TestId: testMachineValidationPluginTestID, Version: testMachineValidationPluginVersion, IsEnabled: true},
	)
}

func TestDisableMachineValidationTestHandler_Handle(t *testing.T) {
	runMachineValidationTestRevisionAction(t,
		func(dbSession *cdb.Session, scp *sc.ClientPool) echo.HandlerFunc {
			return NewDisableMachineValidationTestHandler(dbSession, scp).Handle
		},
		corev1.Forge_MachineValidationTestEnableDisableTest_FullMethodName,
		&corev1.MachineValidationTestEnableDisableTestRequest{TestId: testMachineValidationPluginTestID, Version: testMachineValidationPluginVersion, IsEnabled: false},
	)
}
