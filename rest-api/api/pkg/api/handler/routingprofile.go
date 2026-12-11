// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/url"
	"slices"
	"unicode/utf8"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	tclient "go.temporal.io/sdk/client"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// ~~~~~ Get Tenant Routing Profile Handler ~~~~~ //

// GetTenantRoutingProfileHandler retrieves a Tenant's routing profiles at one Site.
type GetTenantRoutingProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetTenantRoutingProfileHandler initializes the routing-profile handler.
func NewGetTenantRoutingProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetTenantRoutingProfileHandler {
	return GetTenantRoutingProfileHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle godoc
// @Summary Retrieve Tenant routing profiles for a Site
// @Description Retrieve the Tenant's default VPC routing profile and the profiles it may select at one Site.
// @Tags tenant
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "Tenant ID or current"
// @Param siteId query string true "ID of Site"
// @Success 200 {object} model.APITenantRoutingProfile
// @Router /v2/org/{org}/nico/tenant/{id}/routing-profile [get]
// @Router /v2/org/{org}/nico/tenant/current/routing-profile [get]
func (gtrph GetTenantRoutingProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("TenantRoutingProfile", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	provider, tenant, ownTenant, apiErr := resolveRoutingProfileTenant(ctx, logger, gtrph.dbSession, org, dbUser, c.Param("id"), true)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	siteID := c.QueryParam("siteId")
	site, err := common.GetSiteFromIDString(ctx, nil, siteID, gtrph.dbSession)
	if err != nil {
		switch {
		case errors.Is(err, common.ErrInvalidID):
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid Site ID in query", nil)
		case errors.Is(err, cdb.ErrDoesNotExist):
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Could not find Site with ID specified in query", nil)
		default:
			logger.Error().Err(err).Msg("failed to retrieve Site")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Site", nil)
		}
	}

	if provider != nil && site.InfrastructureProviderID != provider.ID {
		if !ownTenant {
			return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "Site does not belong to org's Provider", nil)
		}
		provider = nil
	}
	if provider == nil {
		hasSiteAccess, err := common.TenantHasSiteAccess(ctx, nil, gtrph.dbSession, tenant, site.ID)
		if err != nil {
			logger.Error().Err(err).Msg("error checking Tenant access to Site")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to determine Tenant access to Site, DB error", nil)
		}
		if !hasSiteAccess {
			return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "Tenant does not have access to Site specified in query", nil)
		}
	}
	if site.Status != cdbm.SiteStatusRegistered {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Site specified in query must be in Registered state", nil)
	}
	if site.Config == nil || !site.Config.NativeNetworking {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Site specified in query must have native networking enabled", nil)
	}
	stc, err := gtrph.scp.GetClientByID(site.ID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Temporal client for Site")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve client for Site", nil)
	}

	allowAlternatives, err := common.TenantHasTargetedInstanceCreation(ctx, nil, gtrph.dbSession, tenant, &common.TenantPrivilegeScope{SiteID: &site.ID})
	if err != nil {
		logger.Error().Err(err).Msg("error resolving TargetedInstanceCreation for Tenant/Site")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to verify privileges for Site", nil)
	}

	current, apiErr := findRoutingProfileTenant(ctx, stc, tenant.Org)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to retrieve Tenant routing profile")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	var response model.APITenantRoutingProfile
	response.FromProto(current, allowAlternatives)
	return c.JSON(http.StatusOK, response)
}

// UpdateTenantRoutingProfileHandler changes a Tenant's default at one Site.
type UpdateTenantRoutingProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewUpdateTenantRoutingProfileHandler initializes the routing-profile update handler.
func NewUpdateTenantRoutingProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) UpdateTenantRoutingProfileHandler {
	return UpdateTenantRoutingProfileHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle godoc
// @Summary Update Tenant default routing profile
// @Description Providers may update their Tenants; privileged Tenants may update their own default at a Site.
// @Tags tenant
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of caller organization"
// @Param id path string true "Tenant ID or current"
// @Param request body model.APITenantRoutingProfileUpdateRequest true "Default routing profile update"
// @Success 200 {object} model.APITenantRoutingProfile
// @Router /v2/org/{org}/nico/tenant/{id}/routing-profile [patch]
// @Router /v2/org/{org}/nico/tenant/current/routing-profile [patch]
func (utrph UpdateTenantRoutingProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("TenantRoutingProfile", "Update", c)
	if span != nil {
		defer span.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	// all core calls share one wait budget.
	ctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
	defer cancel()

	provider, tenant, ownTenant, apiErr := resolveRoutingProfileTenant(ctx, logger, utrph.dbSession, org, dbUser, c.Param("id"), false)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	var req model.APITenantRoutingProfileUpdateRequest
	err := c.Bind(&req)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid request body", nil)
	}
	err = req.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid routing profile update request", err)
	}

	site, err := common.GetSiteFromIDString(ctx, nil, req.SiteID, utrph.dbSession)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Could not find Site specified in request", nil)
		}
		logger.Error().Err(err).Msg("failed to retrieve Site")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Site", nil)
	}
	if provider != nil && site.InfrastructureProviderID != provider.ID {
		if !ownTenant {
			return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "Site does not belong to org's Provider", nil)
		}
		provider = nil
	}
	privileged, err := common.TenantHasTargetedInstanceCreation(ctx, nil, utrph.dbSession, tenant, &common.TenantPrivilegeScope{
		SiteID: &site.ID,
	})
	if err != nil {
		logger.Error().Err(err).Msg("failed to resolve Tenant privilege for Site")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to resolve Tenant capability, DB error", nil)
	}
	if provider == nil && !privileged {
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "Tenant does not have Targeted Instance Creation capability enabled for Site", nil)
	}
	if site.Status != cdbm.SiteStatusRegistered || site.Config == nil || !site.Config.NativeNetworking {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Site must be Registered with native networking enabled", nil)
	}
	stc, err := utrph.scp.GetClientByID(site.ID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Temporal client for Site")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve client for Site", nil)
	}

	current, apiErr := findRoutingProfileTenant(ctx, stc, tenant.Org)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to retrieve Tenant routing profile")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	if current.Tenant.GetMetadata() == nil || current.Tenant.GetVersion() == "" {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Site returned incomplete or mismatched Tenant data", nil)
	}
	requestedName := model.NormalizeAPIVpcRoutingProfileForSite(req.DefaultRoutingProfile)
	if provider == nil && !slices.Contains(current.GetPermittedRoutingProfileTypes(), requestedName) {
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "Requested routing profile is not permitted for this Tenant", nil)
	}
	updated := &corev1.UpdateTenantResponse{}
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_UpdateTenant_FullMethodName, req.ToProto(current.Tenant), updated, "")
	if apiErr != nil {
		if apiErr.Code == http.StatusNotFound {
			apiErr.Code = http.StatusBadRequest
		}
		return routingMutationError(c, logger, apiErr, tenantRoutingUpdateFailed, tenantRoutingUpdateRetryAdvice)
	}
	if updated.GetTenant().GetOrganizationId() != tenant.Org || updated.GetTenant().GetRoutingProfileType() != requestedName {
		return routingMutationError(c, logger, cutil.NewAPIError(http.StatusInternalServerError, "Site returned incomplete or mismatched Tenant routing profile", nil), tenantRoutingUpdateFailed, tenantRoutingUpdateRetryAdvice)
	}

	// An unprivileged Tenant's response lists only its default, which the update already confirmed.
	refreshed := &corev1.FindTenantResponse{Tenant: updated.GetTenant()}
	if privileged {
		refreshed, apiErr = findRoutingProfileTenant(ctx, stc, tenant.Org)
		if apiErr != nil {
			logAPIError(logger, apiErr, "failed to retrieve Tenant routing profile after update")
			return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message+"; the default routing profile was updated, retrieve the Tenant routing profile before submitting another request", nil)
		}
	}
	var response model.APITenantRoutingProfile
	response.FromProto(refreshed, privileged)
	return c.JSON(http.StatusOK, response)
}

// resolveRoutingProfileTenant returns the target Tenant and, when Provider rules may apply, the Provider.
// ownTenant reports that the target is the org's own Tenant, which falls back to Tenant rules
// wherever its Provider lacks a Ready account with that Tenant or does not own the Site.
func resolveRoutingProfileTenant(ctx context.Context, logger zerolog.Logger, dbSession *cdb.Session, org string, dbUser *cdbm.User, id string, allowProviderViewer bool) (provider *cdbm.InfrastructureProvider, tenant *cdbm.Tenant, ownTenant bool, apiErr *cutil.APIError) {
	if id == "" || id == "current" {
		tenant, apiErr = common.IsTenant(ctx, logger, dbSession, org, dbUser, nil)
		return nil, tenant, true, apiErr
	}
	provider, callerTenant, apiErr := common.IsProviderOrTenant(ctx, logger, dbSession, org, dbUser, allowProviderViewer, nil)
	if apiErr != nil {
		return nil, nil, false, apiErr
	}

	tenantID, err := uuid.Parse(id)
	if err != nil {
		return nil, nil, false, cutil.NewAPIError(http.StatusBadRequest, "Invalid Tenant ID in URL", nil)
	}
	ownTenant = callerTenant != nil && callerTenant.ID == tenantID
	if provider == nil {
		if !ownTenant {
			return nil, nil, false, cutil.NewAPIError(http.StatusForbidden, "Tenant ID does not match org's Tenant", nil)
		}
		return nil, callerTenant, true, nil
	}

	tenant = callerTenant
	if !ownTenant {
		tenant, err = cdbm.NewTenantDAO(dbSession).GetByID(ctx, nil, tenantID, nil)
		if err != nil {
			if errors.Is(err, cdb.ErrDoesNotExist) {
				return nil, nil, false, cutil.NewAPIError(http.StatusNotFound, "Could not find Tenant", nil)
			}
			logger.Error().Err(err).Msg("failed to retrieve Tenant")
			return nil, nil, false, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Tenant", nil)
		}
	}

	accounts, _, err := cdbm.NewTenantAccountDAO(dbSession).GetAll(ctx, nil, cdbm.TenantAccountFilterInput{
		InfrastructureProviderID: &provider.ID,
		TenantIDs:                []uuid.UUID{tenant.ID},
	}, cdbp.PageInput{
		Limit: cutil.GetPtr(1),
	}, nil)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Tenant Account")
		return nil, nil, false, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Tenant Account", nil)
	}
	if ownTenant && (len(accounts) == 0 || accounts[0].Status != cdbm.TenantAccountStatusReady) {
		return nil, tenant, true, nil
	}
	if len(accounts) == 0 {
		return nil, nil, false, cutil.NewAPIError(http.StatusForbidden, "Tenant is not associated with org's Provider", nil)
	}
	if accounts[0].Status != cdbm.TenantAccountStatusReady {
		return nil, nil, false, cutil.NewAPIError(http.StatusBadRequest, "Tenant Account must be Ready", nil)
	}

	return provider, tenant, ownTenant, nil
}

func findRoutingProfileTenant(ctx context.Context, stc tclient.Client, org string) (*corev1.FindTenantResponse, *cutil.APIError) {
	response := &corev1.FindTenantResponse{}
	apiErr := common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_FindTenant_FullMethodName, &corev1.FindTenantRequest{TenantOrganizationId: org}, response, "")
	if apiErr != nil {
		return nil, apiErr
	}
	if response.GetTenant() == nil {
		return nil, cutil.NewAPIError(http.StatusNotFound, "Tenant was not found on Site", nil)
	}
	if response.Tenant.GetOrganizationId() != org {
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Site returned incomplete or mismatched Tenant data", nil)
	}
	return response, nil
}

// vpcRoutingProfileHandler provides shared dependencies and provider authorization
// for routing operations; ordinary VPC PATCH remains a separate tenant operation.
type vpcRoutingProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// newVPCRoutingProfileHandler initializes the dependencies shared by routing handlers.
func newVPCRoutingProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) vpcRoutingProfileHandler {
	return vpcRoutingProfileHandler{dbSession: dbSession, scp: scp}
}

// GetVPCRoutingProfileHandler reads authoritative VPC routing and allocation state.
type GetVPCRoutingProfileHandler struct {
	vpcRoutingProfileHandler
}

// NewGetVPCRoutingProfileHandler returns a provider-only routing inspection handler.
func NewGetVPCRoutingProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetVPCRoutingProfileHandler {
	return GetVPCRoutingProfileHandler{newVPCRoutingProfileHandler(dbSession, scp)}
}

// Handle godoc
// @Summary Get VPC Routing Profile
// @Description Inspect persisted routing and allocations; this does not verify dataplane convergence.
// @Tags vpc
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of provider organization"
// @Param vpcId path string true "ID of VPC"
// @Success 200 {object} model.APIVpcRoutingState
// @Router /v2/org/{org}/nico/vpc/{vpcId}/routing-profile [get]
func (gvrph GetVPCRoutingProfileHandler) Handle(c echo.Context) error {
	org, user, ctx, logger, span := common.SetupHandler("VPCRoutingProfile", "Get", c)
	if span != nil {
		defer span.End()
	}

	ctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
	defer cancel()

	vpc, stc, apiErr := gvrph.authorize(ctx, logger, org, user, c.Param("id"))
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	state, apiErr := getVPCRoutingState(ctx, stc, vpc.GetSiteID().String())
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to inspect VPC routing state")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	state.VpcID = vpc.ID.String()
	return c.JSON(http.StatusOK, state)
}

// UpdateVPCRoutingProfileHandler changes a profile with one internally observed version.
type UpdateVPCRoutingProfileHandler struct {
	vpcRoutingProfileHandler
}

// NewUpdateVPCRoutingProfileHandler returns a provider-only routing update handler.
func NewUpdateVPCRoutingProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) UpdateVPCRoutingProfileHandler {
	return UpdateVPCRoutingProfileHandler{newVPCRoutingProfileHandler(dbSession, scp)}
}

// Handle godoc
// @Summary Update VPC Routing Profile
// @Description Change the profile and active VNI, retaining the previous allocation until explicit release.
// @Tags vpc
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of provider organization"
// @Param vpcId path string true "ID of VPC"
// @Param request body model.APIVpcRoutingProfileUpdateRequest true "Destination profile and optional VNI"
// @Success 200 {object} model.APIVpcRoutingState
// @Router /v2/org/{org}/nico/vpc/{vpcId}/routing-profile [patch]
func (uvrph UpdateVPCRoutingProfileHandler) Handle(c echo.Context) error {
	org, user, ctx, logger, span := common.SetupHandler("VPCRoutingProfile", "Update", c)
	if span != nil {
		defer span.End()
	}

	// Use one deadline for inspection and update so the second Core call
	// cannot restart the caller's timeout.
	ctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
	defer cancel()

	// First, authorize the provider administrator and resolve the VPC's site client.
	vpc, stc, apiErr := uvrph.authorize(ctx, logger, org, user, c.Param("id"))
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	if vpc.Status == cdbm.VpcStatusPending {
		return cutil.NewAPIErrorResponse(c, http.StatusConflict, "VPC creation is pending; routing mutations are blocked", nil)
	}
	if vpc.CreationRejectedAt != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusConflict, "VPC creation has stopped; routing mutations are blocked", nil)
	}

	// Next, bind and validate the destination profile and optional VNI.
	var req model.APIVpcRoutingProfileUpdateRequest
	err := c.Bind(&req)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid request body", nil)
	}
	err = req.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	req.VpcID = vpc.GetSiteID().String()

	// Read the current state from Core, rather than REST inventory, and use
	// that version to guard against another operator changing the VPC.
	observed, apiErr := getVPCRoutingState(ctx, stc, req.VpcID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to inspect VPC before routing profile update")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	req.IfVersionMatch = observed.Version
	if ctx.Err() != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusGatewayTimeout, "Request expired before VPC routing profile update was submitted", nil)
	}

	// Now submit one change using the observed version. Retrying with a newer
	// version could overwrite another operator's change.
	var raw corev1.VpcRoutingState
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_ChangeVpcRoutingProfile_FullMethodName, req.ToProto(), &raw, "")
	if apiErr != nil {
		return routingMutationError(c, logger, apiErr, vpcRoutingMutationFailed, vpcRoutingMutationRetryAdvice)
	}

	// Check that Core acknowledged the requested change before reporting success.
	err = req.ValidateResponse(&raw, observed)
	if err != nil {
		return routingMutationError(c, logger, cutil.NewAPIError(http.StatusInternalServerError, "Invalid VPC routing profile update response", err), vpcRoutingMutationFailed, vpcRoutingMutationRetryAdvice)
	}

	// Finally, return the committed state using the caller's REST VPC ID.
	// This acknowledges the update, not network convergence.
	var state model.APIVpcRoutingState
	state.FromProto(&raw)
	logger.Info().Str("vpc_id", vpc.ID.String()).Str("site_id", vpc.SiteID.String()).Uint32("active_vni", state.ActiveVni).Msg("VPC routing profile update committed")
	state.VpcID = vpc.ID.String()
	return c.JSON(http.StatusOK, state)
}

// ReleaseVPCInactiveVniHandler releases an allocation after operator convergence checks.
type ReleaseVPCInactiveVniHandler struct {
	vpcRoutingProfileHandler
}

// NewReleaseVPCInactiveVniHandler returns a provider-only inactive VNI release handler.
func NewReleaseVPCInactiveVniHandler(dbSession *cdb.Session, scp *sc.ClientPool) ReleaseVPCInactiveVniHandler {
	return ReleaseVPCInactiveVniHandler{newVPCRoutingProfileHandler(dbSession, scp)}
}

// Handle godoc
// @Summary Release VPC Inactive VNI
// @Description Release the exact inactive allocation after independently verifying all affected consumers.
// @Tags vpc
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of provider organization"
// @Param vpcId path string true "ID of VPC"
// @Param request body model.APIVpcInactiveVniReleaseRequest true "Originally observed version and inactive VNI"
// @Success 200 {object} model.APIVpcInactiveVniReleaseResult
// @Router /v2/org/{org}/nico/vpc/{vpcId}/routing-profile/release-inactive-vni [post]
func (rvivh ReleaseVPCInactiveVniHandler) Handle(c echo.Context) error {
	org, user, ctx, logger, span := common.SetupHandler("VPCRoutingProfile", "ReleaseInactiveVni", c)
	if span != nil {
		defer span.End()
	}

	ctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
	defer cancel()

	// First, authorize the provider administrator and resolve the VPC's site client.
	vpc, stc, apiErr := rvivh.authorize(ctx, logger, org, user, c.Param("id"))
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	if vpc.Status == cdbm.VpcStatusPending {
		return cutil.NewAPIErrorResponse(c, http.StatusConflict, "VPC creation is pending; routing mutations are blocked", nil)
	}
	if vpc.CreationRejectedAt != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusConflict, "VPC creation has stopped; routing mutations are blocked", nil)
	}

	// Next, bind and validate the operator's original version and exact inactive VNI.
	var req model.APIVpcInactiveVniReleaseRequest
	err := c.Bind(&req)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid request body", nil)
	}
	err = req.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	req.VpcID = vpc.GetSiteID().String()

	// Now release the allocation using the version the operator checked.
	// Do not replace it with a fresh observation or retry an uncertain release.
	if ctx.Err() != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusGatewayTimeout, "Request expired before inactive VNI release was submitted", nil)
	}
	var raw corev1.VpcReleaseInactiveVniResult
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_ReleaseVpcInactiveVni_FullMethodName, req.ToProto(), &raw, "")
	if apiErr != nil {
		if apiErr.Code == http.StatusPreconditionFailed {
			apiErr.Message += "; if an earlier release timed out, this rejection does not establish whether it completed; inspect VPC routing state"
		}
		return routingMutationError(c, logger, apiErr, vpcRoutingMutationFailed, vpcRoutingMutationRetryAdvice)
	}

	// Check that Core released the requested VNI and advanced the VPC version.
	err = req.ValidateResponse(&raw)
	if err != nil {
		return routingMutationError(c, logger, cutil.NewAPIError(http.StatusInternalServerError, "Invalid inactive VNI release response", err), vpcRoutingMutationFailed, vpcRoutingMutationRetryAdvice)
	}

	// Finally, return the release acknowledgement using the caller's REST VPC ID.
	var result model.APIVpcInactiveVniReleaseResult
	result.FromProto(&raw)
	logger.Info().Str("vpc_id", vpc.ID.String()).Str("site_id", vpc.SiteID.String()).Uint32("released_inactive_vni", result.ReleasedInactiveVni).Msg("VPC inactive VNI released")
	result.VpcID = vpc.ID.String()
	return c.JSON(http.StatusOK, result)
}

// authorize requires a provider administrator and verifies that both the VPC and
// its registered site belong to that provider. It returns the VPC and its site's
// Temporal client for the Core calls that follow.
func (vrph vpcRoutingProfileHandler) authorize(ctx context.Context, logger zerolog.Logger, org string, user *cdbm.User, vpcID string) (*cdbm.Vpc, tclient.Client, *cutil.APIError) {
	if user == nil {
		return nil, nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}
	provider, apiErr := common.IsProvider(ctx, logger, vrph.dbSession, org, user, false)
	if apiErr != nil {
		return nil, nil, apiErr
	}
	vpc, err := common.GetVpcFromIDString(ctx, nil, vpcID, []string{cdbm.SiteRelationName}, vrph.dbSession)
	if err != nil {
		switch {
		case errors.Is(err, common.ErrInvalidID):
			return nil, nil, cutil.NewAPIError(http.StatusBadRequest, "Invalid VPC ID in request", nil)
		case errors.Is(err, cdb.ErrDoesNotExist):
			return nil, nil, cutil.NewAPIError(http.StatusNotFound, "Could not find VPC with specified ID", nil)
		default:
			logger.Error().Err(err).Msg("failed to retrieve VPC for routing operation")
			return nil, nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve VPC", nil)
		}
	}
	if vpc.InfrastructureProviderID != provider.ID {
		return nil, nil, cutil.NewAPIError(http.StatusForbidden, "VPC does not belong to current Provider", nil)
	}
	if vpc.Site == nil {
		return nil, nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Site for VPC", nil)
	}
	if vpc.Site.InfrastructureProviderID != provider.ID {
		return nil, nil, cutil.NewAPIError(http.StatusForbidden, "VPC Site does not belong to current Provider", nil)
	}
	if vpc.Site.Status != cdbm.SiteStatusRegistered {
		return nil, nil, cutil.NewAPIError(http.StatusBadRequest, "VPC Site is not in Registered state", nil)
	}
	stc, err := vrph.scp.GetClientByID(vpc.SiteID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Temporal client for VPC Site")
		return nil, nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve client for Site", nil)
	}
	return vpc, stc, nil
}

// getVPCRoutingState reads authoritative routing state from Core and checks that
// the response identifies the requested controller VPC.
func getVPCRoutingState(ctx context.Context, stc tclient.Client, controllerID string) (*model.APIVpcRoutingState, *cutil.APIError) {
	var raw corev1.VpcRoutingState
	req := &corev1.VpcRoutingStateRequest{Id: &corev1.VpcId{Value: controllerID}}
	apiErr := common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_GetVpcRoutingState_FullMethodName, req, &raw, "")
	if apiErr != nil {
		return nil, apiErr
	}
	var state model.APIVpcRoutingState
	state.FromProto(&raw)
	err := state.ValidateResponse(controllerID)
	if err != nil {
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Invalid VPC routing state response", err)
	}
	return &state, nil
}

const (
	tenantRoutingUpdateFailed      = "Tenant routing profile update failed"
	tenantRoutingUpdateRetryAdvice = "the update may have committed, retrieve the Tenant routing profile before submitting another request"
	vpcRoutingMutationFailed       = "VPC routing mutation failed"
	vpcRoutingMutationRetryAdvice  = "the operation may have committed, inspect VPC routing state before submitting another request"
)

// routingMutationError logs a failed routing write and returns its HTTP error.
// A server failure other than 501 may have committed, so its message ends with retryAdvice.
func routingMutationError(c echo.Context, logger zerolog.Logger, apiErr *cutil.APIError, logMessage, retryAdvice string) error {
	logAPIError(logger, apiErr, logMessage)
	message := apiErr.Message
	if apiErr.Code >= http.StatusInternalServerError && apiErr.Code != http.StatusNotImplemented {
		message += "; " + retryAdvice
	}
	return cutil.NewAPIErrorResponse(c, apiErr.Code, message, nil)
}

// siteRoutingProfileHandler provides shared dependencies and authorization
// for reading a Site's named routing profile definitions.
type siteRoutingProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// newSiteRoutingProfileHandler initializes the dependencies shared by Site routing profile handlers.
func newSiteRoutingProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) siteRoutingProfileHandler {
	return siteRoutingProfileHandler{dbSession: dbSession, scp: scp}
}

// GetSiteRoutingProfileDefinitionHandler reads one named routing profile definition.
type GetSiteRoutingProfileDefinitionHandler struct {
	siteRoutingProfileHandler
}

// NewGetSiteRoutingProfileDefinitionHandler initializes the named-profile GET handler.
func NewGetSiteRoutingProfileDefinitionHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetSiteRoutingProfileDefinitionHandler {
	return GetSiteRoutingProfileDefinitionHandler{
		siteRoutingProfileHandler: newSiteRoutingProfileHandler(dbSession, scp),
	}
}

// Handle godoc
// @Summary Retrieve a named VPC routing profile
// @Description Retrieve a full configured routing profile by name.
// @Tags site
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of caller organization"
// @Param profileName path string true "Lowercase REST name of a built-in profile or exact configured name of a custom profile"
// @Param siteId query string true "ID of Site"
// @Success 200 {object} model.APISiteRoutingProfileDefinition
// @Router /v2/org/{org}/nico/site/routing-profile/{profileName} [get]
func (gsrpdh GetSiteRoutingProfileDefinitionHandler) Handle(c echo.Context) error {
	org, user, ctx, logger, span := common.SetupHandler("SiteRoutingProfileDefinition", "Get", c)
	if span != nil {
		defer span.End()
	}
	if user == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	// all core calls share one wait budget.
	ctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
	defer cancel()

	provider, tenant, apiErr := common.IsProviderOrTenant(ctx, logger, gsrpdh.dbSession, org, user, true, nil)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	req := model.APISiteRoutingProfileDefinitionGetRequest{}
	err := common.ValidateKnownQueryParams(c.QueryParams(), req)
	if err != nil {
		logger.Warn().Err(err).Msg("error validating known query params")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	// Bind query parameters only: a GET body cannot replace the Site.
	err = (&echo.DefaultBinder{}).BindQueryParams(c, &req)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding routing profile query data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid routing profile query", nil)
	}

	err = req.Validate()
	if err != nil {
		logger.Warn().Err(err).Msg("error validating site ID for routing profile query")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	// Echo retains escaped path parameters. Decode once, preserving '+' and case.
	profileName, err := url.PathUnescape(c.Param("profileName"))
	if err != nil || !utf8.ValidString(profileName) {
		logger.Warn().Err(err).Msg("error unescaping routing profile name")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid routing profile name", nil)
	}

	stc, minimumTier, providerOwnsSite, apiErr := gsrpdh.authorizeProfileDefinition(ctx, logger, provider, tenant, req.SiteID)
	if apiErr != nil {
		logger.Warn().Err(apiErr).Msg("error authorizing profile definition")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	profile, profileErr := getNamedRoutingProfile(ctx, stc, model.NormalizeAPIVpcRoutingProfileForSite(profileName))
	if profileErr != nil {
		logAPIError(logger, profileErr, "failed to retrieve routing profile definition")
		return cutil.NewAPIErrorResponse(c, profileErr.Code, profileErr.Message, nil)
	}

	if !providerOwnsSite && profile.Config.GetAccessTier() < minimumTier {
		logger.Warn().Msg("Tenant not authorized to view a routing profile with an access tier lower than the Tenant's default routing profile")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "Cannot view a routing profile with an access tier lower than the Tenant's default routing profile", nil)
	}

	var result model.APISiteRoutingProfileDefinition
	result.FromProto(profile)
	return c.JSON(http.StatusOK, result)
}

// GetAllSiteRoutingProfileDefinitionHandler lists named routing profile definitions.
type GetAllSiteRoutingProfileDefinitionHandler struct {
	siteRoutingProfileHandler
}

// NewGetAllSiteRoutingProfileDefinitionHandler initializes the profile collection GET handler.
func NewGetAllSiteRoutingProfileDefinitionHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAllSiteRoutingProfileDefinitionHandler {
	return GetAllSiteRoutingProfileDefinitionHandler{
		siteRoutingProfileHandler: newSiteRoutingProfileHandler(dbSession, scp),
	}
}

// Handle godoc
// @Summary List named VPC routing profiles
// @Description Retrieve all configured routing profiles at the Site specified by `siteId` that the caller is eligible to view.
// @Tags site
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of caller organization"
// @Param siteId query string true "ID of Site"
// @Param internal query boolean false "Select internal (true) or external (false) profiles"
// @Param minimumAccessTier query integer false "Inclusive minimum access tier"
// @Param pageNumber query integer false "Page number of results returned"
// @Param pageSize query integer false "Number of results per page"
// @Param orderBy query string false "Profile name ordering" Enums(NAME_ASC, NAME_DESC) default(NAME_ASC)
// @Success 200 {array} model.APISiteRoutingProfileDefinition
// @Router /v2/org/{org}/nico/site/routing-profile [get]
func (gasrpdh GetAllSiteRoutingProfileDefinitionHandler) Handle(c echo.Context) error {
	org, user, ctx, logger, span := common.SetupHandler("SiteRoutingProfileDefinition", "GetAll", c)
	if span != nil {
		defer span.End()
	}
	if user == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	// all core calls share one wait budget.
	ctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
	defer cancel()

	provider, tenant, apiErr := common.IsProviderOrTenant(ctx, logger, gasrpdh.dbSession, org, user, true, nil)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	var req model.APISiteRoutingProfileDefinitionGetAllRequest
	var page pagination.PageRequest
	err := common.ValidateKnownQueryParams(c.QueryParams(), req, page)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	// Bind query parameters only: a GET body cannot replace the Site or filters.
	err = (&echo.DefaultBinder{}).BindQueryParams(c, &req)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding routing profile query data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid routing profile query", nil)
	}

	err = req.Validate()
	if err != nil {
		logger.Warn().Err(err).Msg("error validating routing profile query data")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	// Validate pagination request
	err = (&echo.DefaultBinder{}).BindQueryParams(c, &page)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding pagination request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid pagination query", nil)
	}

	if page.OrderByStr == nil {
		page.OrderByStr = cutil.GetPtr("NAME_ASC")
	}

	err = page.Validate([]string{"name"})
	if err != nil {
		logger.Warn().Err(err).Msg("error validating pagination request data")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	// Determine the organization's level of access to routing profiles on site
	stc, minimumTier, providerOwnsSite, apiErr := gasrpdh.authorizeProfileDefinition(ctx, logger, provider, tenant, req.SiteID)
	if apiErr != nil {
		logger.Warn().Err(apiErr).Msg("error authorizing profile definition")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	// Set filter based on tenant's default access tier and request parameter
	if !providerOwnsSite {
		requestedMinimum := minimumTier
		if req.MinimumAccessTier != nil {
			requestedMinimum = *req.MinimumAccessTier
		}

		// Validate filter parameter against Tenant's access
		if requestedMinimum < minimumTier {
			logger.Warn().Msg("Tenant not authorized to query routing profiles of tier below that of their default routing profile")
			return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "Cannot query routing profiles with access tiers lower than the Tenant's default routing profile", nil)
		}

		req.MinimumAccessTier = cutil.GetPtr(requestedMinimum)
	}

	var names corev1.RoutingProfileNameList
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_FindRoutingProfileNames_FullMethodName, req.ToProto(), &names, "")
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to query routing profile names")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	// core returns names in ascending order, so reverse if descending
	if *page.OrderByStr == "NAME_DESC" {
		slices.Reverse(names.Names)
	}

	total := len(names.Names)
	start := min(*page.Offset, total)
	selected := names.Names[start:min(start+*page.Limit, total)]
	profiles, apiErr := findNamedRoutingProfiles(ctx, stc, selected)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to retrieve routing profile definitions")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	result := make([]model.APISiteRoutingProfileDefinition, 0, len(selected))
	for _, name := range selected {
		profile := profiles[name]

		// Configuration can change between name discovery and definition lookup.
		// Never return a definition that no longer meets the authorized filter.
		if profile == nil || (req.MinimumAccessTier != nil && profile.Config.GetAccessTier() < *req.MinimumAccessTier) || (req.Internal != nil && profile.Config.GetInternal() != *req.Internal) {
			return cutil.NewAPIErrorResponse(c, http.StatusConflict, "Routing profiles changed during the query; retry the request", nil)
		}

		var item model.APISiteRoutingProfileDefinition
		item.FromProto(profile)
		result = append(result, item)
	}
	header, err := json.Marshal(pagination.NewPageResponse(*page.PageNumber, *page.PageSize, total, page.OrderByStr))
	if err != nil {
		logger.Error().Err(err).Msg("error marshaling pagination response")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to create pagination response", nil)
	}

	logger.Info().Int("Count", len(result)).Int("Total", total).Msg("finishing API handler")

	c.Response().Header().Set(pagination.ResponseHeaderName, string(header))
	return c.JSON(http.StatusOK, result)
}

// authorizeProfileDefinition returns whether the Provider owns the Site and, for Tenant access, the minimum tier.
func (srph siteRoutingProfileHandler) authorizeProfileDefinition(ctx context.Context, logger zerolog.Logger, provider *cdbm.InfrastructureProvider, tenant *cdbm.Tenant, siteID string) (tclient.Client, uint32, bool, *cutil.APIError) {
	site, err := common.GetSiteFromIDString(ctx, nil, siteID, srph.dbSession)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return nil, 0, false, cutil.NewAPIError(http.StatusBadRequest, "Could not find Site specified in request", nil)
		}

		logger.Error().Err(err).Msg("failed to retrieve Site")
		return nil, 0, false, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Site", nil)
	}

	providerOwnsSite := provider != nil && site.InfrastructureProviderID == provider.ID
	if !providerOwnsSite && tenant == nil {
		return nil, 0, false, cutil.NewAPIError(http.StatusForbidden, "Site does not belong to org's Provider", nil)
	}

	// handle validation for privileged tenant case
	if !providerOwnsSite {
		hasAccess, accessErr := common.TenantHasTargetedInstanceCreation(ctx, nil, srph.dbSession, tenant, &common.TenantPrivilegeScope{SiteID: &site.ID})
		if accessErr != nil {
			logger.Error().Err(accessErr).Msg("error resolving TargetedInstanceCreation for Tenant/Site")
			return nil, 0, false, cutil.NewAPIError(http.StatusInternalServerError, "Failed to resolve Tenant capability for Site due to DB error", nil)
		}
		if !hasAccess {
			return nil, 0, false, cutil.NewAPIError(http.StatusForbidden, "Tenant does not have Targeted Instance Creation capability enabled for Site", nil)
		}
	}

	if site.Status != cdbm.SiteStatusRegistered || site.Config == nil || !site.Config.NativeNetworking {
		return nil, 0, false, cutil.NewAPIError(http.StatusBadRequest, "Site must be Registered with native networking enabled", nil)
	}

	stc, err := srph.scp.GetClientByID(site.ID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Temporal client for Site")
		return nil, 0, false, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve client for Site", nil)
	}

	if providerOwnsSite {
		return stc, 0, true, nil
	}
	current, apiErr := findRoutingProfileTenant(ctx, stc, tenant.Org)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to retrieve Tenant for routing profile authorization")
		return nil, 0, false, apiErr
	}
	if current.Tenant.GetRoutingProfileType() == "" {
		return nil, 0, false, cutil.NewAPIError(http.StatusInternalServerError, "Site returned incomplete or mismatched Tenant data", nil)
	}
	defaultProfile, profileErr := getNamedRoutingProfile(ctx, stc, current.Tenant.GetRoutingProfileType())
	if profileErr != nil {
		if profileErr.Code == http.StatusNotFound {
			profileErr = cutil.NewAPIError(http.StatusInternalServerError, "Tenant default routing profile was not found on Site", nil)
		}
		logAPIError(logger, profileErr, "failed to retrieve Tenant default routing profile")
		return nil, 0, false, profileErr
	}
	return stc, defaultProfile.Config.GetAccessTier(), false, nil
}

// findNamedRoutingProfiles preserves exact configured names and rejects malformed replies.
func findNamedRoutingProfiles(ctx context.Context, stc tclient.Client, names []string) (map[string]*corev1.NamedRoutingProfile, *cutil.APIError) {
	profiles := make(map[string]*corev1.NamedRoutingProfile, len(names))
	if len(names) == 0 {
		return profiles, nil
	}

	var response corev1.NamedRoutingProfileList
	apiErr := common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_FindRoutingProfilesByNames_FullMethodName, &corev1.RoutingProfilesByNamesRequest{
		Names: names,
	}, &response, "")
	if apiErr != nil {
		return nil, apiErr
	}
	for _, profile := range response.Profiles {
		if profile.GetConfig() == nil || !slices.Contains(names, profile.GetName()) || profiles[profile.GetName()] != nil {
			return nil, cutil.NewAPIError(http.StatusInternalServerError, "Site returned incomplete or mismatched routing profile data", nil)
		}

		profiles[profile.Name] = profile
	}

	return profiles, nil
}

func getNamedRoutingProfile(ctx context.Context, stc tclient.Client, name string) (*corev1.NamedRoutingProfile, *cutil.APIError) {
	profiles, apiErr := findNamedRoutingProfiles(ctx, stc, []string{name})
	if apiErr != nil {
		return nil, apiErr
	}

	profile := profiles[name]
	if profile == nil {
		return nil, cutil.NewAPIError(http.StatusNotFound, "Routing profile was not found on Site", nil)
	}

	return profile, nil
}
