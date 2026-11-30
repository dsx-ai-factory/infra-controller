// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"errors"
	"fmt"
	"net/http"

	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	tclient "go.temporal.io/sdk/client"

	"github.com/NVIDIA/infra-controller/rest-api/api/internal/config"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	auth "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func validateMachineBiosSettingsUser(logger zerolog.Logger, org string, dbUser *cdbm.User) *cutil.APIError {
	if dbUser == nil {
		logger.Error().Msg("Invalid User object found in request context")
		return cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	ok, err := auth.ValidateOrgMembership(dbUser, org)
	if !ok {
		if err != nil {
			logger.Error().Err(err).Msg("Error validating org membership for User in request")
		} else {
			logger.Warn().Msg("Could not validate org membership for user, access denied")
		}
		return cutil.NewAPIError(http.StatusForbidden, fmt.Sprintf("Failed to validate membership for org: %s", org), nil)
	}
	return nil
}

func machineBiosSettingsSite(ctx context.Context, logger zerolog.Logger, dbSession *cdb.Session, scp *sc.ClientPool, org string, dbUser *cdbm.User, machineID string) (tclient.Client, string, *cutil.APIError) {
	provider, _, apiError := common.IsProviderOrTenant(ctx, logger, dbSession, org, dbUser, false, nil)
	if apiError != nil {
		return nil, "", apiError
	}
	if provider == nil {
		logger.Warn().Msg("user does not have Provider role, access denied")
		return nil, "", cutil.NewAPIError(http.StatusForbidden, "User does not have Provider Admin role with org", nil)
	}

	machine, err := cdbm.NewMachineDAO(dbSession).GetByID(ctx, nil, machineID, []string{cdbm.SiteRelationName}, false)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return nil, "", cutil.NewAPIError(http.StatusNotFound, "Could not find Machine with specified ID", nil)
		}
		logger.Error().Err(err).Msg("failed to retrieve Machine details from DB")
		return nil, "", cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Machine details, DB error", nil)
	}

	if machine.InfrastructureProviderID != provider.ID {
		logger.Error().Msg("Machine doesn't belong to org's Infrastructure provider")
		return nil, "", cutil.NewAPIError(http.StatusNotFound, "Could not find Machine with specified ID", nil)
	}

	if machine.IsMissingOnSite {
		logger.Error().Msg("Machine is missing on site, unable to manage its BIOS settings")
		return nil, "", cutil.NewAPIError(http.StatusBadRequest, "Machine is missing on site, unable to manage its BIOS settings", nil)
	}

	if machine.Site == nil {
		logger.Error().Msg("Related Site was not returned for Machine DB entity")
		return nil, "", cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Site details for Machine, DB error", nil)
	}

	if machine.Site.Status != cdbm.SiteStatusRegistered {
		logger.Warn().Msg("Site of the Machine is not in Registered state")
		return nil, "", cutil.NewAPIError(http.StatusBadRequest, "Site of the Machine is not in Registered state, cannot manage its BIOS settings", nil)
	}

	stc, err := scp.GetClientByID(machine.Site.ID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Temporal client for Site")
		return nil, "", cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve workflow client for Site", nil)
	}

	return stc, machine.Site.ID.String(), nil
}

type GetMachineBiosSettingsHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

func NewGetMachineBiosSettingsHandler(dbSession *cdb.Session, scp *sc.ClientPool, _ *config.Config) GetMachineBiosSettingsHandler {
	return GetMachineBiosSettingsHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

func (h GetMachineBiosSettingsHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineBiosSettings", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	apiError := validateMachineBiosSettingsUser(logger, org, dbUser)
	if apiError != nil {
		return cutil.NewAPIErrorResponse(c, apiError.Code, apiError.Message, apiError.Data)
	}

	machineID := c.Param("id")
	if machineID == "" {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Machine ID was not specified in URL", nil)
	}

	stc, siteID, apiError := machineBiosSettingsSite(ctx, logger, h.dbSession, h.scp, org, dbUser, machineID)
	if apiError != nil {
		return cutil.NewAPIErrorResponse(c, apiError.Code, apiError.Message, apiError.Data)
	}

	coreResp := &corev1.MachineBiosSettings{}
	coreReq := &corev1.GetMachineBiosSettingsRequest{MachineId: &corev1.MachineId{Id: machineID}}
	apiErr := common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_GetMachineBiosSettings_FullMethodName, coreReq, coreResp, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "Failed to get Machine BIOS settings via Core gRPC proxy")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	return c.JSON(http.StatusOK, model.NewAPIMachineBiosSettings(coreResp))
}

type CreateOrUpdateMachineBiosSettingsHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

func NewCreateOrUpdateMachineBiosSettingsHandler(dbSession *cdb.Session, scp *sc.ClientPool, _ *config.Config) CreateOrUpdateMachineBiosSettingsHandler {
	return CreateOrUpdateMachineBiosSettingsHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

func (h CreateOrUpdateMachineBiosSettingsHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineBiosSettings", "CreateOrUpdate", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	apiError := validateMachineBiosSettingsUser(logger, org, dbUser)
	if apiError != nil {
		return cutil.NewAPIErrorResponse(c, apiError.Code, apiError.Message, apiError.Data)
	}

	machineID := c.Param("id")
	if machineID == "" {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Machine ID was not specified in URL", nil)
	}

	var apiReq model.APIMachineBiosSettingsCreateOrUpdateRequest
	err := c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	apiReq.MachineID = machineID

	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	stc, siteID, apiError := machineBiosSettingsSite(ctx, logger, h.dbSession, h.scp, org, dbUser, machineID)
	if apiError != nil {
		return cutil.NewAPIErrorResponse(c, apiError.Code, apiError.Message, apiError.Data)
	}

	logger.Info().Str("machine_id", machineID).Int("settings", len(apiReq.Settings)).Str("site_id", siteID).Msg("Sending Machine BIOS settings via Core gRPC proxy")

	coreResp := &corev1.MachineBiosSettings{}
	apiErr := common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_SetMachineBiosSettings_FullMethodName, apiReq.ToProto(), coreResp, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "Failed to set Machine BIOS settings via Core gRPC proxy")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	return c.JSON(http.StatusOK, model.NewAPIMachineBiosSettings(coreResp))
}
