// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"strings"
	"unicode/utf8"

	"github.com/labstack/echo/v4"
	"go.opentelemetry.io/otel/attribute"
	temporalEnums "go.temporal.io/api/enums/v1"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
)

// GetRackFirmwareStateHandler returns rack firmware and outstanding update work to Provider Admins.
type GetRackFirmwareStateHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	// boundRackID binds the literal route needed for inventory ID `task`.
	boundRackID string
}

// NewGetRackFirmwareStateHandler returns a handler that uses the shared site client pool for Flow requests.
func NewGetRackFirmwareStateHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetRackFirmwareStateHandler {
	return GetRackFirmwareStateHandler{dbSession: dbSession, scp: scp}
}

// ForRack binds an inventory ID for a literal route that would otherwise match
// the existing `/rack/task/:id` route. Ordinary rack reads use the path parameter.
func (h GetRackFirmwareStateHandler) ForRack(id string) GetRackFirmwareStateHandler {
	h.boundRackID = id
	return h
}

// Handle returns independently available rack firmware sections without starting firmware work.
// @Summary Get Rack firmware state
// @Tags Rack
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "External inventory Rack ID"
// @Param siteId query string true "ID of the Site"
// @Success 200 {object} model.APIRackFirmwareState
// @Router /v2/org/{org}/nico/rack/{id}/firmware [get]
func (h GetRackFirmwareStateHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("Rack", "GetFirmwareState", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		logger.Error().Msg("invalid User object found in request context")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}
	infrastructureProvider, apiErr := common.IsProvider(ctx, logger, h.dbSession, org, dbUser, false)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	// Resolve ownership before obtaining the site's proxy client.
	siteStrID := c.QueryParam("siteId")
	if siteStrID == "" {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "siteId query parameter is required", nil)
	}
	site, err := common.GetSiteFromIDString(ctx, nil, siteStrID, h.dbSession)
	if err != nil {
		if errors.Is(err, common.ErrInvalidID) {
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid siteId", nil)
		}
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Site specified in request does not exist", nil)
		}
		logger.Error().Err(err).Msg("error retrieving Site from DB")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Site due to DB error", nil)
	}
	if site.InfrastructureProviderID != infrastructureProvider.ID {
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "Site specified in request doesn't belong to current org's Provider", nil)
	}
	if site.Config == nil || !site.Config.Flow {
		logger.Warn().Msg("site does not have NICo Flow enabled")
		return cutil.NewAPIErrorResponse(c, http.StatusPreconditionFailed, "Site does not have NICo Flow enabled", nil)
	}

	// Echo uses RawPath when present; otherwise net/http already decoded Path.
	// Decode once so an inventory ID containing a literal percent escape survives.
	rackStrID := h.boundRackID
	if rackStrID == "" {
		rackStrID = c.Param("id")
		if c.Request().URL.RawPath != "" {
			var decodeErr error
			rackStrID, decodeErr = url.PathUnescape(rackStrID)
			if decodeErr != nil {
				logger.Warn().Err(decodeErr).Msg("invalid percent-encoding in Rack identifier")
				return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Rack identifier in URL is invalid", nil)
			}
		}
	}
	if rackStrID == "" {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Rack identifier is required", nil)
	}
	// Flow's inventory lookup uses Bun, which strips NUL bytes and could
	// select another rack. Reject invalid UTF-8 here too, before protojson
	// would turn the bad selector into a 500 encoding failure.
	if !utf8.ValidString(rackStrID) || strings.ContainsRune(rackStrID, '\x00') {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Rack identifier in URL is invalid", nil)
	}
	cotel.SetAttribute(handlerSpan, attribute.String("rack_id", rackStrID))
	stc, err := h.scp.GetClientByID(site.ID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Temporal client for Site")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve client for Site", nil)
	}

	// Identical in-flight reads can share the site's bounded proxy request.
	request := &flowv1.GetRackFirmwareDetailsRequest{Id: rackStrID}
	var response flowv1.GetRackFirmwareDetailsResponse
	proxyErr := common.ProxyFlowGRPC(ctx, logger, stc,
		flowv1.Flow_GetRackFirmwareDetails_FullMethodName, request, &response,
		fmt.Sprintf("rack-firmware-state-%s", common.RequestHash(request)),
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING,
	)
	if proxyErr != nil {
		return cutil.NewAPIErrorResponse(c, proxyErr.Code, proxyErr.Message, nil)
	}
	if response.Details == nil {
		logger.Error().Msg("Flow returned no rack firmware state")
		return cutil.NewAPIErrorResponse(c, http.StatusBadGateway, "Flow returned no rack firmware state", nil)
	}
	details := model.APIRackFirmwareState{}
	details.FromProto(response.Details)
	return c.JSON(http.StatusOK, details)
}
