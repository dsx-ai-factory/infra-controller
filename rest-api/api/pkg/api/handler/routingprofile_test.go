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
	"time"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
	temporalEnums "go.temporal.io/api/enums/v1"
	tmocks "go.temporal.io/sdk/mocks"
	"go.temporal.io/sdk/temporal"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"

	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cconfig "github.com/NVIDIA/infra-controller/rest-api/common/pkg/config"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

func TestUpdateTenantRoutingProfileHandler_Handle(t *testing.T) {
	cases := []struct {
		name          string
		currentTenant bool
		prepare       func(*testing.T, *tenantRoutingProfileFixture)
		status        int
		calls         int
		commitWarning string
	}{
		{
			name:          "tenant cannot select an unlisted profile",
			currentTenant: true,
			prepare:       func(t *testing.T, f *tenantRoutingProfileFixture) { f.profile = "unknown" },
			status:        http.StatusForbidden,
			calls:         1,
		},
		{
			name:          "tenant without a default has no permitted profiles",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.current.Tenant.RoutingProfileType = nil
				f.current.PermittedRoutingProfileTypes = nil
			},
			status: http.StatusForbidden,
			calls:  1,
		},
		{
			name:          "failure to read updated permissions reports the committed update",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.refreshErr = temporal.NewNonRetryableApplicationError("Core unavailable", swe.ErrTypeNICoUnavailable, nil)
			},
			status:        http.StatusServiceUnavailable,
			calls:         3,
			commitWarning: "the default routing profile was updated",
		},
		{
			name:          "Core failure during update may have committed",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.updateErr = temporal.NewNonRetryableApplicationError("Core unavailable", swe.ErrTypeNICoUnavailable, nil)
			},
			status:        http.StatusServiceUnavailable,
			calls:         2,
			commitWarning: "the update may have committed",
		},
		{
			name:          "privileged tenant updates its own default",
			currentTenant: true,
			status:        http.StatusOK,
			calls:         3,
		},
		{
			name:          "tenant cannot select another organization in the body or query",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.body = fmt.Sprintf(`{"siteId":%q,"defaultRoutingProfile":"internal","tenantId":%q,"organizationId":"other-tenant"}`, f.siteID, uuid.NewString())
			},
			status: http.StatusOK,
			calls:  3,
		},
		{
			name:          "unprivileged tenant cannot update its default",
			currentTenant: true,
			prepare:       func(t *testing.T, f *tenantRoutingProfileFixture) { f.setPrivilege(t, false) },
			status:        http.StatusForbidden,
		},
		{
			name:          "unprivileged tenant cannot probe an unregistered site",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.setPrivilege(t, false)
				_, err := f.db.DB.NewUpdate().Model(f.site).Set("status = ?", cdbm.SiteStatusPending).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusForbidden,
		},
		{
			name:          "site denial overrides account privilege",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				cdbm.TestBuildTenantSite(t, f.db, f.tenant, f.site, &cdbm.TenantSiteConfig{
					TargetedInstanceCreation: cutil.GetPtr(false),
				}, f.user)
			},
			status: http.StatusForbidden,
		},
		{
			name:          "site grant permits update without account-wide privilege",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.setPrivilege(t, false)
				cdbm.TestBuildTenantSite(t, f.db, f.tenant, f.site, &cdbm.TenantSiteConfig{
					TargetedInstanceCreation: cutil.GetPtr(true),
				}, f.user)
			},
			status: http.StatusOK,
			calls:  3,
		},
		{
			name:          "privilege at another provider does not grant access",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				other := common.TestBuildInfrastructureProvider(t, f.db, "Other", "other-provider", f.user)
				_, err := f.db.DB.NewUpdate().Model(f.site).Set("infrastructure_provider_id = ?", other.ID).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusForbidden,
		},
		{
			name:          "site grant still requires a Ready account",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				cdbm.TestBuildTenantSite(t, f.db, f.tenant, f.site, &cdbm.TenantSiteConfig{
					TargetedInstanceCreation: cutil.GetPtr(true),
				}, f.user)
				_, err := f.db.DB.NewUpdate().Model(f.account).Set("status = ?", cdbm.TenantAccountStatusInvited).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusForbidden,
		},
		{
			name:          "provider role alone cannot use current tenant endpoint",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.user = common.TestBuildUser(t, f.db, uuid.NewString(), f.org, []string{authz.ProviderAdminRole})
			},
			status: http.StatusForbidden,
		},
		{
			name:          "tenant cannot use another org path",
			currentTenant: true,
			prepare:       func(t *testing.T, f *tenantRoutingProfileFixture) { f.org = "other-tenant" },
			status:        http.StatusForbidden,
		},
		{
			name:   "provider changes unprivileged default without rereading permissions",
			status: http.StatusOK,
			calls:  2,
		},
		{
			name: "configured profile is passed unchanged",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.profile = "TENANT_EDGE"
				f.updated.Tenant.RoutingProfileType = cutil.GetPtr(f.profile)
			},
			status: http.StatusOK,
			calls:  2,
		},
		{
			name:    "missing user",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) { f.user = nil },
			status:  http.StatusInternalServerError,
		},
		{
			name:    "wrong org membership",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) { f.org = "another-org" },
			status:  http.StatusForbidden,
		},
		{
			name: "provider viewer cannot mutate",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.user = common.TestBuildUser(t, f.db, uuid.NewString(), f.org, []string{authz.ProviderViewerRole})
			},
			status: http.StatusForbidden,
		},
		{
			name:          "privileged tenant updates its own default by UUID",
			currentTenant: true,
			prepare:       func(t *testing.T, f *tenantRoutingProfileFixture) { f.tenantID = f.tenant.ID.String() },
			status:        http.StatusOK,
			calls:         3,
		},
		{
			name: "dual-role org updates its own Tenant by UUID under Provider rules at its own Site",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.org = f.tenant.Org
				provider := f.addProviderRole(t)
				common.TestBuildTenantAccount(t, f.db, provider, &f.tenant.ID, f.tenant.Org, cdbm.TenantAccountStatusReady, f.user)
				_, err := f.db.DB.NewUpdate().Model(f.site).Set("infrastructure_provider_id = ?", provider.ID).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusOK,
			calls:  2,
		},
		{
			name:          "dual-role org updates its own Tenant by UUID under Tenant rules at another Provider's Site",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				provider := f.addProviderRole(t)
				common.TestBuildTenantAccount(t, f.db, provider, &f.tenant.ID, f.tenant.Org, cdbm.TenantAccountStatusReady, f.user)
				f.tenantID = f.tenant.ID.String()
			},
			status: http.StatusOK,
			calls:  3,
		},
		{
			name:          "tenant cannot update another tenant by UUID",
			currentTenant: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				other := common.TestBuildTenant(t, f.db, "Other Tenant", "other-tenant", f.user)
				f.tenantID = other.ID.String()
			},
			status: http.StatusForbidden,
		},
		{
			name:    "malformed tenant ID",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) { f.tenantID = "invalid" },
			status:  http.StatusBadRequest,
		},
		{
			name:    "missing tenant",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) { f.tenantID = uuid.NewString() },
			status:  http.StatusNotFound,
		},
		{
			name:    "account ID cannot be used as Tenant ID",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) { f.tenantID = f.account.ID.String() },
			status:  http.StatusNotFound,
		},
		{
			name: "unlinked Tenant cannot be updated by Provider",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				_, err := f.db.DB.NewUpdate().Model(f.account).Set("tenant_id = NULL").WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusForbidden,
		},
		{
			name: "foreign account",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				other := common.TestBuildInfrastructureProvider(t, f.db, "Other", "other-provider", f.user)
				_, err := f.db.DB.NewUpdate().Model(f.account).Set("infrastructure_provider_id = ?", other.ID).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusForbidden,
		},
		{
			name: "unaccepted account",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				_, err := f.db.DB.NewUpdate().Model(f.account).Set("status = ?", cdbm.TenantAccountStatusInvited).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusBadRequest,
		},
		{
			name:    "malformed JSON",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) { f.body = "{" },
			status:  http.StatusBadRequest,
		},
		{
			name:    "invalid request rejected before proxy",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) { f.profile = "" },
			status:  http.StatusBadRequest,
		},
		{
			name:    "missing site",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) { f.siteID = uuid.NewString() },
			status:  http.StatusBadRequest,
		},
		{
			name: "foreign site",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				other := common.TestBuildInfrastructureProvider(t, f.db, "Other", "other-provider", f.user)
				_, err := f.db.DB.NewUpdate().Model(f.site).Set("infrastructure_provider_id = ?", other.ID).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusForbidden,
		},
		{
			name: "unregistered site",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				_, err := f.db.DB.NewUpdate().Model(f.site).Set("status = ?", cdbm.SiteStatusPending).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusBadRequest,
		},
		{
			name: "site without native networking",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				_, err := f.db.DB.NewUpdate().Model(f.site).Set("config = NULL").WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusBadRequest,
		},
		{
			name:    "tenant missing on Core",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) { f.current.Tenant = nil },
			status:  http.StatusNotFound,
			calls:   1,
		},
		{
			name: "mismatched Core identity cannot target another tenant",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.current.Tenant.OrganizationId = "other-tenant"
			},
			status: http.StatusInternalServerError,
			calls:  1,
		},
		{
			name:    "missing concurrency token prevents update",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) { f.current.Tenant.Version = "" },
			status:  http.StatusInternalServerError,
			calls:   1,
		},
		{
			name:    "metadata cannot be reconstructed from stale REST state",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) { f.current.Tenant.Metadata = nil },
			status:  http.StatusInternalServerError,
			calls:   1,
		},
		{
			name: "Core read failure prevents mutation",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.readErr = temporal.NewNonRetryableApplicationError("Core unavailable", swe.ErrTypeNICoUnavailable, nil)
			},
			status: http.StatusServiceUnavailable,
			calls:  1,
		},
		{
			name: "active FNN VPC rejection is preserved",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.updateErr = temporal.NewNonRetryableApplicationError("tenant has active FNN VPCs", swe.ErrTypeNICoFailedPrecondition, nil)
			},
			status: http.StatusPreconditionFailed,
			calls:  2,
		},
		{
			name: "concurrent update rejection is preserved without retry",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.updateErr = temporal.NewNonRetryableApplicationError("tenant version changed", swe.ErrTypeNICoFailedPrecondition, nil)
			},
			status: http.StatusPreconditionFailed,
			calls:  2,
		},
		{
			name: "unknown profile rejected by Core",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.updateErr = temporal.NewNonRetryableApplicationError("RoutingProfile not found", swe.ErrTypeNICoObjectNotFound, nil)
			},
			status: http.StatusBadRequest,
			calls:  2,
		},
		{
			name:          "empty mutation response is not success",
			prepare:       func(t *testing.T, f *tenantRoutingProfileFixture) { f.updated.Tenant = nil },
			status:        http.StatusInternalServerError,
			calls:         2,
			commitWarning: "the update may have committed",
		},
		{
			name: "unchanged response is not success",
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				f.updated.Tenant.RoutingProfileType = cutil.GetPtr("EXTERNAL")
			},
			status:        http.StatusInternalServerError,
			calls:         2,
			commitWarning: "the update may have committed",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := newTenantRoutingProfileFixture(t)
			if tc.currentTenant {
				f.org = f.tenant.Org
				f.user = common.TestBuildUser(t, f.db, uuid.NewString(), f.org, []string{authz.TenantAdminRole})
				f.setPrivilege(t, true)
				f.tenantID = "current"
			}
			if tc.prepare != nil {
				tc.prepare(t, f)
			}
			if f.body == "" {
				f.body = fmt.Sprintf(`{"siteId":%q,"defaultRoutingProfile":%q}`, f.siteID, f.profile)
			}
			if tc.calls > 0 {
				f.expectProxy(t, corev1.Forge_FindTenant_FullMethodName, f.current, f.readErr)
			}
			if tc.calls >= 2 {
				f.expectProxy(t, corev1.Forge_UpdateTenant_FullMethodName, f.updated, f.updateErr)
			}
			if tc.calls == 3 {
				f.expectProxy(t, corev1.Forge_FindTenant_FullMethodName, &corev1.FindTenantResponse{Tenant: f.updated.Tenant, PermittedRoutingProfileTypes: []string{"INTERNAL", "EDGE"}}, f.refreshErr)
			}
			e := echo.New()
			h := NewUpdateTenantRoutingProfileHandler(f.db, f.scp)
			path := "/org/:orgName/nico/tenant/:id/routing-profile"
			url := "/org/" + f.org + "/nico/tenant/" + f.tenantID + "/routing-profile"
			if f.tenantID == "current" {
				path = "/org/:orgName/nico/tenant/current/routing-profile"
				url = "/org/" + f.org + "/nico/tenant/current/routing-profile?tenantId=" + uuid.NewString()
			}
			e.PATCH(path, h.Handle, func(next echo.HandlerFunc) echo.HandlerFunc {
				return func(c echo.Context) error {
					c.Set("user", f.user)
					return next(c)
				}
			})
			req := httptest.NewRequest(http.MethodPatch, url, strings.NewReader(f.body))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()
			e.ServeHTTP(rec, req)
			assert.Equal(t, tc.status, rec.Code, rec.Body.String())
			require.Len(t, f.calls, tc.calls)
			f.client.AssertExpectations(t)
			if tc.commitWarning != "" {
				assert.Contains(t, rec.Body.String(), tc.commitWarning)
				assert.Contains(t, rec.Body.String(), "retrieve the Tenant routing profile before submitting another request")
			} else {
				assert.NotContains(t, rec.Body.String(), "retrieve the Tenant routing profile before submitting another request")
			}
			if tc.calls > 0 {
				var read corev1.FindTenantRequest
				require.NoError(t, protojson.Unmarshal(f.calls[0].RequestJSON, &read))
				assert.Equal(t, f.tenant.Org, read.TenantOrganizationId)
			}
			if tc.calls >= 2 {
				var update corev1.UpdateTenantRequest
				require.NoError(t, protojson.Unmarshal(f.calls[1].RequestJSON, &update))
				assert.Equal(t, f.tenant.Org, update.OrganizationId)
				assert.Equal(t, f.current.Tenant.Version, update.GetIfVersionMatch())
				assert.True(t, proto.Equal(f.current.Tenant.Metadata, update.Metadata))
				assert.Empty(t, f.calls[1].EncryptedSecrets)
			}
			if tc.status == http.StatusOK {
				if tc.currentTenant {
					assert.JSONEq(t, `{"defaultRoutingProfile":"internal","permittedRoutingProfiles":["internal","EDGE"]}`, rec.Body.String())
				} else {
					assert.JSONEq(t, fmt.Sprintf(`{"defaultRoutingProfile":%q,"permittedRoutingProfiles":[%q]}`, f.profile, f.profile), rec.Body.String())
				}
			}
			if tc.calls == 3 {
				var read corev1.FindTenantRequest
				require.NoError(t, protojson.Unmarshal(f.calls[2].RequestJSON, &read))
				assert.Equal(t, f.tenant.Org, read.TenantOrganizationId)
			}
		})
	}
}

func TestGetTenantRoutingProfileHandler_Handle(t *testing.T) {
	cases := []struct {
		name         string
		tenantAdmin  bool
		current      bool
		prepare      func(*testing.T, *tenantRoutingProfileFixture)
		status       int
		calls        int
		message      string
		wantProfiles string
	}{
		{name: "provider viewer reads linked tenant", prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			f.user = common.TestBuildUser(t, f.db, uuid.NewString(), f.org, []string{authz.ProviderViewerRole})
			f.setPrivilege(t, true)
		}, status: http.StatusOK, calls: 1, wantProfiles: `["external","internal"]`},
		{name: "tenant with an allocation reads its own default without alternatives", tenantAdmin: true, current: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				common.TestBuildAllocation(t, f.db, f.site, f.tenant, "test allocation", f.user)
			}, status: http.StatusOK, calls: 1, wantProfiles: `["external"]`},
		{name: "missing user", prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			f.user = nil
		}, status: http.StatusInternalServerError},
		{name: "unknown site", prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			f.siteID = uuid.NewString()
		}, status: http.StatusBadRequest, message: "Could not find Site with ID specified in query"},
		{name: "unregistered site", prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			_, err := f.db.DB.NewUpdate().Model(f.site).Set("status = ?", cdbm.SiteStatusPending).WherePK().Exec(context.Background())
			require.NoError(t, err)
		}, status: http.StatusBadRequest, message: "Site specified in query must be in Registered state"},
		{name: "site without native networking", prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			_, err := f.db.DB.NewUpdate().Model(f.site).Set("config = NULL").WherePK().Exec(context.Background())
			require.NoError(t, err)
		}, status: http.StatusBadRequest, message: "Site specified in query must have native networking enabled"},
		{name: "Core failure is returned", prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			f.readErr = temporal.NewNonRetryableApplicationError("Core unavailable", swe.ErrTypeNICoUnavailable, nil)
		}, status: http.StatusServiceUnavailable, calls: 1},
		{name: "provider cannot read a foreign site", prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			other := common.TestBuildInfrastructureProvider(t, f.db, "Other", "other-provider", f.user)
			_, err := f.db.DB.NewUpdate().Model(f.site).Set("infrastructure_provider_id = ?", other.ID).WherePK().Exec(context.Background())
			require.NoError(t, err)
		}, status: http.StatusForbidden},
		{name: "provider cannot probe a foreign unregistered site", prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			other := common.TestBuildInfrastructureProvider(t, f.db, "Other", "other-provider", f.user)
			_, err := f.db.DB.NewUpdate().Model(f.site).Set("infrastructure_provider_id = ?", other.ID).Set("status = ?", cdbm.SiteStatusPending).WherePK().Exec(context.Background())
			require.NoError(t, err)
		}, status: http.StatusForbidden},
		{name: "malformed site ID", prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			f.siteID = "invalid"
		}, status: http.StatusBadRequest, message: "Invalid Site ID in query"},
		{name: "provider requires linked account", prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			_, err := f.db.DB.NewUpdate().Model(f.account).Set("tenant_id = NULL").WherePK().Exec(context.Background())
			require.NoError(t, err)
		}, status: http.StatusForbidden},
		{name: "tenant admin reads its own routing profile by UUID", tenantAdmin: true, prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			f.setPrivilege(t, true)
		}, status: http.StatusOK, calls: 1, wantProfiles: `["external","internal"]`},
		{name: "dual-role org reads its own Tenant by UUID without a Tenant Account from its own Provider", tenantAdmin: true, prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			f.addProviderRole(t)
			f.setPrivilege(t, true)
		}, status: http.StatusOK, calls: 1, wantProfiles: `["external","internal"]`},
		{name: "dual-role org reads its own Tenant by UUID under Tenant rules at another Provider's Site", tenantAdmin: true, prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			provider := f.addProviderRole(t)
			common.TestBuildTenantAccount(t, f.db, provider, &f.tenant.ID, f.tenant.Org, cdbm.TenantAccountStatusReady, f.user)
			f.setPrivilege(t, true)
		}, status: http.StatusOK, calls: 1, wantProfiles: `["external","internal"]`},
		{name: "tenant admin needs site access to read by its own UUID", tenantAdmin: true, status: http.StatusForbidden},
		{name: "tenant without site access cannot probe an unregistered site", tenantAdmin: true, current: true,
			prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
				_, err := f.db.DB.NewUpdate().Model(f.site).Set("status = ?", cdbm.SiteStatusPending).WherePK().Exec(context.Background())
				require.NoError(t, err)
			}, status: http.StatusForbidden},
		{name: "tenant admin cannot read another tenant by UUID", tenantAdmin: true, prepare: func(t *testing.T, f *tenantRoutingProfileFixture) {
			f.setPrivilege(t, true)
			other := common.TestBuildTenant(t, f.db, "Other Tenant", "other-tenant", f.user)
			common.TestBuildAllocation(t, f.db, f.site, other, "other tenant allocation", f.user)
			f.tenantID = other.ID.String()
		}, status: http.StatusForbidden},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := newTenantRoutingProfileFixture(t)
			if tc.tenantAdmin {
				f.org = f.tenant.Org
				f.user = common.TestBuildUser(t, f.db, uuid.NewString(), f.org, []string{authz.TenantAdminRole})
			}
			if tc.current {
				f.tenantID = "current"
			}
			if tc.prepare != nil {
				tc.prepare(t, f)
			}
			if tc.calls > 0 {
				f.expectProxy(t, corev1.Forge_FindTenant_FullMethodName, f.current, f.readErr)
			}
			e := echo.New()
			handler := NewGetTenantRoutingProfileHandler(f.db, f.scp)
			withUser := func(c echo.Context) error {
				c.Set("user", f.user)
				return handler.Handle(c)
			}
			e.GET("/org/:orgName/nico/tenant/current/routing-profile", withUser)
			e.GET("/org/:orgName/nico/tenant/:id/routing-profile", withUser)
			rec := httptest.NewRecorder()
			path := fmt.Sprintf("/org/%s/nico/tenant/%s/routing-profile?siteId=%s", f.org, f.tenantID, f.siteID)
			e.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, path, nil))
			require.Equal(t, tc.status, rec.Code, rec.Body.String())
			if tc.message != "" {
				assert.Contains(t, rec.Body.String(), tc.message)
			}
			require.Len(t, f.calls, tc.calls)
			if tc.calls > 0 {
				var read corev1.FindTenantRequest
				require.NoError(t, protojson.Unmarshal(f.calls[0].RequestJSON, &read))
				assert.Equal(t, f.tenant.Org, read.TenantOrganizationId)
			}
			if tc.status == http.StatusOK {
				assert.JSONEq(t, `{"defaultRoutingProfile":"external","permittedRoutingProfiles":`+tc.wantProfiles+`}`, rec.Body.String())
			}
		})
	}
}

type tenantRoutingProfileFixture struct {
	db         *cdb.Session
	org        string
	user       *cdbm.User
	site       *cdbm.Site
	account    *cdbm.TenantAccount
	tenant     *cdbm.Tenant
	tenantID   string
	siteID     string
	profile    string
	body       string
	current    *corev1.FindTenantResponse
	updated    *corev1.UpdateTenantResponse
	readErr    error
	updateErr  error
	refreshErr error
	client     *tmocks.Client
	scp        *sc.ClientPool
	calls      []grpcproxy.Request
}

func newTenantRoutingProfileFixture(t *testing.T) *tenantRoutingProfileFixture {
	t.Helper()
	db := common.TestInitDB(t)
	t.Cleanup(db.Close)
	common.TestSetupSchema(t, db)
	org := "provider-org"
	user := common.TestBuildUser(t, db, uuid.NewString(), org, []string{authz.ProviderAdminRole})
	provider := common.TestBuildInfrastructureProvider(t, db, "Provider", org, user)
	tenant := common.TestBuildTenant(t, db, "REST display name", "tenant-org", user)
	account := common.TestBuildTenantAccount(t, db, provider, &tenant.ID, tenant.Org, cdbm.TenantAccountStatusReady, user)
	site := common.TestBuildSite(t, db, provider, "Site", user)
	_, err := cdbm.NewSiteDAO(db).Update(context.Background(), nil, cdbm.SiteUpdateInput{
		SiteID: site.ID,
		Status: cutil.GetPtr(cdbm.SiteStatusRegistered),
		Config: &cdbm.SiteConfigUpdateInput{
			NativeNetworking: cutil.GetPtr(true),
		},
	})
	require.NoError(t, err)
	client := &tmocks.Client{}
	scp := sc.NewClientPool(nil)
	scp.IDClientMap[site.ID.String()] = client
	current := &corev1.Tenant{
		OrganizationId: tenant.Org,
		Metadata: &corev1.Metadata{
			Name: "Core's authoritative display name",
		},
		Version:            "V7-T1761856992374052",
		RoutingProfileType: cutil.GetPtr("EXTERNAL"),
	}
	updated := proto.Clone(current).(*corev1.Tenant)
	updated.Version = "V8-T1761856992374053"
	updated.RoutingProfileType = cutil.GetPtr("INTERNAL")
	return &tenantRoutingProfileFixture{
		db:       db,
		org:      org,
		user:     user,
		site:     site,
		account:  account,
		tenant:   tenant,
		tenantID: tenant.ID.String(),
		siteID:   site.ID.String(),
		profile:  "internal",
		current: &corev1.FindTenantResponse{
			Tenant:                       current,
			PermittedRoutingProfileTypes: []string{"EXTERNAL", "INTERNAL"},
		},
		updated: &corev1.UpdateTenantResponse{
			Tenant: updated,
		},
		client: client,
		scp:    scp,
	}
}

func (f *tenantRoutingProfileFixture) expectProxy(t *testing.T, method string, response proto.Message, resultErr error) {
	t.Helper()
	run := &tmocks.WorkflowRun{}
	run.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		out := args.Get(1).(*grpcproxy.Response)
		data, err := protojson.Marshal(response)
		require.NoError(t, err)
		out.ResponseJSON = data
	}).Return(resultErr).Once()
	f.client.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName,
		mock.MatchedBy(func(req grpcproxy.Request) bool { return req.FullMethod == method }),
	).Run(func(args mock.Arguments) {
		f.calls = append(f.calls, args.Get(3).(grpcproxy.Request))
	}).Return(run, nil).Once()
	t.Cleanup(func() { run.AssertExpectations(t) })
}

func (f *tenantRoutingProfileFixture) setPrivilege(t *testing.T, enabled bool) {
	t.Helper()
	_, err := cdbm.NewTenantAccountDAO(f.db).Update(context.Background(), nil, cdbm.TenantAccountUpdateInput{
		TenantAccountID: f.account.ID,
		Config: &cdbm.TenantAccountConfig{
			TargetedInstanceCreation: enabled,
		},
	})
	require.NoError(t, err)
}

func (f *tenantRoutingProfileFixture) addProviderRole(t *testing.T) *cdbm.InfrastructureProvider {
	t.Helper()
	f.user = common.TestBuildUser(t, f.db, uuid.NewString(), f.org, []string{authz.TenantAdminRole, authz.ProviderAdminRole})
	return common.TestBuildInfrastructureProvider(t, f.db, "Tenant's Provider", f.org, f.user)
}

func TestGetVPCRoutingProfileHandler_Handle(t *testing.T) {
	cases := []struct {
		name          string
		profile       *string
		retained      *corev1.VpcRetainedVniAllocation
		activeVni     uint32
		expectedState string
	}{
		{
			name:          "authoritative state uses REST identity and normalized profile",
			profile:       cutil.GetPtr("EXTERNAL"),
			retained:      &corev1.VpcRetainedVniAllocation{PoolName: "vpc-vni", Vni: 10100},
			activeVni:     51000,
			expectedState: `{"vpcId":%q,"version":"V7-T1761856992374052","routingProfile":"external","activeVni":51000,"retainedAllocation":{"poolName":"vpc-vni","vni":10100}}`,
		},
		{
			name:          "inspection preserves absent profile and allocation",
			expectedState: `{"vpcId":%q,"version":"V7-T1761856992374052","routingProfile":null,"activeVni":0,"retainedAllocation":null}`,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := newVPCRoutingProfileHandlerFixture(t)
			authorizationDeadline := f.captureAuthorizationDeadline(t)
			state := f.routingState()
			state.RoutingProfileType = tc.profile
			state.RetainedAllocation = tc.retained
			state.ActiveVni = tc.activeVni
			f.expectProxy(t, corev1.Forge_GetVpcRoutingState_FullMethodName, state, nil, nil)

			rec := f.request(t, context.Background(), http.MethodGet, "")
			assert.Equal(t, http.StatusOK, rec.Code, rec.Body.String())
			assert.JSONEq(t, fmt.Sprintf(tc.expectedState, f.vpc.ID.String()), rec.Body.String())
			require.Len(t, f.proxiedReqs, 1)
			var req corev1.VpcRoutingStateRequest
			require.NoError(t, protojson.Unmarshal(f.proxiedReqs[0].RequestJSON, &req))
			assert.Equal(t, f.controllerID.String(), req.GetId().GetValue())
			require.Len(t, f.deadlines, 1)
			assert.Equal(t, *authorizationDeadline, f.deadlines[0], "the proxy must preserve the authorization deadline")
		})
	}
	t.Run("authorization", func(t *testing.T) {
		assertVPCRoutingProfileProviderOnly(t, http.MethodGet, "")
	})
	accessCases := []struct {
		name   string
		setup  func(*testing.T, *vpcRoutingProfileHandlerFixture)
		status int
	}{
		{
			name: "missing user",
			setup: func(t *testing.T, f *vpcRoutingProfileHandlerFixture) {
				f.user = nil
			},
			status: http.StatusInternalServerError,
		},
		{
			name: "dual-role user in tenant-only org has no Provider",
			setup: func(t *testing.T, f *vpcRoutingProfileHandlerFixture) {
				f.org = "tenant-only-org-" + uuid.NewString()
				f.user = common.TestBuildUser(t, f.dbSession, uuid.NewString(), f.org, []string{authz.ProviderAdminRole, authz.TenantAdminRole})
				tenant := common.TestBuildTenant(t, f.dbSession, "Tenant Only", f.org, f.user)
				require.NotNil(t, tenant)
			},
			status: http.StatusBadRequest,
		},
		{
			name: "malformed VPC identity",
			setup: func(t *testing.T, f *vpcRoutingProfileHandlerFixture) {
				f.vpcID = "not-a-uuid"
			},
			status: http.StatusBadRequest,
		},
		{
			name: "missing VPC",
			setup: func(t *testing.T, f *vpcRoutingProfileHandlerFixture) {
				f.vpcID = uuid.NewString()
			},
			status: http.StatusNotFound,
		},
		{
			name: "VPC belongs to another provider",
			setup: func(t *testing.T, f *vpcRoutingProfileHandlerFixture) {
				provider := common.TestBuildInfrastructureProvider(t, f.dbSession, "Other Provider", uuid.NewString(), f.user)
				_, err := f.dbSession.DB.NewUpdate().Model(f.vpc).Set("infrastructure_provider_id = ?", provider.ID).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusForbidden,
		},
		{
			name: "VPC Site belongs to another provider",
			setup: func(t *testing.T, f *vpcRoutingProfileHandlerFixture) {
				provider := common.TestBuildInfrastructureProvider(t, f.dbSession, "Other Provider", uuid.NewString(), f.user)
				_, err := f.dbSession.DB.NewUpdate().Model(f.site).Set("infrastructure_provider_id = ?", provider.ID).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
			status: http.StatusForbidden,
		},
		{
			name: "unregistered Site",
			setup: func(t *testing.T, f *vpcRoutingProfileHandlerFixture) {
				_, err := cdbm.NewSiteDAO(f.dbSession).Update(context.Background(), nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, Status: cutil.GetPtr(cdbm.SiteStatusPending)})
				require.NoError(t, err)
			},
			status: http.StatusBadRequest,
		},
	}
	for _, tc := range accessCases {
		t.Run(tc.name, func(t *testing.T) {
			f := newVPCRoutingProfileHandlerFixture(t)
			tc.setup(t, f)
			rec := f.request(t, context.Background(), http.MethodGet, "")
			assert.Equal(t, tc.status, rec.Code, rec.Body.String())
			assert.Empty(t, f.proxiedReqs)
		})
	}
	readCases := []struct {
		name   string
		change func(*corev1.VpcRoutingState)
		getErr error
		status int
	}{
		{name: "missing authoritative identity", change: func(s *corev1.VpcRoutingState) { s.Id = nil }, status: http.StatusInternalServerError},
		{name: "old Core reports unsupported method", getErr: temporal.NewNonRetryableApplicationError("unsupported method", swe.ErrTypeNICoUnimplemented, nil), status: http.StatusNotImplemented},
	}
	for _, tc := range readCases {
		t.Run(tc.name, func(t *testing.T) {
			f := newVPCRoutingProfileHandlerFixture(t)
			state := f.routingState()
			if tc.change != nil {
				tc.change(state)
			}
			f.expectProxy(t, corev1.Forge_GetVpcRoutingState_FullMethodName, state, tc.getErr, nil)
			rec := f.request(t, context.Background(), http.MethodGet, "")
			assert.Equal(t, tc.status, rec.Code, rec.Body.String())
			assert.NotContains(t, rec.Body.String(), "may have committed")
			require.Len(t, f.proxiedReqs, 1)
		})
	}
}

func TestUpdateVPCRoutingProfileHandler_Handle(t *testing.T) {
	for _, rejected := range []bool{false, true} {
		t.Run(map[bool]string{false: "Pending creation blocks profile mutation", true: "rejected creation blocks profile mutation"}[rejected], func(t *testing.T) {
			f := newVPCRoutingProfileHandlerFixture(t)
			dao := cdbm.NewVpcDAO(f.dbSession)
			_, err := dao.Update(context.Background(), nil, cdbm.VpcUpdateInput{VpcID: f.vpc.ID, Status: cutil.GetPtr(cdbm.VpcStatusPending)})
			require.NoError(t, err)
			message := "creation is pending"
			if rejected {
				_, err = dao.RejectCreation(context.Background(), f.vpc.ID)
				require.NoError(t, err)
				message = "creation has stopped"
			}
			response := f.request(t, context.Background(), http.MethodPatch, `{"ifVersionMatch":"V8-T1761856992374053","routingProfile":"EXTERNAL"}`)
			assert.Equal(t, http.StatusConflict, response.Code)
			assert.Contains(t, response.Body.String(), message)
			assert.Empty(t, f.proxiedReqs)
		})
	}
	cases := []struct {
		name        string
		body        string
		coreProfile string
		apiProfile  string
		exactVni    *uint32
	}{
		{
			name:        "normalizes alias and forwards exact VNI",
			body:        `{"routingProfile":"external","vni":51000,"ifVersionMatch":"V1-T1"}`,
			coreProfile: "EXTERNAL",
			apiProfile:  "external",
			exactVni:    cutil.GetPtr(uint32(51000)),
		},
		{
			name:        "preserves configured profile and delegates VNI selection",
			body:        `{"routingProfile":"tenant-edge"}`,
			coreProfile: "tenant-edge",
			apiProfile:  "tenant-edge",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := newVPCRoutingProfileHandlerFixture(t)
			observed := f.routingState()
			changed := f.routingState()
			changed.Version = "V8-T1761856992374053"
			changed.RoutingProfileType = cutil.GetPtr(tc.coreProfile)
			changed.ActiveVni = 51000
			changed.RetainedAllocation = &corev1.VpcRetainedVniAllocation{PoolName: "vpc-vni", Vni: observed.ActiveVni}
			f.expectProxy(t, corev1.Forge_GetVpcRoutingState_FullMethodName, observed, nil, nil)
			f.expectProxy(t, corev1.Forge_ChangeVpcRoutingProfile_FullMethodName, changed, nil, nil)

			rec := f.request(t, context.Background(), http.MethodPatch, tc.body)
			assert.Equal(t, http.StatusOK, rec.Code, rec.Body.String())
			assert.JSONEq(t, fmt.Sprintf(`{"vpcId":%q,"version":"V8-T1761856992374053","routingProfile":%q,"activeVni":51000,"retainedAllocation":{"poolName":"vpc-vni","vni":10100}}`, f.vpc.ID.String(), tc.apiProfile), rec.Body.String())
			require.Len(t, f.proxiedReqs, 2)
			assert.Equal(t, corev1.Forge_GetVpcRoutingState_FullMethodName, f.proxiedReqs[0].FullMethod)
			assert.Equal(t, corev1.Forge_ChangeVpcRoutingProfile_FullMethodName, f.proxiedReqs[1].FullMethod)
			var read corev1.VpcRoutingStateRequest
			require.NoError(t, protojson.Unmarshal(f.proxiedReqs[0].RequestJSON, &read))
			assert.Equal(t, f.controllerID.String(), read.GetId().GetValue())
			var change corev1.VpcChangeRoutingProfileRequest
			require.NoError(t, protojson.Unmarshal(f.proxiedReqs[1].RequestJSON, &change))
			assert.Equal(t, f.controllerID.String(), change.GetId().GetValue())
			require.NotNil(t, change.IfVersionMatch)
			assert.Equal(t, observed.Version, *change.IfVersionMatch)
			assert.Equal(t, tc.coreProfile, change.RoutingProfileType)
			assert.Equal(t, tc.exactVni, change.Vni)
			require.Len(t, f.deadlines, 2)
			assert.Equal(t, f.deadlines[0], f.deadlines[1], "the mutation must not restart the caller timeout")
			assert.Positive(t, time.Until(f.deadlines[0]))
			assert.LessOrEqual(t, time.Until(f.deadlines[0]), cutil.WorkflowContextTimeout)
		})
	}
	t.Run("authorization", func(t *testing.T) {
		assertVPCRoutingProfileProviderOnly(t, http.MethodPatch, `{"routingProfile":"external"}`)
	})
	failureCases := []struct {
		name             string
		body             string
		readErr          error
		invalidRead      bool
		cancelAfterRead  bool
		mutationErr      error
		changeAck        func(*corev1.VpcRoutingState)
		status           int
		calls            int
		mayHaveCommitted bool
	}{
		{name: "invalid request cannot read or mutate", body: `{"routingProfile":"external","vni":0}`, status: http.StatusBadRequest},
		{name: "failed read cannot mutate", readErr: temporal.NewNonRetryableApplicationError("Core unavailable", swe.ErrTypeNICoUnavailable, nil), status: http.StatusServiceUnavailable, calls: 1},
		{name: "invalid read cannot mutate", invalidRead: true, status: http.StatusInternalServerError, calls: 1},
		{name: "cancellation after read cannot mutate", cancelAfterRead: true, status: http.StatusGatewayTimeout, calls: 1},
		{name: "stale version is returned without reread or retry", mutationErr: temporal.NewNonRetryableApplicationError("stale VPC version", swe.ErrTypeNICoFailedPrecondition, nil), status: http.StatusPreconditionFailed, calls: 2},
		{name: "unsupported mutation remains 501", mutationErr: temporal.NewNonRetryableApplicationError("unsupported method", swe.ErrTypeNICoUnimplemented, nil), status: http.StatusNotImplemented, calls: 2},
		{name: "ambiguous timeout is returned without retry", mutationErr: temporal.NewTimeoutError(temporalEnums.TIMEOUT_TYPE_START_TO_CLOSE, nil), status: http.StatusGatewayTimeout, calls: 2, mayHaveCommitted: true},
		{name: "wrong acknowledged exact VNI", changeAck: func(s *corev1.VpcRoutingState) { s.ActiveVni = 51001 }, status: http.StatusInternalServerError, calls: 2, mayHaveCommitted: true},
	}
	for _, tc := range failureCases {
		t.Run(tc.name, func(t *testing.T) {
			f := newVPCRoutingProfileHandlerFixture(t)
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			if tc.calls > 0 {
				observed := f.routingState()
				if tc.invalidRead {
					observed.Version = ""
				}
				var afterGet func()
				if tc.cancelAfterRead {
					// Return a successful read, then cancel before the handler can submit the change.
					afterGet = cancel
				}
				f.expectProxy(t, corev1.Forge_GetVpcRoutingState_FullMethodName, observed, tc.readErr, afterGet)
			}
			if tc.calls == 2 {
				changed := f.routingState()
				changed.Version = "V8-T1761856992374053"
				changed.RoutingProfileType = cutil.GetPtr("EXTERNAL")
				changed.ActiveVni = 51000
				changed.RetainedAllocation = &corev1.VpcRetainedVniAllocation{PoolName: "vpc-vni", Vni: 10100}
				if tc.changeAck != nil {
					tc.changeAck(changed)
				}
				f.expectProxy(t, corev1.Forge_ChangeVpcRoutingProfile_FullMethodName, changed, tc.mutationErr, nil)
			}
			body := tc.body
			if body == "" {
				body = `{"routingProfile":"external","vni":51000}`
			}
			rec := f.request(t, ctx, http.MethodPatch, body)
			assert.Equal(t, tc.status, rec.Code, rec.Body.String())
			require.Len(t, f.proxiedReqs, tc.calls)
			if tc.mayHaveCommitted {
				assert.Contains(t, rec.Body.String(), "may have committed")
				assert.Contains(t, rec.Body.String(), "inspect VPC routing state before submitting another request")
			} else {
				assert.NotContains(t, rec.Body.String(), "may have committed")
			}
			if tc.calls == 2 {
				var change corev1.VpcChangeRoutingProfileRequest
				require.NoError(t, protojson.Unmarshal(f.proxiedReqs[1].RequestJSON, &change))
				assert.Equal(t, "V7-T1761856992374052", change.GetIfVersionMatch())
			}
		})
	}
}

func TestReleaseVPCInactiveVniHandler_Handle(t *testing.T) {
	for _, rejected := range []bool{false, true} {
		t.Run(map[bool]string{false: "Pending creation blocks release", true: "rejected creation blocks release"}[rejected], func(t *testing.T) {
			f := newVPCRoutingProfileHandlerFixture(t)
			dao := cdbm.NewVpcDAO(f.dbSession)
			_, err := dao.Update(context.Background(), nil, cdbm.VpcUpdateInput{VpcID: f.vpc.ID, Status: cutil.GetPtr(cdbm.VpcStatusPending)})
			require.NoError(t, err)
			message := "creation is pending"
			if rejected {
				_, err = dao.RejectCreation(context.Background(), f.vpc.ID)
				require.NoError(t, err)
				message = "creation has stopped"
			}
			response := f.request(t, context.Background(), http.MethodPost, `{"ifVersionMatch":"V8-T1761856992374053","expectedInactiveVni":10100}`)
			assert.Equal(t, http.StatusConflict, response.Code)
			assert.Contains(t, response.Body.String(), message)
			assert.Empty(t, f.proxiedReqs)
		})
	}
	t.Run("lost release reply preserves original retry and pending inspection", func(t *testing.T) {
		f := newVPCRoutingProfileHandlerFixture(t)
		body := `{"ifVersionMatch":"V8-T1761856992374053","expectedInactiveVni":10100}`
		f.expectProxy(t, corev1.Forge_ReleaseVpcInactiveVni_FullMethodName, nil,
			temporal.NewTimeoutError(temporalEnums.TIMEOUT_TYPE_START_TO_CLOSE, nil), nil)
		first := f.request(t, context.Background(), http.MethodPost, body)
		assert.Equal(t, http.StatusGatewayTimeout, first.Code)
		assert.Contains(t, first.Body.String(), "may have committed")

		f.expectProxy(t, corev1.Forge_ReleaseVpcInactiveVni_FullMethodName, nil,
			temporal.NewNonRetryableApplicationError("original version is stale", swe.ErrTypeNICoFailedPrecondition, nil), nil)
		retry := f.request(t, context.Background(), http.MethodPost, body)
		assert.Equal(t, http.StatusPreconditionFailed, retry.Code)
		assert.Contains(t, retry.Body.String(), "this rejection does not establish whether it completed")
		assert.Contains(t, retry.Body.String(), "inspect VPC routing state")
		require.Len(t, f.proxiedReqs, 2)
		assert.JSONEq(t, string(f.proxiedReqs[0].RequestJSON), string(f.proxiedReqs[1].RequestJSON))

		state := f.routingState()
		state.Version = "V9-T1761856992374054"
		state.ActiveVni = 51000
		state.RetainedAllocation = &corev1.VpcRetainedVniAllocation{PoolName: "vpc-vni", Vni: 10100}
		f.expectProxy(t, corev1.Forge_GetVpcRoutingState_FullMethodName, state, nil, nil)
		pending := f.request(t, context.Background(), http.MethodGet, "")
		assert.Equal(t, http.StatusOK, pending.Code)
		assert.Contains(t, pending.Body.String(), `"retainedAllocation":{"poolName":"vpc-vni","vni":10100}`)
		state.RetainedAllocation = nil
		f.expectProxy(t, corev1.Forge_GetVpcRoutingState_FullMethodName, state, nil, nil)
		confirmed := f.request(t, context.Background(), http.MethodGet, "")
		assert.Equal(t, http.StatusOK, confirmed.Code)
		assert.Contains(t, confirmed.Body.String(), `"retainedAllocation":null`)
		require.Len(t, f.proxiedReqs, 4)
	})
	t.Run("forwards observed version and exact allocation without reading again", func(t *testing.T) {
		f := newVPCRoutingProfileHandlerFixture(t)
		authorizationDeadline := f.captureAuthorizationDeadline(t)
		f.expectProxy(t, corev1.Forge_ReleaseVpcInactiveVni_FullMethodName, f.releaseResult(), nil, nil)

		rec := f.request(t, context.Background(), http.MethodPost, `{"ifVersionMatch":"V8-T1761856992374053","expectedInactiveVni":10100}`)
		assert.Equal(t, http.StatusOK, rec.Code, rec.Body.String())
		assert.JSONEq(t, fmt.Sprintf(`{"vpcId":%q,"version":"V9-T1761856992374054","routingProfile":"external","activeVni":51000,"releasedInactiveVni":10100}`, f.vpc.ID.String()), rec.Body.String())
		require.Len(t, f.proxiedReqs, 1)
		assert.Equal(t, corev1.Forge_ReleaseVpcInactiveVni_FullMethodName, f.proxiedReqs[0].FullMethod)
		var release corev1.VpcReleaseInactiveVniRequest
		require.NoError(t, protojson.Unmarshal(f.proxiedReqs[0].RequestJSON, &release))
		assert.Equal(t, f.controllerID.String(), release.GetId().GetValue())
		require.NotNil(t, release.IfVersionMatch)
		assert.Equal(t, "V8-T1761856992374053", *release.IfVersionMatch)
		require.NotNil(t, release.ExpectedInactiveVni)
		assert.Equal(t, uint32(10100), *release.ExpectedInactiveVni)
		require.Len(t, f.deadlines, 1)
		assert.Equal(t, *authorizationDeadline, f.deadlines[0], "the proxy must preserve the authorization deadline")
	})
	t.Run("authorization", func(t *testing.T) {
		assertVPCRoutingProfileProviderOnly(t, http.MethodPost, `{"ifVersionMatch":"V8-T1761856992374053","expectedInactiveVni":10100}`)
	})
	cases := []struct {
		name             string
		body             string
		getErr           error
		changeAck        func(*corev1.VpcReleaseInactiveVniResult)
		cancelAfterBind  bool
		status           int
		calls            int
		mayHaveCommitted bool
	}{
		{name: "missing observed version cannot release", body: `{"expectedInactiveVni":10100}`, status: http.StatusBadRequest},
		{name: "cancellation after binding cannot release", cancelAfterBind: true, status: http.StatusGatewayTimeout},
		{name: "stale version is returned without refresh or retry", getErr: temporal.NewNonRetryableApplicationError("stale VPC version", swe.ErrTypeNICoFailedPrecondition, nil), status: http.StatusPreconditionFailed, calls: 1},
		{name: "ambiguous timeout is returned without retry", getErr: temporal.NewTimeoutError(temporalEnums.TIMEOUT_TYPE_START_TO_CLOSE, nil), status: http.StatusGatewayTimeout, calls: 1, mayHaveCommitted: true},
		{name: "wrong released VNI is not acknowledged", changeAck: func(r *corev1.VpcReleaseInactiveVniResult) { r.ReleasedInactiveVni = 10101 }, status: http.StatusInternalServerError, calls: 1, mayHaveCommitted: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := newVPCRoutingProfileHandlerFixture(t)
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			if tc.cancelAfterBind {
				f.binder = vpcRoutingProfileBinder(func(req interface{}, c echo.Context) error {
					err := (&echo.DefaultBinder{}).Bind(req, c)
					require.NoError(t, err)
					cancel()
					return err
				})
			}
			if tc.calls != 0 {
				result := f.releaseResult()
				if tc.changeAck != nil {
					tc.changeAck(result)
				}
				f.expectProxy(t, corev1.Forge_ReleaseVpcInactiveVni_FullMethodName, result, tc.getErr, nil)
			}
			body := tc.body
			if body == "" {
				body = `{"ifVersionMatch":"V8-T1761856992374053","expectedInactiveVni":10100}`
			}
			rec := f.request(t, ctx, http.MethodPost, body)
			assert.Equal(t, tc.status, rec.Code, rec.Body.String())
			require.Len(t, f.proxiedReqs, tc.calls)
			if tc.mayHaveCommitted {
				assert.Contains(t, rec.Body.String(), "inspect VPC routing state before submitting another request")
			} else {
				assert.NotContains(t, rec.Body.String(), "may have committed")
			}
			if tc.calls == 1 {
				var release corev1.VpcReleaseInactiveVniRequest
				require.NoError(t, protojson.Unmarshal(f.proxiedReqs[0].RequestJSON, &release))
				assert.Equal(t, "V8-T1761856992374053", release.GetIfVersionMatch())
				assert.Equal(t, uint32(10100), release.GetExpectedInactiveVni())
			}
		})
	}
}

type vpcRoutingProfileHandlerFixture struct {
	dbSession    *cdb.Session
	org          string
	user         *cdbm.User
	vpc          *cdbm.Vpc
	site         *cdbm.Site
	vpcID        string
	controllerID uuid.UUID
	scp          *sc.ClientPool
	tsc          *tmocks.Client
	proxiedReqs  []grpcproxy.Request
	deadlines    []time.Time
	binder       echo.Binder
}

// vpcRoutingProfileQueryHook inspects the context used for authorization queries.
type vpcRoutingProfileQueryHook func(context.Context)

// BeforeQuery observes the query context without changing it.
func (h vpcRoutingProfileQueryHook) BeforeQuery(ctx context.Context, _ *bun.QueryEvent) context.Context {
	h(ctx)
	return ctx
}

// AfterQuery leaves the query result unchanged.
func (vpcRoutingProfileQueryHook) AfterQuery(context.Context, *bun.QueryEvent) {}

// captureAuthorizationDeadline records the deadline shared by authorization and the proxy.
func (f *vpcRoutingProfileHandlerFixture) captureAuthorizationDeadline(t *testing.T) *time.Time {
	t.Helper()
	var deadline time.Time
	f.dbSession.DB.AddQueryHook(vpcRoutingProfileQueryHook(func(ctx context.Context) {
		queryDeadline, ok := ctx.Deadline()
		require.True(t, ok, "authorization queries must have a deadline")
		assert.Positive(t, time.Until(queryDeadline))
		assert.LessOrEqual(t, time.Until(queryDeadline), cutil.WorkflowContextTimeout)
		if deadline.IsZero() {
			deadline = queryDeadline
		}
		assert.Equal(t, deadline, queryDeadline)
	}))
	return &deadline
}

// vpcRoutingProfileBinder lets a test cancel the request after normal binding.
type vpcRoutingProfileBinder func(interface{}, echo.Context) error

// Bind invokes the test's binding callback.
func (b vpcRoutingProfileBinder) Bind(req interface{}, c echo.Context) error {
	return b(req, c)
}

func newVPCRoutingProfileHandlerFixture(t *testing.T) *vpcRoutingProfileHandlerFixture {
	t.Helper()
	dbSession := common.TestInitDB(t)
	t.Cleanup(dbSession.Close)
	common.TestSetupSchema(t, dbSession)
	org := "routing-profile-org-" + uuid.NewString()
	user := common.TestBuildUser(t, dbSession, uuid.NewString(), org, []string{authz.ProviderAdminRole})
	provider := common.TestBuildInfrastructureProvider(t, dbSession, "Routing Profile Provider", org, user)
	tenant := common.TestBuildTenant(t, dbSession, "Routing Profile Tenant", org, user)
	site := common.TestBuildSite(t, dbSession, provider, "Routing Profile Site", user)
	_, err := cdbm.NewSiteDAO(dbSession).Update(context.Background(), nil, cdbm.SiteUpdateInput{
		SiteID: site.ID,
		Status: cutil.GetPtr(cdbm.SiteStatusRegistered),
	})
	require.NoError(t, err)
	controllerID := uuid.New()
	vpc := common.TestBuildVPC(t, dbSession, "Routing Profile VPC", provider, tenant, site, &controllerID, cutil.GetPtr(cdbm.VpcFNN), nil, cdbm.VpcStatusReady, user)
	require.NotEqual(t, vpc.ID, controllerID)
	tsc := &tmocks.Client{}
	tsc.Test(t)
	t.Cleanup(func() { tsc.AssertExpectations(t) })
	scp := sc.NewClientPool(nil)
	scp.IDClientMap[site.ID.String()] = tsc
	return &vpcRoutingProfileHandlerFixture{
		dbSession:    dbSession,
		org:          org,
		user:         user,
		vpc:          vpc,
		site:         site,
		vpcID:        vpc.ID.String(),
		controllerID: controllerID,
		scp:          scp,
		tsc:          tsc,
	}
}

func (f *vpcRoutingProfileHandlerFixture) routingState() *corev1.VpcRoutingState {
	return &corev1.VpcRoutingState{
		Id:                 &corev1.VpcId{Value: f.controllerID.String()},
		Version:            "V7-T1761856992374052",
		RoutingProfileType: cutil.GetPtr("INTERNAL"),
		ActiveVni:          10100,
	}
}

func (f *vpcRoutingProfileHandlerFixture) releaseResult() *corev1.VpcReleaseInactiveVniResult {
	return &corev1.VpcReleaseInactiveVniResult{
		Vpc: &corev1.Vpc{
			Id:      &corev1.VpcId{Value: f.controllerID.String()},
			Version: "V9-T1761856992374054",
			Config:  &corev1.VpcConfig{RoutingProfileType: cutil.GetPtr("EXTERNAL")},
			Status:  &corev1.VpcStatus{Vni: cutil.GetPtr(uint32(51000))},
		},
		ReleasedInactiveVni: 10100,
	}
}

func (f *vpcRoutingProfileHandlerFixture) expectProxy(t *testing.T, method string, response proto.Message, getErr error, afterGet func()) {
	t.Helper()
	wrun := &tmocks.WorkflowRun{}
	wrun.Test(t)
	t.Cleanup(func() { wrun.AssertExpectations(t) })
	wrun.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		if response != nil {
			responseJSON, err := protojson.Marshal(response)
			require.NoError(t, err)
			args.Get(1).(*grpcproxy.Response).ResponseJSON = responseJSON
		}
		if afterGet != nil {
			afterGet()
		}
	}).Return(getErr).Once()
	f.tsc.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName,
		mock.MatchedBy(func(req grpcproxy.Request) bool { return req.FullMethod == method }),
	).Run(func(args mock.Arguments) {
		req := args.Get(3).(grpcproxy.Request)
		assert.Empty(t, req.EncryptedSecrets)
		f.proxiedReqs = append(f.proxiedReqs, req)
		deadline, ok := args.Get(0).(context.Context).Deadline()
		require.True(t, ok)
		f.deadlines = append(f.deadlines, deadline)
	}).Return(wrun, nil).Once()
}

func (f *vpcRoutingProfileHandlerFixture) request(t *testing.T, ctx context.Context, method, body string) *httptest.ResponseRecorder {
	t.Helper()
	path := "/vpc/:id/routing-profile"
	if method == http.MethodPost {
		path += "/release-inactive-vni"
	}
	req := httptest.NewRequest(method, "/", strings.NewReader(body)).WithContext(ctx)
	req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
	rec := httptest.NewRecorder()
	e := echo.New()
	if f.binder != nil {
		e.Binder = f.binder
	}
	c := e.NewContext(req, rec)
	c.SetPath(path)
	c.SetParamNames("orgName", "id")
	c.SetParamValues(f.org, f.vpcID)
	if f.user != nil {
		c.Set("user", f.user)
	}
	var err error
	switch method {
	case http.MethodGet:
		err = NewGetVPCRoutingProfileHandler(f.dbSession, f.scp).Handle(c)
	case http.MethodPatch:
		err = NewUpdateVPCRoutingProfileHandler(f.dbSession, f.scp).Handle(c)
	case http.MethodPost:
		err = NewReleaseVPCInactiveVniHandler(f.dbSession, f.scp).Handle(c)
	default:
		t.Fatalf("unsupported routing profile test method %q", method)
	}
	require.NoError(t, err)
	return rec
}

func assertVPCRoutingProfileProviderOnly(t *testing.T, method, body string) {
	t.Helper()
	for _, role := range []string{authz.ProviderViewerRole, authz.TenantAdminRole} {
		t.Run(role, func(t *testing.T) {
			f := newVPCRoutingProfileHandlerFixture(t)
			org := f.user.OrgData[f.org]
			org.Roles = []string{role}
			f.user.OrgData[f.org] = org
			rec := f.request(t, context.Background(), method, body)
			assert.Equal(t, http.StatusForbidden, rec.Code, rec.Body.String())
			assert.Empty(t, f.proxiedReqs)
		})
	}
}

func TestGetAllSiteRoutingProfileDefinitionHandler_Handle(t *testing.T) {
	cases := []struct {
		name    string
		tenant  bool
		prepare func(*testing.T, *profileQueryFixture)
		status  int
		calls   int
		message string
	}{
		{
			name:    "dual-role tenant on another provider site lists only permitted tiers",
			tenant:  true,
			status:  http.StatusOK,
			calls:   4,
			prepare: func(t *testing.T, f *profileQueryFixture) { f.addProviderRole(t) },
		},
		{
			name:   "provider omitted filters remain omitted",
			tenant: false,
			status: http.StatusOK,
			calls:  2,
		},
		{
			name:   "provider forwards explicit false and zero",
			tenant: false,
			status: http.StatusOK,
			calls:  2,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("internal", "false")
				f.query.Set("minimumAccessTier", "0")
				f.filter.Internal = cutil.GetPtr(false)
				f.filter.MinimumAccessTier = cutil.GetPtr(uint32(0))
			},
		},
		{
			name:   "provider forwards true and maximum tier",
			tenant: false,
			status: http.StatusOK,
			calls:  2,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("internal", "true")
				f.query.Set("minimumAccessTier", "4294967295")
				f.filter.Internal = cutil.GetPtr(true)
				f.filter.MinimumAccessTier = cutil.GetPtr(uint32(4294967295))
				f.profiles.Profiles[0].Config.Internal = cutil.GetPtr(true)
				f.profiles.Profiles[0].Config.AccessTier = cutil.GetPtr(uint32(4294967295))
			},
		},
		{
			name:   "tenant omitted minimum uses default",
			tenant: true,
			status: http.StatusOK,
			calls:  4,
		},
		{
			name:   "tenant equal minimum allowed",
			tenant: true,
			status: http.StatusOK,
			calls:  4,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("minimumAccessTier", "2")
			},
		},
		{
			name:   "tenant higher minimum preserved",
			tenant: true,
			status: http.StatusOK,
			calls:  4,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("minimumAccessTier", "3")
				f.filter.MinimumAccessTier = cutil.GetPtr(uint32(3))
			},
		},
		{
			name:    "tenant lower minimum rejected before listing",
			tenant:  true,
			status:  http.StatusForbidden,
			calls:   2,
			message: "access tiers lower",
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("minimumAccessTier", "1")
			},
		},
		{
			name:   "unset default tier is zero",
			tenant: true,
			status: http.StatusOK,
			calls:  4,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.defaultProfile.Profiles[0].Config.AccessTier = nil
				f.query.Set("minimumAccessTier", "0")
				f.filter.MinimumAccessTier = cutil.GetPtr(uint32(0))
			},
		},
		{
			name:   "unprivileged tenant denied list",
			tenant: true,
			status: http.StatusForbidden,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.setPrivilege(t, false)
			},
		},
		{
			name:    "unprivileged tenant cannot probe an unregistered site",
			tenant:  true,
			status:  http.StatusForbidden,
			calls:   0,
			message: "Tenant does not have Targeted Instance Creation capability enabled for Site",
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.setPrivilege(t, false)
				_, err := f.db.DB.NewUpdate().Model(f.site).Set("status = ?", cdbm.SiteStatusPending).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
		},
		{
			name:   "site denial overrides account grant",
			tenant: true,
			status: http.StatusForbidden,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				cdbm.TestBuildTenantSite(t, f.db, f.tenant, f.site, &cdbm.TenantSiteConfig{TargetedInstanceCreation: cutil.GetPtr(false)}, f.user)
			},
		},
		{
			name:   "site grant allows read",
			tenant: true,
			status: http.StatusOK,
			calls:  4,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.setPrivilege(t, false)
				cdbm.TestBuildTenantSite(t, f.db, f.tenant, f.site, &cdbm.TenantSiteConfig{TargetedInstanceCreation: cutil.GetPtr(true)}, f.user)
			},
		},
		{
			name:   "foreign provider privilege insufficient",
			tenant: true,
			status: http.StatusForbidden,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				other := common.TestBuildInfrastructureProvider(t, f.db, "Other", "other-provider", f.user)
				_, err := f.db.DB.NewUpdate().Model(f.site).Set("infrastructure_provider_id = ?", other.ID).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
		},
		{
			name:   "pending account denied",
			tenant: true,
			status: http.StatusForbidden,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				_, err := f.db.DB.NewUpdate().Model(f.account).Set("status = ?", cdbm.TenantAccountStatusInvited).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
		},
		{
			name:   "provider cannot read another providers site",
			tenant: false,
			status: http.StatusForbidden,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				other := common.TestBuildInfrastructureProvider(t, f.db, "Other", "other-provider", f.user)
				_, err := f.db.DB.NewUpdate().Model(f.site).Set("infrastructure_provider_id = ?", other.ID).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
		},
		{
			name:   "missing user",
			tenant: false,
			status: http.StatusInternalServerError,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.user = nil
			},
		},
		{
			name:   "wrong org",
			tenant: false,
			status: http.StatusForbidden,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.org = "another-org"
			},
		},
		{
			name:   "wrong role",
			tenant: false,
			status: http.StatusForbidden,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.user = common.TestBuildUser(t, f.db, uuid.NewString(), f.org, nil)
			},
		},
		{
			name:   "missing site",
			tenant: false,
			status: http.StatusBadRequest,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Del("siteId")
			},
		},
		{
			name:   "malformed site",
			tenant: false,
			status: http.StatusBadRequest,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("siteId", "invalid")
			},
		},
		{
			name:   "absent site",
			tenant: false,
			status: http.StatusBadRequest,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("siteId", uuid.NewString())
			},
		},
		{
			name:   "unknown filter",
			tenant: false,
			status: http.StatusBadRequest,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("tenantId", uuid.NewString())
			},
		},
		{
			name:    "negative tier",
			tenant:  false,
			status:  http.StatusBadRequest,
			calls:   0,
			message: "Invalid routing profile query",
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("minimumAccessTier", "-1")
			},
		},
		{
			name:   "overflow tier",
			tenant: false,
			status: http.StatusBadRequest,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("minimumAccessTier", "4294967296")
			},
		},
		{
			name:   "invalid boolean",
			tenant: false,
			status: http.StatusBadRequest,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("internal", "not-bool")
			},
		},
		{
			name:   "bad page size",
			tenant: false,
			status: http.StatusBadRequest,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("pageSize", "101")
			},
		},
		{
			name:   "unsupported ordering",
			tenant: false,
			status: http.StatusBadRequest,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("orderBy", "ACCESS_TIER_ASC")
			},
		},
		{
			name:   "unregistered site",
			tenant: false,
			status: http.StatusBadRequest,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				_, err := f.db.DB.NewUpdate().Model(f.site).Set("status = ?", cdbm.SiteStatusPending).WherePK().Exec(context.Background())
				require.NoError(t, err)
			},
		},
		{
			name:   "native networking required",
			tenant: false,
			status: http.StatusBadRequest,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				_, err := cdbm.NewSiteDAO(f.db).Update(context.Background(), nil, cdbm.SiteUpdateInput{SiteID: f.site.ID,
					Config: &cdbm.SiteConfigUpdateInput{NativeNetworking: cutil.GetPtr(false)}})
				require.NoError(t, err)
			},
		},
		{
			name:    "missing Site client stops before Core queries",
			tenant:  true,
			status:  http.StatusInternalServerError,
			calls:   0,
			message: "Failed to retrieve client for Site",
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.scp = sc.NewClientPool(&cconfig.TemporalConfig{
					Host: "%",
					Port: 7233,
				})
			},
		},
		{
			name:    "Tenant query failure stops before default profile lookup",
			tenant:  true,
			status:  http.StatusServiceUnavailable,
			calls:   1,
			message: "Tenant query unavailable",
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.readErr = temporal.NewNonRetryableApplicationError("Tenant query unavailable", swe.ErrTypeNICoUnavailable, nil)
			},
		},
		{
			name:    "default profile query failure stops before listing",
			tenant:  true,
			status:  http.StatusServiceUnavailable,
			calls:   2,
			message: "Default profile query unavailable",
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.defaultProfileErr = temporal.NewNonRetryableApplicationError("Default profile query unavailable", swe.ErrTypeNICoUnavailable, nil)
			},
		},
		{
			name:   "missing tenant on site",
			tenant: true,
			status: http.StatusNotFound,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.current.Tenant = nil
			},
		},
		{
			name:   "mismatched tenant fails closed",
			tenant: true,
			status: http.StatusInternalServerError,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.current.Tenant.OrganizationId = "other-tenant"
			},
		},
		{
			name:   "missing default selection fails closed",
			tenant: true,
			status: http.StatusInternalServerError,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.current.Tenant.RoutingProfileType = nil
			},
		},
		{
			name:   "missing default definition fails closed",
			tenant: true,
			status: http.StatusInternalServerError,
			calls:  2,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.defaultProfile.Profiles = nil
			},
		},
		{
			name:   "missing default config fails closed",
			tenant: true,
			status: http.StatusInternalServerError,
			calls:  2,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.defaultProfile.Profiles[0].Config = nil
			},
		},
		{
			name:   "name query error propagates",
			tenant: false,
			status: http.StatusServiceUnavailable,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.namesErr = temporal.NewNonRetryableApplicationError("Core unavailable", swe.ErrTypeNICoUnavailable, nil)
			},
		},
		{
			name:   "empty list skips definition RPC",
			tenant: false,
			status: http.StatusOK,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.names.Names = nil
				f.expectedNames = nil
			},
		},
		{
			name:   "page beyond end skips definition RPC",
			tenant: false,
			status: http.StatusOK,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("pageNumber", "2")
				f.expectedNames = nil
			},
		},
		{
			name:   "sorted descending page fetches only selected definitions",
			tenant: false,
			status: http.StatusOK,
			calls:  2,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("pageSize", "1")
				f.query.Set("pageNumber", "2")
				f.query.Set("orderBy", "NAME_DESC")
				f.names.Names = []string{"A", "EDGE", "Z"}
			},
		},
		{
			name:   "lower tier after discovery cannot leak",
			tenant: true,
			status: http.StatusConflict,
			calls:  4,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profiles.Profiles[0].Config.AccessTier = cutil.GetPtr(uint32(1))
			},
		},
		{
			name:   "profile removed after discovery fails",
			tenant: false,
			status: http.StatusConflict,
			calls:  2,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profiles.Profiles = nil
			},
		},
		{
			name:   "unexpected profile cannot leak",
			tenant: false,
			status: http.StatusInternalServerError,
			calls:  2,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profiles.Profiles[0].Name = "OTHER"
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := newProfileQueryFixture(t, tc.tenant)
			if tc.prepare != nil {
				tc.prepare(t, f)
			}
			var methods []string
			var requests []proto.Message
			var responses []proto.Message
			var errors []error
			if tc.tenant {
				methods = append(methods, corev1.Forge_FindTenant_FullMethodName, corev1.Forge_FindRoutingProfilesByNames_FullMethodName)
				requests = append(requests, &corev1.FindTenantRequest{TenantOrganizationId: f.tenant.Org}, &corev1.RoutingProfilesByNamesRequest{Names: []string{"EXTERNAL"}})
				responses = append(responses, f.current, f.defaultProfile)
				errors = append(errors, f.readErr, f.defaultProfileErr)
			}
			methods = append(methods, corev1.Forge_FindRoutingProfileNames_FullMethodName)
			requests = append(requests, &f.filter)
			responses = append(responses, &f.names)
			errors = append(errors, f.namesErr)
			methods = append(methods, corev1.Forge_FindRoutingProfilesByNames_FullMethodName)
			requests = append(requests, &corev1.RoutingProfilesByNamesRequest{Names: f.expectedNames})
			responses = append(responses, f.profiles)
			errors = append(errors, f.profilesErr)
			for i := range tc.calls {
				f.expectProxy(t, methods[i], responses[i], errors[i])
			}
			path := "/org/:orgName/nico/site/routing-profile"
			target := "/org/" + f.org + "/nico/site/routing-profile"

			e := echo.New()
			h := NewGetAllSiteRoutingProfileDefinitionHandler(f.db, f.scp)
			e.GET(path, h.Handle, func(next echo.HandlerFunc) echo.HandlerFunc {
				return func(c echo.Context) error {
					c.Set("user", f.user)
					return next(c)
				}
			})
			rec := httptest.NewRecorder()
			e.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, target+"?"+f.query.Encode(), nil))
			require.Equal(t, tc.status, rec.Code, rec.Body.String())
			if tc.message != "" {
				assert.Contains(t, rec.Body.String(), tc.message)
			}
			require.Len(t, f.calls, tc.calls)
			f.client.AssertExpectations(t)
			for i, call := range f.calls {
				got := requests[i].ProtoReflect().New().Interface()
				require.NoError(t, protojson.Unmarshal(call.RequestJSON, got))
				assert.True(t, proto.Equal(requests[i], got), "call %d: want %v, got %v", i, requests[i], got)
				assert.Empty(t, call.EncryptedSecrets)
			}
			if tc.status == http.StatusOK {
				var payload any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &payload))
				items := payload.([]any)
				require.Len(t, items, len(f.expectedNames))
				for i, name := range f.expectedNames {
					item := items[i].(map[string]any)
					assert.Equal(t, name, item["name"])
					assert.Contains(t, item["config"], "accessTier")
				}
				var page pagination.PageResponse
				require.NoError(t, json.Unmarshal([]byte(rec.Header().Get(pagination.ResponseHeaderName)), &page))
				assert.Equal(t, len(f.names.Names), page.Total)
				if f.query.Get("pageNumber") == "2" {
					assert.Equal(t, 2, page.PageNumber)
				} else {
					assert.Equal(t, 1, page.PageNumber)
				}
				if f.query.Get("pageSize") == "1" {
					assert.Equal(t, 1, page.PageSize)
					assert.Equal(t, "NAME_DESC", *page.OrderBy)
				} else {
					assert.Equal(t, 20, page.PageSize)
					assert.Equal(t, "NAME_ASC", *page.OrderBy)
				}
			}
		})
	}
}

func TestGetSiteRoutingProfileDefinitionHandler_Handle(t *testing.T) {
	cases := []struct {
		name    string
		tenant  bool
		prepare func(*testing.T, *profileQueryFixture)
		status  int
		calls   int
		message string
	}{
		{
			name:   "built-in REST name round trips through Core",
			status: http.StatusOK,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profileName = "external"
				f.expectedNames = []string{"EXTERNAL"}
				f.profiles.Profiles[0].Name = "EXTERNAL"
			},
		},
		{
			name:    "dual-role tenant on another provider site reads permitted definition",
			tenant:  true,
			status:  http.StatusOK,
			calls:   3,
			prepare: func(t *testing.T, f *profileQueryFixture) { f.addProviderRole(t) },
		},
		{
			name:   "dual-role tenant on another provider site cannot read broader definition",
			tenant: true,
			status: http.StatusForbidden,
			calls:  3,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.addProviderRole(t)
				f.profiles.Profiles[0].Config.AccessTier = cutil.GetPtr(uint32(1))
			},
		},
		{
			name:   "provider viewer can read",
			tenant: false,
			status: http.StatusOK,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.user = common.TestBuildUser(t, f.db, uuid.NewString(), f.org, []string{authz.ProviderViewerRole})
			},
		},
		{
			name:   "unprivileged tenant denied detail",
			tenant: true,
			status: http.StatusForbidden,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.setPrivilege(t, false)
			},
		},
		{
			name:   "definition query error propagates",
			tenant: false,
			status: http.StatusServiceUnavailable,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profilesErr = temporal.NewNonRetryableApplicationError("Core unavailable", swe.ErrTypeNICoUnavailable, nil)
			},
		},
		{
			name:   "tenant reads equal tier",
			tenant: true,
			status: http.StatusOK,
			calls:  3,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profiles.Profiles[0].Config.AccessTier = cutil.GetPtr(uint32(2))
			},
		},
		{
			name:   "tenant reads higher tier",
			tenant: true,
			status: http.StatusOK,
			calls:  3,
		},
		{
			name:    "tenant lower tier denied",
			tenant:  true,
			status:  http.StatusForbidden,
			calls:   3,
			message: "access tier lower",
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profiles.Profiles[0].Config.AccessTier = cutil.GetPtr(uint32(1))
			},
		},
		{
			name:   "tenant unset target tier is zero",
			tenant: true,
			status: http.StatusForbidden,
			calls:  3,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profiles.Profiles[0].Config.AccessTier = nil
			},
		},
		{
			name:   "provider can read tier zero",
			tenant: false,
			status: http.StatusOK,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profiles.Profiles[0].Config.AccessTier = nil
			},
		},
		{
			name:   "exact escaped profile name",
			tenant: false,
			status: http.StatusOK,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profileName = "edge+%/租户"
				f.expectedNames = []string{f.profileName}
				f.profiles.Profiles[0].Name = f.profileName
			},
		},
		{
			name:   "invalid UTF-8 profile name is a client error",
			status: http.StatusBadRequest,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profileName = string([]byte{0xff})
			},
		},
		{
			name:   "missing named profile",
			tenant: false,
			status: http.StatusNotFound,
			calls:  1,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.profiles.Profiles = nil
			},
		},
		{
			name:   "detail rejects list filters",
			tenant: false,
			status: http.StatusBadRequest,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Set("minimumAccessTier", "5")
			},
		},
		{
			name:    "detail requires site",
			tenant:  false,
			status:  http.StatusBadRequest,
			calls:   0,
			message: "a value is required",
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.query.Del("siteId")
			},
		},
		{
			name:   "wrong role is rejected before query validation",
			tenant: false,
			status: http.StatusForbidden,
			calls:  0,
			prepare: func(t *testing.T, f *profileQueryFixture) {
				f.user = common.TestBuildUser(t, f.db, uuid.NewString(), f.org, nil)
				f.query.Set("minimumAccessTier", "5")
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := newProfileQueryFixture(t, tc.tenant)
			if tc.prepare != nil {
				tc.prepare(t, f)
			}
			var methods []string
			var requests []proto.Message
			var responses []proto.Message
			var errors []error
			if tc.tenant {
				methods = append(methods, corev1.Forge_FindTenant_FullMethodName, corev1.Forge_FindRoutingProfilesByNames_FullMethodName)
				requests = append(requests, &corev1.FindTenantRequest{TenantOrganizationId: f.tenant.Org}, &corev1.RoutingProfilesByNamesRequest{Names: []string{"EXTERNAL"}})
				responses = append(responses, f.current, f.defaultProfile)
				errors = append(errors, f.readErr, nil)
			}

			methods = append(methods, corev1.Forge_FindRoutingProfilesByNames_FullMethodName)
			requests = append(requests, &corev1.RoutingProfilesByNamesRequest{Names: f.expectedNames})
			responses = append(responses, f.profiles)
			errors = append(errors, f.profilesErr)
			for i := range tc.calls {
				f.expectProxy(t, methods[i], responses[i], errors[i])
			}
			path := "/org/:orgName/nico/site/routing-profile"
			target := "/org/" + f.org + "/nico/site/routing-profile"
			path += "/:profileName"
			target += "/" + url.PathEscape(f.profileName)
			e := echo.New()
			h := NewGetSiteRoutingProfileDefinitionHandler(f.db, f.scp)
			e.GET(path, h.Handle, func(next echo.HandlerFunc) echo.HandlerFunc {
				return func(c echo.Context) error {
					c.Set("user", f.user)
					return next(c)
				}
			})
			rec := httptest.NewRecorder()
			e.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, target+"?"+f.query.Encode(), nil))
			require.Equal(t, tc.status, rec.Code, rec.Body.String())
			if tc.message != "" {
				assert.Contains(t, rec.Body.String(), tc.message)
			}
			require.Len(t, f.calls, tc.calls)
			f.client.AssertExpectations(t)
			for i, call := range f.calls {
				got := requests[i].ProtoReflect().New().Interface()
				require.NoError(t, protojson.Unmarshal(call.RequestJSON, got))
				assert.True(t, proto.Equal(requests[i], got), "call %d: want %v, got %v", i, requests[i], got)
				assert.Empty(t, call.EncryptedSecrets)
			}
			if tc.status == http.StatusOK {
				var payload any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &payload))
				item := payload.(map[string]any)
				assert.Equal(t, f.profileName, item["name"])
				assert.Contains(t, item["config"], "routeTargetImports")
				assert.Empty(t, rec.Header().Get(pagination.ResponseHeaderName))
			}
		})
	}
}

type profileQueryFixture struct {
	*tenantRoutingProfileFixture
	profileName       string
	query             url.Values
	filter            corev1.RoutingProfileSearchFilter
	names             corev1.RoutingProfileNameList
	expectedNames     []string
	defaultProfile    *corev1.NamedRoutingProfileList
	profiles          *corev1.NamedRoutingProfileList
	namesErr          error
	profilesErr       error
	defaultProfileErr error
}

func newProfileQueryFixture(t *testing.T, tenant bool) *profileQueryFixture {
	t.Helper()
	base := newTenantRoutingProfileFixture(t)
	f := &profileQueryFixture{
		tenantRoutingProfileFixture: base,
		profileName:                 "EDGE",
		query:                       url.Values{"siteId": []string{base.siteID}},
		names:                       corev1.RoutingProfileNameList{Names: []string{"EDGE"}},
		expectedNames:               []string{"EDGE"},
		defaultProfile: &corev1.NamedRoutingProfileList{Profiles: []*corev1.NamedRoutingProfile{{
			Name:   "EXTERNAL",
			Config: &corev1.NamedRoutingProfileConfig{AccessTier: cutil.GetPtr(uint32(2))},
		}}},
		profiles: &corev1.NamedRoutingProfileList{Profiles: []*corev1.NamedRoutingProfile{{
			Name:   "EDGE",
			Config: &corev1.NamedRoutingProfileConfig{AccessTier: cutil.GetPtr(uint32(3))},
		}}},
	}
	if tenant {
		f.org = f.tenant.Org
		f.user = common.TestBuildUser(t, f.db, uuid.NewString(), f.org, []string{authz.TenantAdminRole})
		f.setPrivilege(t, true)
		f.filter.MinimumAccessTier = cutil.GetPtr(uint32(2))
	}
	return f
}

func TestFindNamedRoutingProfiles(t *testing.T) {
	cases := []struct {
		name      string
		names     []string
		errorType string
		status    int
	}{
		{
			name:      "multi-name validation error is preserved",
			names:     []string{"A", "B"},
			errorType: swe.ErrTypeNICoInvalidArgument,
			status:    http.StatusBadRequest,
		},
		{
			name:      "single-name validation error is preserved",
			names:     []string{"A"},
			errorType: swe.ErrTypeNICoInvalidArgument,
			status:    http.StatusBadRequest,
		},
		{
			name:      "unavailable does not trigger more reads",
			names:     []string{"A", "B"},
			errorType: swe.ErrTypeNICoUnavailable,
			status:    http.StatusServiceUnavailable,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := &tenantRoutingProfileFixture{client: &tmocks.Client{}}
			method := corev1.Forge_FindRoutingProfilesByNames_FullMethodName
			f.expectProxy(t, method, &corev1.NamedRoutingProfileList{}, temporal.NewNonRetryableApplicationError("query rejected", tc.errorType, nil))
			profiles, apiErr := findNamedRoutingProfiles(context.Background(), f.client, tc.names)
			f.client.AssertExpectations(t)
			require.NotNil(t, apiErr)
			assert.Equal(t, tc.status, apiErr.Code)
			require.Len(t, f.calls, 1)
			assert.Nil(t, profiles)
			var request corev1.RoutingProfilesByNamesRequest
			require.NoError(t, protojson.Unmarshal(f.calls[0].RequestJSON, &request))
			assert.Equal(t, tc.names, request.Names)
		})
	}
}
