// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"errors"
	"net/http"

	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	tclient "go.temporal.io/sdk/client"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// GetMachinePowerStateHandler returns a Machine's live power state to Provider Admins.
type GetMachinePowerStateHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetMachinePowerStateHandler uses the shared site client pool for Core requests.
func NewGetMachinePowerStateHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetMachinePowerStateHandler {
	return GetMachinePowerStateHandler{dbSession: dbSession, scp: scp}
}

// Handle reads the Machine's power from its BMC through Core without issuing power commands.
// @Summary Get Machine power state
// @Tags machine
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param machineId path string true "ID of Machine"
// @Success 200 {object} model.APIMachinePowerState
// @Router /v2/org/{org}/nico/machine/{machineId}/power [get]
func (h GetMachinePowerStateHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("Machine", "GetPowerState", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	if dbUser == nil {
		logger.Error().Msg("invalid User object found in request context")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	machine, stc, apiErr := getProviderMachine(ctx, logger, h.dbSession, h.scp, org, dbUser, c.Param("id"))
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	// Core knows the Machine by its controller ID, which can differ from the REST ID.
	request := &corev1.GetComponentPowerDetailsRequest{
		Target: &corev1.GetComponentPowerDetailsRequest_MachineIds{
			MachineIds: &corev1.MachineIdList{MachineIds: []*corev1.MachineId{{Id: machine.ControllerMachineID}}},
		},
	}
	var response corev1.GetComponentPowerDetailsResponse
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_GetComponentPowerDetails_FullMethodName, request, &response, machine.Site.ID.String())
	if apiErr != nil {
		logger.Error().Err(apiErr.Diagnosis()).Msg("failed to read Machine power state from Core")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	// Core returns exactly one entry per requested ID.
	if len(response.Entries) != 1 || response.Entries[0] == nil {
		logger.Error().Int("entry_count", len(response.Entries)).Msg("Core returned no Machine power state")
		return cutil.NewAPIErrorResponse(c, http.StatusBadGateway, "Core returned no Machine power state", nil)
	}

	state := model.APIMachinePowerState{}
	state.FromProto(response.Entries[0])
	return c.JSON(http.StatusOK, state)
}

// getProviderMachine returns a Machine of the org's Provider with the Temporal client of its Site.
// A Machine of another Provider is reported as missing, as the power control endpoint does.
func getProviderMachine(ctx context.Context, logger zerolog.Logger, dbSession *cdb.Session, scp *sc.ClientPool, org string, dbUser *cdbm.User, machineID string) (*cdbm.Machine, tclient.Client, *cutil.APIError) {
	provider, apiErr := common.IsProvider(ctx, logger, dbSession, org, dbUser, false)
	if apiErr != nil {
		return nil, nil, apiErr
	}

	machine, err := cdbm.NewMachineDAO(dbSession).GetByID(ctx, nil, machineID, []string{cdbm.SiteRelationName}, false)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return nil, nil, cutil.NewAPIError(http.StatusNotFound, "Could not find Machine with specified ID", nil)
		}
		logger.Error().Err(err).Msg("failed to retrieve Machine from DB")
		return nil, nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Machine, DB error", nil)
	}
	if machine.InfrastructureProviderID != provider.ID {
		return nil, nil, cutil.NewAPIError(http.StatusNotFound, "Could not find Machine with specified ID", nil)
	}
	if machine.Site == nil {
		logger.Error().Msg("related Site was not returned for Machine")
		return nil, nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Site of Machine, DB error", nil)
	}

	stc, apiErr := common.GetRegisteredSiteClient(logger, scp, machine.Site)
	if apiErr != nil {
		return nil, nil, apiErr
	}
	return machine, stc, nil
}
