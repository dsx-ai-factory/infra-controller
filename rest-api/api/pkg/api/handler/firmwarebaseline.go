// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"fmt"
	"net/http"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	temporalEnums "go.temporal.io/api/enums/v1"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// NICo Core (forge.Forge) methods proxied by this handler.
const (
	setFirmwareBaselineMethod = "/forge.Forge/SetFirmwareBaseline"
)

// CreateOrUpdateFirmwareBaselineHandler handles PUT /firmware/baseline.
type CreateOrUpdateFirmwareBaselineHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewCreateOrUpdateFirmwareBaselineHandler returns a new CreateOrUpdateFirmwareBaselineHandler
func NewCreateOrUpdateFirmwareBaselineHandler(dbSession *cdb.Session, scp *sc.ClientPool) CreateOrUpdateFirmwareBaselineHandler {
	return CreateOrUpdateFirmwareBaselineHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle godoc
// @Summary Store and assign a firmware baseline
// @Description Store a new firmware baseline or reuse an identical baseline and assign it to the requested scope.
// @Tags FirmwareBaseline
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param message body model.APIFirmwareBaselineCreateOrUpdateRequest true "Firmware baseline and assignment scope"
// @Success 200 {object} model.APIFirmwareBaselineResponse "Baseline accepted and assigned"
// @Failure 400 {object} util.APIError "Invalid request, including a manifest over 1.7 MB or a scope naming a rack profile, rack or device that does not exist"
// @Failure 409 {object} util.APIError "Baseline ID already exists with different content"
// @Failure 503 {object} util.APIError
// @Router /v2/org/{org}/nico/firmware/baseline [put]
func (cufbh CreateOrUpdateFirmwareBaselineHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("FirmwareBaseline", "CreateOrUpdate", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	apiRequest := model.APIFirmwareBaselineCreateOrUpdateRequest{}
	err := c.Bind(&apiRequest)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	verr := apiRequest.Validate()
	if verr != nil {
		logger.Warn().Err(verr).Msg("error validating Firmware Baseline create/update request data")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Firmware Baseline create/update request data", verr)
	}

	temporalClient, siteID, apiErr := common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx:       ctx,
		Logger:    logger,
		DBSession: cufbh.dbSession,
		SCP:       cufbh.scp,
		Org:       org,
		User:      dbUser,
		SiteID:    apiRequest.SiteID,
	})
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	protoRequest := apiRequest.ToProto()

	logger = logger.With().
		Object("scope", apiRequest.Scope).
		Str("siteID", apiRequest.SiteID).
		Int("manifestBytes", len(apiRequest.Manifest)).
		Logger()
	logger.Info().Msg("creating or updating Firmware Baseline via Core proxy")

	var protoResponse corev1.SetFirmwareBaselineResponse
	// ExecuteCoreGRPCWithConflictPolicy is used instead of ExecuteCoreGRPC
	// for its error handling, not its conflict policy. ExecuteCoreGRPC returns
	// 404 both when Core cannot find the scope and when Temporal cannot find
	// the workflow or namespace. This variant reports the Temporal cases as
	// 503, so the 404 remapped to 400 below can only be Core's answer and a
	// Temporal fault is never blamed on the caller's request.
	workflowID := "core-grpc-SetFirmwareBaseline-" + uuid.NewString()
	apiErr = common.ExecuteCoreGRPCWithConflictPolicy(ctx, temporalClient, setFirmwareBaselineMethod, protoRequest, &protoResponse,
		workflowID, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_UNSPECIFIED, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to create or update Firmware Baseline via Core proxy")
		// Core reports an unknown rack profile, rack or device as NotFound.
		// The scope arrives in the request body, so REST reports it as 400.
		if apiErr.Code == http.StatusNotFound {
			apiErr.Code = http.StatusBadRequest
		}
		message := apiErr.Message
		// A 500 is the proxy's unclassified failure, which is how Temporal
		// rejecting an oversized payload surfaces. The size cap in Validate is
		// on the raw text, so a large manifest that escapes poorly can still
		// exceed Temporal's limit; point the caller at that possibility.
		if apiErr.Code == http.StatusInternalServerError && len(apiRequest.Manifest) > model.FirmwareBaselineManifestLargeBytes {
			message = fmt.Sprintf("%s (the manifest is large at %d bytes, and its size may be the cause; retry with a smaller manifest if possible)", message, len(apiRequest.Manifest))
		}
		return cutil.NewAPIErrorResponse(c, apiErr.Code, message, nil)
	}

	apiConfig := &model.APIFirmwareBaselineResponse{}
	apiConfig.FromProto(&protoResponse)

	if len(apiConfig.Warnings) > 0 {
		logger.Warn().
			Str("baselineId", apiConfig.BaselineID).
			Strs("warnings", apiConfig.Warnings).
			Msg("Firmware Baseline accepted with warnings")
	} else {
		logger.Info().Str("baselineId", apiConfig.BaselineID).Msg("Firmware Baseline accepted")
	}

	return c.JSON(http.StatusOK, apiConfig)
}
