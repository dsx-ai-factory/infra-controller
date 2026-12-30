// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package middleware

import (
	"context"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	tmocks "go.temporal.io/sdk/mocks"

	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cauth "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/config"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cdbu "github.com/NVIDIA/infra-controller/rest-api/db/pkg/util"
)

func testOrgEntityBuildUser(t *testing.T, dbSession *cdb.Session, org, displayName string, roles ...string) *cdbm.User {
	t.Helper()
	user, err := cdbm.NewUserDAO(dbSession).Create(context.Background(), nil, cdbm.UserCreateInput{
		StarfleetID: cutil.GetPtr(uuid.NewString()),
		OrgData: cdbm.OrgData{
			org: cdbm.Org{Name: org, DisplayName: displayName, Roles: roles},
		},
	})
	require.NoError(t, err)
	return user
}

func testOrgEntityBuildSite(t *testing.T, dbSession *cdb.Session, ip *cdbm.InfrastructureProvider, name, status string, user *cdbm.User) *cdbm.Site {
	t.Helper()
	site := cdbm.TestBuildSite(t, dbSession, ip, name, user)
	_, err := dbSession.DB.NewUpdate().Model((*cdbm.Site)(nil)).Set("status = ?", status).Where("id = ?", site.ID).Exec(context.Background())
	require.NoError(t, err)
	site.Status = status
	return site
}

func TestOrgEntityMiddleware(t *testing.T) {
	ctx := context.Background()
	dbSession := cdbu.TestInitDB(t)
	defer dbSession.Close()
	cdbm.TestSetupSchema(t, dbSession)

	ipDAO := cdbm.NewInfrastructureProviderDAO(dbSession)
	tnDAO := cdbm.NewTenantDAO(dbSession)
	taDAO := cdbm.NewTenantAccountDAO(dbSession)

	getProviders := func(t *testing.T, org string) []cdbm.InfrastructureProvider {
		ips, err := ipDAO.GetAllByOrg(ctx, nil, org, nil)
		require.NoError(t, err)
		return ips
	}
	getTenants := func(t *testing.T, org string) []cdbm.Tenant {
		tns, _, err := tnDAO.GetAll(ctx, nil, cdbm.TenantFilterInput{Orgs: []string{org}}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
		require.NoError(t, err)
		return tns
	}
	getTenantAccounts := func(t *testing.T, org string) []cdbm.TenantAccount {
		tas, _, err := taDAO.GetAll(ctx, nil, cdbm.TenantAccountFilterInput{TenantOrgs: []string{org}}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
		require.NoError(t, err)
		return tas
	}
	assertReadyStatusDetail := func(t *testing.T, ta cdbm.TenantAccount) {
		sds, err := cdbm.NewStatusDetailDAO(dbSession).GetRecentByEntityIDs(ctx, nil, []string{ta.ID.String()}, 1)
		require.NoError(t, err)
		require.Len(t, sds, 1)
		assert.Equal(t, cdbm.TenantAccountStatusReady, sds[0].Status)
	}

	tests := []struct {
		name             string
		org              string
		orgParam         string
		displayName      string
		roles            []string
		isServiceAccount bool
		omitUser         bool
		wantStatusCode   int
		// setup prepares the org's DB entries and returns the Sites the middleware may start Tenant creation on.
		setup func(t *testing.T, org string, user *cdbm.User) []*cdbm.Site
		// instances is how many separate middleware instances, each with its own cache, run concurrently.
		instances int
		// beforeSecondRequest, when set, runs after the first request, then a second request hits the same middleware.
		// Returning a non-nil user sends the second request as that user instead of the initial user.
		beforeSecondRequest func(t *testing.T, org string, oe *OrgEntity) *cdbm.User
		wantCreateTenantOn  []string
		check               func(t *testing.T, org string, oe *OrgEntity)
	}{
		{
			name:           "responds 500 without calling the next handler when user is missing from context",
			org:            "missing-user-org",
			omitUser:       true,
			wantStatusCode: http.StatusInternalServerError,
		},
		{
			name:  "user without a Provider or Tenant role gets no entities and creates none",
			org:   "no-role-org",
			roles: []string{"SOME_OTHER_ROLE"},
			check: func(t *testing.T, org string, oe *OrgEntity) {
				assert.Equal(t, &OrgEntity{}, oe)
				assert.Empty(t, getProviders(t, org))
				assert.Empty(t, getTenants(t, org))
			},
		},
		{
			name:        "Provider Viewer on a new org creates the Infrastructure Provider for the lowercased path org",
			org:         "viewer-org",
			orgParam:    "Viewer-Org",
			displayName: "Viewer Org",
			roles:       []string{authz.ProviderViewerRole},
			check: func(t *testing.T, org string, oe *OrgEntity) {
				require.NotNil(t, oe.InfrastructureProvider)
				assert.Equal(t, org, oe.InfrastructureProvider.Org)
				assert.Equal(t, org, oe.InfrastructureProvider.Name)
				assert.Equal(t, "Viewer Org", *oe.InfrastructureProvider.OrgDisplayName)
				assert.Nil(t, oe.Tenant)
				assert.Len(t, getProviders(t, org), 1)
				assert.Empty(t, getTenants(t, org))
			},
		},
		{
			name:  "Tenant Admin on a new org creates the Tenant and links Tenant Accounts created beforehand",
			org:   "invited-tenant-org",
			roles: []string{authz.TenantAdminRole},
			setup: func(t *testing.T, org string, user *cdbm.User) []*cdbm.Site {
				ip := cdbm.TestBuildInfrastructureProvider(t, dbSession, "inviting-provider", "inviting-provider-org", user)
				_, err := taDAO.Create(ctx, nil, cdbm.TenantAccountCreateInput{
					AccountNumber:            cdbm.GenerateAccountNumber(),
					TenantOrg:                org,
					InfrastructureProviderID: ip.ID,
					Status:                   cdbm.TenantAccountStatusInvited,
					CreatedBy:                user.ID,
				})
				require.NoError(t, err)
				return nil
			},
			check: func(t *testing.T, org string, oe *OrgEntity) {
				require.NotNil(t, oe.Tenant)
				assert.Nil(t, oe.InfrastructureProvider)
				assert.Empty(t, getProviders(t, org))
				tas := getTenantAccounts(t, org)
				require.Len(t, tas, 1)
				require.NotNil(t, tas[0].TenantID)
				assert.Equal(t, oe.Tenant.ID, *tas[0].TenantID)
			},
		},
		{
			name:  "second request on the same middleware returns the cached Tenant without reading the DB",
			org:   "cached-org",
			roles: []string{authz.TenantAdminRole},
			beforeSecondRequest: func(t *testing.T, org string, oe *OrgEntity) *cdbm.User {
				_, err := tnDAO.Update(ctx, nil, cdbm.TenantUpdateInput{TenantID: oe.Tenant.ID, Name: cutil.GetPtr("renamed-in-db")})
				require.NoError(t, err)
				return nil
			},
			check: func(t *testing.T, org string, oe *OrgEntity) {
				require.NotNil(t, oe.Tenant)
				assert.Equal(t, org, oe.Tenant.Name)
			},
		},
		{
			name:             "cached service account org returns only role-granted entities to a Tenant-only caller",
			org:              "shared-cache-org",
			roles:            []string{authz.ProviderAdminRole, authz.TenantAdminRole},
			isServiceAccount: true,
			beforeSecondRequest: func(t *testing.T, org string, oe *OrgEntity) *cdbm.User {
				require.NotNil(t, oe.InfrastructureProvider)
				require.NotNil(t, oe.Tenant)
				assert.True(t, oe.IsServiceAccount)
				return testOrgEntityBuildUser(t, dbSession, org, "", authz.TenantAdminRole)
			},
			check: func(t *testing.T, org string, oe *OrgEntity) {
				require.NotNil(t, oe.Tenant)
				assert.Nil(t, oe.InfrastructureProvider)
				assert.False(t, oe.IsServiceAccount)
			},
		},
		{
			name:        "token with a new org display name updates the stored Infrastructure Provider",
			org:         "renamed-org",
			displayName: "New Name",
			roles:       []string{authz.ProviderAdminRole},
			setup: func(t *testing.T, org string, user *cdbm.User) []*cdbm.Site {
				cdbm.TestBuildInfrastructureProvider(t, dbSession, "renamed-provider", org, user)
				return nil
			},
			check: func(t *testing.T, org string, oe *OrgEntity) {
				require.NotNil(t, oe.InfrastructureProvider)
				assert.Equal(t, "New Name", *oe.InfrastructureProvider.OrgDisplayName)
				ips := getProviders(t, org)
				require.Len(t, ips, 1)
				assert.Equal(t, "New Name", *ips[0].OrgDisplayName)
			},
		},
		{
			name:  "token without an org display name keeps the stored one",
			org:   "unnamed-token-org",
			roles: []string{authz.TenantAdminRole},
			setup: func(t *testing.T, org string, user *cdbm.User) []*cdbm.Site {
				tn := cdbm.TestBuildTenant(t, dbSession, "unnamed-token-tenant", org, user)
				_, err := tnDAO.Update(ctx, nil, cdbm.TenantUpdateInput{TenantID: tn.ID, OrgDisplayName: cutil.GetPtr("Stored Name")})
				require.NoError(t, err)
				return nil
			},
			check: func(t *testing.T, org string, oe *OrgEntity) {
				require.NotNil(t, oe.Tenant)
				assert.Equal(t, "Stored Name", *oe.Tenant.OrgDisplayName)
				tns := getTenants(t, org)
				require.Len(t, tns, 1)
				assert.Equal(t, "Stored Name", *tns[0].OrgDisplayName)
			},
		},
		{
			name:             "service account on a new org creates the Infrastructure Provider, Tenant and a Ready Tenant Account",
			org:              "new-service-account-org",
			roles:            []string{authz.ProviderAdminRole, authz.TenantAdminRole},
			isServiceAccount: true,
			check: func(t *testing.T, org string, oe *OrgEntity) {
				assert.True(t, oe.IsServiceAccount)
				require.NotNil(t, oe.InfrastructureProvider)
				require.NotNil(t, oe.Tenant)
				tas := getTenantAccounts(t, org)
				require.Len(t, tas, 1)
				assert.Equal(t, oe.InfrastructureProvider.ID, tas[0].InfrastructureProviderID)
				require.NotNil(t, tas[0].TenantID)
				assert.Equal(t, oe.Tenant.ID, *tas[0].TenantID)
				assert.Equal(t, cdbm.TenantAccountStatusReady, tas[0].Status)
				assert.True(t, tas[0].Config.TargetedInstanceCreation)
				assertReadyStatusDetail(t, tas[0])
			},
		},
		{
			name:             "service account repairs its Tenant Account, creates missing Tenant Sites and starts Tenant creation on Registered Sites",
			org:              "repaired-service-account-org",
			roles:            []string{authz.ProviderAdminRole, authz.TenantAdminRole},
			isServiceAccount: true,
			setup: func(t *testing.T, org string, user *cdbm.User) []*cdbm.Site {
				ip := cdbm.TestBuildInfrastructureProvider(t, dbSession, "repaired-provider", org, user)
				tn := cdbm.TestBuildTenant(t, dbSession, "repaired-tenant", org, user)
				_, err := taDAO.Create(ctx, nil, cdbm.TenantAccountCreateInput{
					AccountNumber:            cdbm.GenerateAccountNumber(),
					TenantOrg:                org,
					InfrastructureProviderID: ip.ID,
					Status:                   cdbm.TenantAccountStatusPending,
					Config:                   &cdbm.TenantAccountConfig{CrossTenantInterfaceCreation: true},
					CreatedBy:                user.ID,
				})
				require.NoError(t, err)
				associated := testOrgEntityBuildSite(t, dbSession, ip, "associated-site", cdbm.SiteStatusRegistered, user)
				cdbm.TestBuildTenantSite(t, dbSession, tn, associated, nil, user)
				return []*cdbm.Site{
					testOrgEntityBuildSite(t, dbSession, ip, "registered-site", cdbm.SiteStatusRegistered, user),
					testOrgEntityBuildSite(t, dbSession, ip, "pending-site", cdbm.SiteStatusPending, user),
					associated,
				}
			},
			wantCreateTenantOn: []string{"registered-site"},
			check: func(t *testing.T, org string, oe *OrgEntity) {
				require.NotNil(t, oe.Tenant)
				tas := getTenantAccounts(t, org)
				require.Len(t, tas, 1)
				require.NotNil(t, tas[0].TenantID)
				assert.Equal(t, oe.Tenant.ID, *tas[0].TenantID)
				assert.Equal(t, cdbm.TenantAccountStatusReady, tas[0].Status)
				assert.True(t, tas[0].Config.TargetedInstanceCreation)
				assert.True(t, tas[0].Config.CrossTenantInterfaceCreation, "repair keeps the account's other capabilities")
				assertReadyStatusDetail(t, tas[0])
				tss, _, err := cdbm.NewTenantSiteDAO(dbSession).GetAll(ctx, nil, cdbm.TenantSiteFilterInput{
					TenantIDs: []uuid.UUID{oe.Tenant.ID},
				}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, []string{"Site"})
				require.NoError(t, err)
				var siteNames []string
				for _, ts := range tss {
					require.NotNil(t, ts.Site)
					siteNames = append(siteNames, ts.Site.Name)
				}
				assert.ElementsMatch(t, []string{"associated-site", "registered-site"}, siteNames)
			},
		},
		{
			name:             "parallel first requests through separate middleware instances create one of each entity",
			org:              "parallel-org",
			roles:            []string{authz.ProviderAdminRole, authz.TenantAdminRole},
			isServiceAccount: true,
			instances:        5,
			check: func(t *testing.T, org string, oe *OrgEntity) {
				assert.Len(t, getProviders(t, org), 1)
				assert.Len(t, getTenants(t, org), 1)
				assert.Len(t, getTenantAccounts(t, org), 1)
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var user *cdbm.User
			if !tt.omitUser {
				user = testOrgEntityBuildUser(t, dbSession, tt.org, tt.displayName, tt.roles...)
			}

			var sites []*cdbm.Site
			if tt.setup != nil {
				sites = tt.setup(t, tt.org, user)
			}
			scp := sc.NewClientPool(nil)
			siteClients := map[string]*tmocks.Client{}
			siteRuns := map[string]*tmocks.WorkflowRun{}
			siteByName := map[string]*cdbm.Site{}
			for _, site := range sites {
				stc := &tmocks.Client{}
				wrun := &tmocks.WorkflowRun{}
				stc.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateTenant", mock.Anything).Return(wrun, nil).Maybe()
				scp.IDClientMap[site.ID.String()] = stc
				siteClients[site.Name] = stc
				siteRuns[site.Name] = wrun
				siteByName[site.Name] = site
			}

			orgParam := tt.orgParam
			if orgParam == "" {
				orgParam = tt.org
			}
			wantStatusCode := tt.wantStatusCode
			if wantStatusCode == 0 {
				wantStatusCode = http.StatusOK
			}

			runRequest := func(mw echo.MiddlewareFunc, reqUser *cdbm.User, isSA bool) (*OrgEntity, int, bool, error) {
				rec := httptest.NewRecorder()
				c := echo.New().NewContext(httptest.NewRequest(http.MethodGet, "/", nil), rec)
				c.SetParamNames("orgName")
				c.SetParamValues(orgParam)
				if reqUser != nil {
					c.Set("user", reqUser)
				}
				cauth.SetIsServiceAccountInContext(c, isSA)

				var resolved *OrgEntity
				nextCalled := false
				err := mw(func(c echo.Context) error {
					nextCalled = true
					resolved = GetOrgEntity(c.Request().Context())
					return c.NoContent(http.StatusOK)
				})(c)
				return resolved, rec.Code, nextCalled, err
			}

			var oe *OrgEntity
			if tt.instances > 1 {
				results := make([]*OrgEntity, tt.instances)
				codes := make([]int, tt.instances)
				errs := make([]error, tt.instances)
				var wg sync.WaitGroup
				for i := range tt.instances {
					wg.Add(1)
					go func() {
						defer wg.Done()
						results[i], codes[i], _, errs[i] = runRequest(OrgEntityMiddleware(dbSession, scp), user, tt.isServiceAccount)
					}()
				}
				wg.Wait()
				for i := range tt.instances {
					require.NoError(t, errs[i])
					require.Equal(t, http.StatusOK, codes[i])
					assert.Equal(t, results[0].Tenant.ID, results[i].Tenant.ID)
					assert.Equal(t, results[0].InfrastructureProvider.ID, results[i].InfrastructureProvider.ID)
				}
				oe = results[0]
			} else {
				mw := OrgEntityMiddleware(dbSession, scp)
				resolved, code, nextCalled, err := runRequest(mw, user, tt.isServiceAccount)
				require.NoError(t, err)
				assert.Equal(t, wantStatusCode, code)
				assert.Equal(t, wantStatusCode == http.StatusOK, nextCalled)
				oe = resolved

				if tt.beforeSecondRequest != nil {
					secondUser := tt.beforeSecondRequest(t, tt.org, oe)
					secondIsSA := tt.isServiceAccount
					if secondUser == nil {
						secondUser = user
					} else {
						secondIsSA = false
					}
					oe, code, nextCalled, err = runRequest(mw, secondUser, secondIsSA)
					require.NoError(t, err)
					assert.Equal(t, http.StatusOK, code)
					assert.True(t, nextCalled)
				}
			}

			for name, stc := range siteClients {
				wantCalls := 0
				for _, want := range tt.wantCreateTenantOn {
					if want == name {
						wantCalls = 1
					}
				}
				stc.AssertNumberOfCalls(t, "ExecuteWorkflow", wantCalls)
				if wantCalls == 1 && oe != nil && oe.Tenant != nil {
					wrun := siteRuns[name]
					wrun.On("Get", mock.Anything, nil).Return(nil).Once()
					require.NoError(t, EnsurePrivilegedTenantSites(withOrgEntity(ctx, oe), dbSession, scp, zerolog.Nop(), oe.Tenant, user.ID, siteByName[name].ID))
					wrun.AssertExpectations(t)
				}
			}
			if tt.check != nil {
				tt.check(t, tt.org, oe)
			}
		})
	}
}

func TestEnsurePrivilegedTenantSites(t *testing.T) {
	ctx := context.Background()
	dbSession := cdbu.TestInitDB(t)
	defer dbSession.Close()
	cdbm.TestSetupSchema(t, dbSession)

	tsDAO := cdbm.NewTenantSiteDAO(dbSession)

	tests := []struct {
		name           string
		onlyFirst      bool
		primeAsyncInit bool
	}{
		{
			name: "creates missing associations on Registered Sites without altering existing ones",
		},
		{
			name:      "provisions only requested Sites and awaits CreateTenant when onlySiteIDs are given",
			onlyFirst: true,
		},
		{
			name:           "awaits CreateTenant started asynchronously on the same pod when onlySiteIDs are given",
			onlyFirst:      true,
			primeAsyncInit: true,
		},
	}

	for i, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			org := uuid.NewString()
			user := testOrgEntityBuildUser(t, dbSession, org, "", authz.TenantAdminRole)
			provider := cdbm.TestBuildInfrastructureProvider(t, dbSession, "provider", org, user)
			tenant := cdbm.TestBuildTenant(t, dbSession, "tenant", org, user)
			_, err := cdbm.NewTenantAccountDAO(dbSession).Create(ctx, nil, cdbm.TenantAccountCreateInput{
				AccountNumber:            cdbm.GenerateAccountNumber(),
				TenantID:                 &tenant.ID,
				TenantOrg:                tenant.Org,
				InfrastructureProviderID: provider.ID,
				Status:                   cdbm.TenantAccountStatusReady,
				Config:                   &cdbm.TenantAccountConfig{TargetedInstanceCreation: true},
				CreatedBy:                user.ID,
			})
			require.NoError(t, err)

			registered := testOrgEntityBuildSite(t, dbSession, provider, "registered-site", cdbm.SiteStatusRegistered, user)
			otherRegistered := testOrgEntityBuildSite(t, dbSession, provider, "other-registered-site", cdbm.SiteStatusRegistered, user)
			pending := testOrgEntityBuildSite(t, dbSession, provider, "pending-site", cdbm.SiteStatusPending, user)
			granted := testOrgEntityBuildSite(t, dbSession, provider, "granted-site", cdbm.SiteStatusRegistered, user)
			existing := cdbm.TestBuildTenantSite(t, dbSession, tenant, granted, &cdbm.TenantSiteConfig{TargetedInstanceCreation: cutil.GetPtr(true)}, user)

			scp := sc.NewClientPool(nil)
			stc := &tmocks.Client{}
			otherStc := &tmocks.Client{}
			scp.IDClientMap[registered.ID.String()] = stc
			scp.IDClientMap[otherRegistered.ID.String()] = otherStc

			wrun := &tmocks.WorkflowRun{}
			if tt.onlyFirst {
				wrun.On("Get", mock.Anything, nil).Return(nil).Once()
			}
			if !tt.onlyFirst || tt.primeAsyncInit {
				otherStc.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateTenant", tenant.ToCreateRequestProto()).Return(&tmocks.WorkflowRun{}, nil).Once()
			}
			stc.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateTenant", tenant.ToCreateRequestProto()).Return(wrun, nil).Once()

			reqCtx := withOrgEntity(ctx, &OrgEntity{Tenant: tenant, pendingTenantCreates: &sync.Map{}})
			if tt.primeAsyncInit {
				require.NoError(t, EnsurePrivilegedTenantSites(reqCtx, dbSession, scp, zerolog.Nop(), tenant, user.ID))
				wrun.AssertNotCalled(t, "Get", mock.Anything, nil)
			}

			var onlySiteIDs []uuid.UUID
			if tt.onlyFirst {
				onlySiteIDs = []uuid.UUID{registered.ID}
			}
			require.NoError(t, EnsurePrivilegedTenantSites(reqCtx, dbSession, scp, zerolog.Nop(), tenant, user.ID, onlySiteIDs...), "case %d", i)
			if tt.primeAsyncInit {
				// Completed runs are cleared, so later Site-scoped calls do not await them again.
				require.NoError(t, EnsurePrivilegedTenantSites(reqCtx, dbSession, scp, zerolog.Nop(), tenant, user.ID, registered.ID))
			}
			stc.AssertExpectations(t)
			otherStc.AssertExpectations(t)
			wrun.AssertExpectations(t)

			created, err := tsDAO.GetByTenantIDAndSiteID(ctx, nil, tenant.ID, registered.ID, nil)
			require.NoError(t, err)
			assert.Equal(t, user.ID, created.CreatedBy)

			_, err = tsDAO.GetByTenantIDAndSiteID(ctx, nil, tenant.ID, otherRegistered.ID, nil)
			if tt.onlyFirst && !tt.primeAsyncInit {
				assert.ErrorIs(t, err, cdb.ErrDoesNotExist, "unlisted Sites stay unassociated when onlySiteIDs are given")
			} else {
				require.NoError(t, err)
			}

			_, err = tsDAO.GetByTenantIDAndSiteID(ctx, nil, tenant.ID, pending.ID, nil)
			assert.ErrorIs(t, err, cdb.ErrDoesNotExist, "only Registered Sites get associations")
			unchanged, err := tsDAO.GetByID(ctx, nil, existing.ID, nil)
			require.NoError(t, err)
			assert.Equal(t, existing.Config, unchanged.Config, "existing associations keep their settings")
		})
	}
}
