// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	temporalEnums "go.temporal.io/api/enums/v1"
	tclient "go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
	tp "go.temporal.io/sdk/temporal"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/emptypb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

func TestGetNVLinkDomainHandler_Handle(t *testing.T) {
	testNVLinkDomainRead(t, false)
}

func TestGetAllNVLinkDomainHandler_Handle(t *testing.T) {
	testNVLinkDomainRead(t, true)
}

func testNVLinkDomainRead(t *testing.T, list bool) {
	t.Helper()
	fixture := newNVLinkDomainHandlerTestFixture(t)
	for _, tc := range []struct {
		name                          string
		tenant, empty                 bool
		noUser, foreignSite, disabled bool
		status                        int
	}{
		{name: "inventory", status: http.StatusOK},
		{name: "empty", empty: true, status: http.StatusOK},
		{name: "tenant forbidden", tenant: true, status: http.StatusForbidden},
		{name: "missing user", noUser: true, status: http.StatusInternalServerError},
		{name: "another provider site", foreignSite: true, status: http.StatusForbidden},
		{name: "Flow disabled", disabled: true, status: http.StatusPreconditionFailed},
	} {
		t.Run(tc.name, func(t *testing.T) {
			user := fixture.providerUser
			if tc.tenant {
				user = fixture.tenantUser
			}
			if tc.noUser {
				user = nil
			}
			siteID := fixture.site.ID.String()
			if tc.foreignSite {
				provider := &cdbm.InfrastructureProvider{ID: uuid.New(), Name: "foreign-provider", Org: "foreign-org"}
				_, err := fixture.dbSession.DB.NewInsert().Model(provider).Exec(t.Context())
				require.NoError(t, err)
				foreignSite := *fixture.site
				foreignSite.ID = uuid.New()
				foreignSite.InfrastructureProviderID = provider.ID
				foreignSite.Org = provider.Org
				foreignSite.Name = "foreign-site"
				_, err = fixture.dbSession.DB.NewInsert().Model(&foreignSite).Exec(t.Context())
				require.NoError(t, err)
				siteID = foreignSite.ID.String()
			}
			if tc.disabled {
				fixture.site.Config.Flow = false
				_, err := fixture.dbSession.DB.NewUpdate().Model(fixture.site).Column("config").WherePK().Exec(t.Context())
				require.NoError(t, err)
				t.Cleanup(func() {
					fixture.site.Config.Flow = true
					_, err := fixture.dbSession.DB.NewUpdate().Model(fixture.site).Column("config").WherePK().Exec(context.Background())
					require.NoError(t, err)
				})
			}
			topology := "GB200_NVL72R1_C2G4"
			hostID := "host-1"
			r := &flowv1.NVLinkDomain{
				Id: "rack-01", Name: "nvl5", Topology: &topology,
				Members: []*flowv1.NVLinkDomainMember{{SlotIndex: 1, ComponentType: "Compute", ComponentId: &hostID}},
			}
			if tc.empty {
				r = nil
			}
			var response proto.Message = &flowv1.GetNVLinkDomainResponse{Domain: r}
			if list {
				domains := []*flowv1.NVLinkDomain{}
				if r != nil {
					domains = append(domains, r)
				}
				response = &flowv1.GetListOfNVLinkDomainsResponse{Domains: domains, Total: int32(len(domains))}
			}
			var captured *capturedNVLinkDomainProxyCall
			if tc.status == http.StatusOK {
				run := &tmocks.WorkflowRun{}
				testFlowProxyReply(t, run, response)
				captured = fixture.installFlowRun(t, run)
			}
			path := "/?siteId=" + siteID
			if list {
				path += "&pageNumber=1&pageSize=20&orderBy=NAME_DESC&name=domain-a&name=domain-b"
			}
			c, rec := fixture.echoContext(t, path, "", user, "rack-01")
			c.Request().Method = http.MethodGet
			var err error
			if list {
				err = NewGetAllNVLinkDomainHandler(fixture.dbSession, nil, fixture.scp, common.GetTestConfig()).Handle(c)
			} else {
				err = NewGetNVLinkDomainHandler(fixture.dbSession, nil, fixture.scp, common.GetTestConfig()).Handle(c)
			}
			require.NoError(t, err)
			wantStatus := tc.status
			if tc.empty && !list {
				wantStatus = http.StatusNotFound
			}
			assert.Equal(t, wantStatus, rec.Code)
			if tc.status != http.StatusOK {
				return
			}
			if list {
				assert.Equal(t, flowv1.Flow_GetListOfNVLinkDomains_FullMethodName, captured.request.FullMethod)
				var req flowv1.GetListOfNVLinkDomainsRequest
				require.NoError(t, protojson.Unmarshal(captured.request.RequestJSON, &req))
				assert.Equal(t, "NAME_DESC", req.GetOrderBy())
				assert.Equal(t, []string{"domain-a", "domain-b"}, req.GetInfo().GetPatterns())
				assert.True(t, req.GetInfo().GetUseOr())
				assert.False(t, req.GetInfo().GetIsWildcard())
				assert.EqualValues(t, 20, req.GetPagination().GetLimit())
				assert.NotEmpty(t, rec.Header().Get("X-Pagination"))
				var domains []model.APINVLinkDomain
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &domains))
				if tc.empty {
					assert.Empty(t, domains)
					assert.NotNil(t, domains)
					return
				}
				require.Len(t, domains, 1)
				assert.Equal(t, "rack-01", domains[0].ID)
			} else {
				var req flowv1.GetNVLinkDomainRequest
				require.NoError(t, protojson.Unmarshal(captured.request.RequestJSON, &req))
				assert.Equal(t, "rack-01", req.GetId())
			}
			if !tc.empty {
				assert.Contains(t, rec.Body.String(), "GB200_NVL72R1_C2G4")
				assert.Contains(t, rec.Body.String(), `"componentId":"host-1"`)
			}
		})
	}
}

func TestDeleteNVLinkDomainHandler_Handle(t *testing.T) {
	fixture := newNVLinkDomainHandlerTestFixture(t)
	// A Core-managed Domain's ID is its rack group ID.
	domainID := "group-01"
	for _, tc := range []struct {
		name      string
		id        string
		tenant    bool
		flowError error
		status    int
	}{
		{name: "accepted", id: domainID, status: http.StatusAccepted},
		{name: "blank ID", id: " ", status: http.StatusBadRequest},
		{name: "tenant forbidden", id: domainID, tenant: true, status: http.StatusForbidden},
		{
			name: "Core not found", id: domainID, status: http.StatusNotFound,
			flowError: tp.NewNonRetryableApplicationError("domain not found", swe.ErrTypeNICoObjectNotFound, nil),
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			user := fixture.providerUser
			if tc.tenant {
				user = fixture.tenantUser
			}
			var captured *capturedNVLinkDomainProxyCall
			switch {
			case tc.flowError != nil:
				captured = fixture.installFlowError(t, tc.flowError)
			case tc.status == http.StatusAccepted:
				run := &tmocks.WorkflowRun{}
				testFlowProxyReply(t, run, &emptypb.Empty{})
				captured = fixture.installFlowRun(t, run)
			}
			c, rec := fixture.echoContext(t, "/?siteId="+fixture.site.ID.String(), "", user, tc.id)
			c.Request().Method = http.MethodDelete

			require.NoError(t, NewDeleteNVLinkDomainHandler(fixture.dbSession, fixture.scp).Handle(c))
			require.Equal(t, tc.status, rec.Code, rec.Body.String())
			if captured == nil {
				return
			}
			assert.Equal(t, flowv1.Flow_DeleteNVLinkDomain_FullMethodName, captured.request.FullMethod)
			var req flowv1.DeleteNVLinkDomainRequest
			require.NoError(t, protojson.Unmarshal(captured.request.RequestJSON, &req))
			assert.Equal(t, domainID, req.GetId())
			if tc.status == http.StatusAccepted {
				assert.JSONEq(t, `{"message":"`+model.DeletionRequestAcceptedMessage+`"}`, rec.Body.String())
			}
		})
	}
}

type nvLinkDomainHandlerTestFixture struct {
	e            *echo.Echo
	dbSession    *cdb.Session
	scp          *sc.ClientPool
	org          string
	site         *cdbm.Site
	providerUser *cdbm.User
	tenantUser   *cdbm.User
}

func newNVLinkDomainHandlerTestFixture(t *testing.T) *nvLinkDomainHandlerTestFixture {
	t.Helper()

	dbSession := testRackInitDB(t)
	t.Cleanup(func() { dbSession.Close() })

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)
	org := "test-org"
	_, site, _ := testRackSetupTestData(t, dbSession, org)

	return &nvLinkDomainHandlerTestFixture{
		e:            echo.New(),
		dbSession:    dbSession,
		scp:          scp,
		org:          org,
		site:         site,
		providerUser: testRackBuildUser(t, dbSession, "provider-user-domain", org, []string{authz.ProviderAdminRole}),
		tenantUser:   testRackBuildUser(t, dbSession, "tenant-user-domain", org, []string{authz.TenantAdminRole}),
	}
}

type capturedNVLinkDomainProxyCall struct {
	options tclient.StartWorkflowOptions
	request grpcproxy.Request
}

func (f *nvLinkDomainHandlerTestFixture) installFlowReply(
	t *testing.T,
	reply *flowv1.SubmitTaskResponse,
) *capturedNVLinkDomainProxyCall {
	t.Helper()

	workflowRun := &tmocks.WorkflowRun{}
	testFlowProxyReply(t, workflowRun, reply)
	return f.installFlowRun(t, workflowRun)
}

func (f *nvLinkDomainHandlerTestFixture) installFlowError(
	t *testing.T,
	err error,
) *capturedNVLinkDomainProxyCall {
	t.Helper()

	workflowRun := &tmocks.WorkflowRun{}
	workflowRun.Mock.On("Get", mock.Anything, mock.Anything).Return(err)
	return f.installFlowRun(t, workflowRun)
}

func (f *nvLinkDomainHandlerTestFixture) installFlowRun(
	t *testing.T,
	workflowRun *tmocks.WorkflowRun,
) *capturedNVLinkDomainProxyCall {
	t.Helper()

	captured := &capturedNVLinkDomainProxyCall{}
	temporalClient := &tmocks.Client{}
	temporalClient.On(
		"ExecuteWorkflow",
		mock.Anything,
		mock.Anything,
		mock.Anything,
		mock.Anything,
	).Run(func(args mock.Arguments) {
		captured.options = args.Get(1).(tclient.StartWorkflowOptions)
		assert.Equal(t, grpcproxy.Flow.WorkflowName, args.Get(2))
		captured.request = args.Get(3).(grpcproxy.Request)
	}).Return(workflowRun, nil)
	f.scp.IDClientMap[f.site.ID.String()] = temporalClient

	return captured
}

func (f *nvLinkDomainHandlerTestFixture) echoContext(
	t *testing.T,
	path string,
	body string,
	user *cdbm.User,
	nvLinkDomainID string,
) (echo.Context, *httptest.ResponseRecorder) {
	t.Helper()

	req := httptest.NewRequest(http.MethodPatch, path, strings.NewReader(body))
	req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
	rec := httptest.NewRecorder()
	ec := f.e.NewContext(req, rec)
	if nvLinkDomainID == "" {
		ec.SetParamNames("orgName")
		ec.SetParamValues(f.org)
	} else {
		ec.SetParamNames("orgName", "id")
		ec.SetParamValues(f.org, nvLinkDomainID)
	}
	ec.Set("user", user)

	return ec, rec
}

func (f *nvLinkDomainHandlerTestFixture) setSiteStatus(t *testing.T, status string) {
	t.Helper()

	previousStatus := f.site.Status
	f.site.Status = status
	_, err := f.dbSession.DB.NewUpdate().Model(f.site).Column("status").WherePK().Exec(context.Background())
	require.NoError(t, err)
	t.Cleanup(func() {
		f.site.Status = previousStatus
		_, err := f.dbSession.DB.NewUpdate().Model(f.site).Column("status").WherePK().Exec(context.Background())
		require.NoError(t, err)
	})
}

func assertProxiedNVLinkDomainIDs(
	t *testing.T,
	requestJSON []byte,
	request proto.Message,
	wantNVLinkDomainIDs []string,
) {
	t.Helper()
	require.NoError(t, protojson.Unmarshal(requestJSON, request))

	var targetSpec *flowv1.OperationTargetSpec
	switch typed := request.(type) {
	case *flowv1.PowerOnRackRequest:
		targetSpec = typed.GetTargetSpec()
	case *flowv1.PowerResetRackRequest:
		targetSpec = typed.GetTargetSpec()
	case *flowv1.ACPowerCycleRackRequest:
		targetSpec = typed.GetTargetSpec()
	case *flowv1.UpgradeFirmwareRequest:
		targetSpec = typed.GetTargetSpec()
	default:
		t.Fatalf("unsupported request type %T", request)
	}

	targets := targetSpec.GetNvlDomains().GetTargets()
	require.Len(t, targets, len(wantNVLinkDomainIDs))
	for i, nvLinkDomainID := range wantNVLinkDomainIDs {
		assert.Equal(t, nvLinkDomainID, targets[i].GetExternalId())
	}
}

func assertValidationResponseData(
	t *testing.T,
	recorder *httptest.ResponseRecorder,
	wantKeys []string,
	wantBodySubstring string,
) {
	t.Helper()

	var response struct {
		Data map[string]json.RawMessage `json:"data"`
	}
	require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &response))
	for _, key := range wantKeys {
		assert.Contains(t, response.Data, key)
	}
	if wantBodySubstring != "" {
		assert.Contains(t, recorder.Body.String(), wantBodySubstring)
	}
}

func TestUpdateNVLinkDomainPowerStateHandler_Handle(t *testing.T) {
	fixture := newNVLinkDomainHandlerTestFixture(t)
	handler := NewUpdateNVLinkDomainPowerStateHandler(fixture.dbSession, fixture.scp)
	nvLinkDomainID := "Rack-01"
	ruleID := uuid.NewString()

	tests := []struct {
		name           string
		nvLinkDomainID string
		body           string
		user           *cdbm.User
		siteStatus     string
		wantStatus     int
		wantProxy      bool
		flowError      bool
		wantACCycle    bool
		wantBody       string
	}{
		{
			name:           "proxies domain target through shared Flow workflow",
			nvLinkDomainID: strings.ToUpper(nvLinkDomainID),
			body:           fmt.Sprintf(`{"siteId":%q,"state":"on","ruleId":%q,"overrideReadinessCheck":true}`, strings.ToUpper(fixture.site.ID.String()), ruleID),
			user:           fixture.providerUser,
			wantStatus:     http.StatusOK,
			wantProxy:      true,
		},
		{
			name:           "preserves Flow proxy error response",
			nvLinkDomainID: nvLinkDomainID,
			body:           fmt.Sprintf(`{"siteId":%q,"state":"on"}`, fixture.site.ID.String()),
			user:           fixture.providerUser,
			wantStatus:     http.StatusInternalServerError,
			wantProxy:      true,
			flowError:      true,
		},
		{
			name:           "proxies AC power cycle through shared Flow workflow",
			nvLinkDomainID: nvLinkDomainID,
			body:           fmt.Sprintf(`{"siteId":%q,"state":"acpowercycle","ruleId":%q,"overrideReadinessCheck":true}`, fixture.site.ID.String(), ruleID),
			user:           fixture.providerUser,
			wantStatus:     http.StatusOK,
			wantProxy:      true,
			wantACCycle:    true,
		},
		{
			name:           "rejects blank domain ID",
			nvLinkDomainID: " ",
			body:           fmt.Sprintf(`{"siteId":%q,"state":"on"}`, fixture.site.ID.String()),
			user:           fixture.providerUser,
			wantStatus:     http.StatusBadRequest,
		},
		{
			name:           "authorizes before validating the request",
			nvLinkDomainID: " ",
			body:           `{}`,
			user:           fixture.tenantUser,
			wantStatus:     http.StatusForbidden,
		},
		{
			name:           "rejects a site that is not registered",
			nvLinkDomainID: nvLinkDomainID,
			body:           fmt.Sprintf(`{"siteId":%q,"state":"on"}`, fixture.site.ID.String()),
			user:           fixture.providerUser,
			siteStatus:     cdbm.SiteStatusPending,
			wantStatus:     http.StatusBadRequest,
			wantBody:       "Site is not in Registered state",
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			if test.siteStatus != "" {
				fixture.setSiteStatus(t, test.siteStatus)
			}
			var captured *capturedNVLinkDomainProxyCall
			if test.flowError {
				captured = fixture.installFlowError(t, fmt.Errorf("domain not found"))
			} else {
				captured = fixture.installFlowReply(t, &flowv1.SubmitTaskResponse{
					TaskIds: []*flowv1.UUID{{Id: uuid.NewString()}},
				})
			}
			path := fmt.Sprintf("/v2/org/%s/nico/domain/nvlink/%s/power", fixture.org, url.PathEscape(test.nvLinkDomainID))
			ec, rec := fixture.echoContext(t, path, test.body, test.user, test.nvLinkDomainID)

			err := handler.Handle(ec)
			require.NoError(t, err)
			require.Equal(t, test.wantStatus, rec.Code, rec.Body.String())
			if test.wantBody != "" {
				assert.Contains(t, rec.Body.String(), test.wantBody)
			}
			if !test.wantProxy {
				assert.Empty(t, captured.request.FullMethod)
				return
			}

			wantMethod := flowv1.Flow_PowerOnRack_FullMethodName
			wantState := "on"
			if test.wantACCycle {
				wantMethod = flowv1.Flow_ACPowerCycleRack_FullMethodName
				wantState = "acpowercycle"
			}
			assert.Equal(t, wantMethod, captured.request.FullMethod)
			assert.True(t, strings.HasPrefix(captured.options.ID, "nvlink-domain-power-state-update-"+wantState+"-"))
			assert.Equal(t, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING, captured.options.WorkflowIDConflictPolicy)
			if test.flowError {
				var response map[string]any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, "domain not found", response["message"])
				return
			}
			if test.wantACCycle {
				flowRequest := &flowv1.ACPowerCycleRackRequest{}
				assertProxiedNVLinkDomainIDs(t, captured.request.RequestJSON, flowRequest, []string{test.nvLinkDomainID})
				assert.Equal(t, ruleID, flowRequest.GetRuleId().GetId())
				assert.True(t, flowRequest.GetOverrideReadinessCheck())
			} else {
				flowRequest := &flowv1.PowerOnRackRequest{}
				assertProxiedNVLinkDomainIDs(t, captured.request.RequestJSON, flowRequest, []string{test.nvLinkDomainID})
				assert.Equal(t, ruleID, flowRequest.GetRuleId().GetId())
				assert.True(t, flowRequest.GetOverrideReadinessCheck())
			}

			var response model.APIUpdatePowerStateResponse
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
			require.Len(t, response.TaskIDs, 1)
		})
	}
}

func TestBatchUpdateNVLinkDomainPowerStateHandler_Handle(t *testing.T) {
	fixture := newNVLinkDomainHandlerTestFixture(t)
	handler := NewBatchUpdateNVLinkDomainPowerStateHandler(fixture.dbSession, fixture.scp)
	nvLinkDomainIDs := []string{
		"FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
		"00000000000000000000000000000001",
	}
	canonicalNVLinkDomainIDs := []string{
		"00000000000000000000000000000001",
		"FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
	}

	tests := []struct {
		name        string
		body        string
		user        *cdbm.User
		siteStatus  string
		wantStatus  int
		wantProxy   bool
		wantACCycle bool
		wantData    []string
		wantBody    string
	}{
		{
			name: "proxies all domain targets through shared Flow workflow",
			body: fmt.Sprintf(
				`{"siteId":%q,"domainIds":[%q,%q],"state":"on"}`,
				fixture.site.ID.String(),
				nvLinkDomainIDs[0],
				nvLinkDomainIDs[1],
			),
			wantStatus: http.StatusOK,
			wantProxy:  true,
		},
		{
			name: "proxies AC power cycle for all domain targets",
			body: fmt.Sprintf(
				`{"siteId":%q,"domainIds":[%q,%q],"state":"acpowercycle"}`,
				fixture.site.ID.String(),
				nvLinkDomainIDs[0],
				nvLinkDomainIDs[1],
			),
			wantStatus:  http.StatusOK,
			wantProxy:   true,
			wantACCycle: true,
		},
		{
			name:       "rejects empty domain list",
			body:       fmt.Sprintf(`{"siteId":%q,"domainIds":[],"state":"on"}`, fixture.site.ID.String()),
			wantStatus: http.StatusBadRequest,
			wantData:   []string{"domainIds"},
		},
		{
			name:       "rejects duplicate domains",
			body:       fmt.Sprintf(`{"siteId":%q,"domainIds":[%q,%q],"state":"on"}`, fixture.site.ID.String(), nvLinkDomainIDs[0], nvLinkDomainIDs[0]),
			wantStatus: http.StatusBadRequest,
			wantData:   []string{"domainIds"},
			wantBody:   "duplicates NVLink Domain ID",
		},
		{
			name:       "returns all field validation errors",
			body:       `{"domainIds":[" "]}`,
			wantStatus: http.StatusBadRequest,
			wantData:   []string{"siteId", "domainIds", "state"},
			wantBody:   "NVLink Domain ID must not be blank",
		},
		{
			name:       "authorizes before validating the request",
			body:       `{"domainIds":[" "]}`,
			user:       fixture.tenantUser,
			wantStatus: http.StatusForbidden,
		},
		{
			name:       "rejects a site that is not registered",
			body:       fmt.Sprintf(`{"siteId":%q,"domainIds":[%q],"state":"on"}`, fixture.site.ID.String(), nvLinkDomainIDs[0]),
			siteStatus: cdbm.SiteStatusPending,
			wantStatus: http.StatusBadRequest,
			wantBody:   "Site is not in Registered state",
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			if test.siteStatus != "" {
				fixture.setSiteStatus(t, test.siteStatus)
			}
			user := test.user
			if user == nil {
				user = fixture.providerUser
			}
			captured := fixture.installFlowReply(t, &flowv1.SubmitTaskResponse{})
			path := fmt.Sprintf("/v2/org/%s/nico/domain/nvlink/power", fixture.org)
			ec, rec := fixture.echoContext(t, path, test.body, user, "")

			err := handler.Handle(ec)
			require.NoError(t, err)
			require.Equal(t, test.wantStatus, rec.Code, rec.Body.String())
			if !test.wantProxy {
				assert.Empty(t, captured.request.FullMethod)
				if len(test.wantData) > 0 {
					assertValidationResponseData(t, rec, test.wantData, test.wantBody)
				} else if test.wantBody != "" {
					assert.Contains(t, rec.Body.String(), test.wantBody)
				}
				return
			}

			if test.wantACCycle {
				assert.Equal(t, flowv1.Flow_ACPowerCycleRack_FullMethodName, captured.request.FullMethod)
				flowRequest := &flowv1.ACPowerCycleRackRequest{}
				assertProxiedNVLinkDomainIDs(t, captured.request.RequestJSON, flowRequest, canonicalNVLinkDomainIDs)
			} else {
				assert.Equal(t, flowv1.Flow_PowerOnRack_FullMethodName, captured.request.FullMethod)
				assertProxiedNVLinkDomainIDs(t, captured.request.RequestJSON, &flowv1.PowerOnRackRequest{}, canonicalNVLinkDomainIDs)
			}
		})
	}
}

func TestUpdateNVLinkDomainFirmwareHandler_Handle(t *testing.T) {
	fixture := newNVLinkDomainHandlerTestFixture(t)
	handler := NewUpdateNVLinkDomainFirmwareHandler(fixture.dbSession, fixture.scp)
	nvLinkDomainID := "Rack-01"
	version := "1.2.3"
	ruleID := uuid.NewString()

	tests := []struct {
		name             string
		nvLinkDomainID   string
		body             string
		user             *cdbm.User
		siteStatus       string
		wantStatus       int
		wantProxy        bool
		wantVersion      *string
		wantVersionUnset bool
		wantBody         string
	}{
		{
			name:        "proxies domain target through shared Flow workflow",
			body:        fmt.Sprintf(`{"siteId":%q,"version":%q,"ruleId":%q,"overrideReadinessCheck":true,"overrideVersionCheck":true}`, fixture.site.ID.String(), version, ruleID),
			wantStatus:  http.StatusOK,
			wantProxy:   true,
			wantVersion: &version,
		},
		{
			name:             "normalizes an empty version to unset",
			body:             fmt.Sprintf(`{"siteId":%q,"version":""}`, fixture.site.ID.String()),
			wantStatus:       http.StatusOK,
			wantProxy:        true,
			wantVersionUnset: true,
		},
		{
			name:       "rejects missing site",
			body:       `{}`,
			wantStatus: http.StatusBadRequest,
		},
		{
			name:           "authorizes before validating the request",
			nvLinkDomainID: " ",
			body:           `{}`,
			user:           fixture.tenantUser,
			wantStatus:     http.StatusForbidden,
		},
		{
			name:       "rejects a site that is not registered",
			body:       fmt.Sprintf(`{"siteId":%q}`, fixture.site.ID.String()),
			siteStatus: cdbm.SiteStatusPending,
			wantStatus: http.StatusBadRequest,
			wantBody:   "Site is not in Registered state",
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			if test.siteStatus != "" {
				fixture.setSiteStatus(t, test.siteStatus)
			}
			user := test.user
			if user == nil {
				user = fixture.providerUser
			}
			testNVLinkDomainID := test.nvLinkDomainID
			if testNVLinkDomainID == "" {
				testNVLinkDomainID = nvLinkDomainID
			}
			captured := fixture.installFlowReply(t, &flowv1.SubmitTaskResponse{})
			path := fmt.Sprintf("/v2/org/%s/nico/domain/nvlink/%s/firmware", fixture.org, url.PathEscape(testNVLinkDomainID))
			ec, rec := fixture.echoContext(t, path, test.body, user, testNVLinkDomainID)

			err := handler.Handle(ec)
			require.NoError(t, err)
			require.Equal(t, test.wantStatus, rec.Code, rec.Body.String())
			if test.wantBody != "" {
				assert.Contains(t, rec.Body.String(), test.wantBody)
			}
			if !test.wantProxy {
				assert.Empty(t, captured.request.FullMethod)
				return
			}

			assert.Equal(t, flowv1.Flow_UpgradeFirmware_FullMethodName, captured.request.FullMethod)
			request := &flowv1.UpgradeFirmwareRequest{}
			assertProxiedNVLinkDomainIDs(t, captured.request.RequestJSON, request, []string{testNVLinkDomainID})
			if test.wantVersionUnset {
				assert.Nil(t, request.TargetVersion)
			} else {
				require.NotNil(t, request.TargetVersion)
				assert.Equal(t, *test.wantVersion, request.GetTargetVersion())
			}
			if test.wantVersion != nil {
				assert.Equal(t, ruleID, request.GetRuleId().GetId())
				assert.True(t, request.GetOverrideReadinessCheck())
				assert.True(t, request.GetOverrideVersionCheck())
			}
		})
	}
}

func TestBatchUpdateNVLinkDomainFirmwareHandler_Handle(t *testing.T) {
	fixture := newNVLinkDomainHandlerTestFixture(t)
	handler := NewBatchUpdateNVLinkDomainFirmwareHandler(fixture.dbSession, fixture.scp)
	nvLinkDomainIDs := []string{
		"FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
		"00000000000000000000000000000001",
	}
	canonicalNVLinkDomainIDs := []string{
		"00000000000000000000000000000001",
		"FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
	}

	tests := []struct {
		name             string
		body             string
		user             *cdbm.User
		siteStatus       string
		wantStatus       int
		wantProxy        bool
		wantVersion      string
		wantVersionUnset bool
		wantOverride     bool
		wantBody         string
	}{
		{
			name: "proxies all domain targets through shared Flow workflow",
			body: fmt.Sprintf(
				`{"siteId":%q,"domainIds":[%q,%q]}`,
				fixture.site.ID.String(),
				nvLinkDomainIDs[0],
				nvLinkDomainIDs[1],
			),
			wantStatus:       http.StatusOK,
			wantProxy:        true,
			wantVersionUnset: true,
		},
		{
			name: "normalizes an empty version to unset",
			body: fmt.Sprintf(
				`{"siteId":%q,"domainIds":[%q,%q],"version":""}`,
				fixture.site.ID.String(),
				nvLinkDomainIDs[0],
				nvLinkDomainIDs[1],
			),
			wantStatus:       http.StatusOK,
			wantProxy:        true,
			wantVersionUnset: true,
		},
		{
			name: "forwards the requested version",
			body: fmt.Sprintf(
				`{"siteId":%q,"domainIds":[%q,%q],"version":"1.2.3","overrideVersionCheck":true}`,
				fixture.site.ID.String(),
				nvLinkDomainIDs[0],
				nvLinkDomainIDs[1],
			),
			wantStatus:   http.StatusOK,
			wantProxy:    true,
			wantVersion:  "1.2.3",
			wantOverride: true,
		},
		{
			name:       "rejects blank domain ID",
			body:       fmt.Sprintf(`{"siteId":%q,"domainIds":[" "]}`, fixture.site.ID.String()),
			wantStatus: http.StatusBadRequest,
		},
		{
			name:       "authorizes before validating the request",
			body:       `{"domainIds":[" "]}`,
			user:       fixture.tenantUser,
			wantStatus: http.StatusForbidden,
		},
		{
			name:       "rejects a site that is not registered",
			body:       fmt.Sprintf(`{"siteId":%q,"domainIds":[%q]}`, fixture.site.ID.String(), nvLinkDomainIDs[0]),
			siteStatus: cdbm.SiteStatusPending,
			wantStatus: http.StatusBadRequest,
			wantBody:   "Site is not in Registered state",
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			if test.siteStatus != "" {
				fixture.setSiteStatus(t, test.siteStatus)
			}
			user := test.user
			if user == nil {
				user = fixture.providerUser
			}
			captured := fixture.installFlowReply(t, &flowv1.SubmitTaskResponse{})
			path := fmt.Sprintf("/v2/org/%s/nico/domain/nvlink/firmware", fixture.org)
			ec, rec := fixture.echoContext(t, path, test.body, user, "")

			err := handler.Handle(ec)
			require.NoError(t, err)
			require.Equal(t, test.wantStatus, rec.Code, rec.Body.String())
			if test.wantBody != "" {
				assert.Contains(t, rec.Body.String(), test.wantBody)
			}
			if !test.wantProxy {
				assert.Empty(t, captured.request.FullMethod)
				return
			}

			assert.Equal(t, flowv1.Flow_UpgradeFirmware_FullMethodName, captured.request.FullMethod)
			request := &flowv1.UpgradeFirmwareRequest{}
			assertProxiedNVLinkDomainIDs(t, captured.request.RequestJSON, request, canonicalNVLinkDomainIDs)
			if test.wantVersionUnset {
				assert.Nil(t, request.TargetVersion)
			} else {
				require.NotNil(t, request.TargetVersion)
				assert.Equal(t, test.wantVersion, request.GetTargetVersion())
			}
			assert.Equal(t, test.wantOverride, request.GetOverrideVersionCheck())
		})
	}
}

func TestNewNVLinkDomainOperationWorkflowIdentity(t *testing.T) {
	emptyRuleID := ""
	invalidRuleID := "bad"
	ruleID := "AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA"
	canonicalRuleID := "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"

	tests := []struct {
		name            string
		siteID          string
		nvLinkDomainIDs []string
		ruleID          *string
		want            nvLinkDomainOperationWorkflowIdentity
		wantErr         string
	}{
		{
			name:   "canonicalizes site and rule IDs while preserving domain ID spelling",
			siteID: "BBBBBBBB-BBBB-BBBB-BBBB-BBBBBBBBBBBB",
			nvLinkDomainIDs: []string{
				"FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
				"00000000000000000000000000000001",
			},
			ruleID: &ruleID,
			want: nvLinkDomainOperationWorkflowIdentity{
				SiteID: "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
				NVLinkDomainIDs: []string{
					"00000000000000000000000000000001",
					"FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
				},
				RuleID: &canonicalRuleID,
			},
		},
		{
			name:            "normalizes an empty rule ID to unset",
			siteID:          "CCCCCCCC-CCCC-CCCC-CCCC-CCCCCCCCCCCC",
			nvLinkDomainIDs: []string{"DDDDDDDD-DDDD-DDDD-DDDD-DDDDDDDDDDDD"},
			ruleID:          &emptyRuleID,
			want: nvLinkDomainOperationWorkflowIdentity{
				SiteID:          "cccccccc-cccc-cccc-cccc-cccccccccccc",
				NVLinkDomainIDs: []string{"DDDDDDDD-DDDD-DDDD-DDDD-DDDDDDDDDDDD"},
			},
		},
		{
			name:            "rejects invalid site ID",
			siteID:          "bad",
			nvLinkDomainIDs: []string{uuid.NewString()},
			wantErr:         "site ID must be a UUID",
		},
		{
			name:            "rejects invalid NVLink Domain ID",
			siteID:          uuid.NewString(),
			nvLinkDomainIDs: []string{" "},
			wantErr:         "NVLink Domain ID at index 0: NVLink Domain ID must not be blank",
		},
		{
			name:            "rejects nil NVLink Domain ID",
			siteID:          uuid.NewString(),
			nvLinkDomainIDs: []string{uuid.NewString(), ""},
			wantErr:         "NVLink Domain ID at index 1: NVLink Domain ID must not be blank",
		},
		{
			name:            "rejects invalid rule ID",
			siteID:          uuid.NewString(),
			nvLinkDomainIDs: []string{uuid.NewString()},
			ruleID:          &invalidRuleID,
			wantErr:         "rule ID must be a UUID",
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			got, err := newNVLinkDomainOperationWorkflowIdentity(test.siteID, test.nvLinkDomainIDs, test.ruleID)
			if test.wantErr != "" {
				require.EqualError(t, err, test.wantErr)
				return
			}
			require.NoError(t, err)
			assert.Equal(t, test.want, got)
		})
	}
}

func TestNVLinkDomainOperationWorkflowIdentity_PowerWorkflowID(t *testing.T) {
	ruleID := uuid.NewString()
	identity := nvLinkDomainOperationWorkflowIdentity{
		SiteID:          uuid.NewString(),
		NVLinkDomainIDs: []string{uuid.NewString()},
		RuleID:          &ruleID,
	}
	baseID := identity.powerWorkflowID("forceoff", true)
	assert.Equal(t, baseID, identity.powerWorkflowID(model.PowerControlStateForceOff, true),
		"canonical and legacy states must retain the same workflow identity")

	tests := []struct {
		name       string
		identity   nvLinkDomainOperationWorkflowIdentity
		state      string
		override   bool
		wantPrefix string
		wantBase   bool
	}{
		{
			name:       "is deterministic for the same operation",
			identity:   identity,
			state:      "forceoff",
			override:   true,
			wantPrefix: "nvlink-domain-power-state-update-forceoff-",
			wantBase:   true,
		},
		{
			name:       "includes a state change in the identity",
			identity:   identity,
			state:      "on",
			override:   true,
			wantPrefix: "nvlink-domain-power-state-update-on-",
		},
		{
			name: "includes a rule change in the identity",
			identity: nvLinkDomainOperationWorkflowIdentity{
				SiteID:          identity.SiteID,
				NVLinkDomainIDs: identity.NVLinkDomainIDs,
			},
			state:      "forceoff",
			override:   true,
			wantPrefix: "nvlink-domain-power-state-update-forceoff-",
		},
		{
			name:       "includes the readiness override in the identity",
			identity:   identity,
			state:      "forceoff",
			wantPrefix: "nvlink-domain-power-state-update-forceoff-",
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			got := test.identity.powerWorkflowID(test.state, test.override)
			assert.True(t, strings.HasPrefix(got, test.wantPrefix))
			if test.wantBase {
				assert.Equal(t, baseID, got)
				return
			}
			assert.NotEqual(t, baseID, got)
		})
	}
}

func TestNVLinkDomainOperationWorkflowIdentity_FirmwareWorkflowID(t *testing.T) {
	version := "1.2.3"
	emptyVersion := ""
	ruleID := uuid.NewString()
	identity := nvLinkDomainOperationWorkflowIdentity{
		SiteID:          uuid.NewString(),
		NVLinkDomainIDs: []string{uuid.NewString()},
		RuleID:          &ruleID,
	}
	baseID := identity.firmwareWorkflowID(&version, true)
	unsetVersionID := identity.firmwareWorkflowID(nil, true)

	tests := []struct {
		name             string
		version          *string
		override         bool
		wantBase         bool
		wantUnsetVersion bool
	}{
		{
			name:     "is deterministic for the same operation",
			version:  &version,
			override: true,
			wantBase: true,
		},
		{
			name:     "includes a version change in the identity",
			override: true,
		},
		{
			name:             "normalizes an empty version to unset",
			version:          &emptyVersion,
			override:         true,
			wantUnsetVersion: true,
		},
		{
			name:    "includes the readiness override in the identity",
			version: &version,
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			got := identity.firmwareWorkflowID(test.version, test.override)
			assert.True(t, strings.HasPrefix(got, "nvlink-domain-firmware-update-"))
			if test.wantBase {
				assert.Equal(t, baseID, got)
				return
			}
			if test.wantUnsetVersion {
				assert.Equal(t, unsetVersionID, got)
				return
			}
			assert.NotEqual(t, baseID, got)
		})
	}
}
