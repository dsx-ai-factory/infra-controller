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

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	tmocks "go.temporal.io/sdk/mocks"
	tp "go.temporal.io/sdk/temporal"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	"github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
)

func TestGetSiteConfigHandler_Handle(t *testing.T) {
	siteConfig := &corev1.SiteConfig{
		Sitename: cutil.GetPtr("site-a"),
		Asn:      65001,
	}
	unknownSharedMethod := fmt.Errorf("%w: %q on %q", client.ErrUnknownProxyMethod, "GetSiteConfig", "forge.Forge")
	unknownCoreMethod := fmt.Errorf("%w: %q", errors.New("unknown NICo Core method"), "GetSiteConfig")
	preDispatchForbidden := status.Error(codes.PermissionDenied, "unexpected HTTP status code received from server: 403 (Forbidden); malformed header: missing HTTP content-type")
	unimplemented := status.Error(codes.Unimplemented, "")

	tests := []struct {
		name string
		// roles are the caller's roles in the org that owns the Site.
		roles []string
		// noUser leaves the request without an authenticated user.
		noUser bool
		// siteStatus overrides the Registered status of the Site.
		siteStatus string
		// pathSiteID overrides the Site ID in the URL.
		pathSiteID func(f *getSiteConfigHandlerFixture) string
		// rawQuery appends a query string to the request URL.
		rawQuery   string
		proxyError error
		wantStatus int
		// wantProxyCalls is the number of Core calls the handler must make.
		wantProxyCalls int
	}{
		{
			name:           "Provider Admin reads the Site config",
			roles:          []string{authz.ProviderAdminRole},
			wantStatus:     http.StatusOK,
			wantProxyCalls: 1,
		},
		{
			name:           "Provider Viewer reads the Site config",
			roles:          []string{authz.ProviderViewerRole},
			wantStatus:     http.StatusOK,
			wantProxyCalls: 1,
		},
		{
			name:       "rejects a Tenant Admin",
			roles:      []string{authz.TenantAdminRole},
			wantStatus: http.StatusForbidden,
		},
		{
			name:       "rejects a request without a user",
			roles:      []string{authz.ProviderAdminRole},
			noUser:     true,
			wantStatus: http.StatusInternalServerError,
		},
		{
			name:       "rejects unknown query parameters",
			roles:      []string{authz.ProviderAdminRole},
			rawQuery:   "foo=bar",
			wantStatus: http.StatusBadRequest,
		},
		{
			name:  "rejects a Site owned by another Provider",
			roles: []string{authz.ProviderAdminRole},
			pathSiteID: func(f *getSiteConfigHandlerFixture) string {
				return f.otherProviderSiteID
			},
			wantStatus: http.StatusForbidden,
		},
		{
			name:  "returns not found for an unknown Site",
			roles: []string{authz.ProviderAdminRole},
			pathSiteID: func(*getSiteConfigHandlerFixture) string {
				return uuid.NewString()
			},
			wantStatus: http.StatusNotFound,
		},
		{
			name:  "rejects an invalid Site ID",
			roles: []string{authz.ProviderAdminRole},
			pathSiteID: func(*getSiteConfigHandlerFixture) string {
				return "not-a-uuid"
			},
			wantStatus: http.StatusBadRequest,
		},
		{
			name:       "rejects a Site that is not Registered",
			roles:      []string{authz.ProviderAdminRole},
			siteStatus: cdbm.SiteStatusPending,
			wantStatus: http.StatusBadRequest,
		},
		{
			name:           "reports an older Core pre-dispatch 403 as not implemented",
			roles:          []string{authz.ProviderAdminRole},
			proxyError:     skuProxyActivityError("InvokeCoreGRPCOnSite", swe.WrapErr(preDispatchForbidden)),
			wantStatus:     http.StatusNotImplemented,
			wantProxyCalls: 1,
		},
		{
			name:           "reports an older Core Unimplemented reply as not implemented",
			roles:          []string{authz.ProviderAdminRole},
			proxyError:     skuProxyActivityError("InvokeCoreGRPCOnSite", swe.WrapErr(unimplemented)),
			wantStatus:     http.StatusNotImplemented,
			wantProxyCalls: 1,
		},
		{
			name:           "reports a v2.2.2 shared-proxy Site Agent as not implemented",
			roles:          []string{authz.ProviderAdminRole},
			proxyError:     skuProxyActivityError("InvokeCoreGRPCOnSite", unknownSharedMethod),
			wantStatus:     http.StatusNotImplemented,
			wantProxyCalls: 1,
		},
		{
			name:           "reports a v2.0 Core-only Site Agent as not implemented",
			roles:          []string{authz.ProviderAdminRole},
			proxyError:     skuProxyActivityError("InvokeCoreGRPCOnSite", unknownCoreMethod),
			wantStatus:     http.StatusNotImplemented,
			wantProxyCalls: 1,
		},
		{
			name:           "reports a v2.3.0-rc.1 Site Agent typed descriptor rejection as not implemented",
			roles:          []string{authz.ProviderAdminRole},
			proxyError:     skuProxyActivityError("InvokeCoreGRPCOnSite", tp.NewNonRetryableApplicationError(unknownSharedMethod.Error(), swe.ErrTypeNICoUnimplemented, unknownSharedMethod)),
			wantStatus:     http.StatusNotImplemented,
			wantProxyCalls: 1,
		},
		{
			name:           "preserves a handler PermissionDenied reply as forbidden",
			roles:          []string{authz.ProviderAdminRole},
			proxyError:     skuProxyActivityError("InvokeCoreGRPCOnSite", swe.WrapErr(status.Error(codes.PermissionDenied, "caller is not permitted"))),
			wantStatus:     http.StatusForbidden,
			wantProxyCalls: 1,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			siteStatus := cdbm.SiteStatusRegistered
			if tt.siteStatus != "" {
				siteStatus = tt.siteStatus
			}
			fixture := newGetSiteConfigHandlerFixture(t, tt.roles, siteStatus)
			siteID := fixture.siteID
			if tt.pathSiteID != nil {
				siteID = tt.pathSiteID(fixture)
			}
			if tt.wantProxyCalls > 0 {
				fixture.expectProxyResponse(t, siteConfig, tt.proxyError)
			}

			rec := fixture.request(t, siteID, tt.rawQuery, !tt.noUser)
			assert.Equal(t, tt.wantStatus, rec.Code)
			require.Len(t, fixture.proxiedReqs, tt.wantProxyCalls)
			if tt.wantProxyCalls > 0 {
				assert.Equal(t, corev1.Forge_GetSiteConfig_FullMethodName, fixture.proxiedReqs[0].FullMethod)
			}
			if tt.wantStatus != http.StatusOK {
				return
			}

			var resp model.APISiteConfig
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &resp))
			assert.Equal(t, cutil.GetPtr("site-a"), resp.Sitename)
			assert.Equal(t, uint32(65001), resp.Asn)
		})
	}
}

type getSiteConfigHandlerFixture struct {
	org                 string
	siteID              string
	otherProviderSiteID string
	user                *cdbm.User
	handler             GetSiteConfigHandler
	tsc                 *tmocks.Client
	proxiedReqs         []grpcproxy.Request
}

func newGetSiteConfigHandlerFixture(t *testing.T, roles []string, siteStatus string) *getSiteConfigHandlerFixture {
	t.Helper()

	dbSession := common.TestInitDB(t)
	t.Cleanup(dbSession.Close)
	common.TestSetupSchema(t, dbSession)

	org := "test-org-" + uuid.NewString()
	user := common.TestBuildUser(t, dbSession, "test-starfleet-id-"+uuid.NewString(), org, roles)
	ip := common.TestBuildInfrastructureProvider(t, dbSession, "Test Infrastructure Provider", org, user)
	site := common.TestBuildSite(t, dbSession, ip, "Test Site", user)

	otherOrg := "test-org-" + uuid.NewString()
	otherUser := common.TestBuildUser(t, dbSession, "test-starfleet-id-"+uuid.NewString(), otherOrg, []string{authz.ProviderAdminRole})
	otherIP := common.TestBuildInfrastructureProvider(t, dbSession, "Other Infrastructure Provider", otherOrg, otherUser)
	otherSite := common.TestBuildSite(t, dbSession, otherIP, "Other Site", otherUser)

	tsc := &tmocks.Client{}
	scp := sc.NewClientPool(nil)
	sDAO := cdbm.NewSiteDAO(dbSession)
	for _, st := range []*cdbm.Site{site, otherSite} {
		_, err := sDAO.Update(context.Background(), nil, cdbm.SiteUpdateInput{
			SiteID: st.ID,
			Status: cutil.GetPtr(siteStatus),
		})
		require.NoError(t, err)
		scp.IDClientMap[st.ID.String()] = tsc
	}

	return &getSiteConfigHandlerFixture{
		org:                 org,
		siteID:              site.ID.String(),
		otherProviderSiteID: otherSite.ID.String(),
		user:                user,
		handler:             NewGetSiteConfigHandler(dbSession, scp),
		tsc:                 tsc,
	}
}

func (f *getSiteConfigHandlerFixture) expectProxyResponse(t *testing.T, resp *corev1.SiteConfig, proxyError error) {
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
	}).Return(wrun, nil).Once()
}

func (f *getSiteConfigHandlerFixture) request(t *testing.T, siteID string, rawQuery string, withUser bool) *httptest.ResponseRecorder {
	t.Helper()

	target := "/"
	if rawQuery != "" {
		target = "/?" + rawQuery
	}
	e := echo.New()
	req := httptest.NewRequest(http.MethodGet, target, nil)
	rec := httptest.NewRecorder()
	ec := e.NewContext(req, rec)
	ec.SetParamNames("orgName", "id")
	ec.SetParamValues(f.org, siteID)
	if withUser {
		ec.Set("user", f.user)
	}

	require.NoError(t, f.handler.Handle(ec))
	return rec
}
