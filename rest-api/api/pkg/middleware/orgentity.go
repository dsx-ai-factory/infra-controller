// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package middleware

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"strings"
	"sync"
	"time"

	mapset "github.com/deckarep/golang-set/v2"
	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	temporalClient "go.temporal.io/sdk/client"
	"golang.org/x/sync/singleflight"

	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cauth "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/config"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/queue"
)

// orgEntityInitTimeout bounds the shared initialization a burst of first requests waits on.
const orgEntityInitTimeout = 30 * time.Second

type orgEntityContextKey string

const orgEntityKey orgEntityContextKey = "orgEntity"

type pendingTenantCreate struct {
	run       temporalClient.WorkflowRun
	startedAt time.Time
}

// OrgEntity carries the org's Infrastructure Provider and Tenant resolved for the request user's roles.
// InfrastructureProvider is set for Provider Admins and Viewers, Tenant for Tenant Admins.
type OrgEntity struct {
	InfrastructureProvider *cdbm.InfrastructureProvider
	Tenant                 *cdbm.Tenant
	IsServiceAccount       bool
	pendingTenantCreates   *sync.Map
}

func withOrgEntity(ctx context.Context, oe *OrgEntity) context.Context {
	return context.WithValue(ctx, orgEntityKey, oe)
}

// GetOrgEntity returns the OrgEntity stored by OrgEntityMiddleware, or nil when the middleware did not run.
func GetOrgEntity(ctx context.Context) *OrgEntity {
	oe, _ := ctx.Value(orgEntityKey).(*OrgEntity)
	return oe
}

// OrgEntityMiddleware resolves the request org's Infrastructure Provider and Tenant, caches them for the pod's
// lifetime and stores a role-scoped copy in the request context. A Provider Admin or Viewer gets the Infrastructure
// Provider, a Tenant Admin gets the Tenant. Either is created on first request when missing. A service account,
// which holds both roles, also gets a Ready TenantAccount with TargetedInstanceCreation enabled. The API never deletes
// either entity, so a cached entry only refreshes when the token carries a new org display name.
//
// OrgEntityMiddleware never rejects a request based on roles, handlers keep their own authorization. It must run
// after authentication.
func OrgEntityMiddleware(dbSession *cdb.Session, scp *sc.ClientPool) echo.MiddlewareFunc {
	var (
		mu sync.RWMutex
		// cache maps each lowercased org name to the entities resolved on this pod. On a cached entry,
		// IsServiceAccount records whether the org's service account TenantAccount has been verified.
		cache = map[string]*OrgEntity{}
		inits singleflight.Group
	)

	return func(next echo.HandlerFunc) echo.HandlerFunc {
		return func(c echo.Context) error {
			org := strings.ToLower(c.Param("orgName"))
			logger := log.With().Str("Middleware", "OrgEntity").Str("Org", org).Logger()
			user, ok := c.Get("user").(*cdbm.User)
			if org == "" || !ok || user == nil {
				logger.Error().Msg("request has no org or user to resolve org entities for")
				return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to initialize org's Infrastructure Provider/Tenant", nil)
			}

			wantProvider := authz.ValidateUserRoles(user, org, nil, authz.ProviderAdminRole, authz.ProviderViewerRole)
			wantTenant := authz.ValidateUserRoles(user, org, nil, authz.TenantAdminRole)
			isServiceAccount := cauth.GetIsServiceAccountFromContext(c) && wantProvider && wantTenant
			if !wantProvider && !wantTenant {
				c.SetRequest(c.Request().WithContext(withOrgEntity(c.Request().Context(), &OrgEntity{})))
				return next(c)
			}

			name := org
			displayName := ""
			userOrg, err := user.OrgData.GetOrgByName(org)
			if err == nil {
				if userOrg.Name != "" {
					name = userOrg.Name
				}
				displayName = userOrg.DisplayName
			}

			mu.RLock()
			cached := cache[org]
			mu.RUnlock()

			cacheHit := cached != nil &&
				(!wantProvider || (cached.InfrastructureProvider != nil && !orgDisplayNameStale(cached.InfrastructureProvider.OrgDisplayName, displayName))) &&
				(!wantTenant || (cached.Tenant != nil && !orgDisplayNameStale(cached.Tenant.OrgDisplayName, displayName))) &&
				(!isServiceAccount || cached.IsServiceAccount)

			if !cacheHit {
				key := fmt.Sprintf("%s/%t/%t/%t/%s", org, wantProvider, wantTenant, isServiceAccount, displayName)
				v, err, _ := inits.Do(key, func() (any, error) {
					// Runs without the caller's cancellation, so one caller disconnecting doesn't fail the others waiting on it.
					ictx, cancel := context.WithTimeout(context.WithoutCancel(c.Request().Context()), orgEntityInitTimeout)
					defer cancel()

					resolved, derr := syncOrgEntities(ictx, logger, dbSession, scp, org, name, displayName, user.ID, wantProvider, wantTenant, isServiceAccount)
					if derr != nil {
						return nil, derr
					}

					mu.Lock()
					defer mu.Unlock()

					merged := &OrgEntity{}
					prev := cache[org]
					if prev != nil {
						*merged = *prev
					}
					if merged.pendingTenantCreates == nil {
						merged.pendingTenantCreates = &sync.Map{}
					}
					if resolved.InfrastructureProvider != nil {
						merged.InfrastructureProvider = resolved.InfrastructureProvider
					}
					if resolved.Tenant != nil {
						merged.Tenant = resolved.Tenant
					}
					if resolved.IsServiceAccount {
						merged.IsServiceAccount = true
					}
					if resolved.pendingTenantCreates != nil {
						resolved.pendingTenantCreates.Range(func(k, v any) bool {
							merged.pendingTenantCreates.Store(k, v)
							return true
						})
					}
					cache[org] = merged
					return merged, nil
				})
				if err != nil {
					logger.Error().Err(err).Msg("failed to resolve org's Infrastructure Provider/Tenant")
					return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to initialize org's Infrastructure Provider/Tenant", nil)
				}
				cached = v.(*OrgEntity)
			}

			// Copy the cached entities so a handler that mutates one cannot mutate the cache.
			oe := &OrgEntity{IsServiceAccount: isServiceAccount}
			if wantProvider && cached.InfrastructureProvider != nil {
				ip := *cached.InfrastructureProvider
				oe.InfrastructureProvider = &ip
			}
			if wantTenant && cached.Tenant != nil {
				tn := *cached.Tenant
				oe.Tenant = &tn
				oe.pendingTenantCreates = cached.pendingTenantCreates
			}

			c.SetRequest(c.Request().WithContext(withOrgEntity(c.Request().Context(), oe)))
			return next(c)
		}
	}
}

func syncOrgEntities(
	ctx context.Context,
	logger zerolog.Logger,
	dbSession *cdb.Session,
	scp *sc.ClientPool,
	org, name, displayName string,
	createdBy uuid.UUID,
	wantProvider, wantTenant, isServiceAccount bool,
) (*OrgEntity, error) {
	orgDisplayName := displayName
	if orgDisplayName == "" {
		orgDisplayName = org
	}

	resolved := &OrgEntity{IsServiceAccount: isServiceAccount}
	written := false
	serviceAccountRepaired := false

	err := cdb.WithTx(ctx, dbSession, func(tx *cdb.Tx) error {
		// Lock on bare org so rolling upgrades serialize with outgoing replicas' GetCurrentTenantHandler.
		// Retry until ictx (orgEntityInitTimeout) expires so a burst of replicas starting together does not
		// exhaust the default three-attempt cap.
		derr := tx.TryAcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(org), &cdb.LockRetryOptions{
			Retries: cutil.GetPtr(0),
		})
		if derr != nil {
			return fmt.Errorf("failed to acquire org entity lock: %w", derr)
		}

		if wantProvider {
			ipDAO := cdbm.NewInfrastructureProviderDAO(dbSession)
			ips, derr := ipDAO.GetAllByOrg(ctx, tx, org, nil)
			if derr != nil {
				return fmt.Errorf("failed to retrieve Infrastructure Provider for org: %w", derr)
			}
			if len(ips) == 0 {
				ip, derr := ipDAO.Create(ctx, tx, cdbm.InfrastructureProviderCreateInput{
					Name:           name,
					Org:            org,
					OrgDisplayName: &orgDisplayName,
					CreatedBy:      createdBy,
				})
				if derr != nil {
					return fmt.Errorf("failed to create Infrastructure Provider for org: %w", derr)
				}
				resolved.InfrastructureProvider = ip
				written = true
			} else if orgDisplayNameStale(ips[0].OrgDisplayName, displayName) {
				ip, derr := ipDAO.Update(ctx, tx, cdbm.InfrastructureProviderUpdateInput{
					InfrastructureProviderID: ips[0].ID,
					OrgDisplayName:           &displayName,
				})
				if derr != nil {
					return fmt.Errorf("failed to update Infrastructure Provider org display name: %w", derr)
				}
				resolved.InfrastructureProvider = ip
				written = true
			} else {
				resolved.InfrastructureProvider = &ips[0]
			}
		}

		if wantTenant {
			tnDAO := cdbm.NewTenantDAO(dbSession)
			tns, _, derr := tnDAO.GetAll(ctx, tx, cdbm.TenantFilterInput{Orgs: []string{org}}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
			if derr != nil {
				return fmt.Errorf("failed to retrieve Tenant for org: %w", derr)
			}
			if len(tns) == 0 {
				tn, derr := tnDAO.Create(ctx, tx, cdbm.TenantCreateInput{
					Name:           name,
					DisplayName:    &orgDisplayName,
					Org:            org,
					OrgDisplayName: &orgDisplayName,
					CreatedBy:      createdBy,
				})
				if derr != nil {
					return fmt.Errorf("failed to create Tenant for org: %w", derr)
				}
				// Set the new Tenant's ID on TenantAccounts that Providers created for its org beforehand.
				taDAO := cdbm.NewTenantAccountDAO(dbSession)
				tas, _, derr := taDAO.GetAll(ctx, tx, cdbm.TenantAccountFilterInput{TenantOrgs: []string{org}}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
				if derr != nil {
					return fmt.Errorf("failed to retrieve Tenant Accounts for org: %w", derr)
				}
				for _, ta := range tas {
					_, derr = taDAO.Update(ctx, tx, cdbm.TenantAccountUpdateInput{
						TenantAccountID: ta.ID,
						TenantID:        &tn.ID,
					})
					if derr != nil {
						return fmt.Errorf("failed to set Tenant ID on Tenant Account %s: %w", ta.ID, derr)
					}
				}
				resolved.Tenant = tn
				written = true
			} else if orgDisplayNameStale(tns[0].OrgDisplayName, displayName) {
				tn, derr := tnDAO.Update(ctx, tx, cdbm.TenantUpdateInput{
					TenantID:       tns[0].ID,
					OrgDisplayName: &displayName,
				})
				if derr != nil {
					return fmt.Errorf("failed to update Tenant org display name: %w", derr)
				}
				resolved.Tenant = tn
				written = true
			} else {
				resolved.Tenant = &tns[0]
			}
		}

		if isServiceAccount {
			repaired, derr := ensureServiceAccountTenantAccount(ctx, tx, dbSession, resolved.InfrastructureProvider, resolved.Tenant, createdBy)
			if derr != nil {
				return derr
			}
			if repaired {
				serviceAccountRepaired = true
				written = true
			}
		}

		return nil
	})
	if err != nil {
		return nil, err
	}

	if written {
		logger.Info().Bool("Service Account", isServiceAccount).Msg("created or updated org's Infrastructure Provider/Tenant")
	}
	if serviceAccountRepaired {
		resolved.pendingTenantCreates = &sync.Map{}
		err = EnsurePrivilegedTenantSites(withOrgEntity(ctx, resolved), dbSession, scp, logger, resolved.Tenant, createdBy)
		if err != nil {
			logger.Warn().Err(err).Msg("failed to ensure privileged Tenant/Site associations")
		}
	}

	return resolved, nil
}

func ensureServiceAccountTenantAccount(
	ctx context.Context,
	tx *cdb.Tx,
	dbSession *cdb.Session,
	ip *cdbm.InfrastructureProvider,
	tn *cdbm.Tenant,
	createdBy uuid.UUID,
) (bool, error) {
	taDAO := cdbm.NewTenantAccountDAO(dbSession)
	tas, _, err := taDAO.GetAll(ctx, tx, cdbm.TenantAccountFilterInput{
		InfrastructureProviderID: &ip.ID,
		TenantOrgs:               []string{tn.Org},
	}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		return false, fmt.Errorf("failed to retrieve service account Tenant Account for org: %w", err)
	}

	sdDAO := cdbm.NewStatusDetailDAO(dbSession)
	readyMessage := cutil.GetPtr("service account enabled, tenant account ready")

	if len(tas) == 0 {
		created, err := taDAO.Create(ctx, tx, cdbm.TenantAccountCreateInput{
			AccountNumber:             cdbm.GenerateAccountNumber(),
			TenantID:                  &tn.ID,
			TenantOrg:                 tn.Org,
			InfrastructureProviderID:  ip.ID,
			InfrastructureProviderOrg: ip.Org,
			Status:                    cdbm.TenantAccountStatusReady,
			Config:                    &cdbm.TenantAccountConfig{TargetedInstanceCreation: true},
			CreatedBy:                 createdBy,
		})
		if err != nil {
			return false, fmt.Errorf("failed to create service account Tenant Account: %w", err)
		}
		_, err = sdDAO.Create(ctx, tx, cdbm.StatusDetailCreateInput{
			EntityID: created.ID.String(),
			Status:   cdbm.TenantAccountStatusReady,
			Message:  readyMessage,
		})
		if err != nil {
			return false, fmt.Errorf("failed to create Status Detail for service account Tenant Account: %w", err)
		}
		return true, nil
	}

	ta := tas[0]
	if ta.Status == cdbm.TenantAccountStatusReady && ta.Config.TargetedInstanceCreation && ta.TenantID != nil && *ta.TenantID == tn.ID {
		return false, nil
	}

	accountConfig := ta.Config
	accountConfig.TargetedInstanceCreation = true
	_, err = taDAO.Update(ctx, tx, cdbm.TenantAccountUpdateInput{
		TenantAccountID: ta.ID,
		TenantID:        &tn.ID,
		Status:          cutil.GetPtr(cdbm.TenantAccountStatusReady),
		Config:          &accountConfig,
	})
	if err != nil {
		return false, fmt.Errorf("failed to update service account Tenant Account: %w", err)
	}
	if ta.Status != cdbm.TenantAccountStatusReady {
		_, err = sdDAO.Create(ctx, tx, cdbm.StatusDetailCreateInput{
			EntityID: ta.ID.String(),
			Status:   cdbm.TenantAccountStatusReady,
			Message:  readyMessage,
		})
		if err != nil {
			return false, fmt.Errorf("failed to create Status Detail for service account Tenant Account: %w", err)
		}
	}
	return true, nil
}

// EnsurePrivilegedTenantSites creates missing TenantSite entries on Registered privileged Sites without changing
// existing Site settings, then starts CreateTenant for each newly associated Site. When onlySiteIDs are given, only
// those Sites are provisioned and Tenant creation on them is awaited.
func EnsurePrivilegedTenantSites(ctx context.Context, dbSession *cdb.Session, scp *sc.ClientPool, logger zerolog.Logger, tenant *cdbm.Tenant, createdBy uuid.UUID, onlySiteIDs ...uuid.UUID) error {
	siteIDs, err := cdbm.GetPrivilegedAccessSiteIDsForTenant(ctx, nil, dbSession, tenant)
	if err == nil && len(onlySiteIDs) > 0 {
		siteIDs = mapset.NewSet(siteIDs...).Intersect(mapset.NewSet(onlySiteIDs...)).ToSlice()
	}
	if err != nil || len(siteIDs) == 0 {
		return err
	}
	oe := GetOrgEntity(ctx)
	if len(onlySiteIDs) > 0 && oe != nil && oe.pendingTenantCreates != nil {
		for _, siteID := range siteIDs {
			v, ok := oe.pendingTenantCreates.Load(siteID)
			if !ok {
				continue
			}
			p := v.(pendingTenantCreate)
			if time.Since(p.startedAt) < cutil.WorkflowContextTimeout {
				wctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
				_ = p.run.Get(wctx, nil)
				if wctx.Err() == nil {
					oe.pendingTenantCreates.Delete(siteID)
				}
				cancel()
			} else {
				oe.pendingTenantCreates.Delete(siteID)
			}
		}
	}
	tsDAO := cdbm.NewTenantSiteDAO(dbSession)
	tenantSites, _, err := tsDAO.GetAll(ctx, nil, cdbm.TenantSiteFilterInput{
		TenantIDs: []uuid.UUID{tenant.ID}, SiteIDs: siteIDs,
	}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		return err
	}
	missingSiteIDs := mapset.NewSet(siteIDs...)
	for _, ts := range tenantSites {
		missingSiteIDs.Remove(ts.SiteID)
	}
	if missingSiteIDs.IsEmpty() {
		return nil
	}
	sites, _, err := cdbm.NewSiteDAO(dbSession).GetAll(ctx, nil, cdbm.SiteFilterInput{
		SiteIDs: missingSiteIDs.ToSlice(), Statuses: []string{cdbm.SiteStatusRegistered},
	}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		return err
	}
	var errs []error
	for _, site := range sites {
		created, err := cdb.WithTxResult(ctx, dbSession, func(tx *cdb.Tx) (*cdbm.TenantSite, error) {
			// Serialize missing associations with capability updates before taking the allocation lock.
			for _, lockID := range []string{
				fmt.Sprintf("tenant-account-capabilities-%s-%s", tenant.ID, site.InfrastructureProviderID),
				fmt.Sprintf("%s-%s-%s", site.InfrastructureProviderID, site.ID, tenant.ID),
			} {
				derr := tx.TryAcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(lockID), nil)
				if derr != nil {
					return nil, derr
				}
			}
			_, derr := tsDAO.GetByTenantIDAndSiteID(ctx, tx, tenant.ID, site.ID, nil)
			if !errors.Is(derr, cdb.ErrDoesNotExist) {
				return nil, derr
			}
			// Recheck privilege after locking, a Provider may have revoked it since discovery.
			enabled, derr := cdbm.TenantHasTargetedInstanceCreation(ctx, tx, dbSession, tenant, &cdbm.TenantPrivilegeScope{SiteID: &site.ID})
			if derr != nil || !enabled {
				return nil, derr
			}
			return tsDAO.Create(ctx, tx, cdbm.TenantSiteCreateInput{
				TenantID: tenant.ID, TenantOrg: tenant.Org, SiteID: site.ID, CreatedBy: createdBy,
			})
		})
		if err != nil {
			errs = append(errs, fmt.Errorf("site %s: %w", site.ID, err))
			continue
		}
		if created == nil {
			continue
		}
		var we temporalClient.WorkflowRun
		stc, err := scp.GetClientByID(site.ID)
		if err == nil {
			we, err = stc.ExecuteWorkflow(ctx, temporalClient.StartWorkflowOptions{
				ID:        "tenant-create-" + tenant.Org,
				TaskQueue: queue.SiteTaskQueue,
			}, "CreateTenant", tenant.ToCreateRequestProto())
		}
		if err != nil {
			logger.Error().Err(err).Str("Site ID", site.ID.String()).Str("Tenant ID", tenant.ID.String()).Msg("failed to trigger Tenant creation; inventory reconciliation will retry")
		}
		if we != nil {
			if len(onlySiteIDs) > 0 {
				wctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
				// Core reports a Tenant that is still missing, waiting only avoids racing its creation.
				_ = we.Get(wctx, nil)
				cancel()
			} else if oe != nil && oe.pendingTenantCreates != nil {
				oe.pendingTenantCreates.Store(site.ID, pendingTenantCreate{run: we, startedAt: time.Now()})
			}
		}
	}
	return errors.Join(errs...)
}

// orgDisplayNameStale reports whether the token carries an org display name the entity doesn't have yet.
// An empty display name never replaces a stored one, since some token issuers omit it.
func orgDisplayNameStale(stored *string, displayName string) bool {
	return displayName != "" && (stored == nil || *stored != displayName)
}
