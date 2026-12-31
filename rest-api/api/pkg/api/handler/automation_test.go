// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"math"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	temporalEnums "go.temporal.io/api/enums/v1"
	tClient "go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
	"go.temporal.io/sdk/temporal"
	"google.golang.org/genproto/googleapis/rpc/errdetails"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/emptypb"

	"github.com/NVIDIA/infra-controller/rest-api/api/internal/config"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

func TestGetAllAutomationRuleHandler_Handle(t *testing.T) {
	tests := []automationHandlerTestCase{
		{name: "unsupported Site rejects rule listing", verb: http.MethodGet, query: "&name=Example&bound=false", code: http.StatusNotImplemented, method: flowv1.Flow_ListEventRules_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("unknown method ListEventRules", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this automation operation; upgrade Site services before retrying"},

		{name: "unsupported stored format is visible", verb: http.MethodGet, code: http.StatusPreconditionFailed, method: flowv1.Flow_ListEventRules_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("unsupported event action version 3; use a compatible Flow version", swe.ErrTypeNICoFailedPrecondition, nil), wantMessage: "unsupported event action version 3; use a compatible Flow version (type: NICoFailedPrecondition, retryable: false)"},

		{name: "malformed query precedes user preparation", verb: http.MethodGet, query: "&bound=%zz", noUser: true, code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{
			name: "catalog bound false", verb: http.MethodGet, query: "&bound=false&pageNumber=2&pageSize=1&name=Example", code: 200,
			method: flowv1.Flow_ListEventRules_FullMethodName, hashPrefix: "automation-query-rules-",
			reply:   &flowv1.ListEventRulesResponse{Rules: []*flowv1.EventRule{automationHandlerTestPolicy()}, Total: 3},
			request: &flowv1.ListEventRulesRequest{}, list: true,
			wantPage: &pagination.PageResponse{PageNumber: 2, PageSize: 1, Total: 3, OrderBy: proto.String("ID_ASC")},
		},
		{name: "invalid name rejected before Flow", verb: http.MethodGet, query: "&name=Example%20", code: 400},
		{name: "NUL name rejected before Flow", verb: http.MethodGet, query: "&name=A%00B", code: http.StatusBadRequest},
		{name: "invalid UTF-8 name rejected before Flow", verb: http.MethodGet, query: "&name=A%FFB", code: http.StatusBadRequest},
		{name: "unsupported sort", verb: http.MethodGet, query: "&orderBy=NAME_DESC", code: 400, list: true},
		{name: "missing user precedes filter binding", verb: http.MethodGet, query: "&bound=invalid", noUser: true, code: http.StatusInternalServerError, wantMessage: "Failed to retrieve current user"},
		{name: "provider authorization precedes filter binding", verb: http.MethodGet, query: "&bound=invalid", noRole: true, code: http.StatusForbidden, wantMessage: "User does not have Provider Admin role with org"},
		{name: "Site ownership precedes pagination validation", verb: http.MethodGet, query: "&pageSize=0", foreignSite: true, code: http.StatusForbidden, wantMessage: "Site specified in request doesn't belong to current org's Provider"},
		{name: "invalid rule response is private", verb: http.MethodGet, code: http.StatusInternalServerError, method: flowv1.Flow_ListEventRules_FullMethodName, reply: &flowv1.ListEventRulesResponse{Rules: []*flowv1.EventRule{{}}, Total: 1}, wantMessage: "Failed to render API response"},
		{name: "storage failure is private", verb: http.MethodGet, code: 500, method: flowv1.Flow_ListEventRules_FullMethodName, list: true, proxyErr: temporal.NewApplicationError("SQLSTATE 42P01: relation event_rules does not exist", "StorageFailure"), wantMessage: "Failed to process automation request"},
		{name: "rule ID belongs in the resource path", verb: http.MethodGet, query: "&ruleId=POLICY", code: 400},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewGetAllAutomationRuleHandler(db, pool, cfg).Handle
	})
}

func TestCreateAutomationRuleHandler_Handle(t *testing.T) {
	unicodePolicy := automationHandlerTestPolicy()
	unicodePolicy.Name = "A�B"
	rackPolicy := automationHandlerTestPolicy()
	rackPolicy.Actions[0].Condition = &flowv1.EventRuleActionCondition{ResourceKinds: []flowv1.EventResourceType{flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK}}
	disabledPolicy := automationHandlerTestPolicy()
	disabledPolicy.Enabled = false
	description := strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes)
	descriptionPolicy := automationHandlerTestPolicy()
	descriptionPolicy.Description = description
	pinnedPolicy := automationHandlerTestPolicy()
	operationRuleID := "63f1c140-81c9-4711-8c3a-1664aaed2cd9"
	pinnedPolicy.Actions = []*flowv1.EventRuleAction{{Name: "shutdown", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
		TargetStrategy:   flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_SOURCE,
		ConflictStrategy: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
		Operation:        &flowv1.TaskOperation{RuleId: &flowv1.UUID{Id: operationRuleID}, Operation: &flowv1.TaskOperation_PowerControl{PowerControl: &flowv1.PowerControlTaskOperation{Operation: flowv1.PowerControlOperation_POWER_CONTROL_OPERATION_FORCE_POWER_OFF}}},
	}}}}
	tests := []automationHandlerTestCase{
		{name: "malformed body precedes user preparation", verb: http.MethodPost, body: `{`, noUser: true, code: http.StatusBadRequest},
		{name: "malformed UTF-8 name rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"A` + "\xff" + `B","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest, wantMessage: "request body must contain valid UTF-8"},
		{name: "unpaired surrogate name rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"A\uD800B","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest, wantMessage: "request body contains an unpaired Unicode surrogate"},
		{name: "valid replacement character preserved", verb: http.MethodPost, body: `{"siteId":"SITE","name":"A�B","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusCreated, method: flowv1.Flow_CreateEventRule_FullMethodName, reply: unicodePolicy, request: &flowv1.CreateEventRuleRequest{}, wantEnabled: true, wantName: "A�B"},
		{name: "malformed UTF-8 firmware target rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"upgrade","submitTask":{"targetStrategy":"Source","onConflict":"Queue","operation":{"firmwareControl":{"operation":"Upgrade","targetVersion":"A` + "\xff" + `B"}}}}]}`, code: http.StatusBadRequest, wantMessage: "request body must contain valid UTF-8"},
		{name: "NUL rule description rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","description":"A\u0000B","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "NUL action text rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{"reason":"A\u0000B"}}]}`, code: http.StatusBadRequest},

		{name: "Rack-only rule", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"record","condition":{"resourceKinds":["Rack"]},"noAction":{}}]}`, code: http.StatusCreated, method: flowv1.Flow_CreateEventRule_FullMethodName, request: &flowv1.CreateEventRuleRequest{}, reply: rackPolicy, wantEnabled: true, wantResourceKinds: []flowv1.EventResourceType{flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK}},
		{name: "contradictory source condition rejected before workflow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"record","condition":{"resourceKinds":["Rack"],"componentTypes":["Compute"]},"noAction":{}}]}`, code: http.StatusBadRequest},

		{name: "malformed Site query rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, query: "?siteId=%zz", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{name: "response fallback rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"shutdown","submitTask":{"targetStrategy":"Unknown","onConflict":"Queue","operation":{"powerControl":{"operation":"ForcePowerOff"}}}}]}`, code: http.StatusBadRequest},
		{name: "site in query with body", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, query: "?siteId=SITE", code: http.StatusBadRequest},
		{name: "firmware start before protobuf minimum", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"upgrade","submitTask":{"targetStrategy":"Rack","onConflict":"Queue","operation":{"firmwareControl":{"operation":"Upgrade","startTime":"0000-01-01T00:00:00Z","endTime":"2027-01-01T00:00:00Z"}}}}]}`, code: http.StatusBadRequest},
		{name: "firmware end after protobuf maximum in UTC", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"upgrade","submitTask":{"targetStrategy":"Rack","onConflict":"Queue","operation":{"firmwareControl":{"operation":"Upgrade","startTime":"2027-01-01T00:00:00Z","endTime":"9999-12-31T23:59:59-01:00"}}}}]}`, code: http.StatusBadRequest},
		{name: "partial firmware window rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"upgrade","submitTask":{"targetStrategy":"Rack","onConflict":"Queue","operation":{"firmwareControl":{"operation":"Upgrade","startTime":"2027-01-01T00:00:00Z"}}}}]}`, code: http.StatusBadRequest},
		{name: "existing name returns conflict without identity", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: 409, method: flowv1.Flow_CreateEventRule_FullMethodName, request: &flowv1.CreateEventRuleRequest{}, wantEnabled: true, proxyErr: temporal.NewNonRetryableApplicationError("name already exists: "+automationHandlerTestRuleID, swe.ErrTypeNICoAlreadyExists, nil, &errdetails.ResourceInfo{ResourceType: "event_rule", ResourceName: automationHandlerTestRuleID}), wantMessage: "Automation rule name already exists"},
		{name: "name conflict without backend details", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: 409, method: flowv1.Flow_CreateEventRule_FullMethodName, request: &flowv1.CreateEventRuleRequest{}, wantEnabled: true, proxyErr: temporal.NewNonRetryableApplicationError("name already exists", swe.ErrTypeNICoAlreadyExists, nil), wantMessage: "Automation rule name already exists"},
		{name: "unsupported Site rejects creation", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusNotImplemented, method: flowv1.Flow_CreateEventRule_FullMethodName, request: &flowv1.CreateEventRuleRequest{}, wantEnabled: true, proxyErr: temporal.NewNonRetryableApplicationError("unknown method CreateEventRule", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this automation operation; upgrade Site services before retrying"},
		{name: "enabled by default", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: 201, method: flowv1.Flow_CreateEventRule_FullMethodName, reply: automationHandlerTestPolicy(), request: &flowv1.CreateEventRuleRequest{}, wantEnabled: true},
		{name: "description at creation limit", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","description":"` + description + `","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: 201, method: flowv1.Flow_CreateEventRule_FullMethodName, reply: descriptionPolicy, request: &flowv1.CreateEventRuleRequest{}, wantEnabled: true, wantDescription: description},
		{name: "oversized description rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","description":"` + description + `a","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "explicitly enabled", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","enabled":true,"actions":[{"name":"record","noAction":{}}]}`, code: 201, method: flowv1.Flow_CreateEventRule_FullMethodName, reply: automationHandlerTestPolicy(), request: &flowv1.CreateEventRuleRequest{}, wantEnabled: true},
		{name: "explicitly disabled", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","enabled":false,"actions":[{"name":"record","noAction":{}}]}`, code: 201, method: flowv1.Flow_CreateEventRule_FullMethodName, reply: disabledPolicy, request: &flowv1.CreateEventRuleRequest{}, wantEnabled: false},
		{name: "null enabled rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","enabled":null,"actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest, wantMessage: "enabled cannot be null"},
		{name: "non-Boolean enabled rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","enabled":"false","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "padded rule name rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Policy ","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "NUL rule name rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"A\u0000B","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "padded rule description rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Policy","description":"Record leakage ","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "padded no-action reason rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Policy","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{"reason":"record "}}]}`, code: http.StatusBadRequest},
		{name: "padded task description rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Policy","trigger":"HardwareLeak","actions":[{"name":"shutdown","submitTask":{"targetStrategy":"Source","onConflict":"Queue","description":"Power off ","operation":{"powerControl":{"operation":"ForcePowerOff"}}}}]}`, code: http.StatusBadRequest},
		{name: "padded alert message rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Policy","trigger":"HardwareLeak","actions":[{"name":"notify","sendAlert":{"severity":"Warning","message":"Leak detected "}}]}`, code: http.StatusBadRequest},
		{name: "empty condition elements rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"record","condition":{"severities":[""],"componentTypes":[""]},"noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "Site ownership precedes body validation", verb: http.MethodPost, foreignSite: true, body: `{"siteId":"SITE","name":" ","trigger":"HardwareLeak","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusForbidden, wantMessage: "Site specified in request doesn't belong to current org's Provider"},
		{name: "create with operation rule", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","trigger":"HardwareLeak","actions":[{"name":"shutdown","submitTask":{"targetStrategy":"Source","onConflict":"Queue","operation":{"ruleId":"63f1c140-81c9-4711-8c3a-1664aaed2cd9","powerControl":{"operation":"ForcePowerOff"}}}}]}`, code: 201, method: flowv1.Flow_CreateEventRule_FullMethodName, reply: pinnedPolicy, request: &flowv1.CreateEventRuleRequest{}, wantEnabled: true, operationRuleID: operationRuleID},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewCreateAutomationRuleHandler(db, pool, cfg).Handle
	})
}

func TestGetAutomationRuleHandler_Handle(t *testing.T) {
	unknownPolicy := automationHandlerTestPolicy()
	unknownPolicy.Actions = []*flowv1.EventRuleAction{{Name: "shutdown", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
		TargetStrategy: 999, ConflictStrategy: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
		Operation: &flowv1.TaskOperation{Operation: &flowv1.TaskOperation_PowerControl{PowerControl: &flowv1.PowerControlTaskOperation{Operation: flowv1.PowerControlOperation_POWER_CONTROL_OPERATION_FORCE_POWER_OFF}}},
	}}}}
	tests := []automationHandlerTestCase{
		{name: "authorization precedes query validation", verb: http.MethodGet, noRole: true, query: "&bound=true", code: http.StatusForbidden},
		{name: "invalid rule response is private", verb: http.MethodGet, code: http.StatusInternalServerError, method: flowv1.Flow_GetEventRule_FullMethodName, reply: &flowv1.EventRule{}, wantMessage: "Failed to render API response"},
		{name: "unknown target returns readable rule", verb: http.MethodGet, code: http.StatusOK, method: flowv1.Flow_GetEventRule_FullMethodName, reply: unknownPolicy, wantTarget: "Unknown"},
		{name: "escaped rule UUID", escapedPath: "%3550e8400-e29b-41d4-a716-446655440000", wantRawPath: true, verb: http.MethodGet, code: 200, method: flowv1.Flow_GetEventRule_FullMethodName, reply: automationHandlerTestPolicy(), request: &flowv1.GetEventRuleRequest{}},
		{name: "zero rule ID rejected before Flow", verb: http.MethodGet, pathRuleID: uuid.Nil.String(), code: 400},
		{name: "get definition", verb: http.MethodGet, code: 200, method: flowv1.Flow_GetEventRule_FullMethodName, reply: automationHandlerTestPolicy()},
		{name: "irrelevant filter", verb: http.MethodGet, query: "&bound=true", code: 400},
		{name: "proxy timeout", verb: http.MethodGet, code: 504, method: flowv1.Flow_GetEventRule_FullMethodName, timeout: true},
		{name: "single resource does not accept pagination", verb: http.MethodGet, query: "&pageSize=1", code: 400},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewGetAutomationRuleHandler(db, pool, cfg).Handle
	})
}

func TestUpdateAutomationRuleHandler_Handle(t *testing.T) {
	disabledPolicy := automationHandlerTestPolicy()
	disabledPolicy.Enabled = false
	tests := []automationHandlerTestCase{
		{name: "missing user precedes body validation", verb: http.MethodPatch, noUser: true, body: `{"siteId":"SITE","properties":{"description":"Updated"},"enabled":false}`, code: http.StatusInternalServerError, wantMessage: "Failed to retrieve current user"},
		{name: "change description", verb: http.MethodPatch, body: `{"siteId":"SITE","properties":{"description":"Updated"}}`, code: 200, method: flowv1.Flow_UpdateEventRule_FullMethodName, request: &flowv1.UpdateEventRuleRequest{}, reply: automationHandlerTestPolicy(), wantDescription: "Updated", uuidPrefix: "automation-update-rule-"},
		{name: "clear description", verb: http.MethodPatch, body: `{"siteId":"SITE","properties":{"description":""}}`, code: 200, method: flowv1.Flow_UpdateEventRule_FullMethodName, request: &flowv1.UpdateEventRuleRequest{}, reply: automationHandlerTestPolicy()},
		{name: "properties and enabled rejected before dispatch", verb: http.MethodPatch, body: `{"siteId":"SITE","properties":{"description":"Updated"},"enabled":false}`, code: 400},
		{name: "empty properties rejected before dispatch", verb: http.MethodPatch, body: `{"siteId":"SITE","properties":{}}`, code: http.StatusBadRequest},
		{name: "unknown nested property rejected before dispatch", verb: http.MethodPatch, body: `{"siteId":"SITE","properties":{"description":"Updated","name":"changed"}}`, code: http.StatusBadRequest},
		{name: "internal event field rejected", verb: http.MethodPatch, body: `{"siteId":"SITE","eventType":"hardware.leak.detected"}`, code: 400},

		{name: "unsupported Site returns 501", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":true}`, code: http.StatusNotImplemented, method: flowv1.Flow_EnableEventRule_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("unknown method EnableEventRule", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this automation operation; upgrade Site services before retrying"},

		{name: "malformed Site query rejected before Flow", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":true}`, query: "?siteId=%zz", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{name: "zero rule ID rejected before Flow", verb: http.MethodPatch, pathRuleID: uuid.Nil.String(), body: `{"siteId":"SITE","enabled":true}`, code: 400},
		{name: "enable definition", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":true}`, code: 200, method: flowv1.Flow_EnableEventRule_FullMethodName, reply: automationHandlerTestPolicy(), request: &flowv1.EnableEventRuleRequest{}, wantEnabled: true, uuidPrefix: "automation-update-rule-", repeat: true},
		{name: "disable definition", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":false}`, code: 200, method: flowv1.Flow_DisableEventRule_FullMethodName, reply: disabledPolicy, request: &flowv1.DisableEventRuleRequest{}, uuidPrefix: "automation-update-rule-"},
		{name: "strict patch", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":true,"name":"changed"}`, code: 400},
		{name: "missing desired state", verb: http.MethodPatch, body: `{"siteId":"SITE"}`, code: 400},
		{name: "site in query with body", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":true}`, query: "?siteId=SITE", code: 400},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewUpdateAutomationRuleHandler(db, pool, cfg).Handle
	})
}

func TestDeleteAutomationRuleHandler_Handle(t *testing.T) {
	tests := []automationHandlerTestCase{
		{name: "authorization precedes path validation", verb: http.MethodDelete, noRole: true, pathRuleID: uuid.Nil.String(), code: http.StatusForbidden},
		{name: "zero rule ID rejected before Flow", verb: http.MethodDelete, pathRuleID: uuid.Nil.String(), code: 400},
		{name: "delete unbound", verb: http.MethodDelete, code: 204, method: flowv1.Flow_DeleteEventRule_FullMethodName, reply: &emptypb.Empty{}, request: &flowv1.DeleteEventRuleRequest{}},
		{name: "bound rule is a conflict", verb: http.MethodDelete, code: 409, method: flowv1.Flow_DeleteEventRule_FullMethodName, request: &flowv1.DeleteEventRuleRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("policy still has bindings", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "unsupported Site rejects deletion without fallback", verb: http.MethodDelete, code: http.StatusNotImplemented, method: flowv1.Flow_DeleteEventRule_FullMethodName, request: &flowv1.DeleteEventRuleRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("unknown method DeleteEventRule", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this automation operation; upgrade Site services before retrying"},
		{name: "irrelevant filter", verb: http.MethodDelete, query: "&bound=true", code: 400},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewDeleteAutomationRuleHandler(db, pool, cfg).Handle
	})
}

func testCreateSiteAutomationRuleBindingHandler_Handle(t *testing.T) {
	tests := []automationHandlerTestCase{
		{name: "authorization precedes binding validation", verb: http.MethodPost, noRole: true, body: `{"siteId":"SITE","scopeType":"Site","trigger":"invalid","ruleId":"POLICY"}`, code: http.StatusForbidden},
		{name: "unsupported Site returns 501", verb: http.MethodPost, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: http.StatusNotImplemented, method: flowv1.Flow_CreateEventRuleBinding_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("Site does not support this operation", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this automation operation; upgrade Site services before retrying"},

		{name: "malformed Site query rejected before Flow", verb: http.MethodPost, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, query: "?siteId=%zz", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{name: "site in query with body", verb: http.MethodPost, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, query: "?siteId=SITE", code: http.StatusBadRequest},

		{name: "zero rule ID rejected before Flow", verb: http.MethodPost, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"00000000-0000-0000-0000-000000000000"}`, code: 400},
		{name: "reject Rack selector in Site body", verb: http.MethodPost, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","rackId":"rack-17"}`, code: 400},
		{name: "create Site", verb: http.MethodPost, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: 201, method: flowv1.Flow_CreateEventRuleBinding_FullMethodName, reply: automationHandlerTestBinding(""), request: &flowv1.CreateEventRuleBindingRequest{}, uuidPrefix: "automation-create-binding-"},
		{name: "occupied scope rejects creation", verb: http.MethodPost, rackID: "", body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: 409, method: flowv1.Flow_CreateEventRuleBinding_FullMethodName, request: &flowv1.CreateEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding revision does not match", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "reject revision 7", verb: http.MethodPost, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusBadRequest},
		{name: "reject revision null", verb: http.MethodPost, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":null}`, code: http.StatusBadRequest},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewCreateAutomationRuleBindingHandler(db, pool, cfg).Handle
	})
}

func testCreateRackAutomationRuleBindingHandler_Handle(t *testing.T) {
	tests := []automationHandlerTestCase{
		{name: "unsupported Site returns 501", verb: http.MethodPost, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: http.StatusNotImplemented, method: flowv1.Flow_CreateEventRuleBinding_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("Site does not support this operation", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this automation operation; upgrade Site services before retrying"},

		{name: "NUL path rejected before Flow", escapedPath: "rack-%0017", verb: http.MethodPost, rackID: "rack-\x0017", body: `{"scopeType":"Rack","rackId":"rack-\x0017","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: http.StatusBadRequest},
		{name: "invalid UTF-8 path rejected before Flow", escapedPath: "rack-%FF17", verb: http.MethodPost, rackID: "rack-\xff17", body: `{"scopeType":"Rack","rackId":"rack-\xff17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: http.StatusBadRequest},

		{name: "malformed Site query rejected before Flow", verb: http.MethodPost, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, query: "?siteId=%zz", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{name: "site in query with body", verb: http.MethodPost, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, query: "?siteId=SITE", code: http.StatusBadRequest},
		{name: "escaped Rack ID", escapedPath: "rack-%31", wantRawPath: true, verb: http.MethodPost, rackID: "rack-1", body: `{"scopeType":"Rack","rackId":"rack-1","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: 201, method: flowv1.Flow_CreateEventRuleBinding_FullMethodName, reply: automationHandlerTestBinding("rack-1"), request: &flowv1.CreateEventRuleBindingRequest{}},

		{name: "zero rule ID rejected before Flow", verb: http.MethodPost, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"00000000-0000-0000-0000-000000000000"}`, code: 400},
		{name: "Site scope rejects Rack selector", verb: http.MethodPost, rackID: "rack-17", body: `{"scopeType":"Site","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","rackId":"rack-17"}`, code: 400},
		{name: "create Rack", verb: http.MethodPost, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: 201, method: flowv1.Flow_CreateEventRuleBinding_FullMethodName, uuidPrefix: "automation-create-binding-", reply: automationHandlerTestBinding("rack-17"), request: &flowv1.CreateEventRuleBindingRequest{}},
		{name: "occupied scope rejects creation", verb: http.MethodPost, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: 409, method: flowv1.Flow_CreateEventRuleBinding_FullMethodName, request: &flowv1.CreateEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding revision does not match", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "missing Rack identifier", verb: http.MethodPost, body: `{"scopeType":"Rack","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: 400},
		{name: "reject revision 7", verb: http.MethodPost, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusBadRequest},
		{name: "reject revision null", verb: http.MethodPost, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":null}`, code: http.StatusBadRequest},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewCreateAutomationRuleBindingHandler(db, pool, cfg).Handle
	})
}

func testUpdateSiteAutomationRuleBindingHandler_Handle(t *testing.T) {
	tests := []automationHandlerTestCase{
		{name: "authorization precedes binding validation", verb: http.MethodPatch, noRole: true, body: `{"siteId":"SITE","scopeType":"Site","trigger":"invalid","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusForbidden},
		{name: "unsupported Site returns 501", verb: http.MethodPatch, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusNotImplemented, method: flowv1.Flow_ReplaceEventRuleBinding_FullMethodName, expectedRevision: proto.Int64(7), proxyErr: temporal.NewNonRetryableApplicationError("Site does not support this operation", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this automation operation; upgrade Site services before retrying"},

		{name: "malformed Site query rejected before Flow", verb: http.MethodPatch, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, query: "?siteId=%zz", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{name: "site in query with body", verb: http.MethodPatch, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, query: "?siteId=SITE", code: http.StatusBadRequest},
		{name: "zero revision rejected before Flow", verb: http.MethodPatch, rackID: "", body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"0"}`, code: 400},
		{name: "numeric revision rejected before Flow", verb: http.MethodPatch, rackID: "", body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":7}`, code: 400},

		{name: "zero rule ID rejected before Flow", verb: http.MethodPatch, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"00000000-0000-0000-0000-000000000000","expectedRevision":"7"}`, code: 400},
		{name: "reject Rack selector in Site body", verb: http.MethodPatch, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","rackId":"rack-17","expectedRevision":"7"}`, code: 400},
		{name: "assign Site", verb: http.MethodPatch, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: 200, method: flowv1.Flow_ReplaceEventRuleBinding_FullMethodName, reply: automationHandlerTestBinding(""), request: &flowv1.ReplaceEventRuleBindingRequest{}, uuidPrefix: "automation-update-binding-", repeat: true, expectedRevision: proto.Int64(7)},
		{name: "missing revision", verb: http.MethodPatch, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: http.StatusBadRequest},
		{name: "null revision", verb: http.MethodPatch, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":null}`, code: http.StatusBadRequest},
		{name: "stale or absent binding", verb: http.MethodPatch, body: `{"scopeType":"Site","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusConflict, method: flowv1.Flow_ReplaceEventRuleBinding_FullMethodName, request: &flowv1.ReplaceEventRuleBindingRequest{}, expectedRevision: proto.Int64(7), proxyErr: temporal.NewNonRetryableApplicationError("event rule binding revision does not match", swe.ErrTypeNICoAlreadyExists, nil)},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewUpdateAutomationRuleBindingHandler(db, pool, cfg).Handle
	})
}

func testUpdateRackAutomationRuleBindingHandler_Handle(t *testing.T) {
	tests := []automationHandlerTestCase{
		{name: "unsupported Site returns 501", verb: http.MethodPatch, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusNotImplemented, method: flowv1.Flow_ReplaceEventRuleBinding_FullMethodName, expectedRevision: proto.Int64(7), proxyErr: temporal.NewNonRetryableApplicationError("Site does not support this operation", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this automation operation; upgrade Site services before retrying"},

		{name: "NUL path rejected before Flow", escapedPath: "rack-%0017", verb: http.MethodPatch, rackID: "rack-\x0017", body: `{"scopeType":"Rack","rackId":"rack-\x0017","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusBadRequest},
		{name: "invalid UTF-8 path rejected before Flow", escapedPath: "rack-%FF17", verb: http.MethodPatch, rackID: "rack-\xff17", body: `{"scopeType":"Rack","rackId":"rack-\xff17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusBadRequest},

		{name: "malformed Site query rejected before Flow", verb: http.MethodPatch, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, query: "?siteId=%zz", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{name: "site in query with body", verb: http.MethodPatch, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, query: "?siteId=SITE", code: http.StatusBadRequest},
		{name: "zero revision rejected before Flow", verb: http.MethodPatch, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"0"}`, code: 400},
		{name: "numeric revision rejected before Flow", verb: http.MethodPatch, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":7}`, code: 400},

		{name: "zero rule ID rejected before Flow", verb: http.MethodPatch, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"00000000-0000-0000-0000-000000000000","expectedRevision":"7"}`, code: 400},
		{name: "Site scope rejects Rack selector", verb: http.MethodPatch, rackID: "rack-17", body: `{"scopeType":"Site","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","rackId":"rack-17","expectedRevision":"7"}`, code: 400},
		{name: "assign Rack", verb: http.MethodPatch, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: 200, method: flowv1.Flow_ReplaceEventRuleBinding_FullMethodName, uuidPrefix: "automation-update-binding-", reply: automationHandlerTestBinding("rack-17"), request: &flowv1.ReplaceEventRuleBindingRequest{}, repeat: true, expectedRevision: proto.Int64(7)},
		{name: "missing Rack identifier", verb: http.MethodPatch, body: `{"scopeType":"Rack","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: 400},
		{name: "missing revision", verb: http.MethodPatch, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: http.StatusBadRequest},
		{name: "null revision", verb: http.MethodPatch, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":null}`, code: http.StatusBadRequest},
		{name: "stale or absent binding", verb: http.MethodPatch, rackID: "rack-17", body: `{"scopeType":"Rack","rackId":"rack-17","siteId":"SITE","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusConflict, method: flowv1.Flow_ReplaceEventRuleBinding_FullMethodName, request: &flowv1.ReplaceEventRuleBindingRequest{}, expectedRevision: proto.Int64(7), proxyErr: temporal.NewNonRetryableApplicationError("event rule binding revision does not match", swe.ErrTypeNICoAlreadyExists, nil)},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewUpdateAutomationRuleBindingHandler(db, pool, cfg).Handle
	})
}

func testDeleteSiteAutomationRuleBindingHandler_Handle(t *testing.T) {
	tests := []automationHandlerTestCase{
		{name: "authorization precedes revision validation", verb: http.MethodDelete, noRole: true, body: `{"siteId":"SITE","scopeType":"Site","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"0"}`, code: http.StatusForbidden},
		{name: "missing revision", verb: http.MethodDelete, body: `{"siteId":"SITE","scopeType":"Site","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: 400},
		{name: "stale revision", verb: http.MethodDelete, body: `{"siteId":"SITE","scopeType":"Site","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: 409, method: flowv1.Flow_DeleteEventRuleBinding_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding revision does not match", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "zero expected rule rejected before Flow", verb: http.MethodDelete, body: `{"siteId":"SITE","scopeType":"Site","trigger":"HardwareLeak","ruleId":"00000000-0000-0000-0000-000000000000","expectedRevision":"7"}`, code: 400},
		{name: "remove binding", verb: http.MethodDelete, body: `{"siteId":"SITE","scopeType":"Site","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: 204, method: flowv1.Flow_DeleteEventRuleBinding_FullMethodName, reply: &emptypb.Empty{}, request: &flowv1.DeleteEventRuleBindingRequest{}, uuidPrefix: "automation-delete-binding-", repeat: true},
		{name: "missing expected rule", verb: http.MethodDelete, body: `{"siteId":"SITE","scopeType":"Site","trigger":"HardwareLeak","expectedRevision":"7"}`, code: http.StatusBadRequest},
		{name: "invalid expected rule", verb: http.MethodDelete, body: `{"siteId":"SITE","scopeType":"Site","trigger":"HardwareLeak","ruleId":"invalid","expectedRevision":"7"}`, code: http.StatusBadRequest},
		{name: "binding rule changed", verb: http.MethodDelete, body: `{"siteId":"SITE","scopeType":"Site","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusConflict, method: flowv1.Flow_DeleteEventRuleBinding_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding references a different policy", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "binding absent", verb: http.MethodDelete, body: `{"siteId":"SITE","scopeType":"Site","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusNotFound, method: flowv1.Flow_DeleteEventRuleBinding_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding not found", swe.ErrTypeNICoObjectNotFound, nil)},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewDeleteAutomationRuleBindingHandler(db, pool, cfg).Handle
	})
}

func testDeleteRackAutomationRuleBindingHandler_Handle(t *testing.T) {
	tests := []automationHandlerTestCase{
		{name: "NUL path rejected before Flow", escapedPath: "rack-%0017", verb: http.MethodDelete, rackID: "rack-\x0017", body: `{"siteId":"SITE","scopeType":"Rack","rackId":"rack-\u000017","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusBadRequest},
		{name: "invalid UTF-8 path rejected before Flow", escapedPath: "rack-%FF17", verb: http.MethodDelete, rackID: "rack-\xff17", body: "\xff" + `{"siteId":"SITE","scopeType":"Rack","rackId":"rack-17","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusBadRequest},

		{name: "escaped Rack ID", escapedPath: "rack-%31", wantRawPath: true, verb: http.MethodDelete, rackID: "rack-1", body: `{"siteId":"SITE","scopeType":"Rack","rackId":"rack-1","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: 204, method: flowv1.Flow_DeleteEventRuleBinding_FullMethodName, reply: &emptypb.Empty{}, request: &flowv1.DeleteEventRuleBindingRequest{}},
		{name: "missing revision", verb: http.MethodDelete, rackID: "rack-17", body: `{"siteId":"SITE","scopeType":"Rack","rackId":"rack-17","trigger":"HardwareLeak","ruleId":"POLICY"}`, code: 400},
		{name: "stale revision", verb: http.MethodDelete, rackID: "rack-17", body: `{"siteId":"SITE","scopeType":"Rack","rackId":"rack-17","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: 409, method: flowv1.Flow_DeleteEventRuleBinding_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding revision does not match", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "zero expected rule rejected before Flow", verb: http.MethodDelete, rackID: "rack-17", body: `{"siteId":"SITE","scopeType":"Rack","rackId":"rack-17","trigger":"HardwareLeak","ruleId":"00000000-0000-0000-0000-000000000000","expectedRevision":"7"}`, code: 400},
		{name: "remove Rack binding", verb: http.MethodDelete, rackID: "rack-17", body: `{"siteId":"SITE","scopeType":"Rack","rackId":"rack-17","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: 204, method: flowv1.Flow_DeleteEventRuleBinding_FullMethodName, reply: &emptypb.Empty{}, request: &flowv1.DeleteEventRuleBindingRequest{}, uuidPrefix: "automation-delete-binding-", repeat: true},
		{name: "missing Rack identifier", verb: http.MethodDelete, body: `{"siteId":"SITE","scopeType":"Rack","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: 400},
		{name: "missing expected rule", verb: http.MethodDelete, rackID: "rack-17", body: `{"siteId":"SITE","scopeType":"Rack","rackId":"rack-17","trigger":"HardwareLeak","expectedRevision":"7"}`, code: http.StatusBadRequest},
		{name: "invalid expected rule", verb: http.MethodDelete, rackID: "rack-17", body: `{"siteId":"SITE","scopeType":"Rack","rackId":"rack-17","trigger":"HardwareLeak","ruleId":"invalid","expectedRevision":"7"}`, code: http.StatusBadRequest},
		{name: "binding rule changed", verb: http.MethodDelete, rackID: "rack-17", body: `{"siteId":"SITE","scopeType":"Rack","rackId":"rack-17","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusConflict, method: flowv1.Flow_DeleteEventRuleBinding_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding references a different policy", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "binding absent", verb: http.MethodDelete, rackID: "rack-17", body: `{"siteId":"SITE","scopeType":"Rack","rackId":"rack-17","trigger":"HardwareLeak","ruleId":"POLICY","expectedRevision":"7"}`, code: http.StatusNotFound, method: flowv1.Flow_DeleteEventRuleBinding_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding not found", swe.ErrTypeNICoObjectNotFound, nil)},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewDeleteAutomationRuleBindingHandler(db, pool, cfg).Handle
	})
}

func TestGetAllAutomationRuleBindingHandler_Handle(t *testing.T) {
	tests := []automationHandlerTestCase{
		{name: "Site ownership precedes pagination validation", verb: http.MethodGet, foreignSite: true, query: "&pageSize=0", code: http.StatusForbidden},
		{name: "invalid binding response is private", verb: http.MethodGet, code: http.StatusInternalServerError, method: flowv1.Flow_ListEventRuleBindings_FullMethodName, reply: &flowv1.ListEventRuleBindingsResponse{Bindings: []*flowv1.EventRuleBinding{{}}, Total: 1}, wantMessage: "Failed to render API response"},
		{name: "unsupported Site returns 501", verb: http.MethodGet, body: ``, code: http.StatusNotImplemented, method: flowv1.Flow_ListEventRuleBindings_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("Site does not support this operation", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this automation operation; upgrade Site services before retrying"},

		{name: "NUL Rack filter rejected before Flow", verb: http.MethodGet, query: "&rackId=rack-%0017", code: http.StatusBadRequest},
		{name: "invalid UTF-8 Rack filter rejected before Flow", verb: http.MethodGet, query: "&rackId=rack-%FF17", code: http.StatusBadRequest},

		{name: "where used", verb: http.MethodGet, query: "&ruleId=POLICY", code: 200, method: flowv1.Flow_ListEventRuleBindings_FullMethodName, hashPrefix: "automation-list-bindings-", reply: &flowv1.ListEventRuleBindingsResponse{Bindings: []*flowv1.EventRuleBinding{automationHandlerTestBinding("")}, Total: 1}, request: &flowv1.ListEventRuleBindingsRequest{}, list: true},
		{name: "all bindings", verb: http.MethodGet, code: 200, method: flowv1.Flow_ListEventRuleBindings_FullMethodName, hashPrefix: "automation-list-bindings-", reply: &flowv1.ListEventRuleBindingsResponse{}, request: &flowv1.ListEventRuleBindingsRequest{}, list: true},
		{name: "zero rule UUID", verb: http.MethodGet, query: "&ruleId=00000000-0000-0000-0000-000000000000", code: 400},
		{name: "Rack filters", verb: http.MethodGet, query: "&trigger=HardwareLeak&scopeType=Rack&rackId=rack-17", code: 200, method: flowv1.Flow_ListEventRuleBindings_FullMethodName, hashPrefix: "automation-list-bindings-", reply: &flowv1.ListEventRuleBindingsResponse{}, request: &flowv1.ListEventRuleBindingsRequest{}, list: true},
		{name: "incompatible selectors", verb: http.MethodGet, query: "&scopeType=Site&rackId=rack-17", code: 400},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewGetAllAutomationRuleBindingHandler(db, pool, cfg).Handle
	})
}

func TestGetAllAutomationExecutionHandler_Handle(t *testing.T) {
	handling := &flowv1.EventHandling{
		Id:             &flowv1.UUID{Id: automationHandlerTestHandlingID},
		EventType:      "hardware.leak.detected",
		ResourceId:     "component-17",
		ResourceType:   flowv1.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT,
		SourceName:     "collector",
		SourceKey:      "observation-1",
		PayloadJson:    proto.String(`{"alerts":[{"id":"alert-1"}]}`),
		AppliedPolicy:  &flowv1.EventRulePolicy{Actions: []*flowv1.EventRuleAction{automationHandlerTestPolicy().GetActions()[0]}},
		HandlingStatus: flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_FAILED,
	}
	invalidPayload := proto.Clone(handling).(*flowv1.EventHandling)
	invalidPayload.PayloadJson = proto.String(`{"alerts":`)

	tests := []automationHandlerTestCase{
		{name: "authorization precedes source validation", verb: http.MethodGet, noRole: true, query: "&sourceType=Rack&allowPartial=invalid", code: http.StatusForbidden},
		{name: "invalid execution response is private", verb: http.MethodGet, code: http.StatusInternalServerError, method: flowv1.Flow_ListEventHandlings_FullMethodName, reply: &flowv1.ListEventHandlingsResponse{Handlings: []*flowv1.EventHandling{handling, {}, handling}, TotalCount: 3}, wantMessage: "Failed to render API response"},
		{name: "explicit strict mode rejects unreadable records", verb: http.MethodGet, query: "&allowPartial=false", code: http.StatusInternalServerError, method: flowv1.Flow_ListEventHandlings_FullMethodName, reply: &flowv1.ListEventHandlingsResponse{Handlings: []*flowv1.EventHandling{handling, {}}, TotalCount: 2}, wantMessage: "Failed to render API response"},
		{name: "strict mode retains malformed payload as raw text", verb: http.MethodGet, code: http.StatusOK, method: flowv1.Flow_ListEventHandlings_FullMethodName, reply: &flowv1.ListEventHandlingsResponse{Handlings: []*flowv1.EventHandling{handling, invalidPayload}, TotalCount: 2}, list: true, wantRawPayloads: []*string{nil, invalidPayload.PayloadJson}},
		{name: "partial mode retains malformed payload without skipping", verb: http.MethodGet, query: "&allowPartial=true", code: http.StatusOK, method: flowv1.Flow_ListEventHandlings_FullMethodName, reply: &flowv1.ListEventHandlingsResponse{Handlings: []*flowv1.EventHandling{invalidPayload, handling}, TotalCount: 2}, list: true, wantRawPayloads: []*string{invalidPayload.PayloadJson, nil}, wantSkippedCount: proto.Int32(0), wantPage: &pagination.PageResponse{PageNumber: 1, PageSize: 20, Total: 2, OrderBy: proto.String("HANDLED_AT_DESC")}},
		{name: "partial page retains readable failed execution", verb: http.MethodGet, query: "&allowPartial=true", code: http.StatusOK, method: flowv1.Flow_ListEventHandlings_FullMethodName, reply: &flowv1.ListEventHandlingsResponse{Handlings: []*flowv1.EventHandling{{}, handling}, TotalCount: 25}, list: true, handling: true, wantSkippedCount: proto.Int32(1), wantPage: &pagination.PageResponse{PageNumber: 1, PageSize: 20, Total: 25, OrderBy: proto.String("HANDLED_AT_DESC")}},
		{name: "all unreadable page preserves upstream pagination", verb: http.MethodGet, query: "&allowPartial=true&pageNumber=2&pageSize=1", code: http.StatusOK, method: flowv1.Flow_ListEventHandlings_FullMethodName, reply: &flowv1.ListEventHandlingsResponse{Handlings: []*flowv1.EventHandling{{}}, TotalCount: 3}, list: true, wantSkippedCount: proto.Int32(1), wantExecutionIDs: []string{}, wantPage: &pagination.PageResponse{PageNumber: 2, PageSize: 1, Total: 3, OrderBy: proto.String("HANDLED_AT_DESC")}},
		{name: "partial mode with no skipped records", verb: http.MethodGet, query: "&allowPartial=true", code: http.StatusOK, method: flowv1.Flow_ListEventHandlings_FullMethodName, reply: &flowv1.ListEventHandlingsResponse{Handlings: []*flowv1.EventHandling{handling}, TotalCount: 1}, handling: true, wantSkippedCount: proto.Int32(0)},
		{name: "invalid partial option rejected before Flow", verb: http.MethodGet, query: "&allowPartial=invalid", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{name: "partial mode does not hide backend failures", verb: http.MethodGet, query: "&allowPartial=true", code: http.StatusInternalServerError, method: flowv1.Flow_ListEventHandlings_FullMethodName, proxyErr: temporal.NewApplicationError("private storage failure", "StorageFailure"), wantMessage: "Failed to process automation request"},
		{name: "unsupported Site returns 501", verb: http.MethodGet, body: ``, code: http.StatusNotImplemented, method: flowv1.Flow_ListEventHandlings_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("Site does not support this operation", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this automation operation; upgrade Site services before retrying"},

		{name: "NUL source rejected before Flow", verb: http.MethodGet, query: "&sourceType=Rack&sourceId=rack-%0017", code: http.StatusBadRequest},
		{name: "NUL Rack filter rejected before Flow", verb: http.MethodGet, query: "&rackId=rack-%0017", code: http.StatusBadRequest},
		{name: "invalid UTF-8 source rejected before Flow", verb: http.MethodGet, query: "&sourceType=Component&sourceId=component-%FF17", code: http.StatusBadRequest},
		{name: "invalid UTF-8 Rack filter rejected before Flow", verb: http.MethodGet, query: "&rackId=rack-%FF17", code: http.StatusBadRequest},

		{name: "zero rule filter rejected before Flow", verb: http.MethodGet, query: "&ruleId=00000000-0000-0000-0000-000000000000", code: 400},
		{name: "executions for all triggers", verb: http.MethodGet, code: 200, method: flowv1.Flow_ListEventHandlings_FullMethodName, hashPrefix: "automation-list-handlings-", reply: &flowv1.ListEventHandlingsResponse{Handlings: []*flowv1.EventHandling{handling}}, request: &flowv1.ListEventHandlingsRequest{}, list: true, handling: true},
		{name: "total beyond int32 reaches pagination header", verb: http.MethodGet, code: 200, method: flowv1.Flow_ListEventHandlings_FullMethodName, hashPrefix: "automation-list-handlings-", reply: &flowv1.ListEventHandlingsResponse{Handlings: []*flowv1.EventHandling{handling}, TotalCount: math.MaxInt32 + 1}, request: &flowv1.ListEventHandlingsRequest{}, list: true, handling: true, wantPage: &pagination.PageResponse{PageNumber: 1, PageSize: 20, Total: math.MaxInt32 + 1, OrderBy: proto.String("HANDLED_AT_DESC")}},
		{name: "unknown type", verb: http.MethodGet, query: "&trigger=other.event", code: 400, list: true, handling: true},
		{name: "zero page", verb: http.MethodGet, query: "&pageSize=0", code: 400, list: true, handling: true},
		{name: "unpaired source", verb: http.MethodGet, query: "&sourceId=component-17", code: 400, list: true, handling: true},
		{name: "Task activity filter is not a execution selector", verb: http.MethodGet, query: "&activeOnly=true", code: 400},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewGetAllAutomationExecutionHandler(db, pool, cfg).Handle
	})
}

func TestGetRackAutomationRuleHandler_Handle(t *testing.T) {
	tests := []automationHandlerTestCase{
		{name: "effective Rack rule", verb: http.MethodGet, rackID: "rack-17", query: "&trigger=HardwareLeak", code: 200, method: flowv1.Flow_GetEffectiveEventRule_FullMethodName, request: &flowv1.GetEffectiveEventRuleRequest{}, reply: automationHandlerTestPolicy(), hashPrefix: "automation-effective-rule-"},
		{name: "UUID-shaped Rack remains an external ID", verb: http.MethodGet, rackID: "22222222-2222-4222-8222-222222222222", query: "&trigger=HardwareLeak", code: 200, method: flowv1.Flow_GetEffectiveEventRule_FullMethodName, request: &flowv1.GetEffectiveEventRuleRequest{}, reply: automationHandlerTestPolicy()},
		{name: "missing effective rule", verb: http.MethodGet, rackID: "rack-17", query: "&trigger=HardwareLeak", code: 404, method: flowv1.Flow_GetEffectiveEventRule_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("rule not found", swe.ErrTypeNICoObjectNotFound, nil)},
		{name: "missing Rack", verb: http.MethodGet, rackID: "rack-17", query: "&trigger=HardwareLeak", code: 404, method: flowv1.Flow_GetEffectiveEventRule_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("Rack not found", swe.ErrTypeNICoObjectNotFound, nil)},
		{name: "missing trigger", verb: http.MethodGet, rackID: "rack-17", code: 400},
		{name: "internal trigger rejected", verb: http.MethodGet, rackID: "rack-17", query: "&trigger=hardware.leak.detected", code: 400},
		{name: "NUL Rack rejected", verb: http.MethodGet, rackID: "rack-\x0017", query: "&trigger=HardwareLeak", code: 400},
		{name: "Site ownership precedes Rack validation", verb: http.MethodGet, rackID: "rack-\x0017", query: "&trigger=HardwareLeak", foreignSite: true, code: 403},
	}
	runAutomationHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewGetRackAutomationRuleHandler(db, pool, cfg).Handle
	})
}

type automationHandlerTestCase struct {
	expectedRevision  *int64
	escapedPath       string
	wantRawPath       bool
	pathRuleID        string
	operationRuleID   string
	hashPrefix        string
	uuidPrefix        string
	repeat            bool
	name              string
	verb              string
	body              string
	query             string
	code              int
	method            string
	reply             proto.Message
	request           proto.Message
	noUser            bool
	noRole            bool
	foreignSite       bool
	timeout           bool
	proxyErr          error
	wantResourceKinds []flowv1.EventResourceType
	wantEnabled       bool
	wantName          string
	wantDescription   string
	wantMessage       string
	wantTarget        string
	rackID            string
	list              bool
	wantPage          *pagination.PageResponse
	wantSkippedCount  *int32
	wantExecutionIDs  []string
	wantRawPayloads   []*string
	handling          bool
}

const automationHandlerTestHandlingID = "b9a73216-8b7a-4c89-9e6d-391e3dd15012"

const automationHandlerTestRuleID = "550e8400-e29b-41d4-a716-446655440000"

func automationHandlerTestPolicy() *flowv1.EventRule {
	action := &flowv1.EventRuleAction{Name: "record", Spec: &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{}}}
	return &flowv1.EventRule{Id: &flowv1.UUID{Id: automationHandlerTestRuleID}, Name: "Example", EventType: "hardware.leak.detected", Enabled: true, Actions: []*flowv1.EventRuleAction{action}}
}

func automationHandlerTestBinding(rackID string) *flowv1.EventRuleBinding {
	binding := &flowv1.EventRuleBinding{Revision: 7, RuleId: &flowv1.UUID{Id: automationHandlerTestRuleID}, EventType: "hardware.leak.detected", Scope: &flowv1.EventRuleScope{Type: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE}}
	if rackID != "" {
		binding.Scope = &flowv1.EventRuleScope{Type: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &flowv1.UUID{Id: "63f1c140-81c9-4711-8c3a-1664aaed2cd9"}}
		binding.RackExternalId = &rackID
	}
	return binding
}

func runAutomationHandlerTests(t *testing.T, tests []automationHandlerTestCase, newHandler func(*cdb.Session, *sc.ClientPool, *config.Config) echo.HandlerFunc) {
	t.Helper()
	id := automationHandlerTestRuleID
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			db := testRackInitDB(t)
			defer db.Close()
			cfg := common.GetTestConfig()
			temporalCfg, _ := cfg.GetTemporalConfig()
			pool := sc.NewClientPool(temporalCfg)
			org := "automation-test"
			_, site, _ := testRackSetupTestData(t, db, org)
			if tc.foreignSite {
				provider := &cdbm.InfrastructureProvider{ID: uuid.New(), Name: "foreign-event-provider", Org: org + "-foreign"}
				_, err := db.DB.NewInsert().Model(provider).Exec(t.Context())
				require.NoError(t, err)
				foreignSite := *site
				foreignSite.ID = uuid.New()
				foreignSite.Name = "foreign-event-site"
				foreignSite.Org = provider.Org
				foreignSite.InfrastructureProviderID = provider.ID
				_, err = db.DB.NewInsert().Model(&foreignSite).Exec(t.Context())
				require.NoError(t, err)
				site = &foreignSite
			}
			roles := []string{authz.ProviderAdminRole}
			if tc.noRole {
				roles = []string{authz.ProviderViewerRole}
			}
			user := testRackBuildUser(t, db, "automation-user", org, roles)
			client := &tmocks.Client{}
			pool.IDClientMap[site.ID.String()] = client

			var options *tClient.StartWorkflowOptions
			if tc.method != "" {
				run := &tmocks.WorkflowRun{}
				run.On("GetID").Return("automation-workflow")
				if tc.timeout {
					run.On("Get", mock.Anything, mock.Anything).Return(temporal.NewTimeoutError(temporalEnums.TIMEOUT_TYPE_START_TO_CLOSE, nil))
				} else if tc.proxyErr != nil {
					testFlowProxyFailure(run, tc.proxyErr)
				} else {
					testFlowProxyReply(t, run, tc.reply)
				}
				options = testFlowProxyMethodDispatch(t, client, run, tc.method, func(args mock.Arguments) {
					if tc.request == nil {
						return
					}
					testFlowProxyRequest(t, args, tc.request)
					switch r := tc.request.(type) {
					case *flowv1.CreateEventRuleRequest:
						if tc.wantName != "" {
							require.Equal(t, tc.wantName, r.GetName())
						}
						require.Equal(t, tc.wantEnabled, r.GetEnabled())
						require.Equal(t, tc.wantDescription, r.GetDescription())
						require.Equal(t, "hardware.leak.detected", r.GetEventType())
						require.Len(t, r.GetActions(), 1)
						require.Equal(t, tc.wantResourceKinds, r.GetActions()[0].GetCondition().GetResourceKinds())
						if tc.operationRuleID != "" {
							require.Equal(t, tc.operationRuleID, r.GetActions()[0].GetSubmitTask().GetOperation().GetRuleId().GetId())
						}
					case *flowv1.ListEventRulesRequest:
						require.Equal(t, "Example", r.GetName())
						require.NotNil(t, r.Name)
						require.NotNil(t, r.Bound)
						require.False(t, *r.Bound)
						require.EqualValues(t, 1, r.GetPagination().GetOffset())
						require.EqualValues(t, 1, r.GetPagination().GetLimit())
					case *flowv1.ListEventRuleBindingsRequest:
						if strings.Contains(tc.query, "ruleId=") {
							require.Equal(t, id, r.GetRuleId().GetId())
						} else {
							require.Nil(t, r.RuleId)
						}
						if strings.Contains(tc.query, "scopeType=Rack") {
							require.Equal(t, flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, r.GetScopeType())
							require.Equal(t, "rack-17", r.GetRackId())
							require.Equal(t, "hardware.leak.detected", r.GetEventType())
						}

					case *flowv1.UpdateEventRuleRequest:
						require.Equal(t, id, r.GetRuleId().GetId())
						require.Equal(t, tc.wantDescription, r.GetMetadata().GetDescription())
						require.NotNil(t, r.GetMetadata())
					case *flowv1.GetEffectiveEventRuleRequest:
						require.Equal(t, "hardware.leak.detected", r.GetEventType())
						require.IsType(t, &flowv1.GetEffectiveEventRuleRequest_RackExternalId{}, r.GetTarget())
						require.Equal(t, tc.rackID, r.GetRackExternalId())
						require.Nil(t, r.GetRackId())
					case *flowv1.EnableEventRuleRequest:
						require.Equal(t, id, r.GetRuleId().GetId())
						require.True(t, tc.wantEnabled)
					case *flowv1.DisableEventRuleRequest:
						require.Equal(t, id, r.GetRuleId().GetId())
						require.False(t, tc.wantEnabled)
					case *flowv1.GetEventRuleRequest:
						require.Equal(t, id, r.GetRuleId().GetId())
					case *flowv1.DeleteEventRuleRequest:
						require.Equal(t, id, r.GetRuleId().GetId())
					case *flowv1.CreateEventRuleBindingRequest:
						require.Nil(t, tc.expectedRevision)
						require.NotNil(t, r.EventType)
						require.Equal(t, "hardware.leak.detected", r.GetEventType())
						require.Equal(t, tc.rackID, r.GetScope().GetRackExternalId())
						require.Equal(t, id, r.GetRuleId().GetId())
						if tc.rackID == "" {
							require.Equal(t, flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE, r.GetScope().GetType())
						} else {
							require.Equal(t, flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, r.GetScope().GetType())
						}
					case *flowv1.ReplaceEventRuleBindingRequest:
						require.Equal(t, tc.expectedRevision, r.ExpectedRevision)
						require.Equal(t, "hardware.leak.detected", r.GetEventType())
						require.Equal(t, tc.rackID, r.GetScope().GetRackExternalId())
						require.Equal(t, id, r.GetRuleId().GetId())
						if tc.rackID == "" {
							require.Equal(t, flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE, r.GetScope().GetType())
						} else {
							require.Equal(t, flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, r.GetScope().GetType())
						}
					case *flowv1.GetEventRuleBindingRequest:
						require.Equal(t, tc.rackID, r.GetScope().GetRackExternalId())
					case *flowv1.DeleteEventRuleBindingRequest:
						require.Equal(t, tc.rackID, r.GetScope().GetRackExternalId())
						require.Equal(t, id, r.GetExpectedRuleId().GetId())
						require.EqualValues(t, 7, r.GetExpectedRevision())
						require.Equal(t, "hardware.leak.detected", r.GetEventType())
					case *flowv1.ListEventHandlingsRequest:
						require.Nil(t, r.GetFilter().EventType)
						require.Nil(t, r.GetFilter().PolicyId)
					}
				})
			}
			body := strings.ReplaceAll(strings.ReplaceAll(tc.body, "SITE", site.ID.String()), "POLICY", id)
			query := strings.ReplaceAll(strings.ReplaceAll(tc.query, "SITE", site.ID.String()), "POLICY", id)
			if tc.verb == http.MethodGet || (tc.verb == http.MethodDelete && tc.body == "") {
				query = "?siteId=" + site.ID.String() + query
			}
			handle := newHandler(db, pool, cfg)
			invoke := func() *httptest.ResponseRecorder {
				path := "/event"
				route := "/v2/org/:orgName/nico/task/automation/rule/:ruleId"
				if tc.escapedPath != "" {
					if tc.rackID != "" {
						route = "/v2/org/:orgName/nico/task/automation/rule/binding/rack/:rackId"
					}
					path = strings.ReplaceAll(strings.ReplaceAll(strings.ReplaceAll(route, ":orgName", org), ":ruleId", tc.escapedPath), ":rackId", tc.escapedPath)
				}
				req := httptest.NewRequest(tc.verb, path+query, strings.NewReader(body))
				req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
				recorder := httptest.NewRecorder()
				ctx := echo.New().NewContext(req, recorder)
				// Middleware can cache Echo's partially parsed query before dispatch.
				ctx.QueryParams()
				ctx.SetParamNames("orgName", "ruleId", "rackId")
				pathRuleID := id
				if tc.pathRuleID != "" {
					pathRuleID = tc.pathRuleID
				}
				ctx.SetParamValues(org, pathRuleID, tc.rackID)
				if !tc.noUser {
					ctx.Set("user", user)
				}
				if tc.escapedPath != "" {
					require.Equal(t, tc.wantRawPath, req.URL.RawPath != "")
					e := echo.New()
					e.Add(tc.verb, route, func(c echo.Context) error {
						c.Set("user", user)
						return handle(c)
					})
					e.ServeHTTP(recorder, req)
				} else {
					require.NoError(t, handle(ctx))
				}
				require.Equal(t, tc.code, recorder.Code, recorder.Body.String())
				return recorder
			}
			recorder := invoke()
			if tc.repeat {
				previousWorkflowID := options.ID
				recorder = invoke()
				require.NotEqual(t, previousWorkflowID, options.ID, "identical mutation requests must start distinct workflows")
				client.AssertNumberOfCalls(t, "ExecuteWorkflow", 2)
			}
			if tc.wantMessage != "" {
				var response map[string]any
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &response))
				require.Equal(t, tc.wantMessage, response["message"])
				if tc.method == flowv1.Flow_CreateEventRule_FullMethodName && tc.code == http.StatusConflict {
					require.Contains(t, response, "data")
					require.Nil(t, response["data"])
				}
			}
			if tc.uuidPrefix != "" {
				require.True(t, strings.HasPrefix(options.ID, tc.uuidPrefix))
				workflowUUID, err := uuid.Parse(strings.TrimPrefix(options.ID, tc.uuidPrefix))
				require.NoError(t, err)
				require.NotEqual(t, uuid.Nil, workflowUUID)
				require.Equal(t, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_UNSPECIFIED, options.WorkflowIDConflictPolicy)
			}
			if tc.hashPrefix != "" {
				require.True(t, strings.HasPrefix(options.ID, tc.hashPrefix))
				digest, err := hex.DecodeString(strings.TrimPrefix(options.ID, tc.hashPrefix))
				require.NoError(t, err)
				require.Len(t, digest, sha256.Size)
				if tc.request != nil {
					expected, err := common.RequestSHA256(tc.request)
					require.NoError(t, err)
					require.Equal(t, tc.hashPrefix+expected, options.ID)
				}
				require.Equal(t, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING, options.WorkflowIDConflictPolicy)
			}
			if tc.method == flowv1.Flow_GetEventRuleBinding_FullMethodName && tc.rackID == "" {
				require.Equal(t, "automation-get-site-binding-"+model.AutomationTriggerHardwareLeak, options.ID)
				require.Equal(t, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING, options.WorkflowIDConflictPolicy)
			}
			if tc.method == flowv1.Flow_GetEventRule_FullMethodName {
				require.Equal(t, "automation-get-rule-"+id, options.ID)
				require.Equal(t, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING, options.WorkflowIDConflictPolicy)
			}
			if (tc.method == flowv1.Flow_CreateEventRule_FullMethodName || tc.method == flowv1.Flow_EnableEventRule_FullMethodName || tc.method == flowv1.Flow_DisableEventRule_FullMethodName) && (tc.code == http.StatusOK || tc.code == http.StatusCreated) {
				var response struct {
					Name        string                      `json:"name"`
					Enabled     *bool                       `json:"enabled"`
					Description string                      `json:"description"`
					Actions     []model.APIAutomationAction `json:"actions"`
				}
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &response))
				require.NotNil(t, response.Enabled)
				require.Equal(t, tc.wantEnabled, *response.Enabled)
				require.Equal(t, tc.wantDescription, response.Description)
				if tc.wantName != "" {
					require.Equal(t, tc.wantName, response.Name)
				}
				if tc.wantResourceKinds != nil {
					require.Len(t, response.Actions, 1)
					require.NotNil(t, response.Actions[0].Condition)
					require.Equal(t, []string{"Rack"}, response.Actions[0].Condition.ResourceKinds)
				}
			}
			if tc.method == flowv1.Flow_DeleteEventRule_FullMethodName {
				require.Equal(t, "automation-delete-unbound-rule-"+id, options.ID)
				require.Equal(t, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING, options.WorkflowIDConflictPolicy)
				client.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
				if tc.code == http.StatusNoContent {
					require.Empty(t, recorder.Body.String())
				}
			}
			if tc.method == flowv1.Flow_GetEffectiveEventRule_FullMethodName {
				client.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
			}
			if tc.method == "" {
				require.Empty(t, client.Calls)
			} else {
				client.AssertExpectations(t)
			}
			if tc.operationRuleID != "" {
				var policy model.APIAutomationRule
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &policy))
				require.Equal(t, tc.operationRuleID, *policy.Actions[0].SubmitTask.Operation.RuleID)
			}
			if tc.wantTarget != "" {
				var policy model.APIAutomationRule
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &policy))
				require.Len(t, policy.Actions, 1)
				require.NotNil(t, policy.Actions[0].SubmitTask)
				require.Equal(t, tc.wantTarget, policy.Actions[0].SubmitTask.TargetStrategy)
			}
			if tc.code == 204 {
				require.Empty(t, recorder.Body.String())
			}
			if tc.code == 200 && tc.list {
				header := recorder.Header().Get(pagination.ResponseHeaderName)
				require.NotEmpty(t, header)
				if tc.wantPage != nil {
					var page pagination.PageResponse
					require.NoError(t, json.Unmarshal([]byte(header), &page))
					require.Equal(t, *tc.wantPage, page)
				}
			}
			_, directBinding := tc.reply.(*flowv1.EventRuleBinding)
			if directBinding && (tc.code == http.StatusOK || tc.code == http.StatusCreated) {
				var result model.APIAutomationRuleBinding
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &result))
				require.Equal(t, id, result.RuleID)
				require.Equal(t, model.APIAutomationBindingRevision("7"), result.Revision)
				if tc.rackID == "" {
					require.Equal(t, "Site", result.ScopeType)
					require.Nil(t, result.RackID)
				} else {
					require.Equal(t, "Rack", result.ScopeType)
					require.Equal(t, tc.rackID, *result.RackID)
				}
			}
			if tc.wantSkippedCount != nil {
				require.Equal(t, strconv.Itoa(int(*tc.wantSkippedCount)), recorder.Header().Get(pagination.SkippedCountResponseHeaderName))
			} else {
				require.Empty(t, recorder.Header().Get(pagination.SkippedCountResponseHeaderName))
			}
			if tc.wantExecutionIDs != nil {
				var rows []model.APIAutomationExecution
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &rows))
				require.NotNil(t, rows)
				ids := make([]string, 0, len(rows))
				for _, row := range rows {
					ids = append(ids, row.ID)
				}
				require.Equal(t, tc.wantExecutionIDs, ids)
			}
			if (tc.handling && tc.code == 200) || tc.wantRawPayloads != nil {
				var rows []model.APIAutomationExecution
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &rows))
				wantRawPayloads := tc.wantRawPayloads
				if wantRawPayloads == nil {
					wantRawPayloads = []*string{nil}
				}
				require.Len(t, rows, len(wantRawPayloads))
				for i, row := range rows {
					require.Equal(t, automationHandlerTestHandlingID, row.ID)
					require.Equal(t, model.APIAutomationExecutionStatusFailed, row.Status)
					require.Equal(t, "collector", row.Trigger.SourceName)
					require.Equal(t, "observation-1", row.Trigger.SourceKey)
					require.Equal(t, wantRawPayloads[i], row.Trigger.RawPayload)
					if wantRawPayloads[i] == nil {
						require.JSONEq(t, `{"alerts":[{"id":"alert-1"}]}`, string(row.Trigger.Payload))
					} else {
						require.JSONEq(t, "null", string(row.Trigger.Payload))
					}
					require.NotNil(t, row.Tasks)
				}
			}
		})
	}
}

func TestCreateAutomationRuleBindingHandler_Handle(t *testing.T) {
	for _, tc := range []struct {
		name string
		run  func(*testing.T)
	}{{"Site", testCreateSiteAutomationRuleBindingHandler_Handle}, {"Rack", testCreateRackAutomationRuleBindingHandler_Handle}} {
		t.Run(tc.name, tc.run)
	}
}

func TestUpdateAutomationRuleBindingHandler_Handle(t *testing.T) {
	for _, tc := range []struct {
		name string
		run  func(*testing.T)
	}{{"Site", testUpdateSiteAutomationRuleBindingHandler_Handle}, {"Rack", testUpdateRackAutomationRuleBindingHandler_Handle}} {
		t.Run(tc.name, tc.run)
	}
}

func TestDeleteAutomationRuleBindingHandler_Handle(t *testing.T) {
	for _, tc := range []struct {
		name string
		run  func(*testing.T)
	}{{"Site", testDeleteSiteAutomationRuleBindingHandler_Handle}, {"Rack", testDeleteRackAutomationRuleBindingHandler_Handle}} {
		t.Run(tc.name, tc.run)
	}
}
