// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"net/http"

	"github.com/labstack/echo/v4"
	"google.golang.org/protobuf/types/known/emptypb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// CreateUefiSettingsBaselineHandler creates the UEFI settings baseline of a hardware class at a Site.
type CreateUefiSettingsBaselineHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewCreateUefiSettingsBaselineHandler returns a CreateUefiSettingsBaselineHandler.
func NewCreateUefiSettingsBaselineHandler(dbSession *cdb.Session, scp *sc.ClientPool) CreateUefiSettingsBaselineHandler {
	return CreateUefiSettingsBaselineHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle creates the UEFI settings baseline of a hardware class at a Site.
func (cusbh CreateUefiSettingsBaselineHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("UefiSettingsBaseline", "Create", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIUefiSettingsBaselineCreateRequest
	err := c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating UEFI Settings Baseline creation request data", err)
	}

	stc, siteID, apiErr := common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx: ctx, Logger: logger, DBSession: cusbh.dbSession, SCP: cusbh.scp, Org: org, User: dbUser, SiteID: apiReq.SiteID,
	})
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	coreResp := &corev1.UefiSettingsBaseline{}
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_CreateUefiSettingsBaseline_FullMethodName, apiReq.ToProto(), coreResp, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to create UEFI settings baseline")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	var resp model.APIUefiSettingsBaseline
	resp.FromProto(coreResp)
	return c.JSON(http.StatusCreated, resp)
}

// GetAllUefiSettingsBaselineHandler lists the UEFI settings baselines at a Site.
type GetAllUefiSettingsBaselineHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAllUefiSettingsBaselineHandler returns a GetAllUefiSettingsBaselineHandler.
func NewGetAllUefiSettingsBaselineHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAllUefiSettingsBaselineHandler {
	return GetAllUefiSettingsBaselineHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle lists the UEFI settings baselines at a Site.
func (gausbh GetAllUefiSettingsBaselineHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("UefiSettingsBaseline", "GetAll", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	stc, siteID, apiErr := common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx: ctx, Logger: logger, DBSession: gausbh.dbSession, SCP: gausbh.scp, Org: org, User: dbUser, SiteID: c.QueryParam("siteId"),
	})
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	coreResp := &corev1.ListUefiSettingsBaselinesResponse{}
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_ListUefiSettingsBaselines_FullMethodName, &emptypb.Empty{}, coreResp, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to list UEFI settings baselines")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	var resp model.APIUefiSettingsBaselines
	resp.FromProto(coreResp.GetBaselines())
	return c.JSON(http.StatusOK, resp)
}

// GetUefiSettingsBaselineHandler retrieves the UEFI settings baseline of a hardware class at a Site.
type GetUefiSettingsBaselineHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetUefiSettingsBaselineHandler returns a GetUefiSettingsBaselineHandler.
func NewGetUefiSettingsBaselineHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetUefiSettingsBaselineHandler {
	return GetUefiSettingsBaselineHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle retrieves the UEFI settings baseline of a hardware class at a Site.
func (gusbh GetUefiSettingsBaselineHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("UefiSettingsBaseline", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	hardwareClass := c.Param("hardwareClass")
	err := model.ValidateUefiSettingsBaselineHardwareClass(hardwareClass)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating UEFI Settings Baseline retrieval request data", err)
	}

	stc, siteID, apiErr := common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx: ctx, Logger: logger, DBSession: gusbh.dbSession, SCP: gusbh.scp, Org: org, User: dbUser, SiteID: c.QueryParam("siteId"),
	})
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	coreResp := &corev1.UefiSettingsBaseline{}
	coreReq := &corev1.GetUefiSettingsBaselineRequest{HardwareClass: hardwareClass}
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_GetUefiSettingsBaseline_FullMethodName, coreReq, coreResp, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to retrieve UEFI settings baseline")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	var resp model.APIUefiSettingsBaseline
	resp.FromProto(coreResp)
	return c.JSON(http.StatusOK, resp)
}

// GetUefiSettingsFixedSettingsHandler lists the UEFI settings NICo's drivers set themselves on a hardware class at a Site.
type GetUefiSettingsFixedSettingsHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetUefiSettingsFixedSettingsHandler returns a GetUefiSettingsFixedSettingsHandler.
func NewGetUefiSettingsFixedSettingsHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetUefiSettingsFixedSettingsHandler {
	return GetUefiSettingsFixedSettingsHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle lists the UEFI settings NICo's drivers set themselves on a hardware class at a Site.
func (gusfsh GetUefiSettingsFixedSettingsHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("UefiSettingsBaseline", "GetFixed", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	hardwareClass := c.Param("hardwareClass")
	err := model.ValidateUefiSettingsBaselineHardwareClass(hardwareClass)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating UEFI Settings fixed settings request data", err)
	}

	stc, siteID, apiErr := common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx: ctx, Logger: logger, DBSession: gusfsh.dbSession, SCP: gusfsh.scp, Org: org, User: dbUser, SiteID: c.QueryParam("siteId"),
	})
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	coreResp := &corev1.UefiSettingsFixedSettings{}
	coreReq := &corev1.GetUefiSettingsFixedSettingsRequest{HardwareClass: hardwareClass}
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_GetUefiSettingsFixedSettings_FullMethodName, coreReq, coreResp, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to retrieve fixed UEFI settings")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	var resp model.APIUefiSettingsFixedSettings
	err = resp.FromProto(coreResp)
	if err != nil {
		logger.Error().Err(err).Msg("site returned invalid fixed UEFI settings")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Site returned invalid fixed UEFI settings", nil)
	}
	return c.JSON(http.StatusOK, resp)
}

// UpdateUefiSettingsBaselineHandler replaces the settings of a UEFI settings baseline.
type UpdateUefiSettingsBaselineHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewUpdateUefiSettingsBaselineHandler returns an UpdateUefiSettingsBaselineHandler.
func NewUpdateUefiSettingsBaselineHandler(dbSession *cdb.Session, scp *sc.ClientPool) UpdateUefiSettingsBaselineHandler {
	return UpdateUefiSettingsBaselineHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle replaces the settings of a UEFI settings baseline.
func (uusbh UpdateUefiSettingsBaselineHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("UefiSettingsBaseline", "Update", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIUefiSettingsBaselineUpdateRequest
	err := c.Bind(&apiReq)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	apiReq.HardwareClass = c.Param("hardwareClass")
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating UEFI Settings Baseline update request data", err)
	}

	stc, siteID, apiErr := common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx: ctx, Logger: logger, DBSession: uusbh.dbSession, SCP: uusbh.scp, Org: org, User: dbUser, SiteID: apiReq.SiteID,
	})
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	coreResp := &corev1.UefiSettingsBaseline{}
	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_UpdateUefiSettingsBaseline_FullMethodName, apiReq.ToProto(), coreResp, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to update UEFI settings baseline")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	var resp model.APIUefiSettingsBaseline
	resp.FromProto(coreResp)
	return c.JSON(http.StatusOK, resp)
}

// DeleteUefiSettingsBaselineHandler deletes the UEFI settings baseline of a hardware class at a Site.
type DeleteUefiSettingsBaselineHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewDeleteUefiSettingsBaselineHandler returns a DeleteUefiSettingsBaselineHandler.
func NewDeleteUefiSettingsBaselineHandler(dbSession *cdb.Session, scp *sc.ClientPool) DeleteUefiSettingsBaselineHandler {
	return DeleteUefiSettingsBaselineHandler{
		dbSession: dbSession,
		scp:       scp,
	}
}

// Handle deletes the UEFI settings baseline of a hardware class at a Site.
func (dusbh DeleteUefiSettingsBaselineHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("UefiSettingsBaseline", "Delete", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	apiReq := model.APIUefiSettingsBaselineDeleteRequest{HardwareClass: c.Param("hardwareClass")}
	versions, present := c.QueryParams()["ifVersionMatch"]
	if present {
		apiReq.IfVersionMatch = &versions[0]
	}
	err := apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating UEFI Settings Baseline deletion request data", err)
	}

	stc, siteID, apiErr := common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx: ctx, Logger: logger, DBSession: dusbh.dbSession, SCP: dusbh.scp, Org: org, User: dbUser, SiteID: c.QueryParam("siteId"),
	})
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_DeleteUefiSettingsBaseline_FullMethodName, apiReq.ToProto(), nil, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to delete UEFI settings baseline")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	return c.NoContent(http.StatusNoContent)
}
