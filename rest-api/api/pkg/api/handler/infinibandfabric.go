// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"encoding/json"
	"net/http"
	"slices"

	"github.com/labstack/echo/v4"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	infiniBandFabricOrderByFieldID = "id"
	infiniBandFabricOrderByIDAsc   = "ID_ASC"
	infiniBandFabricOrderByIDDesc  = "ID_DESC"

	// infiniBandFabricUnsupportedMessage is returned with 501 when the Site
	// Agent or Core on the Site predates the InfiniBand Fabric RPCs.
	infiniBandFabricUnsupportedMessage = "InfiniBand Fabric PKey ranges are not supported by the NICo version on this Site"
)

// GetAllInfiniBandFabricHandler lists the InfiniBand Fabrics on a Site. Core
// owns InfiniBand Fabrics; REST reads them on every request and keeps no copy.
type GetAllInfiniBandFabricHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAllInfiniBandFabricHandler returns an InfiniBand Fabric list handler.
func NewGetAllInfiniBandFabricHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAllInfiniBandFabricHandler {
	return GetAllInfiniBandFabricHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle godoc
// @Summary Retrieve all InfiniBand Fabrics
// @Description Retrieve the InfiniBand Fabrics on a Site with their PKey ranges and usage, ordered by Fabric ID.
// @Tags InfiniBand Fabric
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of Site"
// @Param pageNumber query integer false "Page number of results returned"
// @Param pageSize query integer false "Number of results per page"
// @Param orderBy query string false "Fabric ID ordering" Enums(ID_ASC, ID_DESC) default(ID_ASC)
// @Success 200 {array} model.APIInfiniBandFabric
// @Router /v2/org/{org}/nico/infiniband-fabric [get]
func (gaibfh GetAllInfiniBandFabricHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("InfiniBandFabric", "GetAll", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	apiReq := model.APIInfiniBandFabricGetAllRequest{}
	err := common.ValidateKnownQueryParams(c.QueryParams(), apiReq, pagination.PageRequest{})
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating InfiniBand Fabric list request data", err)
	}

	pageRequest := pagination.PageRequest{}
	err = c.Bind(&pageRequest)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request pagination data", nil)
	}
	if pageRequest.OrderByStr == nil {
		pageRequest.OrderByStr = cutil.GetPtr(infiniBandFabricOrderByIDAsc)
	}
	err = pageRequest.Validate([]string{infiniBandFabricOrderByFieldID})
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to validate pagination request data", err)
	}

	stc, siteID, apiErr := common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx: ctx, Logger: logger, DBSession: gaibfh.dbSession, SCP: gaibfh.scp, Org: org, User: dbUser, SiteID: apiReq.SiteID,
	})
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	fabricIDs := &corev1.IBFabricIdList{}
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_FindIBFabricIds_FullMethodName, &corev1.IBFabricSearchFilter{}, fabricIDs, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to retrieve InfiniBand Fabric IDs")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	// Core returns Fabric IDs unordered. Order before slicing so pages are stable.
	allIDs := slices.Clone(fabricIDs.GetIbFabricIds())
	slices.Sort(allIDs)
	if *pageRequest.OrderByStr == infiniBandFabricOrderByIDDesc {
		slices.Reverse(allIDs)
	}
	total := len(allIDs)
	start := min(*pageRequest.Offset, total)
	end := min(start+*pageRequest.Limit, total)
	pageIDs := allIDs[start:end]

	apiFabrics := make([]*model.APIInfiniBandFabric, 0, len(pageIDs))
	if len(pageIDs) > 0 {
		fabrics := &corev1.IBFabricList{}
		apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_FindIBFabricsByIds_FullMethodName, &corev1.IBFabricsByIdsRequest{IbFabricIds: pageIDs}, fabrics, siteID)
		if apiErr != nil {
			logAPIError(logger, apiErr, "failed to retrieve InfiniBand Fabrics")
			if coreProxyRPCRejected(apiErr, "FindIBFabricsByIds") {
				return cutil.NewAPIErrorResponse(c, http.StatusNotImplemented, infiniBandFabricUnsupportedMessage, nil)
			}
			return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
		}
		// Core does not promise the order of its reply, so follow the page order.
		fabricsByID := make(map[string]*corev1.IBFabric, len(fabrics.GetIbFabrics()))
		for _, fabric := range fabrics.GetIbFabrics() {
			fabricsByID[fabric.GetId()] = fabric
		}
		for _, fabricID := range pageIDs {
			fabric, ok := fabricsByID[fabricID]
			if ok {
				apiFabrics = append(apiFabrics, model.NewAPIInfiniBandFabric(fabric, siteID))
			}
		}
	}

	pageResponse := pagination.NewPageResponse(*pageRequest.PageNumber, *pageRequest.PageSize, total, pageRequest.OrderByStr)
	pageHeader, err := json.Marshal(pageResponse)
	if err != nil {
		logger.Error().Err(err).Msg("error marshaling pagination response")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to generate pagination response header", nil)
	}
	c.Response().Header().Set(pagination.ResponseHeaderName, string(pageHeader))
	return c.JSON(http.StatusOK, apiFabrics)
}

// GetInfiniBandFabricHandler retrieves one InfiniBand Fabric on a Site.
type GetInfiniBandFabricHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetInfiniBandFabricHandler returns an InfiniBand Fabric retrieval handler.
func NewGetInfiniBandFabricHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetInfiniBandFabricHandler {
	return GetInfiniBandFabricHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle godoc
// @Summary Retrieve an InfiniBand Fabric
// @Description Retrieve an InfiniBand Fabric on a Site by ID with its PKey ranges and usage.
// @Tags InfiniBand Fabric
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "ID of InfiniBand Fabric"
// @Param siteId query string true "ID of Site"
// @Success 200 {object} model.APIInfiniBandFabric
// @Router /v2/org/{org}/nico/infiniband-fabric/{id} [get]
func (gibfh GetInfiniBandFabricHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("InfiniBandFabric", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	apiReq := model.APIInfiniBandFabricGetRequest{SiteID: c.QueryParam("siteId"), ID: c.Param("id")}
	err := common.ValidateKnownQueryParams(c.QueryParams(), apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating InfiniBand Fabric get request data", err)
	}

	stc, siteID, apiErr := common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx: ctx, Logger: logger, DBSession: gibfh.dbSession, SCP: gibfh.scp, Org: org, User: dbUser, SiteID: apiReq.SiteID,
	})
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	// Core leaves an ID that matches no Fabric out of its reply.
	fabrics := &corev1.IBFabricList{}
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_FindIBFabricsByIds_FullMethodName, apiReq.ToProto(), fabrics, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to retrieve InfiniBand Fabric")
		if coreProxyRPCRejected(apiErr, "FindIBFabricsByIds") {
			return cutil.NewAPIErrorResponse(c, http.StatusNotImplemented, infiniBandFabricUnsupportedMessage, nil)
		}
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	if len(fabrics.GetIbFabrics()) == 0 {
		return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "Could not find InfiniBand Fabric with the specified ID", nil)
	}
	return c.JSON(http.StatusOK, model.NewAPIInfiniBandFabric(fabrics.GetIbFabrics()[0], siteID))
}

// UpdateInfiniBandFabricHandler updates the PKey ranges of an InfiniBand
// Fabric on a Site.
type UpdateInfiniBandFabricHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewUpdateInfiniBandFabricHandler returns an InfiniBand Fabric update handler.
func NewUpdateInfiniBandFabricHandler(dbSession *cdb.Session, scp *sc.ClientPool) UpdateInfiniBandFabricHandler {
	return UpdateInfiniBandFabricHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle godoc
// @Summary Update an InfiniBand Fabric
// @Description Set the complete list of PKey ranges of an InfiniBand Fabric on a Site. PKeys are never removed, so a list that leaves out a PKey the Fabric already has is rejected.
// @Tags InfiniBand Fabric
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "ID of InfiniBand Fabric"
// @Param message body model.APIInfiniBandFabricUpdateRequest true "InfiniBand Fabric update request"
// @Success 200 {object} model.APIInfiniBandFabric
// @Router /v2/org/{org}/nico/infiniband-fabric/{id} [patch]
func (uibfh UpdateInfiniBandFabricHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("InfiniBandFabric", "Update", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIInfiniBandFabricUpdateRequest
	err := c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	apiReq.ID = c.Param("id")
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating InfiniBand Fabric update request data", err)
	}

	stc, siteID, apiErr := common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx: ctx, Logger: logger, DBSession: uibfh.dbSession, SCP: uibfh.scp, Org: org, User: dbUser, SiteID: apiReq.SiteID,
	})
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	logger.Info().
		Str("siteID", siteID).
		Str("infiniBandFabricID", apiReq.ID).
		Int("pkeyRanges", len(apiReq.PkeyRanges)).
		Msg("updating InfiniBand Fabric PKey ranges via Core proxy")

	fabric := &corev1.IBFabric{}
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_UpdateIBFabric_FullMethodName, apiReq.ToProto(), fabric, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to update InfiniBand Fabric PKey ranges")
		if coreProxyRPCRejected(apiErr, "UpdateIBFabric") {
			return cutil.NewAPIErrorResponse(c, http.StatusNotImplemented, infiniBandFabricUnsupportedMessage, nil)
		}
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	return c.JSON(http.StatusOK, model.NewAPIInfiniBandFabric(fabric, siteID))
}
