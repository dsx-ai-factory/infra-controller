// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"sort"

	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	tclient "go.temporal.io/sdk/client"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/emptypb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// attestationOperation describes one attestation endpoint's Core call.
type attestationOperation struct {
	// fullMethod is the Core method the endpoint calls
	fullMethod string
	// failure is the log message when the Core call fails
	failure string
	// accepted is the 202 message of a fire-and-forget action
	accepted string
}

// Core operations behind the attestation endpoints.
var (
	opCreateAttestationProfile = attestationOperation{
		fullMethod: corev1.Forge_CreateAttestationProfile_FullMethodName,
		failure:    "Failed to create Attestation Profile",
	}
	opListAttestationProfiles = attestationOperation{
		fullMethod: corev1.Forge_ListAttestationProfiles_FullMethodName,
		failure:    "Failed to list Attestation Profiles",
	}
	opGetAttestationProfile = attestationOperation{
		fullMethod: corev1.Forge_GetAttestationProfile_FullMethodName,
		failure:    "Failed to retrieve Attestation Profile",
	}
	opUpdateAttestationProfile = attestationOperation{
		fullMethod: corev1.Forge_UpdateAttestationProfile_FullMethodName,
		failure:    "Failed to update Attestation Profile",
	}
	opDeleteAttestationProfile = attestationOperation{
		fullMethod: corev1.Forge_DeleteAttestationProfile_FullMethodName,
		failure:    "Failed to delete Attestation Profile",
	}
	opGetAttestationCoverage = attestationOperation{
		fullMethod: corev1.Forge_GetAttestationCoverage_FullMethodName,
		failure:    "Failed to retrieve Attestation Coverage",
	}
	opListAttestationJobs = attestationOperation{
		fullMethod: corev1.Forge_ListAttestation_FullMethodName,
		failure:    "Failed to list Attestation Jobs",
	}
	opGetAttestationJob = attestationOperation{
		fullMethod: corev1.Forge_GetAttestation_FullMethodName,
		failure:    "Failed to retrieve Attestation Job",
	}
	opWaiveAttestationJob = attestationOperation{
		fullMethod: corev1.Forge_WaiveAttestation_FullMethodName,
		failure:    "Failed to waive Attestation Job",
		accepted:   "Attestation Job waive request was accepted",
	}
	opFailAttestationJob = attestationOperation{
		fullMethod: corev1.Forge_FailAttestation_FullMethodName,
		failure:    "Failed to fail Attestation Job",
		accepted:   "Attestation Job fail request was accepted",
	}
	opListMachineAttestationStatuses = attestationOperation{
		fullMethod: corev1.Forge_ListMachineAttestationStatuses_FullMethodName,
		failure:    "Failed to list Machine Attestation statuses",
	}
	opTriggerMachineAttestation = attestationOperation{
		fullMethod: corev1.Forge_TriggerMachineAttestation_FullMethodName,
		failure:    "Failed to trigger Machine Attestation",
	}
	opGetMachineAttestationStatus = attestationOperation{
		fullMethod: corev1.Forge_ListMachineAttestationStatuses_FullMethodName,
		failure:    "Failed to retrieve Machine Attestation status",
	}
	opGetMachineAttestationState = attestationOperation{
		fullMethod: corev1.Forge_GetMachineAttestationState_FullMethodName,
		failure:    "Failed to retrieve Machine Attestation state",
	}
	opSetAttestationStandingWaiver = attestationOperation{
		fullMethod: corev1.Forge_SetAttestationStandingWaiver_FullMethodName,
		failure:    "Failed to set Machine Attestation standing waiver",
	}
	opClearAttestationStandingWaiver = attestationOperation{
		fullMethod: corev1.Forge_ClearAttestationStandingWaiver_FullMethodName,
		failure:    "Failed to clear Machine Attestation standing waiver",
	}
)

const errMsgInvalidCoreReply = "Received an invalid Core proxy response"

// invalidReplyError reports a Core reply that decoded but broke the endpoint's
// contract. The message stays short; the cause is logged.
func (op attestationOperation) invalidReplyError(logger zerolog.Logger, cause error) *cutil.APIError {
	logger.Error().Err(cause).Str("method", op.fullMethod).Msg("invalid Core reply")
	return cutil.NewAPIError(http.StatusBadGateway, errMsgInvalidCoreReply, nil).WithCause(cause)
}

// call runs the operation's Core method and returns the proxy error unchanged.
func (op attestationOperation) call(ctx context.Context, logger zerolog.Logger, stc tclient.Client, siteID string, req, resp proto.Message) *cutil.APIError {
	apiErr := common.ExecuteCoreGRPC(ctx, stc, op.fullMethod, req, resp, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, op.failure)
		return apiErr
	}
	return nil
}

// authorizeAttestationSite requires a Provider Admin of the org's provider and
// returns the client of the provider's Registered Site.
func authorizeAttestationSite(ctx context.Context, logger zerolog.Logger, dbSession *cdb.Session, scp *sc.ClientPool, org string, user *cdbm.User, siteID string) (tclient.Client, string, *cutil.APIError) {
	return common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx: ctx, Logger: logger, DBSession: dbSession, SCP: scp, Org: org, User: user, SiteID: siteID,
	})
}

// CreateAttestationProfileHandler creates the attestation profile for a
// hardware class.
type CreateAttestationProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewCreateAttestationProfileHandler returns an attestation profile creation handler.
func NewCreateAttestationProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) CreateAttestationProfileHandler {
	return CreateAttestationProfileHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Create Attestation Profile
// @Description Create the SPDM attestation profile for a hardware class recorded on the Site, or the reserved `any` fallback profile.
// @Tags attestation
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param request body model.APIAttestationProfileCreateRequest true "Attestation profile"
// @Success 201 {object} model.APIAttestationProfile
// @Router /v2/org/{org}/nico/attestation/profile [post]
func (h CreateAttestationProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationProfile", "Create", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	err := common.ValidateKnownQueryParams(c.QueryParams())
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	var apiReq model.APIAttestationProfileCreateRequest
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Profile creation request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	logger = logger.With().Str("siteID", siteID).Str("hardwareClass", apiReq.HardwareClass).Str("mode", string(apiReq.Selection.Mode)).Logger()
	logger.Info().Msg("creating attestation profile")

	coreResp := &corev1.AttestationProfile{}
	apiErr = opCreateAttestationProfile.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationProfile
	err = resp.FromProtoForClass(apiReq.HardwareClass, coreResp)
	if err != nil {
		return opCreateAttestationProfile.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusCreated, resp)
}

// GetAllAttestationProfileHandler lists a Site's attestation profiles.
type GetAllAttestationProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAllAttestationProfileHandler returns an attestation profile list handler.
func NewGetAllAttestationProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAllAttestationProfileHandler {
	return GetAllAttestationProfileHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve all Attestation Profiles
// @Description List the Site's SPDM attestation profiles ordered by hardware class.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Param pageNumber query integer false "Page number of results returned"
// @Param pageSize query integer false "Number of results per page"
// @Param orderBy query string false "Order by field; only HARDWARE_CLASS_ASC is supported"
// @Success 200 {array} model.APIAttestationProfile
// @Router /v2/org/{org}/nico/attestation/profile [get]
func (h GetAllAttestationProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationProfile", "GetAll", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationProfileListRequest
	err := common.ValidateKnownQueryParams(c.QueryParams(), apiReq.Site, apiReq.Page)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	err = c.Bind(&apiReq.Site)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	err = c.Bind(&apiReq.Page)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request pagination data", nil)
	}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Profile list request data", err)
	}
	err = apiReq.ValidatePage()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to validate pagination request data", err)
	}
	page := apiReq.Page

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.Site.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.ListAttestationProfilesResponse{}
	apiErr = opListAttestationProfiles.call(ctx, logger, stc, siteID, &emptypb.Empty{}, coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	profiles := make([]model.APIAttestationProfile, 0, len(coreResp.GetProfiles()))
	for _, p := range coreResp.GetProfiles() {
		var profile model.APIAttestationProfile
		err = profile.FromProto(p)
		if err != nil {
			return opListAttestationProfiles.invalidReplyError(logger, err).Send(c)
		}
		profiles = append(profiles, profile)
	}
	sort.Slice(profiles, func(i, j int) bool { return profiles[i].HardwareClass < profiles[j].HardwareClass })

	total := len(profiles)
	start := min(*page.Offset, total)
	end := min(start+*page.Limit, total)

	pageHeader, err := json.Marshal(pagination.NewPageResponse(*page.PageNumber, *page.PageSize, total, page.OrderByStr))
	if err != nil {
		logger.Error().Err(err).Msg("error marshaling pagination response")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to generate pagination response header", nil)
	}
	c.Response().Header().Set(pagination.ResponseHeaderName, string(pageHeader))
	return c.JSON(http.StatusOK, profiles[start:end])
}

// GetAttestationProfileHandler reads one attestation profile.
type GetAttestationProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAttestationProfileHandler returns an attestation profile read handler.
func NewGetAttestationProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAttestationProfileHandler {
	return GetAttestationProfileHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve Attestation Profile
// @Description Read the SPDM attestation profile for a hardware class, including the version to pass when changing it.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param hardwareClass path string true "Hardware class, or any"
// @Param siteId query string true "ID of the Site"
// @Success 200 {object} model.APIAttestationProfile
// @Router /v2/org/{org}/nico/attestation/profile/{hardwareClass} [get]
func (h GetAttestationProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationProfile", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationProfileGetRequest
	err := common.ValidateKnownQueryParams(c.QueryParams(), apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	apiReq.HardwareClass = c.Param("hardwareClass")
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Profile request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.AttestationProfile{}
	apiErr = opGetAttestationProfile.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationProfile
	err = resp.FromProtoForClass(apiReq.HardwareClass, coreResp)
	if err != nil {
		return opGetAttestationProfile.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// UpdateAttestationProfileHandler replaces an attestation profile's selection.
type UpdateAttestationProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewUpdateAttestationProfileHandler returns an attestation profile update handler.
func NewUpdateAttestationProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) UpdateAttestationProfileHandler {
	return UpdateAttestationProfileHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Update Attestation Profile
// @Description Replace an attestation profile's selection when version is the profile's current version. Setting the any profile to None requires acknowledgeFallbackImpact=true.
// @Tags attestation
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param hardwareClass path string true "Hardware class, or any"
// @Param request body model.APIAttestationProfileUpdateRequest true "Attestation profile update"
// @Success 200 {object} model.APIAttestationProfile
// @Router /v2/org/{org}/nico/attestation/profile/{hardwareClass} [patch]
func (h UpdateAttestationProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationProfile", "Update", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	err := common.ValidateKnownQueryParams(c.QueryParams())
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	var apiReq model.APIAttestationProfileUpdateRequest
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	apiReq.HardwareClass = c.Param("hardwareClass")
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Profile update request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	logger = logger.With().Str("siteID", siteID).Str("hardwareClass", apiReq.HardwareClass).Str("mode", string(apiReq.Selection.Mode)).Logger()
	logger.Info().Msg("updating attestation profile")

	coreResp := &corev1.AttestationProfile{}
	apiErr = opUpdateAttestationProfile.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationProfile
	err = resp.FromProtoForClass(apiReq.HardwareClass, coreResp)
	if err != nil {
		return opUpdateAttestationProfile.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// DeleteAttestationProfileHandler deletes an attestation profile.
type DeleteAttestationProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewDeleteAttestationProfileHandler returns an attestation profile deletion handler.
func NewDeleteAttestationProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) DeleteAttestationProfileHandler {
	return DeleteAttestationProfileHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Delete Attestation Profile
// @Description Delete an attestation profile when version is the profile's current version. Deleting the any profile requires acknowledgeFallbackImpact=true.
// @Tags attestation
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param hardwareClass path string true "Hardware class, or any"
// @Param siteId query string true "ID of the Site"
// @Param version query string true "Version the caller read"
// @Param acknowledgeFallbackImpact query boolean false "Required to delete the any profile"
// @Success 204
// @Router /v2/org/{org}/nico/attestation/profile/{hardwareClass} [delete]
func (h DeleteAttestationProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationProfile", "Delete", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationProfileDeleteRequest
	err := common.ValidateKnownQueryParams(c.QueryParams(), apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	apiReq.HardwareClass = c.Param("hardwareClass")
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Profile deletion request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	logger = logger.With().Str("siteID", siteID).Str("hardwareClass", apiReq.HardwareClass).Logger()
	logger.Info().Msg("deleting attestation profile")

	apiErr = opDeleteAttestationProfile.call(ctx, logger, stc, siteID, apiReq.ToProto(), &corev1.DeleteAttestationProfileResponse{})
	if apiErr != nil {
		return apiErr.Send(c)
	}
	return c.NoContent(http.StatusNoContent)
}

// GetAttestationCoverageHandler reports which profile covers each recorded
// hardware class.
type GetAttestationCoverageHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAttestationCoverageHandler returns an attestation coverage handler.
func NewGetAttestationCoverageHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAttestationCoverageHandler {
	return GetAttestationCoverageHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve Attestation Coverage
// @Description Report, for every hardware class recorded on the Site's explored endpoints, which attestation profile would decide attestation and which attester sets the class has reported.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Success 200 {object} model.APIAttestationCoverage
// @Router /v2/org/{org}/nico/attestation/coverage [get]
func (h GetAttestationCoverageHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationCoverage", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var siteQuery model.APIAttestationSiteQuery
	err := common.ValidateKnownQueryParams(c.QueryParams(), siteQuery)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	err = c.Bind(&siteQuery)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	err = siteQuery.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Coverage request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, siteQuery.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.GetAttestationCoverageResponse{}
	apiErr = opGetAttestationCoverage.call(ctx, logger, stc, siteID, &emptypb.Empty{}, coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationCoverage
	err = resp.FromProto(coreResp)
	if err != nil {
		return opGetAttestationCoverage.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// GetAllAttestationJobHandler lists a Site's retained attestation jobs.
type GetAllAttestationJobHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAllAttestationJobHandler returns an attestation job list handler.
func NewGetAllAttestationJobHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAllAttestationJobHandler {
	return GetAllAttestationJobHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve all Attestation Jobs
// @Description List one page of the Site's retained attestation jobs with the given aggregate status, ordered by job ID. Pass nextPageToken as pageToken, with the same status, for the next page.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Param status query string false "Aggregate status; InProgress when omitted"
// @Param pageSize query integer false "Maximum jobs per page, 1-100"
// @Param pageToken query string false "nextPageToken from the previous page"
// @Param orderBy query string false "Only JOB_ID_ASC is supported"
// @Success 200 {object} model.APIAttestationJobList
// @Router /v2/org/{org}/nico/attestation/job [get]
func (h GetAllAttestationJobHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationJob", "GetAll", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationJobListRequest
	err := common.ValidateKnownQueryParams(c.QueryParams(), apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Job list request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.SpdmListAttestationResponse{}
	apiErr = opListAttestationJobs.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationJobList
	err = resp.FromProto(coreResp)
	if err != nil {
		return opListAttestationJobs.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// GetAttestationJobHandler reads one retained attestation job.
type GetAttestationJobHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAttestationJobHandler returns an attestation job read handler.
func NewGetAttestationJobHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAttestationJobHandler {
	return GetAttestationJobHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve Attestation Job
// @Description Read the device entries of one retained attestation job.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param jobId path string true "ID of the attestation job"
// @Param siteId query string true "ID of the Site"
// @Success 200 {object} model.APIAttestationJob
// @Router /v2/org/{org}/nico/attestation/job/{jobId} [get]
func (h GetAttestationJobHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationJob", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationJobRequest
	err := common.ValidateKnownQueryParams(c.QueryParams(), apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	apiReq.JobID = c.Param("jobId")
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Job request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.SpdmGetAttestationResponse{}
	apiErr = opGetAttestationJob.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationJob
	err = resp.FromProto(apiReq.JobID, coreResp)
	if err != nil {
		return opGetAttestationJob.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// AttestationJobActionHandler waives or fails every retained device of an
// attestation job. The Site applies the action to every retained device entry
// of the job, across every machine the job covers.
type AttestationJobActionHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewAttestationJobActionHandler returns an attestation job action handler.
func NewAttestationJobActionHandler(dbSession *cdb.Session, scp *sc.ClientPool) AttestationJobActionHandler {
	return AttestationJobActionHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Trigger Attestation Job Action
// @Description Request that every retained device of the job, on every machine it covers, end as Waived (`Waive`) or Failed (`Fail`). Unfinished devices finish after BMC cleanup; completed devices keep their historical phase while the latest request decides the effective result.
// @Tags attestation
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param jobId path string true "ID of the attestation job"
// @Param request body model.APIAttestationJobActionRequest true "Site of the job and the action to apply"
// @Success 202 {object} model.APIMessageResponse
// @Router /v2/org/{org}/nico/attestation/job/{jobId}/action [post]
func (h AttestationJobActionHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationJobAction", "Create", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	err := common.ValidateKnownQueryParams(c.QueryParams())
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	var apiReq model.APIAttestationJobActionRequest
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	apiReq.JobID = c.Param("jobId")
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Job action request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var op attestationOperation
	switch apiReq.Action {
	case model.AttestationCancellationTargetWaive:
		op = opWaiveAttestationJob
	case model.AttestationCancellationTargetFail:
		op = opFailAttestationJob
	}
	logger = logger.With().Str("siteID", siteID).Str("jobID", apiReq.JobID).Str("action", string(apiReq.Action)).Logger()
	logger.Info().Msg("requesting attestation job action")
	apiErr = op.call(ctx, logger, stc, siteID, apiReq.ToProto(), &emptypb.Empty{})
	if apiErr != nil {
		return apiErr.Send(c)
	}
	return c.JSON(http.StatusAccepted, model.APIMessageResponse{Message: op.accepted})
}

// attestationMachine is an owned machine on a Registered Site.
type attestationMachine struct {
	machine *cdbm.Machine
	stc     tclient.Client
	siteID  string
}

// resolveAttestationMachine requires a Provider Admin whose provider owns the
// machine, which must be present on a Registered Site. A missing or foreign
// machine is 404 so ownership is not disclosed. checkMachine runs before the
// Site client is acquired.
func resolveAttestationMachine(ctx context.Context, logger zerolog.Logger, dbSession *cdb.Session, scp *sc.ClientPool, org string, user *cdbm.User, machineID string, checkMachine func(*cdbm.Machine) *cutil.APIError) (*attestationMachine, *cutil.APIError) {
	if user == nil {
		logger.Error().Msg("invalid User object found in request context")
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}
	provider, apiErr := common.IsProvider(ctx, logger, dbSession, org, user, false)
	if apiErr != nil {
		return nil, apiErr
	}
	machine, err := cdbm.NewMachineDAO(dbSession).GetByID(ctx, nil, machineID, []string{cdbm.SiteRelationName}, false)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return nil, cutil.NewAPIError(http.StatusNotFound, "Could not find Machine with specified ID", nil)
		}
		logger.Error().Err(err).Msg("failed to retrieve Machine for attestation")
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Machine details, DB error", nil)
	}
	if machine.InfrastructureProviderID != provider.ID {
		return nil, cutil.NewAPIError(http.StatusNotFound, "Could not find Machine with specified ID", nil)
	}
	if machine.Site == nil || machine.Site.ID != machine.SiteID {
		logger.Error().Msg("Machine has no consistent Site relation")
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Site details for Machine, DB error", nil)
	}
	if machine.IsMissingOnSite {
		return nil, cutil.NewAPIError(http.StatusBadRequest, "Machine is missing on Site", nil)
	}
	if checkMachine != nil {
		apiErr = checkMachine(machine)
		if apiErr != nil {
			return nil, apiErr
		}
	}
	stc, apiErr := common.GetRegisteredSiteClient(logger, scp, machine.Site)
	if apiErr != nil {
		return nil, apiErr
	}
	return &attestationMachine{machine: machine, stc: stc, siteID: machine.Site.ID.String()}, nil
}

// TriggerMachineAttestationHandler schedules attestation of a machine's
// devices selected by its profile.
type TriggerMachineAttestationHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewTriggerMachineAttestationHandler returns a machine attestation trigger handler.
func NewTriggerMachineAttestationHandler(dbSession *cdb.Session, scp *sc.ClientPool) TriggerMachineAttestationHandler {
	return TriggerMachineAttestationHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Trigger Machine Attestation
// @Description Schedule SPDM attestation of the devices the machine's attestation profile selects. The receipt reports the job, or why nothing was scheduled. Machines assigned to an Instance are rejected.
// @Tags attestation
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param machineId path string true "ID of Machine"
// @Param request body model.APIMachineAttestationTriggerRequest true "Trigger options"
// @Success 200 {object} model.APIMachineAttestationTrigger
// @Router /v2/org/{org}/nico/machine/{machineId}/attestation [post]
func (h TriggerMachineAttestationHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineAttestation", "Trigger", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	err := common.ValidateKnownQueryParams(c.QueryParams())
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	var apiReq model.APIMachineAttestationTriggerRequest
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	apiReq.MachineID = c.Param("id")
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Machine Attestation trigger request data", err)
	}

	target, apiErr := resolveAttestationMachine(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.MachineID, func(m *cdbm.Machine) *cutil.APIError {
		if m.IsAssigned {
			return cutil.NewAPIError(http.StatusBadRequest, "Machine is assigned to an Instance and cannot be attested on demand", nil)
		}
		return nil
	})
	if apiErr != nil {
		return apiErr.Send(c)
	}
	logger = logger.With().Str("siteID", target.siteID).Str("machineID", apiReq.MachineID).Logger()
	logger.Info().Msg("requesting machine attestation")

	coreResp := &corev1.SpdmMachineAttestationTriggerResponse{}
	apiErr = opTriggerMachineAttestation.call(ctx, logger, target.stc, target.siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIMachineAttestationTrigger
	err = resp.FromProto(apiReq.MachineID, coreResp)
	if err != nil {
		return opTriggerMachineAttestation.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// GetMachineAttestationStatusHandler assesses one machine's attestation live.
type GetMachineAttestationStatusHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetMachineAttestationStatusHandler returns a live machine attestation status handler.
func NewGetMachineAttestationStatusHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetMachineAttestationStatusHandler {
	return GetMachineAttestationStatusHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve Machine Attestation Status
// @Description Assess the machine's attestation using its current profile and BMC component inventory. The assessment is read-only.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param machineId path string true "ID of Machine"
// @Param redfishTimeoutSecs query integer false "Bound on the whole assessment in seconds, 1-35; 30 when omitted"
// @Success 200 {object} model.APIMachineAttestationStatus
// @Router /v2/org/{org}/nico/machine/{machineId}/attestation [get]
func (h GetMachineAttestationStatusHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineAttestation", "GetStatus", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIMachineAttestationStatusRequest
	err := common.ValidateKnownQueryParams(c.QueryParams(), apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	apiReq.MachineID = c.Param("id")
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Machine Attestation status request data", err)
	}

	target, apiErr := resolveAttestationMachine(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.MachineID, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.ListMachineAttestationStatusesResponse{}
	apiErr = opGetMachineAttestationStatus.call(ctx, logger, target.stc, target.siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIMachineAttestationStatus
	err = resp.FromProto(apiReq.MachineID, coreResp)
	if err != nil {
		return opGetMachineAttestationStatus.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// GetAllMachineAttestationStatusHandler lists predicted attestation status
// per machine across a Site.
type GetAllMachineAttestationStatusHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAllMachineAttestationStatusHandler returns a fleet attestation status handler.
func NewGetAllMachineAttestationStatusHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAllMachineAttestationStatusHandler {
	return GetAllMachineAttestationStatusHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve all Machine Attestation Statuses
// @Description List one page of per-machine attestation status predicted from each machine's latest retained controller job, ordered by machine ID. Pass nextPageToken as pageToken, with the same filters, for the next page.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Param status query string false "Keep machines with this status"
// @Param machineType query string false "Host or Dpu"
// @Param pageSize query integer false "Maximum machines per page, 1-100"
// @Param pageToken query string false "nextPageToken from the previous page"
// @Param orderBy query string false "Only MACHINE_ID_ASC is supported"
// @Success 200 {object} model.APIAttestationFleetPage
// @Router /v2/org/{org}/nico/attestation/status [get]
func (h GetAllMachineAttestationStatusHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineAttestation", "GetAllStatus", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationFleetRequest
	err := common.ValidateKnownQueryParams(c.QueryParams(), apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Machine Attestation status list request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.ListMachineAttestationStatusesResponse{}
	apiErr = opListMachineAttestationStatuses.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationFleetPage
	err = resp.FromProto(coreResp)
	if err != nil {
		return opListMachineAttestationStatuses.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// GetMachineAttestationStateHandler reads one machine's attestation state.
// The read does not contact the BMC.
type GetMachineAttestationStateHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetMachineAttestationStateHandler returns a machine attestation state handler.
func NewGetMachineAttestationStateHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetMachineAttestationStateHandler {
	return GetMachineAttestationStateHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve Machine Attestation State
// @Description Read the Machine's attestation state. The read does not contact the BMC. A Machine with no attestation state yet returns revision 0.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param machineId path string true "ID of Machine"
// @Success 200 {object} model.APIMachineAttestationState
// @Router /v2/org/{org}/nico/machine/{machineId}/attestation/state [get]
func (h GetMachineAttestationStateHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineAttestation", "GetState", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	err := common.ValidateKnownQueryParams(c.QueryParams())
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	apiReq := model.APIAttestationMachineRequest{MachineID: c.Param("id")}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Machine Attestation state request data", err)
	}

	target, apiErr := resolveAttestationMachine(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.MachineID, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.MachineAttestationState{}
	apiErr = opGetMachineAttestationState.call(ctx, logger, target.stc, target.siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIMachineAttestationState
	err = resp.FromProto(apiReq.MachineID, coreResp)
	if err != nil {
		return opGetMachineAttestationState.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// SetAttestationStandingWaiverHandler sets a machine's standing waiver,
// replacing any earlier one.
type SetAttestationStandingWaiverHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewSetAttestationStandingWaiverHandler returns a standing waiver set handler.
func NewSetAttestationStandingWaiverHandler(dbSession *cdb.Session, scp *sc.ClientPool) SetAttestationStandingWaiverHandler {
	return SetAttestationStandingWaiverHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Set Machine Attestation Standing Waiver
// @Description Set the machine's standing waiver, replacing any earlier one. While it is set, the machine's attestation failures do not block allocation.
// @Tags attestation
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param machineId path string true "ID of Machine"
// @Param request body model.APIAttestationStandingWaiverRequest true "Waiver reason"
// @Success 200 {object} model.APIAttestationStandingWaiver
// @Router /v2/org/{org}/nico/machine/{machineId}/attestation/standing-waiver [put]
func (h SetAttestationStandingWaiverHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineAttestation", "SetStandingWaiver", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	err := common.ValidateKnownQueryParams(c.QueryParams())
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	var apiReq model.APIAttestationStandingWaiverRequest
	err = c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	apiReq.MachineID = c.Param("id")
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Machine Attestation standing waiver request data", err)
	}

	target, apiErr := resolveAttestationMachine(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.MachineID, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	logger = logger.With().Str("siteID", target.siteID).Str("machineID", apiReq.MachineID).Logger()
	logger.Info().Msg("setting machine attestation standing waiver")

	coreResp := &corev1.AttestationStandingWaiver{}
	apiErr = opSetAttestationStandingWaiver.call(ctx, logger, target.stc, target.siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationStandingWaiver
	err = resp.FromProto(coreResp)
	if err != nil {
		return opSetAttestationStandingWaiver.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// ClearAttestationStandingWaiverHandler clears a machine's standing waiver.
type ClearAttestationStandingWaiverHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewClearAttestationStandingWaiverHandler returns a standing waiver clear handler.
func NewClearAttestationStandingWaiverHandler(dbSession *cdb.Session, scp *sc.ClientPool) ClearAttestationStandingWaiverHandler {
	return ClearAttestationStandingWaiverHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Clear Machine Attestation Standing Waiver
// @Description Clear the machine's standing waiver. Clearing a machine without one succeeds and changes nothing.
// @Tags attestation
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param machineId path string true "ID of Machine"
// @Success 204
// @Router /v2/org/{org}/nico/machine/{machineId}/attestation/standing-waiver [delete]
func (h ClearAttestationStandingWaiverHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineAttestation", "ClearStandingWaiver", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	err := common.ValidateKnownQueryParams(c.QueryParams())
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	apiReq := model.APIAttestationMachineRequest{MachineID: c.Param("id")}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Machine Attestation standing waiver request data", err)
	}

	target, apiErr := resolveAttestationMachine(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.MachineID, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	logger = logger.With().Str("siteID", target.siteID).Str("machineID", apiReq.MachineID).Logger()
	logger.Info().Msg("clearing machine attestation standing waiver")

	apiErr = opClearAttestationStandingWaiver.call(ctx, logger, target.stc, target.siteID, apiReq.ToProto(), &emptypb.Empty{})
	if apiErr != nil {
		return apiErr.Send(c)
	}
	return c.NoContent(http.StatusNoContent)
}
