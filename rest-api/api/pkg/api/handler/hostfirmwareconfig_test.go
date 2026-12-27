// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
	"context"
	"encoding/json"
	"net"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	commonpb "go.temporal.io/api/common/v1"
	"go.temporal.io/sdk/converter"
	tmocks "go.temporal.io/sdk/mocks"
	tp "go.temporal.io/sdk/temporal"
	"go.temporal.io/sdk/testsuite"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swactivity "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/activity"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	swclient "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
	swutil "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/util"
	swworkflow "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/workflow"
)

// TestCreateOrUpdateHostFirmwareConfigHandler_Handle protects response status,
// authorization and validation before requests can start a Core workflow.
func TestCreateOrUpdateHostFirmwareConfigHandler_Handle(t *testing.T) {
	cases := []struct {
		name  string
		check func(*testing.T)
	}{
		{name: "create", check: func(t *testing.T) {
			fixture := newHostFirmwareConfigHandlerFixture(t, hostFirmwareConfigHandlerFixtureOptions{
				responseProto: hostFirmwareConfigProtoResponse(t, true),
			})

			rec, proxiedReq := fixture.put(t, validHostFirmwareUpsertRequest(fixture.siteID))
			assert.Equal(t, http.StatusCreated, rec.Code)
			fixture.temporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)

			var resp model.APIHostFirmwareConfig
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &resp))
			assert.Equal(t, hostFirmwareArtifactURL, resp.Components[0].Firmware[0].Artifacts[0].URL)

			assert.Equal(t, upsertHostFirmwareConfigMethod, proxiedReq.FullMethod)
			assert.NotContains(t, string(proxiedReq.RequestJSON), hostFirmwareArtifactURL)
			assert.Equal(t, []string{"components"}, proxiedReq.ResponseSecretFields)
			requestJSON, err := grpcproxy.MergeSecrets(proxiedReq.RequestJSON, cutil.DecryptData(proxiedReq.EncryptedSecrets, fixture.siteID))
			require.NoError(t, err)
			var coreReq corev1.UpsertHostFirmwareConfigRequest
			require.NoError(t, protojson.Unmarshal(requestJSON, &coreReq))
			assert.Equal(t, hostFirmwareArtifactURL, coreReq.Components[0].Firmware[0].Artifacts[0].Url)
		}},

		{name: "URLs stay out of Temporal payloads through the site proxy", check: func(t *testing.T) {
			const scriptURL = "https://token:synthetic-secret@firmware.example.invalid/upgrade.sh"
			const sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
			core := &hostFirmwareCore{response: hostFirmwareConfigProtoResponse(t, true)}
			var recorded []byte
			fixture := newHostFirmwareConfigHandlerFixture(t, hostFirmwareConfigHandlerFixtureOptions{
				runOnSite: func(siteID string, req grpcproxy.Request) grpcproxy.Response {
					resp, payloads := runCoreProxyOnSite(t, core, siteID, req)
					recorded = payloads
					return resp
				},
			})

			apiReq := validHostFirmwareUpsertRequest(fixture.siteID)
			version := &apiReq.Components[0].Firmware[0]
			version.Artifacts[0].Sha256 = cutil.GetPtr(sha256)
			version.UpgradeScript = &model.APIHostFirmwareUpgradeScript{
				URL:                            scriptURL,
				Sha256:                         sha256,
				ExecutionTimeoutSeconds:        600,
				ArtifactDownloadTimeoutSeconds: 300,
			}

			rec, _ := fixture.put(t, apiReq)
			require.Equal(t, http.StatusCreated, rec.Code, rec.Body.String())

			require.NotEmpty(t, recorded)
			assert.NotContains(t, string(recorded), "synthetic-secret")

			coreVersion := core.request.GetComponents()[0].GetFirmware()[0]
			assert.Equal(t, hostFirmwareArtifactURL, coreVersion.GetArtifacts()[0].GetUrl())
			assert.Equal(t, scriptURL, coreVersion.GetUpgradeScript().GetUrl())

			var resp model.APIHostFirmwareConfig
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &resp))
			assert.Equal(t, hostFirmwareArtifactURL, resp.Components[0].Firmware[0].Artifacts[0].URL)
			assert.Equal(t, scriptURL, resp.Components[0].Firmware[0].UpgradeScript.URL)
		}},
		{name: "undecryptable site response secrets are a server error", check: func(t *testing.T) {
			fixture := newHostFirmwareConfigHandlerFixture(t, hostFirmwareConfigHandlerFixtureOptions{
				runOnSite: func(string, grpcproxy.Request) grpcproxy.Response {
					responseJSON, err := grpcproxy.AttachEncryptedSecrets([]byte(`{}`), []byte("not ciphertext from this site"))
					require.NoError(t, err)
					return grpcproxy.Response{ResponseJSON: responseJSON}
				},
			})

			rec, _ := fixture.put(t, validHostFirmwareUpsertRequest(fixture.siteID))
			assert.Equal(t, http.StatusInternalServerError, rec.Code)
			assert.Contains(t, rec.Body.String(), "Failed to decode Core proxy response")
		}},
		{name: "update", check: func(t *testing.T) {
			fixture := newHostFirmwareConfigHandlerFixture(t, hostFirmwareConfigHandlerFixtureOptions{
				responseProto: hostFirmwareConfigProtoResponse(t, false),
			})

			rec, _ := fixture.put(t, validHostFirmwareUpsertRequest(fixture.siteID))
			assert.Equal(t, http.StatusOK, rec.Code)
		}},

		{name: "reject before dispatch", check: func(t *testing.T) {
			fixture := newHostFirmwareConfigHandlerFixture(t, hostFirmwareConfigHandlerFixtureOptions{})
			cases := []struct {
				name      string
				mutate    func(*model.APIHostFirmwareConfigCreateOrUpdateRequest)
				errorText string
			}{
				// Required components are checked before any workflow starts.
				{name: "missing components", mutate: func(r *model.APIHostFirmwareConfigCreateOrUpdateRequest) { r.Components = nil }, errorText: "components"},
				// Writable ordering leaves the component as the only invalid field.
				{name: "Cx8 component", mutate: func(r *model.APIHostFirmwareConfigCreateOrUpdateRequest) {
					r.Components[0].Type = model.HostFirmwareComponentTypeCx8
				}, errorText: "components"},
			}
			for _, tc := range cases {
				t.Run(tc.name, func(t *testing.T) {
					request := validHostFirmwareUpsertRequest(fixture.siteID)
					tc.mutate(&request)

					rec, _ := fixture.put(t, request)

					assert.Equal(t, http.StatusBadRequest, rec.Code)
					assert.Contains(t, rec.Body.String(), tc.errorText)
					fixture.temporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 0)
				})
			}
		}},

		{name: "provider authorization", check: func(t *testing.T) {
			fixture := newHostFirmwareConfigHandlerFixture(t, hostFirmwareConfigHandlerFixtureOptions{
				roles: []string{authz.TenantAdminRole},
			})

			rec, _ := fixture.put(t, validHostFirmwareUpsertRequest(fixture.siteID))
			assert.Equal(t, http.StatusForbidden, rec.Code)
			fixture.temporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 0)
		}},

		{name: "Core error", check: func(t *testing.T) {
			grpcErr := status.Error(codes.InvalidArgument, "model is required")
			fixture := newHostFirmwareConfigHandlerFixture(t, hostFirmwareConfigHandlerFixtureOptions{
				getErr: tp.NewApplicationErrorWithCause("model is required", swe.ErrTypeNICoInvalidArgument, grpcErr),
			})

			rec, _ := fixture.put(t, validHostFirmwareUpsertRequest(fixture.siteID))
			assert.Equal(t, http.StatusBadRequest, rec.Code)
			assert.Contains(t, rec.Body.String(), "model is required")
		}},
	}
	for _, tc := range cases {
		t.Run(tc.name, tc.check)
	}
}

func TestDeleteHostFirmwareConfigHandler_success(t *testing.T) {
	fixture := newHostFirmwareConfigHandlerFixture(t, hostFirmwareConfigHandlerFixtureOptions{})

	rec, proxiedReq := fixture.delete(t, model.APIHostFirmwareConfigDeleteRequest{
		SiteID: fixture.siteID,
		Vendor: "Nvidia",
		Model:  "DGXH100",
	})
	assert.Equal(t, http.StatusNoContent, rec.Code)
	assert.Empty(t, rec.Body.String())

	var coreReq corev1.DeleteHostFirmwareConfigRequest
	require.NoError(t, protojson.Unmarshal(proxiedReq.RequestJSON, &coreReq))
}

func TestDeleteHostFirmwareConfigHandler_rejectsInvalidRequest(t *testing.T) {
	fixture := newHostFirmwareConfigHandlerFixture(t, hostFirmwareConfigHandlerFixtureOptions{})

	rec, _ := fixture.delete(t, model.APIHostFirmwareConfigDeleteRequest{
		SiteID: fixture.siteID,
		Vendor: "Nvidia",
	})
	assert.Equal(t, http.StatusBadRequest, rec.Code)
}

func TestDeleteHostFirmwareConfigHandler_surfacesCoreGRPCError(t *testing.T) {
	grpcErr := status.Error(codes.NotFound, "host firmware config not found")
	fixture := newHostFirmwareConfigHandlerFixture(t, hostFirmwareConfigHandlerFixtureOptions{
		getErr: tp.NewApplicationErrorWithCause("host firmware config not found", swe.ErrTypeNICoObjectNotFound, grpcErr),
	})

	rec, _ := fixture.delete(t, model.APIHostFirmwareConfigDeleteRequest{
		SiteID: fixture.siteID,
		Vendor: "Nvidia",
		Model:  "DGXH100",
	})
	assert.Equal(t, http.StatusNotFound, rec.Code)
	assert.Contains(t, rec.Body.String(), "host firmware config not found")
}

type hostFirmwareConfigHandlerFixtureOptions struct {
	roles         []string
	user          *cdbm.User
	getErr        error
	responseProto *corev1.HostFirmwareConfigResponse
	// runOnSite, when set, produces the workflow result from the proxied
	// request in place of responseProto.
	runOnSite func(siteID string, req grpcproxy.Request) grpcproxy.Response
}

type hostFirmwareConfigHandlerFixture struct {
	org                 string
	siteID              string
	user                *cdbm.User
	createUpdateHandler CreateOrUpdateHostFirmwareConfigHandler
	deleteHandler       DeleteHostFirmwareConfigHandler
	proxiedReq          *grpcproxy.Request
	temporalClient      *tmocks.Client
}

func newHostFirmwareConfigHandlerFixture(t *testing.T, opts hostFirmwareConfigHandlerFixtureOptions) hostFirmwareConfigHandlerFixture {
	t.Helper()

	dbSession := common.TestInitDB(t)
	t.Cleanup(dbSession.Close)
	common.TestSetupSchema(t, dbSession)

	org := "test-org"
	user := opts.user
	if user == nil {
		roles := opts.roles
		if roles == nil {
			roles = []string{authz.ProviderAdminRole}
		}
		user = common.TestBuildUser(t, dbSession, uuid.NewString(), org, roles)
	}
	ip := common.TestBuildInfrastructureProvider(t, dbSession, "Test Infrastructure Provider", org, user)
	site := common.TestBuildSite(t, dbSession, ip, "Test Site", user)
	sDAO := cdbm.NewSiteDAO(dbSession)
	_, err := sDAO.Update(context.Background(), nil, cdbm.SiteUpdateInput{
		SiteID: site.ID,
		Status: cutil.GetPtr(cdbm.SiteStatusRegistered),
	})
	require.NoError(t, err)

	siteID := site.ID.String()

	proxiedReq := &grpcproxy.Request{}
	wrun := &tmocks.WorkflowRun{}
	if opts.getErr != nil {
		wrun.On("Get", mock.Anything, mock.Anything).Return(opts.getErr)
	} else {
		var responseJSON []byte
		if opts.responseProto != nil {
			var err error
			responseJSON, err = protojson.Marshal(opts.responseProto)
			require.NoError(t, err)
		}
		wrun.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
			out, ok := args.Get(1).(*grpcproxy.Response)
			require.True(t, ok)
			if opts.runOnSite != nil {
				*out = opts.runOnSite(siteID, *proxiedReq)
				return
			}
			out.ResponseJSON = responseJSON
			// Return the response the way the site activity does.
			if len(proxiedReq.ResponseSecretFields) > 0 {
				redacted, secretsJSON, err := grpcproxy.RedactSecrets(responseJSON, proxiedReq.ResponseSecretFields)
				require.NoError(t, err)
				require.NotContains(t, string(redacted), hostFirmwareArtifactURL)
				out.ResponseJSON, err = grpcproxy.AttachEncryptedSecrets(redacted, cutil.EncryptData(secretsJSON, siteID))
				require.NoError(t, err)
			}
		}).Return(nil)
	}

	tsc := &tmocks.Client{}
	tsc.On(
		"ExecuteWorkflow",
		mock.Anything,
		mock.Anything,
		grpcproxy.Core.WorkflowName,
		mock.MatchedBy(func(req grpcproxy.Request) bool {
			*proxiedReq = req
			return true
		}),
	).Return(wrun, nil)

	scp := sc.NewClientPool(nil)
	scp.IDClientMap[site.ID.String()] = tsc

	return hostFirmwareConfigHandlerFixture{
		org:                 org,
		siteID:              siteID,
		user:                user,
		createUpdateHandler: NewCreateOrUpdateHostFirmwareConfigHandler(dbSession, scp),
		deleteHandler:       NewDeleteHostFirmwareConfigHandler(dbSession, scp),
		proxiedReq:          proxiedReq,
		temporalClient:      tsc,
	}
}

func (f hostFirmwareConfigHandlerFixture) put(t *testing.T, apiReq model.APIHostFirmwareConfigCreateOrUpdateRequest) (*httptest.ResponseRecorder, grpcproxy.Request) {
	t.Helper()
	rec := f.doRequest(t, http.MethodPut, apiReq, f.createUpdateHandler.Handle)
	return rec, *f.proxiedReq
}

func (f hostFirmwareConfigHandlerFixture) delete(t *testing.T, apiReq model.APIHostFirmwareConfigDeleteRequest) (*httptest.ResponseRecorder, grpcproxy.Request) {
	t.Helper()
	rec := f.doRequest(t, http.MethodDelete, apiReq, f.deleteHandler.Handle)
	return rec, *f.proxiedReq
}

func (f hostFirmwareConfigHandlerFixture) doRequest(t *testing.T, method string, apiReq any, handler func(echo.Context) error) *httptest.ResponseRecorder {
	t.Helper()

	body, err := json.Marshal(apiReq)
	require.NoError(t, err)

	e := echo.New()
	req := httptest.NewRequest(method, "/", bytes.NewReader(body))
	req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
	rec := httptest.NewRecorder()
	ec := e.NewContext(req, rec)
	ec.SetParamNames("orgName")
	ec.SetParamValues(f.org)
	ec.Set("user", f.user)

	require.NoError(t, handler(ec))
	return rec
}

// hostFirmwareCore stands in for NICo Core: it records the upsert it receives
// and echoes its firmware versions back, as Core does.
type hostFirmwareCore struct {
	corev1.UnimplementedForgeServer
	request  *corev1.UpsertHostFirmwareConfigRequest
	response *corev1.HostFirmwareConfigResponse
}

func (c *hostFirmwareCore) Version(context.Context, *corev1.VersionRequest) (*corev1.BuildInfo, error) {
	return &corev1.BuildInfo{}, nil
}

func (c *hostFirmwareCore) UpsertHostFirmwareConfig(_ context.Context, req *corev1.UpsertHostFirmwareConfigRequest) (*corev1.HostFirmwareConfigResponse, error) {
	c.request = req
	c.response.Components[0].Firmware = req.GetComponents()[0].GetFirmware()
	return c.response, nil
}

// recordingDataConverter keeps the bytes of every payload Temporal encodes
// while an execution runs.
type recordingDataConverter struct {
	converter.DataConverter
	mu       sync.Mutex
	recorded []byte
}

func (c *recordingDataConverter) ToPayload(value any) (*commonpb.Payload, error) {
	payload, err := c.DataConverter.ToPayload(value)
	c.record(payload)
	return payload, err
}

func (c *recordingDataConverter) ToPayloads(values ...any) (*commonpb.Payloads, error) {
	payloads, err := c.DataConverter.ToPayloads(values...)
	c.record(payloads.GetPayloads()...)
	return payloads, err
}

func (c *recordingDataConverter) record(payloads ...*commonpb.Payload) {
	c.mu.Lock()
	defer c.mu.Unlock()
	for _, payload := range payloads {
		c.recorded = append(c.recorded, payload.GetData()...)
	}
}

// runCoreProxyOnSite runs the site's Core proxy workflow and activity against
// core over gRPC. It returns the workflow result and the bytes of every payload
// Temporal encoded during the execution.
func runCoreProxyOnSite(t *testing.T, core corev1.ForgeServer, siteID string, req grpcproxy.Request) (grpcproxy.Response, []byte) {
	t.Helper()

	listener, err := net.Listen("tcp", "127.0.0.1:0")
	require.NoError(t, err)
	server := grpc.NewServer()
	corev1.RegisterForgeServer(server, core)
	go func() { _ = server.Serve(listener) }()
	t.Cleanup(server.Stop)

	coreConfig := &swclient.CoreGrpcClientConfig{Address: listener.Addr().String(), Secure: swclient.InsecureGrpc}
	coreClient, err := swclient.NewCoreGrpcClient(coreConfig)
	require.NoError(t, err)
	t.Cleanup(func() { _ = coreClient.Close() })
	atomicClient := swclient.NewCoreGrpcAtomicClient(coreConfig)
	atomicClient.SwapClient(coreClient)
	manager := swactivity.NewManageCoreProxy(atomicClient, siteID)

	dataConverter := &recordingDataConverter{DataConverter: swutil.NewTemporalDataConverter()}
	var suite testsuite.WorkflowTestSuite
	env := suite.NewTestWorkflowEnvironment()
	env.SetDataConverter(dataConverter)
	env.RegisterActivity(manager.InvokeCoreGRPCOnSite)
	env.ExecuteWorkflow(swworkflow.InvokeCoreGRPC, req)
	require.True(t, env.IsWorkflowCompleted())
	require.NoError(t, env.GetWorkflowError())
	var resp grpcproxy.Response
	require.NoError(t, env.GetWorkflowResult(&resp))

	// The workflow input, the activity input and the activity result.
	require.GreaterOrEqual(t, bytes.Count(dataConverter.recorded, []byte(`"fullMethod"`)), 2)
	require.Contains(t, string(dataConverter.recorded), `"responseJson"`)
	return resp, dataConverter.recorded
}

// hostFirmwareArtifactURL carries a signed query parameter that must stay out
// of Temporal-visible payloads.
const hostFirmwareArtifactURL = "https://firmware.example.invalid/28.47.2682/fw.bin?sig=synthetic-secret"

func validHostFirmwareUpsertRequest(siteID string) model.APIHostFirmwareConfigCreateOrUpdateRequest {
	explicitStart := true
	return model.APIHostFirmwareConfigCreateOrUpdateRequest{
		SiteID:              siteID,
		Vendor:              "Nvidia",
		Model:               "DGXH100",
		ExplicitStartNeeded: &explicitStart,
		Ordering:            []model.APIHostFirmwareComponentRef{{Type: model.HostFirmwareComponentTypeCx7}},
		Components: []model.APIHostFirmwareComponentConfig{{
			Type: model.HostFirmwareComponentTypeCx7,
			Firmware: []model.APIHostFirmwareVersionConfig{{
				Version: "28.47.2682",
				Default: true,
				Artifacts: []model.APIHostFirmwareArtifact{{
					URL: hostFirmwareArtifactURL,
				}},
			}},
		}},
	}
}

func hostFirmwareConfigProtoResponse(t *testing.T, created bool) *corev1.HostFirmwareConfigResponse {
	t.Helper()

	createdAt := time.Date(2026, 1, 1, 12, 0, 0, 0, time.UTC)
	updatedAt := createdAt
	if !created {
		updatedAt = createdAt.Add(time.Hour)
	}

	return &corev1.HostFirmwareConfigResponse{
		Vendor:              "Nvidia",
		Model:               "DGXH100",
		ExplicitStartNeeded: true,
		ComponentOrdering:   []*corev1.HostFirmwareComponentRef{{Type: corev1.HostFirmwareComponentType_HOST_FIRMWARE_COMPONENT_TYPE_CX7}},
		CreatedAt:           timestamppb.New(createdAt),
		UpdatedAt:           timestamppb.New(updatedAt),
		Components: []*corev1.HostFirmwareComponentConfigResponse{{
			Type: corev1.HostFirmwareComponentType_HOST_FIRMWARE_COMPONENT_TYPE_CX7,
			Firmware: []*corev1.HostFirmwareVersionConfig{{
				Version: "28.47.2682",
				Default: true,
				Artifacts: []*corev1.HostFirmwareArtifact{{
					Url: hostFirmwareArtifactURL,
				}},
			}},
		}},
	}
}
