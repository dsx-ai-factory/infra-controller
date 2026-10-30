// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"net/http"
	"net/http/httptest"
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

func TestGetAllEventPolicyHandler_Handle(t *testing.T) {
	tests := []eventHandlerTestCase{
		{name: "older Site rejects query without fallback", verb: http.MethodGet, query: "&name=Example&bound=false", code: http.StatusNotImplemented, method: flowv1.Flow_QueryEventRules_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("unknown method QueryEventRules", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support event policy queries; upgrade Site services before retrying"},

		{name: "unsupported stored format is visible", verb: http.MethodGet, code: http.StatusPreconditionFailed, method: flowv1.Flow_QueryEventRules_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("unsupported event action version 3; use a compatible Flow version", swe.ErrTypeNICoFailedPrecondition, nil), wantMessage: "unsupported event action version 3; use a compatible Flow version (type: NICoFailedPrecondition, retryable: false)"},

		{name: "malformed bound rejected before Flow", verb: http.MethodGet, query: "&bound=%zz", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{
			name: "catalog bound false", verb: http.MethodGet, query: "&bound=false&pageNumber=2&pageSize=1&name=Example", code: 200,
			method: flowv1.Flow_QueryEventRules_FullMethodName, hashPrefix: "event-query-policies-",
			reply:   &flowv1.ListEventRulesResponse{Rules: []*flowv1.EventRule{eventHandlerTestPolicy()}, Total: 3},
			request: &flowv1.QueryEventRulesRequest{}, list: true,
			wantPage: &pagination.PageResponse{PageNumber: 2, PageSize: 1, Total: 3, OrderBy: proto.String("ID_ASC")},
		},
		{name: "invalid name rejected before Flow", verb: http.MethodGet, query: "&name=Example%20", code: 400},
		{name: "NUL name rejected before Flow", verb: http.MethodGet, query: "&name=A%00B", code: http.StatusBadRequest},
		{name: "invalid UTF-8 name rejected before Flow", verb: http.MethodGet, query: "&name=A%FFB", code: http.StatusBadRequest},
		{name: "unsupported sort", verb: http.MethodGet, query: "&orderBy=NAME_DESC", code: 400, list: true},
		{name: "missing user", verb: http.MethodGet, noUser: true, code: 500, list: true},
		{name: "requires provider admin", verb: http.MethodGet, noRole: true, code: 403, list: true},
		{name: "foreign Site with Provider Admin", verb: http.MethodGet, foreignSite: true, code: http.StatusForbidden, wantMessage: "Site specified in request doesn't belong to current org's Provider"},
		{name: "storage failure is private", verb: http.MethodGet, code: 500, method: flowv1.Flow_QueryEventRules_FullMethodName, list: true, proxyErr: temporal.NewApplicationError("SQLSTATE 42P01: relation event_rules does not exist", "StorageFailure"), wantMessage: "Failed to process event request"},
		{name: "policy ID belongs in the resource path", verb: http.MethodGet, query: "&policyId=POLICY", code: 400},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewGetAllEventPolicyHandler(db, pool, cfg).Handle
	})
}

func TestCreateEventPolicyHandler_Handle(t *testing.T) {
	rackPolicy := eventHandlerTestPolicy()
	rackPolicy.Actions[0].Condition = &flowv1.EventRuleActionCondition{ResourceKinds: []flowv1.EventResourceType{flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK}}
	disabledPolicy := eventHandlerTestPolicy()
	disabledPolicy.Enabled = false
	description := strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes)
	descriptionPolicy := eventHandlerTestPolicy()
	descriptionPolicy.Description = description
	pinnedPolicy := eventHandlerTestPolicy()
	operationRuleID := "63f1c140-81c9-4711-8c3a-1664aaed2cd9"
	pinnedPolicy.Actions = []*flowv1.EventRuleAction{{Name: "shutdown", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
		TargetStrategy:   flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_SOURCE,
		ConflictStrategy: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
		Operation:        &flowv1.TaskOperation{RuleId: &flowv1.UUID{Id: operationRuleID}, Operation: &flowv1.TaskOperation_PowerControl{PowerControl: &flowv1.PowerControlTaskOperation{Operation: flowv1.PowerControlOperation_POWER_CONTROL_OPERATION_FORCE_POWER_OFF}}},
	}}}}
	tests := []eventHandlerTestCase{
		{name: "NUL policy description rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","description":"A\u0000B","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "NUL action text rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{"reason":"A\u0000B"}}]}`, code: http.StatusBadRequest},

		{name: "Rack-only policy", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"record","condition":{"resourceKinds":["Rack"]},"noAction":{}}]}`, code: http.StatusCreated, method: flowv1.Flow_CreateEventRuleWithState_FullMethodName, request: &flowv1.CreateEventRuleWithStateRequest{}, reply: rackPolicy, wantEnabled: true, wantResourceKinds: []flowv1.EventResourceType{flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK}},
		{name: "contradictory source condition rejected before workflow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"record","condition":{"resourceKinds":["Rack"],"componentTypes":["Compute"]},"noAction":{}}]}`, code: http.StatusBadRequest},

		{name: "malformed Site query rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, query: "?siteId=%zz", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{name: "response fallback rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"shutdown","submitTask":{"targetStrategy":"Unknown","onConflict":"Queue","operation":{"powerControl":{"operation":"ForcePowerOff"}}}}]}`, code: http.StatusBadRequest},
		{name: "site in query with body", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, query: "?siteId=SITE", code: http.StatusBadRequest},
		{name: "firmware start before protobuf minimum", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"upgrade","submitTask":{"targetStrategy":"Rack","onConflict":"Queue","operation":{"firmwareControl":{"operation":"Upgrade","startTime":"0000-01-01T00:00:00Z"}}}}]}`, code: http.StatusBadRequest},
		{name: "firmware end after protobuf maximum in UTC", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"upgrade","submitTask":{"targetStrategy":"Rack","onConflict":"Queue","operation":{"firmwareControl":{"operation":"Upgrade","endTime":"9999-12-31T23:59:59-01:00"}}}}]}`, code: http.StatusBadRequest},
		{name: "existing name returns conflict identity", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, code: 409, method: flowv1.Flow_CreateEventRuleWithState_FullMethodName, request: &flowv1.CreateEventRuleWithStateRequest{}, wantEnabled: true, proxyErr: temporal.NewNonRetryableApplicationError("name already exists", swe.ErrTypeNICoAlreadyExists, nil, &errdetails.ResourceInfo{ResourceType: "event_rule", ResourceName: eventHandlerTestPolicyID}), wantConflictID: eventHandlerTestPolicyID, wantMessage: "Event policy name already exists"},
		{name: "older Site rejects atomic creation", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusNotImplemented, method: flowv1.Flow_CreateEventRuleWithState_FullMethodName, request: &flowv1.CreateEventRuleWithStateRequest{}, wantEnabled: true, proxyErr: temporal.NewNonRetryableApplicationError("unknown method CreateEventRuleWithState", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site Flow does not support event policy creation with an explicit initial state; upgrade Flow before retrying"},
		{name: "enabled by default", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, code: 201, method: flowv1.Flow_CreateEventRuleWithState_FullMethodName, reply: eventHandlerTestPolicy(), request: &flowv1.CreateEventRuleWithStateRequest{}, wantEnabled: true},
		{name: "description at creation limit", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","description":"` + description + `","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, code: 201, method: flowv1.Flow_CreateEventRuleWithState_FullMethodName, reply: descriptionPolicy, request: &flowv1.CreateEventRuleWithStateRequest{}, wantEnabled: true, wantDescription: description},
		{name: "oversized description rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","description":"` + description + `a","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "explicitly enabled", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","enabled":true,"actions":[{"name":"record","noAction":{}}]}`, code: 201, method: flowv1.Flow_CreateEventRuleWithState_FullMethodName, reply: eventHandlerTestPolicy(), request: &flowv1.CreateEventRuleWithStateRequest{}, wantEnabled: true},
		{name: "explicitly disabled", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","enabled":false,"actions":[{"name":"record","noAction":{}}]}`, code: 201, method: flowv1.Flow_CreateEventRuleWithState_FullMethodName, reply: disabledPolicy, request: &flowv1.CreateEventRuleWithStateRequest{}, wantEnabled: false},
		{name: "null enabled rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","enabled":null,"actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest, wantMessage: "enabled cannot be null"},
		{name: "non-Boolean enabled rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","enabled":"false","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "padded policy name rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Policy ","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "NUL policy name rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"A\u0000B","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "padded policy description rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Policy","description":"Record leakage ","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "padded no-action reason rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Policy","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{"reason":"record "}}]}`, code: http.StatusBadRequest},
		{name: "padded task description rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Policy","eventType":"hardware.leak.detected","actions":[{"name":"shutdown","submitTask":{"targetStrategy":"Source","onConflict":"Queue","description":"Power off ","operation":{"powerControl":{"operation":"ForcePowerOff"}}}}]}`, code: http.StatusBadRequest},
		{name: "padded alert message rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Policy","eventType":"hardware.leak.detected","actions":[{"name":"notify","sendAlert":{"severity":"Warning","message":"Leak detected "}}]}`, code: http.StatusBadRequest},
		{name: "empty condition elements rejected before Flow", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"record","condition":{"severities":[""],"componentTypes":[""]},"noAction":{}}]}`, code: http.StatusBadRequest},
		{name: "foreign Site with Provider Admin", verb: http.MethodPost, foreignSite: true, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"record","noAction":{}}]}`, code: http.StatusForbidden, wantMessage: "Site specified in request doesn't belong to current org's Provider"},
		{name: "create with operation rule", verb: http.MethodPost, body: `{"siteId":"SITE","name":"Example","eventType":"hardware.leak.detected","actions":[{"name":"shutdown","submitTask":{"targetStrategy":"Source","onConflict":"Queue","operation":{"ruleId":"63f1c140-81c9-4711-8c3a-1664aaed2cd9","powerControl":{"operation":"ForcePowerOff"}}}}]}`, code: 201, method: flowv1.Flow_CreateEventRuleWithState_FullMethodName, reply: pinnedPolicy, request: &flowv1.CreateEventRuleWithStateRequest{}, wantEnabled: true, operationRuleID: operationRuleID},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewCreateEventPolicyHandler(db, pool, cfg).Handle
	})
}

func TestGetEventPolicyHandler_Handle(t *testing.T) {
	unknownPolicy := eventHandlerTestPolicy()
	unknownPolicy.Actions = []*flowv1.EventRuleAction{{Name: "shutdown", Spec: &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{
		TargetStrategy: 999, ConflictStrategy: flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
		Operation: &flowv1.TaskOperation{Operation: &flowv1.TaskOperation_PowerControl{PowerControl: &flowv1.PowerControlTaskOperation{Operation: flowv1.PowerControlOperation_POWER_CONTROL_OPERATION_FORCE_POWER_OFF}}},
	}}}}
	tests := []eventHandlerTestCase{
		{name: "unknown target returns readable policy", verb: http.MethodGet, code: http.StatusOK, method: flowv1.Flow_GetEventRule_FullMethodName, reply: unknownPolicy, wantTarget: "Unknown"},
		{name: "escaped policy UUID", escapedPath: "%3550e8400-e29b-41d4-a716-446655440000", wantRawPath: true, verb: http.MethodGet, code: 200, method: flowv1.Flow_GetEventRule_FullMethodName, reply: eventHandlerTestPolicy(), request: &flowv1.GetEventRuleRequest{}},
		{name: "zero policy ID rejected before Flow", verb: http.MethodGet, pathPolicyID: uuid.Nil.String(), code: 400},
		{name: "get definition", verb: http.MethodGet, code: 200, method: flowv1.Flow_GetEventRule_FullMethodName, reply: eventHandlerTestPolicy()},
		{name: "irrelevant filter", verb: http.MethodGet, query: "&bound=true", code: 400},
		{name: "proxy timeout", verb: http.MethodGet, code: 504, method: flowv1.Flow_GetEventRule_FullMethodName, timeout: true},
		{name: "single resource does not accept pagination", verb: http.MethodGet, query: "&pageSize=1", code: 400},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewGetEventPolicyHandler(db, pool, cfg).Handle
	})
}

func TestUpdateEventPolicyHandler_Handle(t *testing.T) {
	disabledPolicy := eventHandlerTestPolicy()
	disabledPolicy.Enabled = false
	tests := []eventHandlerTestCase{
		{name: "unsupported Site returns 501", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":true}`, code: http.StatusNotImplemented, method: flowv1.Flow_SetEventRuleEnabled_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("Site does not support this operation", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this operation (type: NICoUnimplemented, retryable: false)"},

		{name: "malformed Site query rejected before Flow", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":true}`, query: "?siteId=%zz", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{name: "zero policy ID rejected before Flow", verb: http.MethodPatch, pathPolicyID: uuid.Nil.String(), body: `{"siteId":"SITE","enabled":true}`, code: 400},
		{name: "enable definition", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":true}`, code: 200, method: flowv1.Flow_SetEventRuleEnabled_FullMethodName, reply: eventHandlerTestPolicy(), request: &flowv1.SetEventRuleEnabledRequest{}, wantEnabled: true, uuidPrefix: "event-set-policy-enabled-", repeat: true},
		{name: "disable definition", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":false}`, code: 200, method: flowv1.Flow_SetEventRuleEnabled_FullMethodName, reply: disabledPolicy, request: &flowv1.SetEventRuleEnabledRequest{}, uuidPrefix: "event-set-policy-enabled-"},
		{name: "strict patch", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":true,"name":"changed"}`, code: 400},
		{name: "missing desired state", verb: http.MethodPatch, body: `{"siteId":"SITE"}`, code: 400},
		{name: "site in query with body", verb: http.MethodPatch, body: `{"siteId":"SITE","enabled":true}`, query: "?siteId=SITE", code: 400},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewUpdateEventPolicyHandler(db, pool, cfg).Handle
	})
}

func TestDeleteEventPolicyHandler_Handle(t *testing.T) {
	tests := []eventHandlerTestCase{
		{name: "zero policy ID rejected before Flow", verb: http.MethodDelete, pathPolicyID: uuid.Nil.String(), code: 400},
		{name: "delete unbound", verb: http.MethodDelete, code: 204, method: flowv1.Flow_DeleteEventRuleIfUnbound_FullMethodName, reply: &emptypb.Empty{}, request: &flowv1.DeleteEventRuleRequest{}},
		{name: "bound policy is a conflict", verb: http.MethodDelete, code: 409, method: flowv1.Flow_DeleteEventRuleIfUnbound_FullMethodName, request: &flowv1.DeleteEventRuleRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("policy still has bindings", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "unsupported Site rejects deletion without fallback", verb: http.MethodDelete, code: http.StatusNotImplemented, method: flowv1.Flow_DeleteEventRuleIfUnbound_FullMethodName, request: &flowv1.DeleteEventRuleRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("unknown method DeleteEventRuleIfUnbound", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support deletion restricted to unbound event policies; upgrade Site services before retrying"},
		{name: "irrelevant filter", verb: http.MethodDelete, query: "&bound=true", code: 400},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewDeleteEventPolicyHandler(db, pool, cfg).Handle
	})
}

func TestGetSiteEventPolicyBindingHandler_Handle(t *testing.T) {
	tests := []eventHandlerTestCase{
		{name: "read explicit binding", verb: http.MethodGet, query: "&eventType=hardware.leak.detected", code: 200, method: flowv1.Flow_GetEventRuleBinding_FullMethodName, reply: eventHandlerTestBinding(""), request: &flowv1.GetEventRuleBindingRequest{}},
		{name: "missing event type for slot", verb: http.MethodGet, code: 400},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewGetSiteEventPolicyBindingHandler(db, pool, cfg).Handle
	})
}

func TestGetRackEventPolicyBindingHandler_Handle(t *testing.T) {
	externalRackID := "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
	tests := []eventHandlerTestCase{
		{name: "NUL path rejected before Flow", escapedPath: "rack-%0017", verb: http.MethodGet, rackID: "rack-\x0017", query: "&eventType=hardware.leak.detected", code: http.StatusBadRequest},
		{name: "invalid UTF-8 path rejected before Flow", escapedPath: "rack-%FF17", verb: http.MethodGet, rackID: "rack-\xff17", query: "&eventType=hardware.leak.detected", code: http.StatusBadRequest, wantMessage: "external ID must be valid UTF-8"},

		{name: "escaped Rack ID", escapedPath: "rack-%31", wantRawPath: true, verb: http.MethodGet, rackID: "rack-1", query: "&eventType=hardware.leak.detected", code: 200, method: flowv1.Flow_GetEventRuleBinding_FullMethodName, reply: eventHandlerTestBinding("rack-1"), request: &flowv1.GetEventRuleBindingRequest{}, hashPrefix: "event-get-rack-binding-"},
		{name: "literal percent in Rack ID", escapedPath: "rack-%25zz", verb: http.MethodGet, rackID: "rack-%zz", query: "&eventType=hardware.leak.detected", code: 200, method: flowv1.Flow_GetEventRuleBinding_FullMethodName, reply: eventHandlerTestBinding("rack-%zz"), request: &flowv1.GetEventRuleBindingRequest{}, hashPrefix: "event-get-rack-binding-"},
		{name: "UUID-shaped external Rack ID", verb: http.MethodGet, rackID: externalRackID, query: "&eventType=hardware.leak.detected", code: 200, method: flowv1.Flow_GetEventRuleBinding_FullMethodName, reply: eventHandlerTestBinding(externalRackID), request: &flowv1.GetEventRuleBindingRequest{}, hashPrefix: "event-get-rack-binding-"},
		{name: "long Rack identifier uses full digest", verb: http.MethodGet, rackID: strings.Repeat("r", 80), query: "&eventType=hardware.leak.detected", code: 200, method: flowv1.Flow_GetEventRuleBinding_FullMethodName, reply: eventHandlerTestBinding(strings.Repeat("r", 80)), request: &flowv1.GetEventRuleBindingRequest{}, hashPrefix: "event-get-rack-binding-"},
		{name: "read explicit Rack binding", verb: http.MethodGet, rackID: "rack-17", query: "&eventType=hardware.leak.detected", code: 200, method: flowv1.Flow_GetEventRuleBinding_FullMethodName, reply: eventHandlerTestBinding("rack-17"), request: &flowv1.GetEventRuleBindingRequest{}, hashPrefix: "event-get-rack-binding-"},
		{name: "Rack identifier with separators", verb: http.MethodGet, rackID: "rack-17-2:ab", query: "&eventType=hardware.leak.detected", code: 200, method: flowv1.Flow_GetEventRuleBinding_FullMethodName, reply: eventHandlerTestBinding("rack-17-2:ab"), request: &flowv1.GetEventRuleBindingRequest{}, hashPrefix: "event-get-rack-binding-"},
		{name: "missing Rack identifier", verb: http.MethodGet, query: "&eventType=hardware.leak.detected", code: 400},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewGetRackEventPolicyBindingHandler(db, pool, cfg).Handle
	})
}

func TestPutSiteEventPolicyBindingHandler_Handle(t *testing.T) {
	tests := []eventHandlerTestCase{
		{name: "unsupported Site returns 501", verb: http.MethodPut, body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, code: http.StatusNotImplemented, method: flowv1.Flow_PutEventRuleBinding_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("Site does not support this operation", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this operation (type: NICoUnimplemented, retryable: false)"},

		{name: "malformed Site query rejected before Flow", verb: http.MethodPut, body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, query: "?siteId=%zz", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{name: "site in query with body", verb: http.MethodPut, body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, query: "?siteId=SITE", code: http.StatusBadRequest},
		{name: "conditional assignment", verb: http.MethodPut, rackID: "", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY","expectedRevision":"7"}`, code: 200, method: flowv1.Flow_PutEventRuleBinding_FullMethodName, reply: &flowv1.PutEventRuleBindingResponse{Binding: eventHandlerTestBinding("")}, request: &flowv1.PutEventRuleBindingRequest{}, expectedRevision: proto.Int64(7)},
		{name: "zero revision rejected before Flow", verb: http.MethodPut, rackID: "", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY","expectedRevision":"0"}`, code: 400},
		{name: "numeric revision rejected before Flow", verb: http.MethodPut, rackID: "", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY","expectedRevision":7}`, code: 400},

		{name: "zero policy ID rejected before Flow", verb: http.MethodPut, body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"00000000-0000-0000-0000-000000000000"}`, code: 400},
		{name: "reject Rack selector in Site body", verb: http.MethodPut, body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY","rackId":"rack-17"}`, code: 400},
		{name: "create Site", verb: http.MethodPut, body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, code: 201, method: flowv1.Flow_PutEventRuleBinding_FullMethodName, reply: &flowv1.PutEventRuleBindingResponse{Binding: eventHandlerTestBinding(""), Created: true}, request: &flowv1.PutEventRuleBindingRequest{}, uuidPrefix: "event-put-site-binding-"},
		{name: "occupied scope requires revision", verb: http.MethodPut, rackID: "", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, code: 409, method: flowv1.Flow_PutEventRuleBinding_FullMethodName, request: &flowv1.PutEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding revision does not match", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "assign Site", verb: http.MethodPut, body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY","expectedRevision":"7"}`, code: 200, method: flowv1.Flow_PutEventRuleBinding_FullMethodName, reply: &flowv1.PutEventRuleBindingResponse{Binding: eventHandlerTestBinding("")}, request: &flowv1.PutEventRuleBindingRequest{}, uuidPrefix: "event-put-site-binding-", repeat: true, expectedRevision: proto.Int64(7)},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewPutSiteEventPolicyBindingHandler(db, pool, cfg).Handle
	})
}

func TestPutRackEventPolicyBindingHandler_Handle(t *testing.T) {
	tests := []eventHandlerTestCase{
		{name: "unsupported Site returns 501", verb: http.MethodPut, rackID: "rack-17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, code: http.StatusNotImplemented, method: flowv1.Flow_PutEventRuleBinding_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("Site does not support this operation", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this operation (type: NICoUnimplemented, retryable: false)"},

		{name: "NUL path rejected before Flow", escapedPath: "rack-%0017", verb: http.MethodPut, rackID: "rack-\x0017", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, code: http.StatusBadRequest},
		{name: "invalid UTF-8 path rejected before Flow", escapedPath: "rack-%FF17", verb: http.MethodPut, rackID: "rack-\xff17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, code: http.StatusBadRequest},

		{name: "malformed Site query rejected before Flow", verb: http.MethodPut, rackID: "rack-17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, query: "?siteId=%zz", code: http.StatusBadRequest, wantMessage: "failed to parse request query"},
		{name: "site in query with body", verb: http.MethodPut, rackID: "rack-17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, query: "?siteId=SITE", code: http.StatusBadRequest},
		{name: "escaped Rack ID", escapedPath: "rack-%31", wantRawPath: true, verb: http.MethodPut, rackID: "rack-1", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, code: 201, method: flowv1.Flow_PutEventRuleBinding_FullMethodName, reply: &flowv1.PutEventRuleBindingResponse{Binding: eventHandlerTestBinding("rack-1"), Created: true}, request: &flowv1.PutEventRuleBindingRequest{}},
		{name: "conditional assignment", verb: http.MethodPut, rackID: "rack-17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY","expectedRevision":"7"}`, code: 200, method: flowv1.Flow_PutEventRuleBinding_FullMethodName, reply: &flowv1.PutEventRuleBindingResponse{Binding: eventHandlerTestBinding("rack-17")}, request: &flowv1.PutEventRuleBindingRequest{}, expectedRevision: proto.Int64(7)},
		{name: "zero revision rejected before Flow", verb: http.MethodPut, rackID: "rack-17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY","expectedRevision":"0"}`, code: 400},
		{name: "numeric revision rejected before Flow", verb: http.MethodPut, rackID: "rack-17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY","expectedRevision":7}`, code: 400},

		{name: "zero policy ID rejected before Flow", verb: http.MethodPut, rackID: "rack-17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"00000000-0000-0000-0000-000000000000"}`, code: 400},
		{name: "reject body Rack override", verb: http.MethodPut, rackID: "rack-17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY","rackId":"rack-18"}`, code: 400},
		{name: "create Rack", verb: http.MethodPut, rackID: "rack-17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, code: 201, method: flowv1.Flow_PutEventRuleBinding_FullMethodName, uuidPrefix: "event-put-rack-binding-", reply: &flowv1.PutEventRuleBindingResponse{Binding: eventHandlerTestBinding("rack-17"), Created: true}, request: &flowv1.PutEventRuleBindingRequest{}},
		{name: "occupied scope requires revision", verb: http.MethodPut, rackID: "rack-17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, code: 409, method: flowv1.Flow_PutEventRuleBinding_FullMethodName, request: &flowv1.PutEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding revision does not match", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "assign Rack", verb: http.MethodPut, rackID: "rack-17", body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY","expectedRevision":"7"}`, code: 200, method: flowv1.Flow_PutEventRuleBinding_FullMethodName, uuidPrefix: "event-put-rack-binding-", reply: &flowv1.PutEventRuleBindingResponse{Binding: eventHandlerTestBinding("rack-17")}, request: &flowv1.PutEventRuleBindingRequest{}, repeat: true, expectedRevision: proto.Int64(7)},
		{name: "missing Rack identifier", verb: http.MethodPut, body: `{"siteId":"SITE","eventType":"hardware.leak.detected","policyId":"POLICY"}`, code: 400},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewPutRackEventPolicyBindingHandler(db, pool, cfg).Handle
	})
}

func TestDeleteSiteEventPolicyBindingHandler_Handle(t *testing.T) {
	tests := []eventHandlerTestCase{
		{name: "missing revision", verb: http.MethodDelete, query: "&eventType=hardware.leak.detected&policyId=POLICY", code: 400},
		{name: "stale revision", verb: http.MethodDelete, query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: 409, method: flowv1.Flow_DeleteEventRuleBindingIfRevision_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding revision does not match", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "zero expected policy rejected before Flow", verb: http.MethodDelete, query: "&eventType=hardware.leak.detected&policyId=00000000-0000-0000-0000-000000000000&expectedRevision=7", code: 400},
		{name: "remove binding", verb: http.MethodDelete, query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: 204, method: flowv1.Flow_DeleteEventRuleBindingIfRevision_FullMethodName, reply: &emptypb.Empty{}, request: &flowv1.DeleteEventRuleBindingRequest{}, uuidPrefix: "event-delete-site-binding-", repeat: true},
		{name: "missing expected policy", verb: http.MethodDelete, query: "&eventType=hardware.leak.detected&expectedRevision=7", code: http.StatusBadRequest},
		{name: "invalid expected policy", verb: http.MethodDelete, query: "&eventType=hardware.leak.detected&policyId=invalid&expectedRevision=7", code: http.StatusBadRequest},
		{name: "binding policy changed", verb: http.MethodDelete, query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: http.StatusConflict, method: flowv1.Flow_DeleteEventRuleBindingIfRevision_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding references a different policy", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "binding absent", verb: http.MethodDelete, query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: http.StatusNotFound, method: flowv1.Flow_DeleteEventRuleBindingIfRevision_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding not found", swe.ErrTypeNICoObjectNotFound, nil)},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewDeleteSiteEventPolicyBindingHandler(db, pool, cfg).Handle
	})
}

func TestDeleteRackEventPolicyBindingHandler_Handle(t *testing.T) {
	tests := []eventHandlerTestCase{
		{name: "NUL path rejected before Flow", escapedPath: "rack-%0017", verb: http.MethodDelete, rackID: "rack-\x0017", query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: http.StatusBadRequest},
		{name: "invalid UTF-8 path rejected before Flow", escapedPath: "rack-%FF17", verb: http.MethodDelete, rackID: "rack-\xff17", query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: http.StatusBadRequest},

		{name: "escaped Rack ID", escapedPath: "rack-%31", wantRawPath: true, verb: http.MethodDelete, rackID: "rack-1", query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: 204, method: flowv1.Flow_DeleteEventRuleBindingIfRevision_FullMethodName, reply: &emptypb.Empty{}, request: &flowv1.DeleteEventRuleBindingRequest{}},
		{name: "missing revision", verb: http.MethodDelete, rackID: "rack-17", query: "&eventType=hardware.leak.detected&policyId=POLICY", code: 400},
		{name: "stale revision", verb: http.MethodDelete, rackID: "rack-17", query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: 409, method: flowv1.Flow_DeleteEventRuleBindingIfRevision_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding revision does not match", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "zero expected policy rejected before Flow", verb: http.MethodDelete, rackID: "rack-17", query: "&eventType=hardware.leak.detected&policyId=00000000-0000-0000-0000-000000000000&expectedRevision=7", code: 400},
		{name: "remove Rack binding", verb: http.MethodDelete, rackID: "rack-17", query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: 204, method: flowv1.Flow_DeleteEventRuleBindingIfRevision_FullMethodName, reply: &emptypb.Empty{}, request: &flowv1.DeleteEventRuleBindingRequest{}, uuidPrefix: "event-delete-rack-binding-", repeat: true},
		{name: "missing Rack identifier", verb: http.MethodDelete, query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: 400},
		{name: "missing expected policy", verb: http.MethodDelete, rackID: "rack-17", query: "&eventType=hardware.leak.detected&expectedRevision=7", code: http.StatusBadRequest},
		{name: "invalid expected policy", verb: http.MethodDelete, rackID: "rack-17", query: "&eventType=hardware.leak.detected&policyId=invalid&expectedRevision=7", code: http.StatusBadRequest},
		{name: "binding policy changed", verb: http.MethodDelete, rackID: "rack-17", query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: http.StatusConflict, method: flowv1.Flow_DeleteEventRuleBindingIfRevision_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding references a different policy", swe.ErrTypeNICoAlreadyExists, nil)},
		{name: "binding absent", verb: http.MethodDelete, rackID: "rack-17", query: "&eventType=hardware.leak.detected&policyId=POLICY&expectedRevision=7", code: http.StatusNotFound, method: flowv1.Flow_DeleteEventRuleBindingIfRevision_FullMethodName, request: &flowv1.DeleteEventRuleBindingRequest{}, proxyErr: temporal.NewNonRetryableApplicationError("event rule binding not found", swe.ErrTypeNICoObjectNotFound, nil)},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewDeleteRackEventPolicyBindingHandler(db, pool, cfg).Handle
	})
}

func TestGetAllEventPolicyBindingHandler_Handle(t *testing.T) {
	tests := []eventHandlerTestCase{
		{name: "unsupported Site returns 501", verb: http.MethodGet, body: ``, code: http.StatusNotImplemented, method: flowv1.Flow_ListEventRuleBindings_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("Site does not support this operation", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this operation (type: NICoUnimplemented, retryable: false)"},

		{name: "NUL Rack filter rejected before Flow", verb: http.MethodGet, query: "&rackId=rack-%0017", code: http.StatusBadRequest},
		{name: "invalid UTF-8 Rack filter rejected before Flow", verb: http.MethodGet, query: "&rackId=rack-%FF17", code: http.StatusBadRequest},

		{name: "where used", verb: http.MethodGet, query: "&policyId=POLICY", code: 200, method: flowv1.Flow_ListEventRuleBindings_FullMethodName, hashPrefix: "event-list-bindings-", reply: &flowv1.ListEventRuleBindingsResponse{Bindings: []*flowv1.EventRuleBinding{eventHandlerTestBinding("")}, Total: 1}, request: &flowv1.ListEventRuleBindingsRequest{}, list: true},
		{name: "all bindings", verb: http.MethodGet, code: 200, method: flowv1.Flow_ListEventRuleBindings_FullMethodName, hashPrefix: "event-list-bindings-", reply: &flowv1.ListEventRuleBindingsResponse{}, request: &flowv1.ListEventRuleBindingsRequest{}, list: true},
		{name: "zero policy UUID", verb: http.MethodGet, query: "&policyId=00000000-0000-0000-0000-000000000000", code: 400},
		{name: "Rack filters", verb: http.MethodGet, query: "&eventType=hardware.leak.detected&scopeType=Rack&rackId=rack-17", code: 200, method: flowv1.Flow_ListEventRuleBindings_FullMethodName, hashPrefix: "event-list-bindings-", reply: &flowv1.ListEventRuleBindingsResponse{}, request: &flowv1.ListEventRuleBindingsRequest{}, list: true},
		{name: "incompatible selectors", verb: http.MethodGet, query: "&scopeType=Site&rackId=rack-17", code: 400},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewGetAllEventPolicyBindingHandler(db, pool, cfg).Handle
	})
}

func TestGetAllEventHandlingHandler_Handle(t *testing.T) {
	tests := []eventHandlerTestCase{
		{name: "unsupported Site returns 501", verb: http.MethodGet, body: ``, code: http.StatusNotImplemented, method: flowv1.Flow_ListEventHandlings_FullMethodName, proxyErr: temporal.NewNonRetryableApplicationError("Site does not support this operation", swe.ErrTypeNICoUnimplemented, nil), wantMessage: "Site does not support this operation (type: NICoUnimplemented, retryable: false)"},

		{name: "NUL source rejected before Flow", verb: http.MethodGet, query: "&sourceType=Rack&sourceId=rack-%0017", code: http.StatusBadRequest},
		{name: "NUL Rack filter rejected before Flow", verb: http.MethodGet, query: "&rackId=rack-%0017", code: http.StatusBadRequest},
		{name: "invalid UTF-8 source rejected before Flow", verb: http.MethodGet, query: "&sourceType=Component&sourceId=component-%FF17", code: http.StatusBadRequest},
		{name: "invalid UTF-8 Rack filter rejected before Flow", verb: http.MethodGet, query: "&rackId=rack-%FF17", code: http.StatusBadRequest},

		{name: "zero policy filter rejected before Flow", verb: http.MethodGet, query: "&policyId=00000000-0000-0000-0000-000000000000", code: 400},
		{name: "handling all types", verb: http.MethodGet, code: 200, method: flowv1.Flow_ListEventHandlings_FullMethodName, hashPrefix: "event-list-handlings-", reply: &flowv1.ListEventHandlingsResponse{Handlings: []*flowv1.EventHandling{{Id: &flowv1.UUID{Id: eventHandlerTestHandlingID}, EventType: model.EventTypeHardwareLeakDetected, ResourceId: "component-17", ResourceType: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, AppliedPolicy: &flowv1.EventRulePolicy{Actions: []*flowv1.EventRuleAction{eventHandlerTestPolicy().GetActions()[0]}}, HandlingStatus: flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_FAILED}}}, request: &flowv1.ListEventHandlingsRequest{}, list: true, handling: true},
		{name: "unknown type", verb: http.MethodGet, query: "&eventType=other.event", code: 400, list: true, handling: true},
		{name: "zero page", verb: http.MethodGet, query: "&pageSize=0", code: 400, list: true, handling: true},
		{name: "unpaired source", verb: http.MethodGet, query: "&sourceId=component-17", code: 400, list: true, handling: true},
		{name: "Task activity filter is not a handling selector", verb: http.MethodGet, query: "&activeOnly=true", code: 400},
	}
	runEventHandlerTests(t, tests, func(db *cdb.Session, pool *sc.ClientPool, cfg *config.Config) echo.HandlerFunc {
		return NewGetAllEventHandlingHandler(db, pool, cfg).Handle
	})
}

type eventHandlerTestCase struct {
	expectedRevision  *int64
	escapedPath       string
	wantRawPath       bool
	pathPolicyID      string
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
	wantDescription   string
	wantMessage       string
	wantConflictID    string
	wantTarget        string
	rackID            string
	list              bool
	wantPage          *pagination.PageResponse
	handling          bool
}

const eventHandlerTestHandlingID = "b9a73216-8b7a-4c89-9e6d-391e3dd15012"

const eventHandlerTestPolicyID = "550e8400-e29b-41d4-a716-446655440000"

func eventHandlerTestPolicy() *flowv1.EventRule {
	action := &flowv1.EventRuleAction{Name: "record", Spec: &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{}}}
	return &flowv1.EventRule{Id: &flowv1.UUID{Id: eventHandlerTestPolicyID}, Name: "Example", EventType: model.EventTypeHardwareLeakDetected, Enabled: true, Actions: []*flowv1.EventRuleAction{action}}
}

func eventHandlerTestBinding(rackID string) *flowv1.EventRuleBinding {
	binding := &flowv1.EventRuleBinding{Revision: 7, RuleId: &flowv1.UUID{Id: eventHandlerTestPolicyID}, EventType: model.EventTypeHardwareLeakDetected, Scope: &flowv1.EventRuleScope{Type: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE}}
	if rackID != "" {
		binding.Scope = &flowv1.EventRuleScope{Type: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &flowv1.UUID{Id: "63f1c140-81c9-4711-8c3a-1664aaed2cd9"}}
		binding.RackExternalId = &rackID
	}
	return binding
}

func runEventHandlerTests(t *testing.T, tests []eventHandlerTestCase, newHandler func(*cdb.Session, *sc.ClientPool, *config.Config) echo.HandlerFunc) {
	t.Helper()
	id := eventHandlerTestPolicyID
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			db := testRackInitDB(t)
			defer db.Close()
			cfg := common.GetTestConfig()
			temporalCfg, _ := cfg.GetTemporalConfig()
			pool := sc.NewClientPool(temporalCfg)
			org := "event-test"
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
			user := testRackBuildUser(t, db, "event-user", org, roles)
			client := &tmocks.Client{}
			pool.IDClientMap[site.ID.String()] = client
			var options *tClient.StartWorkflowOptions
			if tc.method != "" {
				run := &tmocks.WorkflowRun{}
				run.On("GetID").Return("event-workflow")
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
					case *flowv1.CreateEventRuleWithStateRequest:
						require.Equal(t, tc.wantEnabled, r.GetEnabled())
						require.Equal(t, tc.wantDescription, r.GetDescription())
						require.Equal(t, model.EventTypeHardwareLeakDetected, r.GetEventType())
						require.Len(t, r.GetActions(), 1)
						require.Equal(t, tc.wantResourceKinds, r.GetActions()[0].GetCondition().GetResourceKinds())
						if tc.operationRuleID != "" {
							require.Equal(t, tc.operationRuleID, r.GetActions()[0].GetSubmitTask().GetOperation().GetRuleId().GetId())
						}
					case *flowv1.QueryEventRulesRequest:
						require.Equal(t, "Example", r.GetName())
						require.NotNil(t, r.Name)
						require.NotNil(t, r.Bound)
						require.False(t, *r.Bound)
						require.EqualValues(t, 1, r.GetPagination().GetOffset())
						require.EqualValues(t, 1, r.GetPagination().GetLimit())
					case *flowv1.ListEventRuleBindingsRequest:
						if strings.Contains(tc.query, "policyId=") {
							require.Equal(t, id, r.GetRuleId().GetId())
						} else {
							require.Nil(t, r.RuleId)
						}
						if strings.Contains(tc.query, "scopeType=Rack") {
							require.Equal(t, flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, r.GetScopeType())
							require.Equal(t, "rack-17", r.GetRackId())
							require.Equal(t, model.EventTypeHardwareLeakDetected, r.GetEventType())
						}
					case *flowv1.SetEventRuleEnabledRequest:
						require.Equal(t, id, r.GetRuleId().GetId())
						require.NotNil(t, r.Enabled)
						require.Equal(t, tc.wantEnabled, r.GetEnabled())
					case *flowv1.GetEventRuleRequest:
						require.Equal(t, id, r.GetRuleId().GetId())
					case *flowv1.DeleteEventRuleRequest:
						require.Equal(t, id, r.GetRuleId().GetId())
					case *flowv1.PutEventRuleBindingRequest:
						require.Equal(t, tc.expectedRevision, r.ExpectedRevision)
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
						require.Equal(t, model.EventTypeHardwareLeakDetected, r.GetEventType())
					case *flowv1.ListEventHandlingsRequest:
						require.Nil(t, r.GetFilter().EventType)
						require.Nil(t, r.GetFilter().PolicyId)
					}
				})
			}
			body := strings.ReplaceAll(strings.ReplaceAll(tc.body, "SITE", site.ID.String()), "POLICY", id)
			query := strings.ReplaceAll(strings.ReplaceAll(tc.query, "SITE", site.ID.String()), "POLICY", id)
			if tc.verb == http.MethodGet || tc.verb == http.MethodDelete {
				query = "?siteId=" + site.ID.String() + query
			}
			handle := newHandler(db, pool, cfg)
			invoke := func() *httptest.ResponseRecorder {
				path := "/event"
				route := "/v2/org/:orgName/nico/event/policy/:policyId"
				if tc.escapedPath != "" {
					if tc.rackID != "" {
						route = "/v2/org/:orgName/nico/event/policy/binding/rack/:rackId"
					}
					path = strings.ReplaceAll(strings.ReplaceAll(strings.ReplaceAll(route, ":orgName", org), ":policyId", tc.escapedPath), ":rackId", tc.escapedPath)
				}
				req := httptest.NewRequest(tc.verb, path+query, strings.NewReader(body))
				req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
				recorder := httptest.NewRecorder()
				ctx := echo.New().NewContext(req, recorder)
				// Middleware can cache Echo's partially parsed query before dispatch.
				ctx.QueryParams()
				ctx.SetParamNames("orgName", "policyId", "rackId")
				pathPolicyID := id
				if tc.pathPolicyID != "" {
					pathPolicyID = tc.pathPolicyID
				}
				ctx.SetParamValues(org, pathPolicyID, tc.rackID)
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
			if tc.wantConflictID != "" {
				var response struct {
					Data model.APIEventPolicyNameConflict `json:"data"`
				}
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &response))
				require.Equal(t, tc.wantConflictID, response.Data.PolicyID)
			}
			if tc.wantMessage != "" {
				var response map[string]any
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &response))
				require.Equal(t, tc.wantMessage, response["message"])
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
				require.Equal(t, "event-get-site-binding-"+model.EventTypeHardwareLeakDetected, options.ID)
				require.Equal(t, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING, options.WorkflowIDConflictPolicy)
			}
			if tc.method == flowv1.Flow_GetEventRule_FullMethodName {
				require.Equal(t, "event-get-policy-"+id, options.ID)
				require.Equal(t, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING, options.WorkflowIDConflictPolicy)
			}
			if (tc.method == flowv1.Flow_CreateEventRuleWithState_FullMethodName || tc.method == flowv1.Flow_SetEventRuleEnabled_FullMethodName) && (tc.code == http.StatusOK || tc.code == http.StatusCreated) {
				var response struct {
					Enabled     *bool                  `json:"enabled"`
					Description string                 `json:"description"`
					Actions     []model.APIEventAction `json:"actions"`
				}
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &response))
				require.NotNil(t, response.Enabled)
				require.Equal(t, tc.wantEnabled, *response.Enabled)
				require.Equal(t, tc.wantDescription, response.Description)
				if tc.wantResourceKinds != nil {
					require.Len(t, response.Actions, 1)
					require.NotNil(t, response.Actions[0].Condition)
					require.Equal(t, []string{"Rack"}, response.Actions[0].Condition.ResourceKinds)
				}
			}
			if tc.method == flowv1.Flow_DeleteEventRuleIfUnbound_FullMethodName {
				require.Equal(t, "event-delete-unbound-policy-"+id, options.ID)
				require.Equal(t, temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING, options.WorkflowIDConflictPolicy)
				client.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
				if tc.code == http.StatusNoContent {
					require.Empty(t, recorder.Body.String())
				}
			}
			if tc.method == "" {
				require.Empty(t, client.Calls)
			} else {
				client.AssertExpectations(t)
			}
			if tc.operationRuleID != "" {
				var policy model.APIEventPolicy
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &policy))
				require.Equal(t, tc.operationRuleID, *policy.Actions[0].SubmitTask.Operation.RuleID)
			}
			if tc.wantTarget != "" {
				var policy model.APIEventPolicy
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
			_, savedBinding := tc.reply.(*flowv1.PutEventRuleBindingResponse)
			if (directBinding || savedBinding) && (tc.code == http.StatusOK || tc.code == http.StatusCreated) {
				var result model.APIEventPolicyBinding
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &result))
				require.Equal(t, site.ID.String(), result.SiteID)
				require.Equal(t, id, result.PolicyID)
				require.Equal(t, model.APIEventBindingRevision("7"), result.Revision)
				if tc.rackID == "" {
					require.Equal(t, "Site", result.ScopeType)
					require.Nil(t, result.RackID)
				} else {
					require.Equal(t, "Rack", result.ScopeType)
					require.Equal(t, tc.rackID, *result.RackID)
				}
			}
			if tc.handling && tc.code == 200 {
				var rows []model.APIEventHandling
				require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &rows))
				require.Len(t, rows, 1)
				require.Equal(t, eventHandlerTestHandlingID, rows[0].ID)
				require.Equal(t, model.APIEventHandlingStatusFailed, rows[0].Status)
				require.NotNil(t, rows[0].Tasks)
			}
		})
	}
}
