// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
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
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	"github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
)

// infiniBandFabricTestSiteID stands for the fixture's Site ID in a test case's request.
const infiniBandFabricTestSiteID = "{siteId}"

// infiniBandFabricProxyReply is one Core reply the proxy returns, in call order.
type infiniBandFabricProxyReply struct {
	resp proto.Message
	err  error
}

// testInfiniBandFabric builds a Core InfiniBand Fabric with one PKey range.
func testInfiniBandFabric(id string) *corev1.IBFabric {
	return &corev1.IBFabric{
		Id: id,
		Config: &corev1.IBFabricConfig{PkeyRanges: []*corev1.IBFabricPkeyRange{
			{First: "0x100", Last: "0x3ff", AutoAssign: true},
		}},
		Status: &corev1.IBFabricStatus{PkeyStats: &corev1.ResourcePoolStats{
			Used: 12, Free: 756, AutoAssignUsed: 12, AutoAssignFree: 756,
		}},
	}
}

// testInfiniBandFabricJSON is the REST form of testInfiniBandFabric.
func testInfiniBandFabricJSON(id, siteID string) string {
	return `{"id":"` + id + `","siteId":"` + siteID + `","pkeyRanges":[{"first":"0x100","last":"0x3ff","autoAssign":true}],"pkeyStats":{"size":768,"used":12,"free":756,"autoAssignUsed":12,"autoAssignFree":756}}`
}

// infiniBandFabricOlderSiteErrors are the rejections a Site returns before
// the named RPC runs because its Site Agent or Core predates the RPC.
func infiniBandFabricOlderSiteErrors(method string) map[string]error {
	preDispatchForbidden := status.Error(codes.PermissionDenied, "unexpected HTTP status code received from server: 403 (Forbidden); malformed header: missing HTTP content-type")
	unknownMethod := fmt.Errorf("%w: %q on %q", client.ErrUnknownProxyMethod, method, "forge.Forge")
	return map[string]error{
		"Core rejects the RPC before dispatch":    skuProxyActivityError("InvokeCoreGRPCOnSite", swe.WrapErr(preDispatchForbidden)),
		"Site Agent has no descriptor of the RPC": skuProxyActivityError("InvokeCoreGRPCOnSite", unknownMethod),
	}
}

func TestGetAllInfiniBandFabricHandler_Handle(t *testing.T) {
	// Core returns Fabric IDs and Fabrics in no particular order.
	coreIDs := &corev1.IBFabricIdList{IbFabricIds: []string{"fabric-b", "default", "fabric-a"}}
	olderSite := infiniBandFabricOlderSiteErrors("FindIBFabricsByIds")

	tests := []struct {
		name        string
		roles       []string
		query       string
		replies     []infiniBandFabricProxyReply
		wantStatus  int
		wantCalls   int
		wantPageIDs []string
		wantTotal   int
		wantOrderBy string
	}{
		{
			name:  "orders by ID ascending by default",
			query: "siteId=" + infiniBandFabricTestSiteID,
			replies: []infiniBandFabricProxyReply{
				{resp: coreIDs},
				{resp: &corev1.IBFabricList{IbFabrics: []*corev1.IBFabric{testInfiniBandFabric("fabric-b"), testInfiniBandFabric("default"), testInfiniBandFabric("fabric-a")}}},
			},
			wantStatus:  http.StatusOK,
			wantCalls:   2,
			wantPageIDs: []string{"default", "fabric-a", "fabric-b"},
			wantTotal:   3,
			wantOrderBy: infiniBandFabricOrderByIDAsc,
		},
		{
			name:  "orders descending and requests only the page from Core",
			query: "siteId=" + infiniBandFabricTestSiteID + "&orderBy=ID_DESC&pageSize=2&pageNumber=2",
			replies: []infiniBandFabricProxyReply{
				{resp: coreIDs},
				{resp: &corev1.IBFabricList{IbFabrics: []*corev1.IBFabric{testInfiniBandFabric("default")}}},
			},
			wantStatus:  http.StatusOK,
			wantCalls:   2,
			wantPageIDs: []string{"default"},
			wantTotal:   3,
			wantOrderBy: infiniBandFabricOrderByIDDesc,
		},
		{
			name:        "a Site without Fabrics skips the lookup by IDs",
			query:       "siteId=" + infiniBandFabricTestSiteID,
			replies:     []infiniBandFabricProxyReply{{resp: &corev1.IBFabricIdList{}}},
			wantStatus:  http.StatusOK,
			wantCalls:   1,
			wantPageIDs: []string{},
			wantTotal:   0,
			wantOrderBy: infiniBandFabricOrderByIDAsc,
		},
		{
			name:       "a Core that rejects the lookup by IDs before dispatch is not implemented",
			query:      "siteId=" + infiniBandFabricTestSiteID,
			replies:    []infiniBandFabricProxyReply{{resp: coreIDs}, {err: olderSite["Core rejects the RPC before dispatch"]}},
			wantStatus: http.StatusNotImplemented,
			wantCalls:  2,
		},
		{
			name:       "an unavailable Core is passed through",
			query:      "siteId=" + infiniBandFabricTestSiteID,
			replies:    []infiniBandFabricProxyReply{{err: swe.WrapErr(status.Error(codes.Unavailable, "connection closed"))}},
			wantStatus: http.StatusServiceUnavailable,
			wantCalls:  1,
		},
		{name: "missing Site", query: "", wantStatus: http.StatusBadRequest},
		{name: "unknown query parameter", query: "siteId=" + infiniBandFabricTestSiteID + "&name=default", wantStatus: http.StatusBadRequest},
		{name: "unsupported ordering", query: "siteId=" + infiniBandFabricTestSiteID + "&orderBy=NAME_ASC", wantStatus: http.StatusBadRequest},
		{name: "Tenant Admin is rejected", roles: []string{authz.TenantAdminRole}, query: "siteId=" + infiniBandFabricTestSiteID, wantStatus: http.StatusForbidden},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			fixture := newInfiniBandFabricHandlerFixture(t, tt.roles, tt.replies)
			handler := NewGetAllInfiniBandFabricHandler(fixture.dbSession, fixture.scp)

			query := strings.ReplaceAll(tt.query, infiniBandFabricTestSiteID, fixture.siteID)
			rec := fixture.request(t, handler.Handle, http.MethodGet, "/?"+query, "", nil)
			require.Equal(t, tt.wantStatus, rec.Code, rec.Body.String())
			require.Len(t, fixture.proxiedReqs, tt.wantCalls)
			if tt.wantCalls > 0 {
				assert.Equal(t, corev1.Forge_FindIBFabricIds_FullMethodName, fixture.proxiedReqs[0].FullMethod)
			}
			if tt.wantStatus != http.StatusOK {
				return
			}

			var got []struct {
				ID     string `json:"id"`
				SiteID string `json:"siteId"`
			}
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &got))
			gotIDs := make([]string, 0, len(got))
			for _, fabric := range got {
				gotIDs = append(gotIDs, fabric.ID)
				assert.Equal(t, fixture.siteID, fabric.SiteID)
			}
			assert.Equal(t, tt.wantPageIDs, gotIDs)
			assert.NotEqual(t, "null", strings.TrimSpace(rec.Body.String()), "an empty list serializes as []")

			var pageResponse pagination.PageResponse
			require.NoError(t, json.Unmarshal([]byte(rec.Header().Get(pagination.ResponseHeaderName)), &pageResponse))
			assert.Equal(t, tt.wantTotal, pageResponse.Total)
			require.NotNil(t, pageResponse.OrderBy)
			assert.Equal(t, tt.wantOrderBy, *pageResponse.OrderBy)

			if tt.wantCalls == 2 {
				assert.Equal(t, corev1.Forge_FindIBFabricsByIds_FullMethodName, fixture.proxiedReqs[1].FullMethod)
				var byIDs corev1.IBFabricsByIdsRequest
				require.NoError(t, protojson.Unmarshal(fixture.proxiedReqs[1].RequestJSON, &byIDs))
				assert.Equal(t, tt.wantPageIDs, byIDs.GetIbFabricIds())
			}
		})
	}
}

func TestGetInfiniBandFabricHandler_Handle(t *testing.T) {
	found := &corev1.IBFabricList{IbFabrics: []*corev1.IBFabric{testInfiniBandFabric("default")}}
	olderSite := infiniBandFabricOlderSiteErrors("FindIBFabricsByIds")

	tests := []struct {
		name       string
		roles      []string
		query      string
		id         string
		reply      *infiniBandFabricProxyReply
		wantStatus int
	}{
		{name: "returns the Fabric Core finds by ID", query: "siteId=" + infiniBandFabricTestSiteID, id: "default", reply: &infiniBandFabricProxyReply{resp: found}, wantStatus: http.StatusOK},
		{name: "no match in Core is not found", query: "siteId=" + infiniBandFabricTestSiteID, id: "missing", reply: &infiniBandFabricProxyReply{resp: &corev1.IBFabricList{}}, wantStatus: http.StatusNotFound},
		{name: "a Core that rejects the RPC before dispatch is not implemented", query: "siteId=" + infiniBandFabricTestSiteID, id: "default", reply: &infiniBandFabricProxyReply{err: olderSite["Core rejects the RPC before dispatch"]}, wantStatus: http.StatusNotImplemented},
		{name: "a Site Agent without the RPC is not implemented", query: "siteId=" + infiniBandFabricTestSiteID, id: "default", reply: &infiniBandFabricProxyReply{err: olderSite["Site Agent has no descriptor of the RPC"]}, wantStatus: http.StatusNotImplemented},
		{name: "missing Site", query: "", id: "default", wantStatus: http.StatusBadRequest},
		{name: "unknown query parameter", query: "siteId=" + infiniBandFabricTestSiteID + "&orderBy=ID_ASC", id: "default", wantStatus: http.StatusBadRequest},
		{name: "Tenant Admin is rejected", roles: []string{authz.TenantAdminRole}, query: "siteId=" + infiniBandFabricTestSiteID, id: "default", wantStatus: http.StatusForbidden},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var replies []infiniBandFabricProxyReply
			if tt.reply != nil {
				replies = append(replies, *tt.reply)
			}
			fixture := newInfiniBandFabricHandlerFixture(t, tt.roles, replies)
			handler := NewGetInfiniBandFabricHandler(fixture.dbSession, fixture.scp)

			query := strings.ReplaceAll(tt.query, infiniBandFabricTestSiteID, fixture.siteID)
			rec := fixture.request(t, handler.Handle, http.MethodGet, "/?"+query, tt.id, nil)
			require.Equal(t, tt.wantStatus, rec.Code, rec.Body.String())

			if tt.reply == nil {
				assert.Empty(t, fixture.proxiedReqs, "a rejected request must not reach Core")
				return
			}
			require.Len(t, fixture.proxiedReqs, 1)
			assert.Equal(t, corev1.Forge_FindIBFabricsByIds_FullMethodName, fixture.proxiedReqs[0].FullMethod)
			var coreReq corev1.IBFabricsByIdsRequest
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReqs[0].RequestJSON, &coreReq))
			assert.Equal(t, []string{tt.id}, coreReq.GetIbFabricIds())

			if tt.wantStatus == http.StatusOK {
				assert.JSONEq(t, testInfiniBandFabricJSON("default", fixture.siteID), rec.Body.String())
			}
		})
	}
}

func TestUpdateInfiniBandFabricHandler_Handle(t *testing.T) {
	olderSite := infiniBandFabricOlderSiteErrors("UpdateIBFabric")
	validRanges := []map[string]any{
		{"first": "0x100", "last": "0x3ff"},
		{"first": "0x500", "last": "0x500", "autoAssign": false},
	}
	coreError := func(code codes.Code, message string) *infiniBandFabricProxyReply {
		return &infiniBandFabricProxyReply{err: skuProxyActivityError("InvokeCoreGRPCOnSite", swe.WrapErr(status.Error(code, message)))}
	}

	tests := []struct {
		name       string
		roles      []string
		body       any
		id         string
		reply      *infiniBandFabricProxyReply
		wantStatus int
	}{
		{name: "sends the complete list to Core and returns the Fabric", body: map[string]any{"siteId": infiniBandFabricTestSiteID, "pkeyRanges": validRanges}, id: "default", reply: &infiniBandFabricProxyReply{resp: testInfiniBandFabric("default")}, wantStatus: http.StatusOK},
		{name: "ID in the body does not replace the path ID", body: map[string]any{"siteId": infiniBandFabricTestSiteID, "pkeyRanges": validRanges, "id": "other"}, id: "default", reply: &infiniBandFabricProxyReply{resp: testInfiniBandFabric("default")}, wantStatus: http.StatusOK},
		{name: "a list that leaves out an existing PKey is a failed precondition", body: map[string]any{"siteId": infiniBandFabricTestSiteID, "pkeyRanges": validRanges}, id: "default", reply: coreError(codes.FailedPrecondition, "PKey ranges must include every PKey of the fabric"), wantStatus: http.StatusPreconditionFailed},
		{name: "a range Core rejects is a bad request", body: map[string]any{"siteId": infiniBandFabricTestSiteID, "pkeyRanges": validRanges}, id: "default", reply: coreError(codes.InvalidArgument, "invalid PKey range"), wantStatus: http.StatusBadRequest},
		{name: "a Fabric Core does not know is not found", body: map[string]any{"siteId": infiniBandFabricTestSiteID, "pkeyRanges": validRanges}, id: "missing", reply: coreError(codes.NotFound, "ib_fabric not found: missing"), wantStatus: http.StatusNotFound},
		{name: "a Core that rejects the RPC before dispatch is not implemented", body: map[string]any{"siteId": infiniBandFabricTestSiteID, "pkeyRanges": validRanges}, id: "default", reply: &infiniBandFabricProxyReply{err: olderSite["Core rejects the RPC before dispatch"]}, wantStatus: http.StatusNotImplemented},
		{name: "a permission error from the RPC stays forbidden", body: map[string]any{"siteId": infiniBandFabricTestSiteID, "pkeyRanges": validRanges}, id: "default", reply: coreError(codes.PermissionDenied, "caller is not permitted"), wantStatus: http.StatusForbidden},
		{name: "malformed body", body: "invalid", id: "default", wantStatus: http.StatusBadRequest},
		{name: "missing ranges", body: map[string]any{"siteId": infiniBandFabricTestSiteID}, id: "default", wantStatus: http.StatusBadRequest},
		{name: "bound is not a PKey", body: map[string]any{"siteId": infiniBandFabricTestSiteID, "pkeyRanges": []map[string]any{{"first": "0x100", "last": "0x8000"}}}, id: "default", wantStatus: http.StatusBadRequest},
		{name: "Tenant Admin is rejected", roles: []string{authz.TenantAdminRole}, body: map[string]any{"siteId": infiniBandFabricTestSiteID, "pkeyRanges": validRanges}, id: "default", wantStatus: http.StatusForbidden},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var replies []infiniBandFabricProxyReply
			if tt.reply != nil {
				replies = append(replies, *tt.reply)
			}
			fixture := newInfiniBandFabricHandlerFixture(t, tt.roles, replies)
			handler := NewUpdateInfiniBandFabricHandler(fixture.dbSession, fixture.scp)

			body := tt.body
			fields, ok := body.(map[string]any)
			if ok {
				fields["siteId"] = fixture.siteID
			}
			rec := fixture.request(t, handler.Handle, http.MethodPatch, "/", tt.id, body)
			require.Equal(t, tt.wantStatus, rec.Code, rec.Body.String())

			if tt.reply == nil {
				assert.Empty(t, fixture.proxiedReqs, "a rejected request must not reach Core")
				return
			}
			require.Len(t, fixture.proxiedReqs, 1)
			assert.Equal(t, corev1.Forge_UpdateIBFabric_FullMethodName, fixture.proxiedReqs[0].FullMethod)
			var coreReq corev1.IBFabricUpdateRequest
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReqs[0].RequestJSON, &coreReq))
			assert.Equal(t, tt.id, coreReq.GetId())
			coreRanges := coreReq.GetConfig().GetPkeyRanges()
			require.Len(t, coreRanges, 2)
			assert.Equal(t, "0x100", coreRanges[0].GetFirst())
			assert.Equal(t, "0x3ff", coreRanges[0].GetLast())
			assert.True(t, coreRanges[0].GetAutoAssign(), "an omitted autoAssign is sent as true")
			assert.False(t, coreRanges[1].GetAutoAssign())

			if tt.wantStatus == http.StatusOK {
				assert.JSONEq(t, testInfiniBandFabricJSON("default", fixture.siteID), rec.Body.String())
			}
		})
	}
}

type infiniBandFabricHandlerFixture struct {
	dbSession   *cdb.Session
	scp         *sc.ClientPool
	org         string
	siteID      string
	user        *cdbm.User
	proxiedReqs []grpcproxy.Request
}

// newInfiniBandFabricHandlerFixture builds a Registered Site whose Core proxy
// returns the given replies in call order. Nil roles mean Provider Admin.
func newInfiniBandFabricHandlerFixture(t *testing.T, roles []string, replies []infiniBandFabricProxyReply) *infiniBandFabricHandlerFixture {
	t.Helper()

	dbSession := common.TestInitDB(t)
	t.Cleanup(dbSession.Close)
	common.TestSetupSchema(t, dbSession)

	if roles == nil {
		roles = []string{authz.ProviderAdminRole}
	}
	org := "test-org"
	user := common.TestBuildUser(t, dbSession, "test-starfleet-id", org, roles)
	ip := common.TestBuildInfrastructureProvider(t, dbSession, "Test Infrastructure Provider", org, user)
	site := common.TestBuildSite(t, dbSession, ip, "Test Site", user)
	sDAO := cdbm.NewSiteDAO(dbSession)
	_, err := sDAO.Update(context.Background(), nil, cdbm.SiteUpdateInput{SiteID: site.ID, Status: cutil.GetPtr(cdbm.SiteStatusRegistered)})
	require.NoError(t, err)

	fixture := &infiniBandFabricHandlerFixture{dbSession: dbSession, org: org, siteID: site.ID.String(), user: user}

	tsc := &tmocks.Client{}
	for _, reply := range replies {
		wrun := &tmocks.WorkflowRun{}
		wrun.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
			if reply.resp == nil {
				return
			}
			responseJSON, err := protojson.Marshal(reply.resp)
			require.NoError(t, err)
			args.Get(1).(*grpcproxy.Response).ResponseJSON = responseJSON
		}).Return(reply.err).Once()

		tsc.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).Run(func(args mock.Arguments) {
			fixture.proxiedReqs = append(fixture.proxiedReqs, args.Get(3).(grpcproxy.Request))
		}).Return(wrun, nil).Once()
	}

	fixture.scp = sc.NewClientPool(nil)
	fixture.scp.IDClientMap[site.ID.String()] = tsc
	return fixture
}

func (f *infiniBandFabricHandlerFixture) request(t *testing.T, handler func(echo.Context) error, method, target, id string, body any) *httptest.ResponseRecorder {
	t.Helper()

	var requestBody []byte
	if body != nil {
		data, err := json.Marshal(body)
		require.NoError(t, err)
		requestBody = data
	}
	req := httptest.NewRequest(method, target, bytes.NewReader(requestBody))
	req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
	rec := httptest.NewRecorder()
	ec := echo.New().NewContext(req, rec)
	ec.SetParamNames("orgName", "id")
	ec.SetParamValues(f.org, id)
	ec.Set("user", f.user)

	require.NoError(t, handler(ec))
	return rec
}
