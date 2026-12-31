// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"strconv"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	temporalEnums "go.temporal.io/api/enums/v1"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/api/internal/config"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
)

// ~~~~~ Get All Automation Rule Handler ~~~~~ //

// GetAllAutomationRuleHandler is the API Handler for listing automation rules.
type GetAllAutomationRuleHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewGetAllAutomationRuleHandler initializes and returns a new handler for listing automation rules.
func NewGetAllAutomationRuleHandler(db *cdb.Session, scp *sc.ClientPool, cfg *config.Config) GetAllAutomationRuleHandler {
	return GetAllAutomationRuleHandler{dbSession: db, scp: scp, cfg: cfg}
}

// Handle godoc
// @Summary List automation rules
// @Description Returns persisted and built-in rules, including disabled and unbound rules. Filters combine with AND before pagination. Sites without full query support return 501; upgrade Site services before retrying.
// @Tags automation
// @Accept json
// @Produce json
// @Security JWTBearerToken
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Param trigger query string false "Automation trigger; omission includes all supported types"
// @Param enabled query bool false "Filter by enabled state"
// @Param bound query bool false "Filter by explicit binding presence"
// @Param name query string false "Exact case-sensitive rule name"
// @Param pageNumber query int false "Page number" minimum(1) default(1)
// @Param pageSize query int false "Records per page" minimum(1) maximum(100) default(20)
// @Param orderBy query string false "Only ID_ASC is supported" default(ID_ASC)
// @Header 200 {string} X-Pagination "Page number, page size, total matching records, and ordering"
// @Success 200 {array} model.APIAutomationRule
// @Router /v2/org/{org}/nico/task/automation/rule [get]
func (h GetAllAutomationRuleHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("AutomationRule", "List", c)
	if span != nil {
		defer span.End()
	}

	siteID, apiErr := siteIDFromQuery(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	_, stc, apiErr := prepareFlowHandler(ctx, h.dbSession, h.scp, dbUser, org, siteID, logger)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var query model.APIAutomationRuleQuery
	var page pagination.PageRequest
	apiErr = bindAndValidateQueryRequest(c, &query, &page, "ID_ASC")
	if apiErr != nil {
		return apiErr.Send(c)
	}

	request := query.ToProto(&page)
	hash, apiErr := hashWorkflowRequest(logger, request)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	// Avoid joining legacy list workflows that may have ignored name or bound.
	var response flowv1.ListEventRulesResponse
	apiErr = common.ProxyFlowGRPC(
		ctx,
		logger,
		stc,
		flowv1.Flow_ListEventRules_FullMethodName,
		request,
		&response,
		"automation-query-rules-"+hash,
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING,
	)
	if apiErr != nil {
		return handleAutomationProxyError(c, apiErr)
	}

	items := make([]model.APIAutomationRule, 0, len(response.GetRules()))
	for _, value := range response.GetRules() {
		var item model.APIAutomationRule
		apiErr = convertProtoResponse(logger, &item, value)
		if apiErr != nil {
			return apiErr.Send(c)
		}

		items = append(items, item)
	}

	return writeAutomationPage(c, page, int(response.GetTotal()), items)
}

// ~~~~~ Create Automation Rule Handler ~~~~~ //

// CreateAutomationRuleHandler is the API Handler for creating an automation rule.
type CreateAutomationRuleHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewCreateAutomationRuleHandler initializes and returns a new handler for creating an automation rule.
func NewCreateAutomationRuleHandler(db *cdb.Session, scp *sc.ClientPool, cfg *config.Config) CreateAutomationRuleHandler {
	return CreateAutomationRuleHandler{dbSession: db, scp: scp, cfg: cfg}
}

// Handle godoc
// @Summary Create an automation rule
// @Description Creates a rule with its initial enabled state atomically. Description and enabled state can be changed after creation. Enabled defaults to true. An unbound rule does not affect selection.
// @Description Upgrade every serving Site service before exposure; older services may ignore initial state or uniqueness guarantees.
// @Tags automation
// @Accept json
// @Produce json
// @Security JWTBearerToken
// @Param org path string true "Name of NGC organization"
// @Param body body model.APIAutomationRuleCreateRequest true "Automation rule"
// @Success 201 {object} model.APIAutomationRule
// @Router /v2/org/{org}/nico/task/automation/rule [post]
func (h CreateAutomationRuleHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("AutomationRule", "Create", c)
	if span != nil {
		defer span.End()
	}

	// Seed the default so decoding distinguishes omission from an explicit null.
	body := model.APIAutomationRuleCreateRequest{Enabled: cutil.GetPtr(true)}
	err := decodeJSONRequest(c, &body)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	_, stc, apiErr := prepareFlowHandler(ctx, h.dbSession, h.scp, dbUser, org, body.SiteID, logger)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	apiErr = validateBodyRequest(
		c,
		&body,
		func() error {
			if body.Enabled == nil {
				return errors.New("enabled cannot be null")
			}
			return nil
		},
	)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	request := body.ToProto()
	var response flowv1.EventRule
	apiErr = common.ProxyFlowGRPC(
		ctx,
		logger,
		stc,
		flowv1.Flow_CreateEventRule_FullMethodName,
		request,
		&response,
		"automation-create-rule-"+uuid.NewString(),
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_UNSPECIFIED,
	)
	if apiErr != nil {
		if apiErr.Code == http.StatusConflict {
			return cutil.NewAPIErrorResponse(c, http.StatusConflict, "Automation rule name already exists", nil)
		}

		return handleAutomationProxyError(c, apiErr)
	}

	var result model.APIAutomationRule
	apiErr = convertProtoResponse(logger, &result, &response)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	return c.JSON(http.StatusCreated, result)
}

// ~~~~~ Get Automation Rule Handler ~~~~~ //

// GetAutomationRuleHandler is the API Handler for getting an automation rule by UUID.
type GetAutomationRuleHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewGetAutomationRuleHandler initializes and returns a new handler for getting an automation rule by UUID.
func NewGetAutomationRuleHandler(db *cdb.Session, scp *sc.ClientPool, cfg *config.Config) GetAutomationRuleHandler {
	return GetAutomationRuleHandler{dbSession: db, scp: scp, cfg: cfg}
}

// Handle godoc
// @Summary Get an automation rule
// @Description Returns the complete rule definition and enabled state.
// @Tags automation
// @Accept json
// @Produce json
// @Security JWTBearerToken
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Param ruleId path string true "UUID of the rule"
// @Success 200 {object} model.APIAutomationRule
// @Router /v2/org/{org}/nico/task/automation/rule/{ruleId} [get]
func (h GetAutomationRuleHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("AutomationRule", "Get", c)
	if span != nil {
		defer span.End()
	}

	siteID, apiErr := siteIDFromQuery(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	_, stc, apiErr := prepareFlowHandler(ctx, h.dbSession, h.scp, dbUser, org, siteID, logger)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var query model.APIAutomationRuleGetRequest
	apiErr = bindAndValidateQueryRequest(c, &query, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	ruleID, apiErr := automationRuleID(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var response flowv1.EventRule
	apiErr = common.ProxyFlowGRPC(
		ctx,
		logger,
		stc,
		flowv1.Flow_GetEventRule_FullMethodName,
		&flowv1.GetEventRuleRequest{RuleId: ruleID},
		&response,
		"automation-get-rule-"+ruleID.GetId(),
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING,
	)
	if apiErr != nil {
		return handleAutomationProxyError(c, apiErr)
	}

	var result model.APIAutomationRule
	apiErr = convertProtoResponse(logger, &result, &response)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	return c.JSON(http.StatusOK, result)
}

// ~~~~~ Update Automation Rule Handler ~~~~~ //

// UpdateAutomationRuleHandler is the API Handler for updating an automation rule.
type UpdateAutomationRuleHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewUpdateAutomationRuleHandler initializes and returns a new handler for updating an automation rule.
func NewUpdateAutomationRuleHandler(db *cdb.Session, scp *sc.ClientPool, cfg *config.Config) UpdateAutomationRuleHandler {
	return UpdateAutomationRuleHandler{dbSession: db, scp: scp, cfg: cfg}
}

// Handle godoc
// @Summary Update an automation rule
// @Description Updates exactly one of properties or enabled. Names, triggers, and actions are immutable. Disabled rules retain bindings but are skipped during selection.
// @Tags automation
// @Accept json
// @Produce json
// @Security JWTBearerToken
// @Param org path string true "Name of NGC organization"
// @Param ruleId path string true "UUID of the rule"
// @Param body body model.APIAutomationRuleUpdateRequest true "Desired properties or enabled state"
// @Success 200 {object} model.APIAutomationRule
// @Router /v2/org/{org}/nico/task/automation/rule/{ruleId} [patch]
func (h UpdateAutomationRuleHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("AutomationRule", "Update", c)
	if span != nil {
		defer span.End()
	}

	var body model.APIAutomationRuleUpdateRequest
	err := decodeJSONRequest(c, &body)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	_, stc, apiErr := prepareFlowHandler(ctx, h.dbSession, h.scp, dbUser, org, body.SiteID, logger)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	apiErr = validateBodyRequest(c, &body, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	ruleID, apiErr := automationRuleID(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var method string
	var request proto.Message
	if body.Properties != nil {
		method = flowv1.Flow_UpdateEventRule_FullMethodName
		request = &flowv1.UpdateEventRuleRequest{
			RuleId: ruleID,
			Update: &flowv1.UpdateEventRuleRequest_Metadata{
				Metadata: body.Properties.ToProto(),
			},
		}
	} else if *body.Enabled {
		method = flowv1.Flow_EnableEventRule_FullMethodName
		request = &flowv1.EnableEventRuleRequest{RuleId: ruleID}
	} else {
		method = flowv1.Flow_DisableEventRule_FullMethodName
		request = &flowv1.DisableEventRuleRequest{RuleId: ruleID}
	}

	var response flowv1.EventRule
	apiErr = common.ProxyFlowGRPC(
		ctx,
		logger,
		stc,
		method,
		request,
		&response,
		"automation-update-rule-"+uuid.NewString(),
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_UNSPECIFIED,
	)
	if apiErr != nil {
		return handleAutomationProxyError(c, apiErr)
	}

	var result model.APIAutomationRule
	apiErr = convertProtoResponse(logger, &result, &response)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	return c.JSON(http.StatusOK, result)
}

// ~~~~~ Delete Automation Rule Handler ~~~~~ //

// DeleteAutomationRuleHandler is the API Handler for deleting an unbound automation rule.
type DeleteAutomationRuleHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewDeleteAutomationRuleHandler initializes and returns a new handler for deleting an unbound automation rule.
func NewDeleteAutomationRuleHandler(db *cdb.Session, scp *sc.ClientPool, cfg *config.Config) DeleteAutomationRuleHandler {
	return DeleteAutomationRuleHandler{dbSession: db, scp: scp, cfg: cfg}
}

// Handle godoc
// @Summary Delete an unbound automation rule
// @Description Deletes an unbound persisted rule. A rule with explicit bindings returns 409, including when disabled. A Site unable to enforce this protection returns 501 without deleting the rule or bindings. Built-in rules cannot be deleted.
// @Tags automation
// @Accept json
// @Produce json
// @Security JWTBearerToken
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Param ruleId path string true "UUID of the rule"
// @Success 204
// @Router /v2/org/{org}/nico/task/automation/rule/{ruleId} [delete]
func (h DeleteAutomationRuleHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("AutomationRule", "Delete", c)
	if span != nil {
		defer span.End()
	}

	siteID, apiErr := siteIDFromQuery(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	_, stc, apiErr := prepareFlowHandler(ctx, h.dbSession, h.scp, dbUser, org, siteID, logger)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var query model.APIAutomationRuleDeleteRequest
	apiErr = bindAndValidateQueryRequest(c, &query, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	ruleID, apiErr := automationRuleID(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	apiErr = common.ProxyFlowGRPC(
		ctx,
		logger,
		stc,
		flowv1.Flow_DeleteEventRule_FullMethodName,
		&flowv1.DeleteEventRuleRequest{RuleId: ruleID},
		nil,
		"automation-delete-unbound-rule-"+ruleID.GetId(),
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING,
	)
	if apiErr != nil {
		return handleAutomationProxyError(c, apiErr)
	}

	return c.NoContent(http.StatusNoContent)
}

// ~~~~~ Create Automation Rule Binding Handler ~~~~~ //

// CreateAutomationRuleBindingHandler is the API Handler for creating a Site or Rack automation rule binding.
type CreateAutomationRuleBindingHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewCreateAutomationRuleBindingHandler initializes and returns a handler for creating an automation rule binding.
func NewCreateAutomationRuleBindingHandler(db *cdb.Session, scp *sc.ClientPool, cfg *config.Config) CreateAutomationRuleBindingHandler {
	return CreateAutomationRuleBindingHandler{dbSession: db, scp: scp, cfg: cfg}
}

// Handle godoc
// @Summary Create an automation rule binding
// @Description Validates the request, scope, and destination rule before creating a binding in an empty scope. An occupied scope returns 409, even for the same rule. A missing rule or trigger mismatch returns 400. The referenced rule is unchanged.
// @Tags automation
// @Accept json
// @Produce json
// @Security JWTBearerToken
// @Param org path string true "Name of NGC organization"
// @Param body body model.APIAutomationRuleBindingCreateRequest true "Automation rule assignment"
// @Success 201 {object} model.APIAutomationRuleBinding
// @Router /v2/org/{org}/nico/task/automation/rule/binding [post]
func (h CreateAutomationRuleBindingHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("AutomationRuleBinding", "Post", c)
	if span != nil {
		defer span.End()
	}

	var body model.APIAutomationRuleBindingCreateRequest
	err := decodeJSONRequest(c, &body)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	_, stc, apiErr := prepareFlowHandler(ctx, h.dbSession, h.scp, dbUser, org, body.SiteID, logger)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	apiErr = validateBodyRequest(c, &body, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var response flowv1.EventRuleBinding
	apiErr = common.ProxyFlowGRPC(
		ctx,
		logger,
		stc,
		flowv1.Flow_CreateEventRuleBinding_FullMethodName,
		body.ToProto(),
		&response,
		"automation-create-binding-"+uuid.NewString(),
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_UNSPECIFIED,
	)
	if apiErr != nil {
		return handleAutomationProxyError(c, apiErr)
	}

	var result model.APIAutomationRuleBinding
	apiErr = convertProtoResponse(logger, &result, &response)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	return c.JSON(http.StatusCreated, result)
}

// ~~~~~ Update Automation Rule Binding Handler ~~~~~ //

// UpdateAutomationRuleBindingHandler is the API Handler for updating a Site or Rack automation rule binding.
type UpdateAutomationRuleBindingHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewUpdateAutomationRuleBindingHandler initializes and returns a handler for updating an automation rule binding.
func NewUpdateAutomationRuleBindingHandler(db *cdb.Session, scp *sc.ClientPool, cfg *config.Config) UpdateAutomationRuleBindingHandler {
	return UpdateAutomationRuleBindingHandler{dbSession: db, scp: scp, cfg: cfg}
}

// Handle godoc
// @Summary Update an automation rule binding
// @Description Requires expectedRevision and updates an existing binding only when its revision matches. A changed or absent binding returns 409 after request, scope, and destination-rule validation. A missing rule or trigger mismatch returns 400. The referenced rule is unchanged.
// @Tags automation
// @Accept json
// @Produce json
// @Security JWTBearerToken
// @Param org path string true "Name of NGC organization"
// @Param body body model.APIAutomationRuleBindingUpdateRequest true "Automation rule assignment"
// @Success 200 {object} model.APIAutomationRuleBinding
// @Router /v2/org/{org}/nico/task/automation/rule/binding [patch]
func (h UpdateAutomationRuleBindingHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("AutomationRuleBinding", "Patch", c)
	if span != nil {
		defer span.End()
	}

	var body model.APIAutomationRuleBindingUpdateRequest
	err := decodeJSONRequest(c, &body)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	_, stc, apiErr := prepareFlowHandler(ctx, h.dbSession, h.scp, dbUser, org, body.SiteID, logger)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	apiErr = validateBodyRequest(c, &body, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var response flowv1.EventRuleBinding
	apiErr = common.ProxyFlowGRPC(
		ctx,
		logger,
		stc,
		flowv1.Flow_ReplaceEventRuleBinding_FullMethodName,
		body.ToProto(),
		&response,
		"automation-update-binding-"+uuid.NewString(),
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_UNSPECIFIED,
	)
	if apiErr != nil {
		return handleAutomationProxyError(c, apiErr)
	}

	var result model.APIAutomationRuleBinding
	apiErr = convertProtoResponse(logger, &result, &response)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	return c.JSON(http.StatusOK, result)
}

// ~~~~~ Delete Automation Rule Binding Handler ~~~~~ //

// DeleteAutomationRuleBindingHandler is the API Handler for removing an explicit Site or Rack automation rule binding.
type DeleteAutomationRuleBindingHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewDeleteAutomationRuleBindingHandler initializes and returns a new handler for removing an explicit Site or Rack automation rule binding.
func NewDeleteAutomationRuleBindingHandler(db *cdb.Session, scp *sc.ClientPool, cfg *config.Config) DeleteAutomationRuleBindingHandler {
	return DeleteAutomationRuleBindingHandler{dbSession: db, scp: scp, cfg: cfg}
}

// Handle godoc
// @Summary Delete an automation rule binding
// @Description After request and scope validation, deletes only when ruleId and expectedRevision match the current binding. An existing binding with a mismatch returns 409; an absent binding returns 404. The rule definition is preserved.
// @Tags automation
// @Accept json
// @Produce json
// @Security JWTBearerToken
// @Param org path string true "Name of NGC organization"
// @Param body body model.APIAutomationRuleBindingDeleteRequest true "Binding selector and observed revision"
// @Success 204
// @Router /v2/org/{org}/nico/task/automation/rule/binding [delete]
func (h DeleteAutomationRuleBindingHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("AutomationRuleBinding", "Delete", c)
	if span != nil {
		defer span.End()
	}

	var body model.APIAutomationRuleBindingDeleteRequest
	err := decodeJSONRequest(c, &body)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	_, stc, apiErr := prepareFlowHandler(ctx, h.dbSession, h.scp, dbUser, org, body.SiteID, logger)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	apiErr = validateBodyRequest(c, &body, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	apiErr = common.ProxyFlowGRPC(
		ctx,
		logger,
		stc,
		flowv1.Flow_DeleteEventRuleBinding_FullMethodName,
		body.ToProto(),
		nil,
		"automation-delete-binding-"+uuid.NewString(),
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_UNSPECIFIED,
	)
	if apiErr != nil {
		return handleAutomationProxyError(c, apiErr)
	}

	return c.NoContent(http.StatusNoContent)
}

// ~~~~~ Get All Automation Rule Binding Handler ~~~~~ //

// GetAllAutomationRuleBindingHandler is the API Handler for listing explicit automation rule bindings.
type GetAllAutomationRuleBindingHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewGetAllAutomationRuleBindingHandler initializes and returns a new handler for listing explicit automation rule bindings.
func NewGetAllAutomationRuleBindingHandler(db *cdb.Session, scp *sc.ClientPool, cfg *config.Config) GetAllAutomationRuleBindingHandler {
	return GetAllAutomationRuleBindingHandler{dbSession: db, scp: scp, cfg: cfg}
}

// Handle godoc
// @Summary List automation rule bindings
// @Description Lists explicit assignments with filters combined with AND, including disabled rules. Orders by scope, canonical Rack UUID, trigger, and binding UUID before pagination.
// @Tags automation
// @Accept json
// @Produce json
// @Security JWTBearerToken
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Param trigger query string false "Automation trigger; omission includes all supported types"
// @Param scopeType query string false "Site or Rack scope"
// @Param rackId query string false "External inventory Rack ID"
// @Param ruleId query string false "UUID of the referenced rule"
// @Param pageNumber query int false "Page number" minimum(1) default(1)
// @Param pageSize query int false "Records per page" minimum(1) maximum(100) default(20)
// @Param orderBy query string false "Only SCOPE_ASC is supported" default(SCOPE_ASC)
// @Header 200 {string} X-Pagination "Page number, page size, total matching records, and ordering"
// @Success 200 {array} model.APIAutomationRuleBinding
// @Router /v2/org/{org}/nico/task/automation/rule/binding [get]
func (h GetAllAutomationRuleBindingHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("AutomationRuleBinding", "List", c)
	if span != nil {
		defer span.End()
	}

	siteID, apiErr := siteIDFromQuery(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	_, stc, apiErr := prepareFlowHandler(ctx, h.dbSession, h.scp, dbUser, org, siteID, logger)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var query model.APIAutomationRuleBindingListRequest
	var page pagination.PageRequest
	apiErr = bindAndValidateQueryRequest(c, &query, &page, "SCOPE_ASC")
	if apiErr != nil {
		return apiErr.Send(c)
	}

	request := query.ToProto(&page)
	var response flowv1.ListEventRuleBindingsResponse
	hash, apiErr := hashWorkflowRequest(logger, request)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	apiErr = common.ProxyFlowGRPC(
		ctx,
		logger,
		stc,
		flowv1.Flow_ListEventRuleBindings_FullMethodName,
		request,
		&response,
		"automation-list-bindings-"+hash,
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING,
	)
	if apiErr != nil {
		return handleAutomationProxyError(c, apiErr)
	}

	items := make([]model.APIAutomationRuleBinding, 0, len(response.GetBindings()))
	for _, value := range response.GetBindings() {
		var item model.APIAutomationRuleBinding
		apiErr = convertProtoResponse(logger, &item, value)
		if apiErr != nil {
			return apiErr.Send(c)
		}

		items = append(items, item)
	}

	return writeAutomationPage(c, page, int(response.GetTotal()), items)
}

// ~~~~~ Get All Automation Execution Handler ~~~~~ //

// GetAllAutomationExecutionHandler is the API Handler for listing automation executions.
type GetAllAutomationExecutionHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewGetAllAutomationExecutionHandler initializes and returns a new handler for listing automation executions.
func NewGetAllAutomationExecutionHandler(db *cdb.Session, scp *sc.ClientPool, cfg *config.Config) GetAllAutomationExecutionHandler {
	return GetAllAutomationExecutionHandler{dbSession: db, scp: scp, cfg: cfg}
}

// Handle godoc
// @Summary List automation executions
// @Description Returns automation execution results, captured trigger and rule metadata, and Task IDs and statuses. Filters combine with AND before pagination. allowPartial skips records that cannot be converted and reports their count in X-Skipped-Count. An empty Task list does not imply success.
// @Tags automation
// @Accept json
// @Produce json
// @Security JWTBearerToken
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Param trigger query string false "Automation trigger; omission includes all supported types"
// @Param ruleId query string false "Captured automation-rule UUID"
// @Param rackId query string false "External inventory ID of the captured source Rack"
// @Param sourceType query string false "Component or Rack; requires sourceId and live inventory resolution. Omit both source selectors to query retained history when the source is no longer resolvable."
// @Param sourceId query string false "Requires sourceType and live inventory resolution; an ID not found returns 400 even when history remains. Omit both source selectors to query retained history without source resolution. Component: unique external ID or BMC MAC across Site inventory; ambiguous IDs return 412 and rackId does not disambiguate them. Rack: external Rack ID."
// @Param allowPartial query bool false "Allow successful responses that omit records failing conversion; defaults to false"
// @Param pageNumber query int false "Page number" minimum(1) default(1)
// @Param pageSize query int false "Records per page" minimum(1) maximum(100) default(20)
// @Param orderBy query string false "Only HANDLED_AT_DESC is supported" default(HANDLED_AT_DESC)
// @Header 200 {string} X-Pagination "Page number, page size, total matching records, and ordering"
// @Success 200 {array} model.APIAutomationExecution
// @Header 200 {integer} X-Skipped-Count "Records omitted from this page; present when allowPartial=true, including zero"
// @Router /v2/org/{org}/nico/task/automation/execution [get]
func (h GetAllAutomationExecutionHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("AutomationExecution", "List", c)
	if span != nil {
		defer span.End()
	}

	siteID, apiErr := siteIDFromQuery(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	_, stc, apiErr := prepareFlowHandler(ctx, h.dbSession, h.scp, dbUser, org, siteID, logger)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var query model.APIAutomationExecutionQuery
	var page pagination.PageRequest
	apiErr = bindAndValidateQueryRequest(c, &query, &page, "HANDLED_AT_DESC")
	if apiErr != nil {
		return apiErr.Send(c)
	}

	request := query.ToProto(&page)
	hash, apiErr := hashWorkflowRequest(logger, request)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var response flowv1.ListEventHandlingsResponse
	apiErr = common.ProxyFlowGRPC(
		ctx,
		logger,
		stc,
		flowv1.Flow_ListEventHandlings_FullMethodName,
		request,
		&response,
		"automation-list-handlings-"+hash,
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING,
	)
	if apiErr != nil {
		if apiErr.Code == http.StatusNotFound && (query.RackID != nil || query.SourceID != nil) {
			apiErr.Code = http.StatusBadRequest
		}

		return handleAutomationProxyError(c, apiErr)
	}

	skipped := 0
	items := make([]model.APIAutomationExecution, 0, len(response.GetHandlings()))
	for _, value := range response.GetHandlings() {
		var item model.APIAutomationExecution
		apiErr = convertProtoResponse(logger, &item, value)
		if apiErr != nil {
			if !query.AllowPartial {
				return apiErr.Send(c)
			}

			skipped++
			continue
		}

		items = append(items, item)
	}

	if query.AllowPartial {
		c.Response().Header().Set(pagination.SkippedCountResponseHeaderName, strconv.Itoa(skipped))
	}

	return writeAutomationPage(c, page, int(response.GetTotalCount()), items)
}

// GetRackAutomationRuleHandler returns the effective rule for an external Rack ID.
type GetRackAutomationRuleHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewGetRackAutomationRuleHandler creates an effective rule reader.
func NewGetRackAutomationRuleHandler(db *cdb.Session, scp *sc.ClientPool, cfg *config.Config) GetRackAutomationRuleHandler {
	return GetRackAutomationRuleHandler{dbSession: db, scp: scp, cfg: cfg}
}

// Handle returns the selected rule for an external Rack ID, including fallback rules.
func (h GetRackAutomationRuleHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, span := common.SetupHandler("AutomationRule", "GetEffective", c)
	if span != nil {
		defer span.End()
	}

	siteID, apiErr := siteIDFromQuery(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	_, stc, apiErr := prepareFlowHandler(ctx, h.dbSession, h.scp, dbUser, org, siteID, logger)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var query model.APIRackAutomationRuleQuery
	apiErr = bindAndValidateQueryRequest(c, &query, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	rackID, err := decodedPathParam(c, "rackId")
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	err = flowvalidation.ValidateExternalID(rackID)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	request := &flowv1.GetEffectiveEventRuleRequest{
		EventType: model.AutomationTrigger(query.Trigger).ToProto(),
		Target:    &flowv1.GetEffectiveEventRuleRequest_RackExternalId{RackExternalId: rackID},
	}
	hash, apiErr := hashWorkflowRequest(logger, request)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var response flowv1.EventRule
	apiErr = common.ProxyFlowGRPC(
		ctx,
		logger,
		stc,
		flowv1.Flow_GetEffectiveEventRule_FullMethodName,
		request,
		&response,
		"automation-effective-rule-"+hash,
		temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING,
	)
	if apiErr != nil {
		return handleAutomationProxyError(c, apiErr)
	}

	var result model.APIAutomationRule
	apiErr = convertProtoResponse(logger, &result, &response)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	return c.JSON(http.StatusOK, result)
}

func automationRuleID(c echo.Context) (*flowv1.UUID, *cutil.APIError) {
	id, err := decodedPathParam(c, "ruleId")
	if err != nil {
		return nil, cutil.NewAPIError(http.StatusBadRequest, fmt.Sprintf("invalid rule ID: %v", err), nil).WithCause(err)
	}

	parsedID, err := uuid.Parse(id)
	if err != nil || parsedID == uuid.Nil {
		return nil, cutil.NewAPIError(http.StatusBadRequest, "invalid rule ID", nil)
	}

	return &flowv1.UUID{Id: id}, nil
}

// handleAutomationProxyError applies shared error handling and writes the HTTP response.
// It hides unexpected backend details for HTTP 500 and provides upgrade guidance
// for HTTP 501. Other status codes and messages are preserved. Call-specific
// translations belong in the handlers. ProxyFlowGRPC has already logged the full error.
func handleAutomationProxyError(c echo.Context, apiErr *cutil.APIError) error {
	message := apiErr.Message
	switch apiErr.Code {
	case http.StatusInternalServerError:
		message = "Failed to process automation request"
	case http.StatusNotImplemented:
		message = "Site does not support this automation operation; upgrade Site services before retrying"
	}

	return cutil.NewAPIErrorResponse(c, apiErr.Code, message, nil)
}

func writeAutomationPage(c echo.Context, page pagination.PageRequest, total int, items any) error {
	header, err := json.Marshal(pagination.NewPageResponse(*page.PageNumber, *page.PageSize, total, page.OrderByStr))
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to create pagination response", nil)
	}

	c.Response().Header().Set(pagination.ResponseHeaderName, string(header))
	return c.JSON(http.StatusOK, items)
}
