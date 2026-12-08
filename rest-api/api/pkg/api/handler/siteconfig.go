// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"errors"
	"net/http"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"go.opentelemetry.io/otel/attribute"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// GetSiteConfigHandler reads the Site config that NICo Core loaded at startup.
type GetSiteConfigHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetSiteConfigHandler returns a handler that reads a Site's config live from Core.
func NewGetSiteConfigHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetSiteConfigHandler {
	return GetSiteConfigHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle godoc
// @Summary Retrieve Site config
// @Description Retrieve the Site config NICo Core loaded at startup, with secrets removed. The values are read-only.
// @Tags site
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "ID of Site"
// @Success 200 {object} model.APISiteConfig
// @Router /v2/org/{org}/nico/site/{id}/config [get]
func (gsch GetSiteConfigHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("SiteConfig", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	// The Site config is Provider data, so Tenants cannot read it. Provider
	// Viewers can, because nothing under this path can be written.
	provider, apiErr := common.IsProvider(ctx, logger, gsch.dbSession, org, dbUser, true)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	err := common.ValidateKnownQueryParams(c.QueryParams(), struct{}{})
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	siteStrID := c.Param("id")
	cotel.SetAttribute(handlerSpan, attribute.String("site_id", siteStrID))
	siteID, err := uuid.Parse(siteStrID)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid Site ID in URL", nil)
	}

	site, err := cdbm.NewSiteDAO(gsch.dbSession).GetByID(ctx, nil, siteID, nil, false, false)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "Could not find Site with specified ID", nil)
		}
		logger.Error().Err(err).Msg("error retrieving Site from DB")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Site", nil)
	}
	if site.InfrastructureProviderID != provider.ID {
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "Site specified in request doesn't belong to current org's Provider", nil)
	}

	stc, apiErr := common.GetRegisteredSiteClient(logger, gsch.scp, site)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	// Read the config from Core on every request. REST keeps no copy, so the
	// response always reflects what the running Core loaded.
	var siteConfig corev1.SiteConfig
	apiErr = common.ExecuteCoreGRPC(
		ctx,
		stc,
		corev1.Forge_GetSiteConfig_FullMethodName,
		&corev1.GetSiteConfigRequest{},
		&siteConfig,
		"",
	)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to retrieve Site config from Site")
		if coreProxyRPCRejected(apiErr, "GetSiteConfig") {
			return cutil.NewAPIErrorResponse(c, http.StatusNotImplemented, "Site config read is not supported by the NICo version on this Site", nil)
		}
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	logger.Info().Msg("finishing API handler")

	return c.JSON(http.StatusOK, model.NewAPISiteConfig(&siteConfig))
}
