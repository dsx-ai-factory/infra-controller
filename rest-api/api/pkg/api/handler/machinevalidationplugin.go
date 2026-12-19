// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"fmt"
	"net/http"
	"path"

	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"go.opentelemetry.io/otel/attribute"
	tclient "go.temporal.io/sdk/client"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	auth "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// VerifyMachineValidationTestHandler is the API Handler for verifying a MachineValidationTest revision
type VerifyMachineValidationTestHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewVerifyMachineValidationTestHandler initializes and returns a new handler for verifying a MachineValidationTest revision
func NewVerifyMachineValidationTestHandler(dbSession *cdb.Session, scp *sc.ClientPool) VerifyMachineValidationTestHandler {
	return VerifyMachineValidationTestHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle godoc
// @Summary Verify a MachineValidationTest revision
// @Description Verify a MachineValidationTest revision
// @Tags MachineValidationTest
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Success 200 {object} model.APIMachineValidationTest
// @Param message body model.APIMachineValidationTestRevisionRequest true "Site of the MachineValidationTest revision"
// @Router /v2/org/{org}/nico/machine-validation/test/{id}/version/{version}/verify [post]
func (handler VerifyMachineValidationTestHandler) Handle(c echo.Context) error {
	return executeMachineValidationTestRevisionAction(c, handler.dbSession, handler.scp, "Verify",
		corev1.Forge_MachineValidationTestVerfied_FullMethodName,
		func(testID string, testVersion string) machineValidationTestRevisionRequest {
			return &corev1.MachineValidationTestVerfiedRequest{TestId: testID, Version: testVersion}
		})
}

// ApproveFullHostMachineValidationTestHandler is the API Handler for approving full host access for a MachineValidationTest revision
type ApproveFullHostMachineValidationTestHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewApproveFullHostMachineValidationTestHandler initializes and returns a new handler for approving full host access for a MachineValidationTest revision
func NewApproveFullHostMachineValidationTestHandler(dbSession *cdb.Session, scp *sc.ClientPool) ApproveFullHostMachineValidationTestHandler {
	return ApproveFullHostMachineValidationTestHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle godoc
// @Summary Approve full host access for a MachineValidationTest revision
// @Description Approve full host access for a MachineValidationTest revision
// @Tags MachineValidationTest
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Success 200 {object} model.APIMachineValidationTest
// @Param message body model.APIMachineValidationTestRevisionRequest true "Site of the MachineValidationTest revision"
// @Router /v2/org/{org}/nico/machine-validation/test/{id}/version/{version}/approve-full-host [post]
func (handler ApproveFullHostMachineValidationTestHandler) Handle(c echo.Context) error {
	return executeMachineValidationTestRevisionAction(c, handler.dbSession, handler.scp, "ApproveFullHost",
		corev1.Forge_MachineValidationTestApproveFullHost_FullMethodName,
		func(testID string, testVersion string) machineValidationTestRevisionRequest {
			return &corev1.MachineValidationTestFullHostApprovalRequest{TestId: testID, Version: testVersion}
		})
}

type machineValidationTestRevisionRequest interface {
	proto.Message
	GetTestId() string
	GetVersion() string
}

func executeMachineValidationTestRevisionAction(c echo.Context, dbSession *cdb.Session, scp *sc.ClientPool, operation string, fullMethod string, buildRequest func(testID string, testVersion string) machineValidationTestRevisionRequest) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineValidationTest", operation, c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	ok, err := auth.ValidateOrgMembership(dbUser, org)
	if !ok {
		if err != nil {
			logger.Error().Err(err).Msg("error validating org membership for User in request")
		} else {
			logger.Warn().Msg("could not validate org membership for user, access denied")
		}
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, fmt.Sprintf("Failed to validate membership for org: %s", org), nil)
	}

	ok = auth.ValidateUserRoles(dbUser, org, nil, auth.ProviderAdminRole)
	if !ok {
		logger.Warn().Msg("user does not have Provider Admin role, access denied")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "User does not have Provider Admin role with org", nil)
	}

	testID := c.Param("id")
	cotel.SetAttribute(handlerSpan, attribute.String("machine_validation_test_id", testID))
	testVersion := c.Param("version")
	cotel.SetAttribute(handlerSpan, attribute.String("machine_validation_test_version", testVersion))

	apiRequest := model.APIMachineValidationTestRevisionRequest{}
	err = c.Bind(&apiRequest)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	siteID, err := machineValidationTestSiteID(c, apiRequest.SiteID)
	if err != nil {
		logger.Warn().Err(err).Msg("error reading Site ID from request")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	ip, err := common.GetInfrastructureProviderForOrg(ctx, nil, dbSession, org)
	if err != nil {
		logger.Warn().Err(err).Msg("error getting infrastructure provider for org")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to retrieve Infrastructure Provider for org", nil)
	}

	site, err := common.GetSiteFromIDString(ctx, nil, siteID, dbSession)
	if err != nil {
		logger.Warn().Err(err).Str("Site ID", siteID).Msg("error getting site from request")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error retrieving Site in request", nil)
	}
	if site.InfrastructureProviderID != ip.ID {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Site specified in request doesn't belong to current org's Provider", nil)
	}

	temporalClient, err := scp.GetClientByID(site.ID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Temporal client for Site")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve client for Site", nil)
	}

	return proxyMachineValidationTestRevisionUpdate(ctx, c, logger, temporalClient, site.ID.String(), fullMethod, buildRequest(testID, testVersion))
}

func proxyMachineValidationTestRevisionUpdate(ctx context.Context, c echo.Context, logger zerolog.Logger, temporalClient tclient.Client, siteID string, fullMethod string, request machineValidationTestRevisionRequest) error {
	logger.Info().Str("Method", path.Base(fullMethod)).Str("Site ID", siteID).Msg("updating MachineValidationTest revision via Core gRPC proxy")

	apiErr := common.ExecuteCoreGRPC(ctx, temporalClient, fullMethod, request, nil, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to update MachineValidationTest revision via Core gRPC proxy")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	test, err := getMachineValidationTest(ctx, c, logger, temporalClient, request.GetTestId(), request.GetVersion())
	if test == nil {
		return err
	}

	logger.Info().Msg("finishing API handler")
	return c.JSON(http.StatusOK, model.NewAPIMachineValidationTest(test))
}
