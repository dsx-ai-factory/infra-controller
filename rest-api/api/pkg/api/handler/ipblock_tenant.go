// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"strings"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	tp "go.temporal.io/sdk/temporal"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

const (
	createTenantIPBlockMethod    = corev1.Forge_CreateSitePrefix_FullMethodName
	updateTenantIPBlockMethod    = corev1.Forge_UpdateSitePrefix_FullMethodName
	deleteTenantIPBlockMethod    = corev1.Forge_DeleteSitePrefix_FullMethodName
	findTenantIPBlockMethod      = corev1.Forge_FindSitePrefixesByIds_FullMethodName
	tenantIPBlockAcceptedMessage = "Core accepted tenant IP Block mutation; waiting for inventory"
)

func bindTenantIPBlockRequest(c echo.Context, request any) error {
	r := c.Request()
	// Form binding skips the JSON model and can turn a tenant PATCH into an empty update.
	mediaType, _, _ := strings.Cut(r.Header.Get(echo.HeaderContentType), ";")
	if strings.TrimSpace(mediaType) != echo.MIMEApplicationJSON {
		return echo.ErrUnsupportedMediaType
	}
	body, err := io.ReadAll(r.Body)
	if err != nil {
		return err
	}
	// Echo skips empty bodies and decodes only the first JSON value. Tenant writes require exactly one object.
	object := bytes.TrimLeft(body, " \t\r\n")
	if len(object) == 0 || object[0] != '{' || !json.Valid(object) {
		return errors.New("expected a single JSON object")
	}
	original := r.Body
	r.Body = io.NopCloser(bytes.NewReader(object))
	defer func() { r.Body = original }()
	return c.Bind(request)
}

func getTenantIPBlock(ctx context.Context, logger zerolog.Logger, session *cdb.Session, idString string, tenantID uuid.UUID) (*cdbm.IPBlock, *cutil.APIError) {
	id, err := uuid.Parse(idString)
	if err != nil {
		return nil, cutil.NewAPIError(http.StatusBadRequest, "Invalid IP Block ID", nil)
	}
	block, err := cdbm.NewIPBlockDAO(session).GetOne(ctx, nil, id, cdbm.IPBlockFilterInput{TenantIDs: []uuid.UUID{tenantID}, Managed: cutil.GetPtr(false), CoreLinkedOnly: true}, nil)
	if errors.Is(err, cdb.ErrDoesNotExist) {
		return nil, cutil.NewAPIError(http.StatusNotFound, "IP Block not found", nil)
	}
	if err != nil {
		logger.Error().Err(err).Msg("failed to find tenant IP Block")
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve IP Block", nil).WithCause(err)
	}
	return block, nil
}

// Recheck effective access and registration under the lifecycle lock at admission.
func getTenantIPBlockSite(ctx context.Context, logger zerolog.Logger, session *cdb.Session, tx *cdb.Tx, siteID uuid.UUID, tenant *cdbm.Tenant, requireAccess bool) (*cdbm.Site, error) {
	if tx != nil {
		err := tx.TryAcquireSharedAdvisoryLock(ctx, siteTenantIPBlockLockID(siteID), nil)
		if err != nil {
			return nil, err
		}
	}
	site, err := cdbm.NewSiteDAO(session).GetByID(ctx, tx, siteID, nil, false, false)
	if err != nil && !errors.Is(err, cdb.ErrDoesNotExist) {
		return nil, err
	}
	if requireAccess {
		if err == nil {
			err = common.ValidateTenantSiteAccess(ctx, tx, session, tenant, siteID)
		}
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return nil, cutil.NewAPIError(http.StatusForbidden, "Tenant does not have access to this Site", nil)
		}
		if err != nil {
			logger.Error().Err(err).Msg("failed to validate Site access")
			return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to validate Site access", nil).WithCause(err)
		}
	} else if err != nil {
		return nil, cutil.NewAPIError(http.StatusBadRequest, "Site is unavailable to this Tenant", nil)
	}
	if site.Status != cdbm.SiteStatusRegistered {
		return nil, cutil.NewAPIError(http.StatusBadRequest, "Site is not Registered", nil)
	}
	return site, nil
}

func lockTenantIPBlock(ctx context.Context, session *cdb.Session, tx *cdb.Tx, block *cdbm.IPBlock, tenantID uuid.UUID) (*cdbm.IPBlock, error) {
	err := tx.TryAcquireAdvisoryLock(ctx, cdbm.SitePrefixIPBlockLockID(*block.SitePrefixID), nil)
	if err != nil {
		return nil, err
	}
	block, err = cdbm.NewIPBlockDAO(session).GetByIDForUpdate(ctx, tx, block.ID)
	if errors.Is(err, cdb.ErrDoesNotExist) {
		return nil, cutil.NewAPIError(http.StatusNotFound, "IP Block not found", nil)
	}
	if err != nil {
		return nil, err
	}
	if block.Managed || block.TenantID == nil || *block.TenantID != tenantID || block.SitePrefixID == nil {
		return nil, cutil.NewAPIError(http.StatusNotFound, "IP Block not found", nil)
	}
	return block, nil
}

func tenantIPBlockCoreError(logger zerolog.Logger, method string, apiErr *cutil.APIError) *cutil.APIError {
	// Core errors can contain provider configuration or other tenants' aggregate usage.
	logAPIError(logger, apiErr, "tenant IP Block Core request failed")
	if method == createTenantIPBlockMethod && apiErr.Code == http.StatusNotFound {
		return cutil.NewAPIError(http.StatusServiceUnavailable, "Tenant setup at this Site is incomplete. Retry creation after setup completes.", nil)
	}
	if apiErr.Code == http.StatusGatewayTimeout {
		return cutil.NewAPIError(apiErr.Code, "Tenant IP Block request timed out", nil)
	}
	message := "Core IP Block request failed: " + http.StatusText(apiErr.Code)
	var coreErr *tp.ApplicationError
	if errors.As(apiErr, &coreErr) {
		switch coreErr.Type() {
		case swe.ErrTypeNICoInvalidArgument, swe.ErrTypeCarbideInvalidArgument:
			if method == createTenantIPBlockMethod {
				message = "Check that the prefix is permitted at this Site and does not overlap an existing prefix"
			}
		case swe.ErrTypeNICoResourceExhausted:
			message = "IP Block capacity reached. Release unused IP Blocks or contact the Site provider"
		case swe.ErrTypeNICoFailedPrecondition, swe.ErrTypeCarbideFailedPrecondition:
			message = "IP Block precondition failed. Refresh the resource and verify its state before retrying"
		}
	}
	return cutil.NewAPIError(apiErr.Code, message, nil)
}

func handleTenantIPBlockTxError(c echo.Context, ctx context.Context, logger zerolog.Logger, err error) error {
	if errors.Is(err, context.DeadlineExceeded) || (errors.Is(err, sql.ErrTxDone) && errors.Is(ctx.Err(), context.DeadlineExceeded)) {
		return cutil.NewAPIErrorResponse(c, http.StatusGatewayTimeout, "Tenant IP Block request timed out", nil)
	}
	if errors.Is(err, cdb.ErrXactAdvisoryLockFailed) {
		return cutil.NewAPIErrorResponse(c, http.StatusConflict, "Site or IP Block is being modified; retry the request", nil)
	}
	return common.HandleTxError(c, logger, err, "Failed to mutate tenant IP Block")
}
