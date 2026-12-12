// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"errors"
	"net/http"

	"github.com/NVIDIA/infra-controller/rest-api/api/internal/config"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	auth "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/emptypb"
)

// expectedInventoryBatchBase holds the dependencies shared by full-Site
// Expected Inventory mutations.
type expectedInventoryBatchBase struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

func newExpectedInventoryBatchBase(dbSession *cdb.Session, scp *sc.ClientPool, _ *config.Config) expectedInventoryBatchBase {
	return expectedInventoryBatchBase{
		dbSession: dbSession,
		scp:       scp,
	}
}

func (b expectedInventoryBatchBase) resolveSite(ctx context.Context, logger zerolog.Logger, org string, dbUser *cdbm.User, siteID string, requireRegistered bool) (*cdbm.Site, *cutil.APIError) {
	return b.resolveSiteForMutation(ctx, logger, org, dbUser, siteID, requireRegistered, false)
}

func (b expectedInventoryBatchBase) resolveSiteForMutation(ctx context.Context, logger zerolog.Logger, org string, dbUser *cdbm.User, siteID string, requireRegistered, requireProviderAdmin bool) (*cdbm.Site, *cutil.APIError) {
	if requireProviderAdmin {
		apiErr := requireExpectedInventoryProviderAdmin(dbUser, org)
		if apiErr != nil {
			return nil, apiErr
		}
	}
	site, err := common.GetSiteFromIDString(ctx, nil, siteID, b.dbSession)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return nil, cutil.NewAPIError(http.StatusBadRequest, "Site specified in request does not exist", nil)
		}
		logger.Error().Err(err).Msg("error retrieving Site from DB")
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Site due to DB error", nil)
	}

	if requireProviderAdmin {
		apiErr := requireExpectedInventoryProviderOwnership(ctx, logger, b.dbSession, org, site)
		if apiErr != nil {
			return nil, apiErr
		}
	} else {
		infrastructureProvider, tenant, apiErr := common.IsProviderOrTenant(ctx, logger, b.dbSession, org, dbUser, false, &common.TenantPrivilegeScope{SiteID: &site.ID})
		if apiErr != nil {
			return nil, apiErr
		}
		hasAccess, apiErr := ValidateProviderOrTenantSiteAccess(ctx, logger, b.dbSession, site, infrastructureProvider, tenant)
		if apiErr != nil {
			return nil, apiErr
		}
		if !hasAccess {
			return nil, cutil.NewAPIError(http.StatusForbidden, "Current org is not associated with the Site", nil)
		}
	}
	if requireRegistered && site.Status != cdbm.SiteStatusRegistered {
		return nil, cutil.NewAPIError(http.StatusBadRequest, "Site is not in Registered state, cannot perform operation", nil)
	}
	return site, nil
}

func requireExpectedInventoryProviderAdmin(user *cdbm.User, org string) *cutil.APIError {
	if !auth.ValidateUserRoles(user, org, nil, auth.ProviderAdminRole) {
		return cutil.NewAPIError(http.StatusForbidden, "User doesn't have Provider Admin role with org", nil)
	}
	return nil
}

func requireExpectedInventoryProviderOwnership(ctx context.Context, logger zerolog.Logger, session *cdb.Session, org string, site *cdbm.Site) *cutil.APIError {
	provider, err := common.GetInfrastructureProviderForOrg(ctx, nil, session, org)
	if err != nil {
		if errors.Is(err, common.ErrOrgInstrastructureProviderNotFound) {
			return cutil.NewAPIError(http.StatusForbidden, "Site is not owned by org's Infrastructure Provider", nil)
		}
		logger.Error().Err(err).Msg("error retrieving Infrastructure Provider for org")
		return cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Infrastructure Provider for org", nil)
	}
	if provider.ID != site.InfrastructureProviderID {
		return cutil.NewAPIError(http.StatusForbidden, "Site is not owned by org's Infrastructure Provider", nil)
	}
	return nil
}

func validateDeleteAllSiteID(c echo.Context) (string, *cutil.APIError) {
	siteID := c.QueryParam("siteId")
	if siteID == "" {
		return "", cutil.NewAPIError(http.StatusBadRequest, "siteId query parameter is required", nil)
	}
	if _, err := uuid.Parse(siteID); err != nil {
		return "", cutil.NewAPIError(http.StatusBadRequest, "Invalid siteId in query parameter", nil)
	}
	return siteID, nil
}

// Expected Inventory mutations for one Site share one lock key across resource
// types because rack membership and derived inventory fields cross resource
// boundaries. Ordinary mutations take a shared lock, while complete mutations
// and batch serial admission take the exclusive form of the same lock.
func acquireExpectedInventorySharedMutationLock(ctx context.Context, logger zerolog.Logger, tx *cdb.Tx, siteID uuid.UUID) *cutil.APIError {
	return acquireExpectedInventoryMutationLock(ctx, logger, tx, siteID, true)
}

func acquireExpectedInventoryExclusiveMutationLock(ctx context.Context, logger zerolog.Logger, tx *cdb.Tx, siteID uuid.UUID) *cutil.APIError {
	return acquireExpectedInventoryMutationLock(ctx, logger, tx, siteID, false)
}

func acquireExpectedInventoryMutationLock(ctx context.Context, logger zerolog.Logger, tx *cdb.Tx, siteID uuid.UUID, shared bool) *cutil.APIError {
	lockID := cdbm.ExpectedInventoryMutationLockID(siteID)
	var err error
	if shared {
		err = tx.TryAcquireSharedAdvisoryLock(ctx, lockID, nil)
	} else {
		err = tx.TryAcquireAdvisoryLock(ctx, lockID, nil)
	}
	if err == nil {
		return nil
	}
	if errors.Is(err, cdb.ErrXactAdvisoryLockFailed) {
		logger.Warn().Err(err).Msg("Expected Inventory mutation lock is held by another writer")
		return cutil.NewAPIError(http.StatusConflict, "Expected Inventory for this Site is being updated; retry the request", nil)
	}
	logger.Error().Err(err).Msg("failed to acquire Expected Inventory mutation lock")
	return cutil.NewAPIError(http.StatusInternalServerError, "Failed to lock Expected Inventory for update", nil)
}

func (b expectedInventoryBatchBase) deleteAll(c echo.Context, resource, method string, deleteDB func(context.Context, *cdb.Tx, uuid.UUID) error) error {
	return b.deleteAllWithRequest(c, resource, method, &emptypb.Empty{}, false, deleteDB)
}

func (b expectedInventoryBatchBase) deleteAllWithRequest(c echo.Context, resource, method string, request proto.Message, requireProviderAdmin bool, deleteDB func(context.Context, *cdb.Tx, uuid.UUID) error) error {
	org, dbUser, ctx, logger, span := common.SetupHandler(resource, "DeleteAll", c)
	if span != nil {
		defer span.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}
	siteID, apiErr := validateDeleteAllSiteID(c)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}
	site, apiErr := b.resolveSiteForMutation(ctx, logger, org, dbUser, siteID, false, requireProviderAdmin)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}
	logger = logger.With().Str("SiteID", site.ID.String()).Logger()
	stc, err := b.scp.GetClientByID(site.ID)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve client for Site", nil)
	}
	err = cdb.WithTx(ctx, b.dbSession, func(tx *cdb.Tx) error {
		apiErr := acquireExpectedInventoryExclusiveMutationLock(ctx, logger, tx, site.ID)
		if apiErr != nil {
			return apiErr
		}
		derr := deleteDB(ctx, tx, site.ID)
		if derr != nil {
			var callbackErr *cutil.APIError
			if errors.As(derr, &callbackErr) {
				return callbackErr
			}
			logger.Error().Err(derr).Msg("error deleting Expected Inventory records from DB")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to delete Expected Inventory due to DB error", nil)
		}
		apiErr = common.ExecuteCoreGRPC(ctx, stc, method, request, nil, site.ID.String())
		if apiErr != nil {
			return apiErr
		}
		return nil
	})
	if err != nil {
		return common.HandleTxError(c, logger, err, "Failed to delete Expected Inventory due to DB transaction error")
	}
	return c.NoContent(http.StatusNoContent)
}
