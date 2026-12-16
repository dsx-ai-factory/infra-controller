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
	"time"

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
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

// networkSegmentFixture holds a registered Site, a Provider Admin and a mocked Temporal client.
type networkSegmentFixture struct {
	dbSession   *cdb.Session
	org         string
	user        *cdbm.User
	ip          *cdbm.InfrastructureProvider
	site        *cdbm.Site
	tenant      *cdbm.Tenant
	scp         *sc.ClientPool
	tsc         *tmocks.Client
	proxiedReqs []grpcproxy.Request
	deadlines   []time.Time
}

func newNetworkSegmentFixture(t *testing.T, roles []string) *networkSegmentFixture {
	t.Helper()

	dbSession := common.TestInitDB(t)
	t.Cleanup(dbSession.Close)
	common.TestSetupSchema(t, dbSession)

	org := "test-org-" + uuid.NewString()
	user := common.TestBuildUser(t, dbSession, "test-starfleet-id-"+uuid.NewString(), org, roles)
	ip := common.TestBuildInfrastructureProvider(t, dbSession, "Test Infrastructure Provider", org, user)
	site := common.TestBuildSite(t, dbSession, ip, "Test Site", user)
	_, err := cdbm.NewSiteDAO(dbSession).Update(context.Background(), nil, cdbm.SiteUpdateInput{
		SiteID: site.ID,
		Status: cutil.GetPtr(cdbm.SiteStatusRegistered),
	})
	require.NoError(t, err)
	tenant := common.TestBuildTenant(t, dbSession, "test-tenant", "tenant-org-"+uuid.NewString(), user)

	tsc := &tmocks.Client{}
	scp := sc.NewClientPool(nil)
	scp.IDClientMap[site.ID.String()] = tsc

	return &networkSegmentFixture{
		dbSession: dbSession,
		org:       org,
		user:      user,
		ip:        ip,
		site:      site,
		tenant:    tenant,
		scp:       scp,
		tsc:       tsc,
	}
}

// expectProxyResponse queues one proxied Core call that returns resp or proxyError.
func (f *networkSegmentFixture) expectProxyResponse(t *testing.T, resp proto.Message, proxyError error) {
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

	f.tsc.On(
		"ExecuteWorkflow",
		mock.Anything,
		mock.Anything,
		grpcproxy.Core.WorkflowName,
		mock.Anything,
	).Run(func(args mock.Arguments) {
		f.proxiedReqs = append(f.proxiedReqs, args.Get(3).(grpcproxy.Request))
		deadline, ok := args.Get(0).(context.Context).Deadline()
		require.True(t, ok)
		f.deadlines = append(f.deadlines, deadline)
	}).Return(wrun, nil).Once()
}

func (f *networkSegmentFixture) buildVPC(t *testing.T, site *cdbm.Site, ip *cdbm.InfrastructureProvider, virtualization string, controllerID *uuid.UUID) *cdbm.Vpc {
	t.Helper()
	return common.TestBuildVPC(t, f.dbSession, "test-vpc-"+uuid.NewString(), ip, f.tenant, site, controllerID, &virtualization, nil, cdbm.VpcStatusReady, f.user)
}

// newContext builds a request for org; a nil user leaves the request context without a user.
func (f *networkSegmentFixture) newContext(method, target, org string, user *cdbm.User, rec *httptest.ResponseRecorder) echo.Context {
	ec := echo.New().NewContext(httptest.NewRequest(method, target, nil), rec)
	ec.SetParamNames("orgName")
	ec.SetParamValues(org)
	if user != nil {
		ec.Set("user", user)
	}
	return ec
}

// unregisterSite moves the fixture's Site out of the Registered state.
func (f *networkSegmentFixture) unregisterSite(t *testing.T) {
	t.Helper()
	_, err := cdbm.NewSiteDAO(f.dbSession).Update(context.Background(), nil, cdbm.SiteUpdateInput{
		SiteID: f.site.ID,
		Status: cutil.GetPtr(cdbm.SiteStatusPending),
	})
	require.NoError(t, err)
}

func TestGetAllNetworkSegmentHandler_Handle(t *testing.T) {
	segment := func(id string, segmentType corev1.NetworkSegmentType, vpcID string) *corev1.NetworkSegment {
		return &corev1.NetworkSegment{
			Id:       &corev1.NetworkSegmentId{Value: id},
			Metadata: &corev1.Metadata{Name: "name-" + id},
			Config: &corev1.NetworkSegmentConfig{
				VpcId:       &corev1.VpcId{Value: vpcID},
				SegmentType: segmentType,
				Prefixes:    []*corev1.NetworkPrefix{{Prefix: "10.0.0." + id + "/24"}},
			},
			Status: &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_READY},
		}
	}
	ids := &corev1.NetworkSegmentIdList{NetworkSegmentsIds: []*corev1.NetworkSegmentId{{Value: "3"}, {Value: "1"}, {Value: "2"}}}
	segments := &corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{
		segment("3", corev1.NetworkSegmentType_HOST_INBAND, ""),
		segment("1", corev1.NetworkSegmentType_HOST_INBAND, "vpc-1"),
		segment("2", corev1.NetworkSegmentType_TENANT, ""),
	}}

	tests := []struct {
		name       string
		roles      []string
		query      string // appended after siteId, or the full query when noSiteID
		noSiteID   bool
		noUser     bool
		otherOrg   bool
		unregister bool
		legacyVPC  bool // binds the segment to a VPC whose Core ID differs from its REST ID
		ids        *corev1.NetworkSegmentIdList
		segments   *corev1.NetworkSegmentList
		proxyError error
		wantStatus int
		wantCalls  int
		wantIDs    []string
		wantTotal  int
	}{
		{
			name:       "type filter returns only HostInband segments ordered by ID",
			roles:      []string{authz.ProviderAdminRole},
			query:      "&type=HostInband",
			ids:        ids,
			segments:   segments,
			wantStatus: http.StatusOK,
			wantCalls:  3,
			wantIDs:    []string{"1", "3"},
			wantTotal:  2,
		},
		{
			name:       "no type returns every segment",
			roles:      []string{authz.ProviderAdminRole},
			ids:        ids,
			segments:   segments,
			wantStatus: http.StatusOK,
			wantCalls:  3,
			wantIDs:    []string{"1", "2", "3"},
			wantTotal:  3,
		},
		{
			name:       "descending order and paging",
			roles:      []string{authz.ProviderAdminRole},
			query:      "&orderBy=ID_DESC&pageSize=2&pageNumber=2",
			ids:        ids,
			segments:   segments,
			wantStatus: http.StatusOK,
			wantCalls:  3,
			wantIDs:    []string{"1"},
			wantTotal:  3,
		},
		{
			name:       "legacy VPC is reported by its REST ID",
			roles:      []string{authz.ProviderAdminRole},
			legacyVPC:  true,
			wantStatus: http.StatusOK,
			wantCalls:  3,
			wantIDs:    []string{"1"},
			wantTotal:  1,
		},
		{
			name:       "no segments skips the by-IDs call",
			roles:      []string{authz.ProviderAdminRole},
			ids:        &corev1.NetworkSegmentIdList{},
			wantStatus: http.StatusOK,
			wantCalls:  1,
			wantIDs:    []string{},
		},
		{
			name:       "core error is translated",
			roles:      []string{authz.ProviderAdminRole},
			proxyError: swe.WrapErr(status.Error(codes.InvalidArgument, "bad filter")),
			wantStatus: http.StatusBadRequest,
			wantCalls:  1,
		},
		{
			name:       "tenant admin is forbidden",
			roles:      []string{authz.TenantAdminRole},
			wantStatus: http.StatusForbidden,
		},
		{
			name:       "user missing from request context",
			roles:      []string{authz.ProviderAdminRole},
			noUser:     true,
			wantStatus: http.StatusInternalServerError,
		},
		{
			name:       "user is not a member of the org",
			roles:      []string{authz.ProviderAdminRole},
			otherOrg:   true,
			wantStatus: http.StatusForbidden,
		},
		{
			name:       "Site is not registered",
			roles:      []string{authz.ProviderAdminRole},
			unregister: true,
			wantStatus: http.StatusBadRequest,
		},
		{
			name:       "missing siteId",
			roles:      []string{authz.ProviderAdminRole},
			noSiteID:   true,
			wantStatus: http.StatusBadRequest,
		},
		{
			name:       "unknown type",
			roles:      []string{authz.ProviderAdminRole},
			query:      "&type=Bogus",
			wantStatus: http.StatusBadRequest,
		},
		{
			name:       "unknown query parameter",
			roles:      []string{authz.ProviderAdminRole},
			query:      "&foo=bar",
			wantStatus: http.StatusBadRequest,
		},
		{
			name:       "unsupported ordering",
			roles:      []string{authz.ProviderAdminRole},
			query:      "&orderBy=NAME_ASC",
			wantStatus: http.StatusBadRequest,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			f := newNetworkSegmentFixture(t, tt.roles)
			h := NewGetAllNetworkSegmentHandler(f.dbSession, f.scp, common.GetTestConfig())
			if tt.unregister {
				f.unregisterSite(t)
			}

			var legacyVPC *cdbm.Vpc
			if tt.legacyVPC {
				coreVPCID := uuid.New()
				legacyVPC = f.buildVPC(t, f.site, f.ip, cdbm.VpcFlat, &coreVPCID)
				tt.ids = &corev1.NetworkSegmentIdList{NetworkSegmentsIds: []*corev1.NetworkSegmentId{{Value: "1"}}}
				tt.segments = &corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{
					segment("1", corev1.NetworkSegmentType_HOST_INBAND, coreVPCID.String()),
				}}
			}

			if tt.ids != nil {
				f.expectProxyResponse(t, tt.ids, nil)
			} else if tt.proxyError != nil {
				f.expectProxyResponse(t, nil, tt.proxyError)
			}
			if tt.segments != nil {
				f.expectProxyResponse(t, &corev1.BuildInfo{RuntimeConfig: &corev1.RuntimeConfig{MaxFindByIds: 100}}, nil)
				f.expectProxyResponse(t, tt.segments, nil)
			}

			target := "/?siteId=" + f.site.ID.String() + tt.query
			if tt.noSiteID {
				target = "/"
			}
			org, user := f.org, f.user
			if tt.noUser {
				user = nil
			}
			if tt.otherOrg {
				org = "other-org-" + uuid.NewString()
			}
			rec := httptest.NewRecorder()
			require.NoError(t, h.Handle(f.newContext(http.MethodGet, target, org, user, rec)))

			require.Equal(t, tt.wantStatus, rec.Code)
			require.Len(t, f.proxiedReqs, tt.wantCalls)
			if tt.wantStatus != http.StatusOK {
				return
			}

			assert.Equal(t, corev1.Forge_FindNetworkSegmentIds_FullMethodName, f.proxiedReqs[0].FullMethod)
			if tt.wantCalls == 3 {
				assert.Equal(t, corev1.Forge_Version_FullMethodName, f.proxiedReqs[1].FullMethod)
				assert.Equal(t, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, f.proxiedReqs[2].FullMethod)
			}

			var got []*model.APINetworkSegment
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &got))
			gotIDs := []string{}
			for _, s := range got {
				gotIDs = append(gotIDs, s.ID)
			}
			assert.Equal(t, tt.wantIDs, gotIDs)

			var page pagination.PageResponse
			require.NoError(t, json.Unmarshal([]byte(rec.Header().Get(pagination.ResponseHeaderName)), &page))
			assert.Equal(t, tt.wantTotal, page.Total)

			if tt.name == "descending order and paging" {
				assert.Equal(t, 2, page.PageNumber)
				assert.Equal(t, 2, page.PageSize)
				require.NotNil(t, page.OrderBy)
				assert.Equal(t, "ID_DESC", *page.OrderBy)
			}
			if legacyVPC != nil {
				require.NotNil(t, got[0].VpcID)
				assert.Equal(t, legacyVPC.ID.String(), *got[0].VpcID)
			}

			if tt.name == "type filter returns only HostInband segments ordered by ID" {
				assert.Equal(t, "vpc-1", *got[0].VpcID)
				assert.Nil(t, got[1].VpcID)
				assert.Equal(t, model.APINetworkSegmentTypeHostInband, got[0].Type)
				assert.Equal(t, []string{"10.0.0.1/24"}, got[0].Prefixes)
			}
		})
	}
}

// TestGetAllNetworkSegmentHandler_Batches checks that records are read within
// Core's ID limit, all under one deadline, and that later batches still count.
func TestGetAllNetworkSegmentHandler_Batches(t *testing.T) {
	const segmentCount = 101

	tests := []struct {
		name        string
		maxFindByID uint32
		wantBatches []int
	}{
		{name: "Core default limit", maxFindByID: 100, wantBatches: []int{100, 1}},
		{name: "lower configured limit", maxFindByID: 50, wantBatches: []int{50, 50, 1}},
		{name: "limit not reported", maxFindByID: 0, wantBatches: []int{100, 1}},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			f := newNetworkSegmentFixture(t, []string{authz.ProviderAdminRole})
			h := NewGetAllNetworkSegmentHandler(f.dbSession, f.scp, common.GetTestConfig())

			ids := &corev1.NetworkSegmentIdList{}
			for i := range segmentCount {
				ids.NetworkSegmentsIds = append(ids.NetworkSegmentsIds, &corev1.NetworkSegmentId{Value: fmt.Sprintf("segment-%03d", i)})
			}
			lastID := ids.NetworkSegmentsIds[segmentCount-1].GetValue()

			// Only the last segment, which lands in the final batch, is HostInband.
			f.expectProxyResponse(t, ids, nil)
			f.expectProxyResponse(t, &corev1.BuildInfo{RuntimeConfig: &corev1.RuntimeConfig{MaxFindByIds: tt.maxFindByID}}, nil)
			start := 0
			for _, size := range tt.wantBatches {
				segments := &corev1.NetworkSegmentList{}
				for _, id := range ids.NetworkSegmentsIds[start : start+size] {
					segmentType := corev1.NetworkSegmentType_TENANT
					if id.GetValue() == lastID {
						segmentType = corev1.NetworkSegmentType_HOST_INBAND
					}
					segments.NetworkSegments = append(segments.NetworkSegments, &corev1.NetworkSegment{
						Id:     id,
						Config: &corev1.NetworkSegmentConfig{SegmentType: segmentType},
					})
				}
				f.expectProxyResponse(t, segments, nil)
				start += size
			}

			rec := httptest.NewRecorder()
			target := "/?siteId=" + f.site.ID.String() + "&type=HostInband&pageSize=1"
			require.NoError(t, h.Handle(f.newContext(http.MethodGet, target, f.org, f.user, rec)))
			require.Equal(t, http.StatusOK, rec.Code, rec.Body.String())

			require.Len(t, f.proxiedReqs, 2+len(tt.wantBatches))
			for i, size := range tt.wantBatches {
				var coreReq corev1.NetworkSegmentsByIdsRequest
				require.NoError(t, protojson.Unmarshal(f.proxiedReqs[2+i].RequestJSON, &coreReq))
				assert.Len(t, coreReq.GetNetworkSegmentsIds(), size)
			}

			// A shared budget gives every Core call the same deadline.
			for _, deadline := range f.deadlines {
				assert.Equal(t, f.deadlines[0], deadline)
			}

			var got []*model.APINetworkSegment
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &got))
			require.Len(t, got, 1)
			assert.Equal(t, lastID, got[0].ID)

			var page pagination.PageResponse
			require.NoError(t, json.Unmarshal([]byte(rec.Header().Get(pagination.ResponseHeaderName)), &page))
			assert.Equal(t, 1, page.Total)
		})
	}
}

func TestCreateOrUpdateVPCNetworkSegmentHandler_Handle(t *testing.T) {
	segmentID := uuid.NewString()
	bound := func(vpcID string) *corev1.NetworkSegment {
		return &corev1.NetworkSegment{
			Id:       &corev1.NetworkSegmentId{Value: segmentID},
			Metadata: &corev1.Metadata{Name: "inband"},
			Config: &corev1.NetworkSegmentConfig{
				VpcId:       &corev1.VpcId{Value: vpcID},
				SegmentType: corev1.NetworkSegmentType_HOST_INBAND,
			},
		}
	}

	tests := []struct {
		name string
		// vpc selects the VPC: "flat", "flat-controller-id", "non-flat", "other-provider" or "missing".
		vpc        string
		roles      []string
		badVPCID   bool
		badSegID   bool
		noUser     bool
		otherOrg   bool
		unregister bool
		proxyError error
		wantStatus int
		wantCalls  int
	}{
		{name: "binds a FLAT VPC", vpc: "flat", wantStatus: http.StatusOK, wantCalls: 1},
		{name: "uses the controller VPC ID on Core", vpc: "flat-controller-id", wantStatus: http.StatusOK, wantCalls: 1},
		{name: "non-FLAT VPC is rejected", vpc: "non-flat", wantStatus: http.StatusBadRequest},
		{name: "missing VPC", vpc: "missing", wantStatus: http.StatusNotFound},
		{name: "VPC on another provider's Site", vpc: "other-provider", wantStatus: http.StatusForbidden},
		{name: "tenant admin is forbidden", vpc: "flat", roles: []string{authz.TenantAdminRole}, wantStatus: http.StatusForbidden},
		{name: "invalid VPC ID", vpc: "flat", badVPCID: true, wantStatus: http.StatusBadRequest},
		{name: "invalid segment ID", vpc: "flat", badSegID: true, wantStatus: http.StatusBadRequest},
		{name: "user missing from request context", vpc: "flat", noUser: true, wantStatus: http.StatusInternalServerError},
		{name: "user is not a member of the org", vpc: "flat", otherOrg: true, wantStatus: http.StatusForbidden},
		{name: "VPC Site is not registered", vpc: "flat", unregister: true, wantStatus: http.StatusBadRequest},
		{
			name:       "segment bound to another VPC",
			vpc:        "flat",
			proxyError: swe.WrapErr(status.Error(codes.FailedPrecondition, "bound to another VPC")),
			wantStatus: http.StatusConflict,
			wantCalls:  1,
		},
		{
			name:       "segment not found",
			vpc:        "flat",
			proxyError: swe.WrapErr(status.Error(codes.NotFound, "segment not found")),
			wantStatus: http.StatusNotFound,
			wantCalls:  1,
		},
		{
			name:       "segment is not HostInband",
			vpc:        "flat",
			proxyError: swe.WrapErr(status.Error(codes.InvalidArgument, "not a HostInband segment")),
			wantStatus: http.StatusBadRequest,
			wantCalls:  1,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			roles := tt.roles
			if roles == nil {
				roles = []string{authz.ProviderAdminRole}
			}
			f := newNetworkSegmentFixture(t, roles)
			h := NewCreateOrUpdateVPCNetworkSegmentHandler(f.dbSession, f.scp, common.GetTestConfig())

			vpcID := uuid.New()
			coreVPCID := vpcID
			switch tt.vpc {
			case "flat":
				vpcID = f.buildVPC(t, f.site, f.ip, cdbm.VpcFlat, nil).ID
				coreVPCID = vpcID
			case "flat-controller-id":
				coreVPCID = uuid.New()
				vpcID = f.buildVPC(t, f.site, f.ip, cdbm.VpcFlat, &coreVPCID).ID
			case "non-flat":
				vpcID = f.buildVPC(t, f.site, f.ip, cdbm.VpcFNN, nil).ID
			case "other-provider":
				otherOrg := "other-org-" + uuid.NewString()
				otherUser := common.TestBuildUser(t, f.dbSession, "other-starfleet-"+uuid.NewString(), otherOrg, []string{authz.ProviderAdminRole})
				otherIP := common.TestBuildInfrastructureProvider(t, f.dbSession, "Other Provider", otherOrg, otherUser)
				otherSite := common.TestBuildSite(t, f.dbSession, otherIP, "Other Site", otherUser)
				vpcID = f.buildVPC(t, otherSite, otherIP, cdbm.VpcFlat, nil).ID
			}

			if tt.unregister {
				f.unregisterSite(t)
			}
			if tt.wantCalls > 0 {
				f.expectProxyResponse(t, bound(coreVPCID.String()), tt.proxyError)
			}

			vpcParam, segParam := vpcID.String(), segmentID
			if tt.badVPCID {
				vpcParam = "not-a-uuid"
			}
			if tt.badSegID {
				segParam = "not-a-uuid"
			}
			org, user := f.org, f.user
			if tt.noUser {
				user = nil
			}
			if tt.otherOrg {
				org = "other-org-" + uuid.NewString()
			}
			rec := httptest.NewRecorder()
			ec := f.newContext(http.MethodPut, "/", org, user, rec)
			ec.SetParamNames("orgName", "id", "networkSegmentId")
			ec.SetParamValues(org, vpcParam, segParam)
			require.NoError(t, h.Handle(ec))

			require.Equal(t, tt.wantStatus, rec.Code)
			require.Len(t, f.proxiedReqs, tt.wantCalls)
			if tt.wantCalls == 0 {
				return
			}

			assert.Equal(t, corev1.Forge_AttachNetworkSegmentToVpc_FullMethodName, f.proxiedReqs[0].FullMethod)
			var req corev1.AttachNetworkSegmentToVpcRequest
			require.NoError(t, protojson.Unmarshal(f.proxiedReqs[0].RequestJSON, &req))
			assert.Equal(t, segmentID, req.GetNetworkSegmentId().GetValue())
			assert.Equal(t, coreVPCID.String(), req.GetVpcId().GetValue())
			assert.False(t, req.GetAllowReplace())

			if tt.wantStatus == http.StatusOK {
				var got model.APINetworkSegment
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &got))
				assert.Equal(t, segmentID, got.ID)
				assert.Equal(t, model.APINetworkSegmentTypeHostInband, got.Type)
				require.NotNil(t, got.VpcID)
				// The response reports the REST VPC ID even when Core uses another one.
				assert.Equal(t, vpcID.String(), *got.VpcID)
			}
		})
	}
}
