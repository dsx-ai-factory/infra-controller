// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"net/http"

	"github.com/labstack/echo/v4"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// GetMachineStateHistoryHandler returns the lifecycle states a Machine went through to Provider Admins.
type GetMachineStateHistoryHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetMachineStateHistoryHandler uses the shared site client pool for Core requests.
func NewGetMachineStateHistoryHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetMachineStateHistoryHandler {
	return GetMachineStateHistoryHandler{dbSession: dbSession, scp: scp}
}

// Handle reads the Machine's lifecycle state history live from its Site through Core.
// @Summary Get Machine state history
// @Tags machine
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param machineId path string true "ID of Machine"
// @Success 200 {array} model.APIMachineStateHistoryRecord
// @Router /v2/org/{org}/nico/machine/{machineId}/state-history [get]
func (h GetMachineStateHistoryHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("Machine", "GetStateHistory", c)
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
	request := &corev1.MachineStateHistoriesRequest{
		MachineIds: []*corev1.MachineId{{Id: machine.ControllerMachineID}},
	}
	var response corev1.MachineStateHistories
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_FindMachineStateHistories_FullMethodName, request, &response, machine.Site.ID.String())
	if apiErr != nil {
		logger.Error().Err(apiErr.Diagnosis()).Msg("failed to read Machine state history from Core")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	// Core lists the oldest record first; REST status histories start with the newest.
	events := response.GetHistories()[machine.ControllerMachineID].GetRecords()
	records := make([]model.APIMachineStateHistoryRecord, len(events))
	for i, event := range events {
		records[len(events)-1-i].FromProto(event)
	}
	return c.JSON(http.StatusOK, records)
}
