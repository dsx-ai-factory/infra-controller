// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"fmt"
	"net/http"

	temporalClient "go.temporal.io/sdk/client"

	"github.com/labstack/echo/v4"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"

	"github.com/NVIDIA/infra-controller/rest-api/api/internal/config"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/middleware"
	auth "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
)

// ~~~~~ Create Handler ~~~~~ //

// CreateTenantHandler is the API Handler for creating new Tenant
type CreateTenantHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	cfg       *config.Config
}

// NewCreateTenantHandler initializes and returns a new handler for creating Tenant
func NewCreateTenantHandler(dbSession *cdb.Session, tc temporalClient.Client, cfg *config.Config) CreateTenantHandler {
	return CreateTenantHandler{
		dbSession: dbSession,
		tc:        tc,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Create a Tenant for the org
// @Description Create a Tenant for the org. Only one Tenant is allowed per org.
// @Tags tenant
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param message body model.APITenantCreateRequest true "Tenant creation request"
// @Success 201 {object} model.APITenant
// @Router /v2/org/{org}/nico/tenant [post]
func (cth CreateTenantHandler) Handle(c echo.Context) error {
	org, dbUser, _, logger, handlerSpan := common.SetupHandler("Tenant", "Create", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	// Validate org
	ok, err := auth.ValidateOrgMembership(dbUser, org)
	if !ok {
		if err != nil {
			logger.Error().Err(err).Msg("error validating org membership for User in request")
		} else {
			logger.Warn().Msg("could not validate org membership for user, access denied")
		}
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, fmt.Sprintf("Failed to validate membership for org: %s", org), nil)
	}

	// Validate role, only Tenant Admins are allowed to interact with Tenant endpoints
	ok = auth.ValidateUserRoles(dbUser, org, nil, auth.TenantAdminRole)
	if !ok {
		logger.Warn().Msg("user does not have Tenant Admin role with org, access denied")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "User does not have Tenant Admin role with org", nil)
	}

	return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, model.ErrMsgTenantCreateEndpointDeprecated, nil)
}

// ~~~~~ Get Current Handler ~~~~~ //

// GetCurrentTenantHandler is the API Handler for retrieving Tenant associated with the org
type GetCurrentTenantHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	tc        temporalClient.Client
	cfg       *config.Config
}

// NewGetCurrentTenantHandler initializes and returns a new handler to retrieve Tenant associate with the org
func NewGetCurrentTenantHandler(dbSession *cdb.Session, scp *sc.ClientPool, tc temporalClient.Client, cfg *config.Config) GetCurrentTenantHandler {
	return GetCurrentTenantHandler{
		dbSession: dbSession,
		scp:       scp,
		tc:        tc,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Retrieve the Tenant associated with the org
// @Description Retrieve the Tenant associated with the org. The org's first request to any endpoint from a Tenant Admin creates it.
// @Tags tenant
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Success 200 {object} model.APITenant
// @Router /v2/org/{org}/nico/tenant/current [get]
func (gcth GetCurrentTenantHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("Tenant", "GetCurrent", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	// Validate org
	ok, err := auth.ValidateOrgMembership(dbUser, org)
	if !ok {
		if err != nil {
			logger.Error().Err(err).Msg("error validating org membership for User in request")
		} else {
			logger.Warn().Msg("could not validate org membership for user, access denied")
		}
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, fmt.Sprintf("Failed to validate membership for org: %s", org), nil)
	}

	//Validate role, only Tenant Admins are allowed to interact with Tenant endpoints
	ok = auth.ValidateUserRoles(dbUser, org, nil, auth.TenantAdminRole)
	if !ok {
		logger.Warn().Msg("user does not have Tenant Admin role with org, access denied")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "User does not have Tenant Admin role with org", nil)
	}

	oe := middleware.GetOrgEntity(ctx)
	if oe == nil || oe.Tenant == nil {
		logger.Error().Msg("Tenant for this org was not resolved by org entity middleware")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current Tenant", nil)
	}
	tn := oe.Tenant

	err = middleware.EnsurePrivilegedTenantSites(ctx, gcth.dbSession, gcth.scp, logger, tn, dbUser.ID)
	if err != nil {
		logger.Warn().Err(err).Msg("failed to ensure privileged Tenant/Site associations")
	}

	targetedInstanceCreation, err := common.TenantHasLegacyTargetedInstanceCreation(ctx, nil, gcth.dbSession, tn)
	if err != nil {
		logger.Error().Err(err).Msg("error resolving deprecated TargetedInstanceCreation Tenant capability")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to resolve Tenant capability due to DB error", nil)
	}

	apiInstance := model.NewAPITenant(tn, targetedInstanceCreation)

	logger.Info().Msg("finishing API handler")

	return c.JSON(http.StatusOK, apiInstance)
}

// ~~~~~ Get Current Stats Handler ~~~~~ //

// GetCurrentTenantStatsHandler is the API Handler for retrieving Tenant stats associated with the org
type GetCurrentTenantStatsHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	cfg       *config.Config
}

// NewGetCurrentTenantStatsHandler initializes and returns a new handler to retrieve Tenant stats associate with the org
func NewGetCurrentTenantStatsHandler(dbSession *cdb.Session, tc temporalClient.Client, cfg *config.Config) GetCurrentTenantStatsHandler {
	return GetCurrentTenantStatsHandler{
		dbSession: dbSession,
		tc:        tc,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Retrieve the Tenant stats  associated with the org
// @Description Retrieve the Tenant stats associated with the org
// @Tags tenant
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Success 200 {object} model.APITenantStats
// @Router /v2/org/{org}/nico/tenant/current/stats [get]
func (gcth GetCurrentTenantStatsHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("Tenant", "GetCurrentStats", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	// Validate org
	ok, err := auth.ValidateOrgMembership(dbUser, org)
	if !ok {
		if err != nil {
			logger.Error().Err(err).Msg("error validating org membership for User in request")
		} else {
			logger.Warn().Msg("could not validate org membership for user, access denied")
		}
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, fmt.Sprintf("Failed to validate membership for org: %s", org), nil)
	}

	// Validate role, only Tenant Admins are allowed to interact with Tenant endpoints
	ok = auth.ValidateUserRoles(dbUser, org, nil, auth.TenantAdminRole)
	if !ok {
		logger.Warn().Msg("user does not have Tenant Admin role with org, access denied")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "User does not have Tenant Admin role with org", nil)
	}

	// Get Tenant for this org
	tnDAO := cdbm.NewTenantDAO(gcth.dbSession)

	tns, _, err := tnDAO.GetAll(ctx, nil, cdbm.TenantFilterInput{Orgs: []string{org}}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving Tenant for this org")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Tenant", nil)
	}
	if len(tns) == 0 {
		return cutil.NewAPIErrorResponse(c, http.StatusNotFound,
			fmt.Sprintf("Org '%v' does not have an Tenant", org), nil)
	}

	// Get VPC stats for this org tenant
	vpcDAO := cdbm.NewVpcDAO(gcth.dbSession)
	vpcStatsMap, err := vpcDAO.GetCountByStatus(ctx, nil, nil, cutil.GetPtr(tns[0].ID), nil)
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving VPC stats for this org's tenant")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Vpc stats", nil)
	}

	// Get Subnet stats for this org tenant
	subnetDAO := cdbm.NewSubnetDAO(gcth.dbSession)
	subnetStatsMap, err := subnetDAO.GetCountByStatus(ctx, nil, cutil.GetPtr(tns[0].ID), nil)
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving Subnet stats for this org's tenant")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Subnet stats", nil)
	}

	// Get Instance stats for this org tenant
	inDAO := cdbm.NewInstanceDAO(gcth.dbSession)
	instanceStats, err := inDAO.GetCountByStatus(ctx, nil, cutil.GetPtr(tns[0].ID), nil)
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving Instance stats for this org's tenant")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Instance stats", nil)
	}

	// Get TenantAccount stats for this org tenant
	taDAO := cdbm.NewTenantAccountDAO(gcth.dbSession)
	taStatsMap, err := taDAO.GetCountByStatus(ctx, nil, nil, cutil.GetPtr(tns[0].ID))
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving TenantAccount stats for this org's tenant")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve TenantAccount stats", nil)
	}

	// Create response
	apiTenantStats := model.NewAPITenantStats(instanceStats, vpcStatsMap, subnetStatsMap, taStatsMap)
	logger.Info().Msg("finishing API handler")

	return c.JSON(http.StatusOK, apiTenantStats)
}

// ~~~~~ Update Handler ~~~~~ //

// UpdateCurrentTenantHandler is the API Handler for updating the current Tenant
type UpdateCurrentTenantHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	cfg       *config.Config
}

// NewUpdateCurrentTenantHandler initializes and returns a new handler for updating the current Tenant
func NewUpdateCurrentTenantHandler(dbSession *cdb.Session, tc temporalClient.Client, cfg *config.Config) UpdateCurrentTenantHandler {
	return UpdateCurrentTenantHandler{
		dbSession: dbSession,
		tc:        tc,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Update Tenant for org
// @Description Update the current Tenant for the org
// @Tags tenant
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param message body model.APITenantUpdateRequest true "Tenant update request"
// @Success 200 {object} model.APITenant
// @Router /v2/org/{org}/nico/tenant/current [patch]
func (ucth UpdateCurrentTenantHandler) Handle(c echo.Context) error {
	org, dbUser, _, logger, handlerSpan := common.SetupHandler("Tenant", "UpdateCurrent", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	// Validate org
	ok, err := auth.ValidateOrgMembership(dbUser, org)
	if !ok {
		if err != nil {
			logger.Error().Err(err).Msg("error validating org membership for User in request")
		} else {
			logger.Warn().Msg("could not validate org membership for user, access denied")
		}
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, fmt.Sprintf("Failed to validate membership for org: %s", org), nil)
	}

	// Validate role, only Tenant Admins are allowed to interact with Tenant endpoints
	ok = auth.ValidateUserRoles(dbUser, org, nil, auth.TenantAdminRole)
	if !ok {
		logger.Warn().Msg("user does not have Tenant Admin role with org, access denied")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "User does not have Tenant Admin role with org", nil)
	}

	return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, model.ErrMsgTenantUpdateEndpointDeprecated, nil)
}
