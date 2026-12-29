// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"errors"
	"net/http"

	"github.com/labstack/echo/v4"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// UpdateDpuMachinePowerHandler power controls one DPU Machine for a Site via Core.
type UpdateDpuMachinePowerHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewUpdateDpuMachinePowerHandler returns a handler for DPU Machine power control.
func NewUpdateDpuMachinePowerHandler(dbSession *cdb.Session, scp *sc.ClientPool) UpdateDpuMachinePowerHandler {
	return UpdateDpuMachinePowerHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle godoc
// @Summary DPU Machine power control
// @Description Execute a power control action on a DPU Machine. When an Instance is attached to the DPU's host Machine, or that host Machine is not in the Site's Machine inventory, acknowledgeAttachedInstance must be true.
// @Tags DPU Machine
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param dpuMachineId path string true "ID of DPU Machine"
// @Param request body model.APIDpuMachinePowerUpdateRequest true "DPU Machine power control request"
// @Success 202 {object} model.APIMessageResponse
// @Router /v2/org/{org}/nico/dpu/{dpuMachineId}/power [patch]
func (udmph UpdateDpuMachinePowerHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("DpuMachinePower", "Update", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	err := common.ValidateKnownQueryParams(c.QueryParams(), struct{}{})
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	apiRequest := model.APIDpuMachinePowerUpdateRequest{}
	err = c.Bind(&apiRequest)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	err = apiRequest.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating DPU Machine power update request data", err)
	}
	apiRequest.DpuMachineID = c.Param("id")

	// Share one deadline across the DPU Machine lookup and the power request.
	ctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
	defer cancel()

	// Provider Admin only: resolveDpuMachine rejects Provider Viewer and Tenant roles.
	stc, site, machine, apiErr := resolveDpuMachine(common.AuthorizeProviderSiteForCoreInput{
		Ctx:       ctx,
		Logger:    logger,
		DBSession: udmph.dbSession,
		SCP:       udmph.scp,
		Org:       org,
		User:      dbUser,
		SiteID:    apiRequest.SiteID,
	}, apiRequest.DpuMachineID)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	// Power control of a DPU can interrupt its host Machine's network through
	// this DPU, so an Instance on that host must be acknowledged. Core names
	// the host; the REST Machine table says whether it is assigned. A DPU
	// without a host in Core cannot carry an Instance. A host Machine that is
	// not in the Site's Machine inventory, or that the inventory records under
	// another Site, has unknown assignment and is treated as if an Instance
	// were attached.
	hostMachineID := machine.GetStatus().GetAssociatedHostMachineId().GetId()
	if hostMachineID != "" && (apiRequest.AcknowledgeAttachedInstance == nil || !*apiRequest.AcknowledgeAttachedInstance) {
		hostMachine, err := cdbm.NewMachineDAO(udmph.dbSession).GetByID(ctx, nil, hostMachineID, nil, false)
		if err != nil {
			if errors.Is(err, cdb.ErrDoesNotExist) {
				logger.Warn().Str("hostMachineId", hostMachineID).Msg("host Machine of DPU Machine has no REST record, power control requires acknowledgement")
				return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Could not determine whether the DPU Machine's host Machine is in use by an Instance, set acknowledgeAttachedInstance to true to proceed", nil)
			}
			logger.Error().Err(err).Str("hostMachineId", hostMachineID).Msg("failed to retrieve host Machine of DPU Machine from DB")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve host Machine of DPU Machine, DB error", nil)
		}
		if hostMachine.SiteID != site.ID {
			logger.Warn().Str("hostMachineId", hostMachineID).Str("hostMachineSiteId", hostMachine.SiteID.String()).Msg("host Machine of DPU Machine is recorded under another Site, power control requires acknowledgement")
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Could not determine whether the DPU Machine's host Machine is in use by an Instance, set acknowledgeAttachedInstance to true to proceed", nil)
		}
		if hostMachine.IsAssigned {
			logger.Warn().Str("hostMachineId", hostMachineID).Msg("host Machine of DPU Machine is in use by an Instance, power control requires acknowledgement")
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "DPU Machine's host Machine is currently in use by an Instance, set acknowledgeAttachedInstance to true to proceed", nil)
		}
	}

	logger.Info().Str("dpuMachineId", apiRequest.DpuMachineID).Str("hostMachineId", hostMachineID).Str("action", string(apiRequest.Action)).Str("siteId", site.ID.String()).Msg("sending DPU Machine power control request via Core gRPC proxy")

	coreResponse := &corev1.AdminPowerControlResponse{}
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_AdminPowerControl_FullMethodName, apiRequest.ToProto(), coreResponse, "")
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to execute DPU Machine power control request via Core gRPC proxy")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	logger.Info().Str("dpuMachineId", apiRequest.DpuMachineID).Msg("finishing API handler")
	return c.JSON(http.StatusAccepted, model.APIMessageResponse{
		Message: coreResponse.GetMsg(),
	})
}
