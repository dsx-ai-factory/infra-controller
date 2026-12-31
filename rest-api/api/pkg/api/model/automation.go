// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"fmt"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"
	"github.com/google/uuid"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
)

// AutomationTriggerHardwareLeak identifies the supported hardware leak trigger.
const AutomationTriggerHardwareLeak = "HardwareLeak"

// AutomationTrigger is the public name for a supported automation trigger.
type AutomationTrigger string

// ToProto translates the REST trigger into Flow's registered trigger.
func (t AutomationTrigger) ToProto() string {
	if t == AutomationTriggerHardwareLeak {
		return "hardware.leak.detected"
	}
	return string(t)
}

// FromProto translates Flow's registered trigger into the REST trigger.
func (t *AutomationTrigger) FromProto(value string) {
	if value == "hardware.leak.detected" {
		*t = AutomationTriggerHardwareLeak
		return
	}
	*t = AutomationTrigger(unknownEnumValue)
}

func automationTriggerName(value string) string {
	var trigger AutomationTrigger
	trigger.FromProto(value)
	return string(trigger)
}

func automationTriggerFilter(value *string) *string {
	if value == nil {
		return nil
	}
	result := AutomationTrigger(*value).ToProto()
	return &result
}

// Match Flow's Unicode whitespace rule and reject unrepresentable request text.
var automationTextRule = validation.NewStringRule(func(value string) bool {
	return value == strings.TrimSpace(value) && flowvalidation.ValidateText(value) == nil
}, "must be valid UTF-8 and must not contain NUL bytes or leading or trailing whitespace")

var automationExternalIDRule = validation.NewStringRule(func(value string) bool {
	return flowvalidation.ValidateExternalID(value) == nil
}, "must be valid UTF-8 and must not contain NUL bytes")

var automationActionName = regexp.MustCompile(`^[a-z][a-z0-9_]*$`)
var automationSeverities = map[string]flowv1.EventRuleSeverity{
	"Info":     flowv1.EventRuleSeverity_EVENT_RULE_SEVERITY_INFO,
	"Warning":  flowv1.EventRuleSeverity_EVENT_RULE_SEVERITY_WARNING,
	"Critical": flowv1.EventRuleSeverity_EVENT_RULE_SEVERITY_CRITICAL,
}
var automationComponentTypes = map[string]flowv1.ComponentType{
	"Compute":    flowv1.ComponentType_COMPONENT_TYPE_COMPUTE,
	"NVSwitch":   flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH,
	"PowerShelf": flowv1.ComponentType_COMPONENT_TYPE_POWERSHELF,
	"TORSwitch":  flowv1.ComponentType_COMPONENT_TYPE_TORSWITCH,
	"UMS":        flowv1.ComponentType_COMPONENT_TYPE_UMS,
	"CDU":        flowv1.ComponentType_COMPONENT_TYPE_CDU,
}
var automationResourceKinds = map[string]flowv1.EventResourceType{
	"Rack":      flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK,
	"Component": flowv1.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT,
}
var automationTargets = map[string]flowv1.EventRuleTargetStrategy{
	"Component":          flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_COMPONENT,
	"Source":             flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_SOURCE,
	"Rack":               flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_RACK,
	"AffectedComponents": flowv1.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_AFFECTED_COMPONENTS,
}
var automationConflicts = map[string]flowv1.EventRuleConflictStrategy{
	"Queue":  flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
	"Reject": flowv1.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_REJECT,
}

func automationEnumRule[T comparable](values map[string]T) validation.Rule {
	accepted := make([]any, 0, len(values))
	for name := range values {
		accepted = append(accepted, name)
	}
	return validation.In(accepted...)
}

func automationEnumName[T comparable](values map[string]T, value T) string {
	for name, v := range values {
		if v == value {
			return name
		}
	}
	return unknownEnumValue
}

// APIAutomationActionCondition combines OR within each list and AND across lists.
// Null lists impose no constraint; explicitly empty lists are rejected.
type APIAutomationActionCondition struct {
	ResourceKinds  []string `json:"resourceKinds"`
	Severities     []string `json:"severities"`
	ComponentTypes []string `json:"componentTypes"`
}

// Validate checks the REST contract before conversion or side effects.
func (c APIAutomationActionCondition) Validate() error {
	if c.ResourceKinds != nil && c.ComponentTypes != nil && !slices.Contains(c.ResourceKinds, "Component") {
		return fmt.Errorf("componentTypes requires a Component resource kind")
	}
	return validation.ValidateStruct(&c,
		validation.Field(&c.ResourceKinds, validation.When(c.ResourceKinds != nil, validation.Required), validation.Each(validation.Required, automationEnumRule(automationResourceKinds))),
		validation.Field(&c.Severities, validation.When(c.Severities != nil, validation.Required), validation.Each(validation.Required, automationEnumRule(automationSeverities))),
		validation.Field(&c.ComponentTypes, validation.When(c.ComponentTypes != nil, validation.Required), validation.Each(validation.Required, automationEnumRule(automationComponentTypes))),
	)
}

// ToProto maps validated REST values to the corresponding Flow request.
func (c APIAutomationActionCondition) ToProto() *flowv1.EventRuleActionCondition {
	p := &flowv1.EventRuleActionCondition{}
	for _, v := range c.ResourceKinds {
		p.ResourceKinds = append(p.ResourceKinds, automationResourceKinds[v])
	}
	for _, v := range c.Severities {
		p.Severities = append(p.Severities, automationSeverities[v])
	}
	for _, v := range c.ComponentTypes {
		p.ComponentTypes = append(p.ComponentTypes, automationComponentTypes[v])
	}
	return p
}

// APIAutomationSubmitTask resolves trigger-derived targets and submits a typed operation.
type APIAutomationSubmitTask struct {
	TargetStrategy string           `json:"targetStrategy"`
	OnConflict     string           `json:"onConflict"`
	Description    string           `json:"description"`
	Operation      APITaskOperation `json:"operation"`
}

// Validate checks the REST contract before conversion or side effects.
func (s APIAutomationSubmitTask) Validate() error {
	return validation.ValidateStruct(&s,
		validation.Field(&s.TargetStrategy, validation.Required, automationEnumRule(automationTargets)),
		validation.Field(&s.OnConflict, validation.Required, automationEnumRule(automationConflicts)),
		validation.Field(&s.Description, automationTextRule),
		validation.Field(&s.Operation),
	)
}

// APIAutomationSendAlert configures an alert when the Site has an alert executor.
type APIAutomationSendAlert struct {
	Severity string `json:"severity"`
	Message  string `json:"message"`
}

// Validate checks the REST contract before conversion or side effects.
func (a APIAutomationSendAlert) Validate() error {
	return validation.ValidateStruct(&a,
		validation.Field(&a.Severity, validation.Required, automationEnumRule(automationSeverities)),
		validation.Field(&a.Message, automationTextRule),
	)
}

// APIAutomationNoAction records an explicit no-op and its reason.
type APIAutomationNoAction struct {
	Reason string `json:"reason"`
}

// Validate checks the REST contract before conversion or side effects.
func (a APIAutomationNoAction) Validate() error {
	return validation.ValidateStruct(&a, validation.Field(&a.Reason, automationTextRule))
}

// APIAutomationAction selects exactly one specification; names are unique within a rule.
type APIAutomationAction struct {
	Name       string                        `json:"name"`
	Condition  *APIAutomationActionCondition `json:"condition"`
	SubmitTask *APIAutomationSubmitTask      `json:"submitTask"`
	SendAlert  *APIAutomationSendAlert       `json:"sendAlert"`
	NoAction   *APIAutomationNoAction        `json:"noAction"`
}

// Validate checks the REST contract before conversion or side effects.
func (a APIAutomationAction) Validate() error {
	errors := validation.Errors{"name": validation.Validate(a.Name, validation.Required, validation.Match(automationActionName)), "condition": validation.Validate(a.Condition), "submitTask": validation.Validate(a.SubmitTask), "sendAlert": validation.Validate(a.SendAlert), "noAction": validation.Validate(a.NoAction)}
	count := 0
	if a.SubmitTask != nil {
		count++
	}
	if a.SendAlert != nil {
		count++
	}
	if a.NoAction != nil {
		count++
	}
	if count != 1 {
		errors["specification"] = fmt.Errorf("exactly one submitTask, sendAlert, or noAction is required")
	}
	return errors.Filter()
}

// ToProto maps validated REST values to the corresponding Flow request.
func (a APIAutomationAction) ToProto() *flowv1.EventRuleAction {
	p := &flowv1.EventRuleAction{Name: a.Name}
	if a.Condition != nil {
		p.Condition = a.Condition.ToProto()
	}
	if a.SubmitTask != nil {
		s := a.SubmitTask
		p.Spec = &flowv1.EventRuleAction_SubmitTask{SubmitTask: &flowv1.EventRuleSubmitTaskAction{TargetStrategy: automationTargets[s.TargetStrategy], ConflictStrategy: automationConflicts[s.OnConflict], Description: s.Description, Operation: s.Operation.ToProto()}}
	}
	if a.SendAlert != nil {
		p.Spec = &flowv1.EventRuleAction_SendAlert{SendAlert: &flowv1.EventRuleSendAlertAction{Severity: automationSeverities[a.SendAlert.Severity], Message: a.SendAlert.Message}}
	}
	if a.NoAction != nil {
		p.Spec = &flowv1.EventRuleAction_Noop{Noop: &flowv1.EventRuleNoopAction{Reason: a.NoAction.Reason}}
	}
	return p
}

// FromProto replaces the receiver with the structured Flow representation.
func (a *APIAutomationAction) FromProto(p *flowv1.EventRuleAction) error {
	*a = APIAutomationAction{Name: p.GetName()}
	if p.GetCondition() != nil {
		a.Condition = &APIAutomationActionCondition{}
		for _, v := range p.GetCondition().GetResourceKinds() {
			a.Condition.ResourceKinds = append(a.Condition.ResourceKinds, automationEnumName(automationResourceKinds, v))
		}
		for _, v := range p.GetCondition().GetSeverities() {
			a.Condition.Severities = append(a.Condition.Severities, automationEnumName(automationSeverities, v))
		}
		for _, v := range p.GetCondition().GetComponentTypes() {
			a.Condition.ComponentTypes = append(a.Condition.ComponentTypes, automationEnumName(automationComponentTypes, v))
		}
	}
	switch {
	case p.GetSubmitTask() != nil:
		s := p.GetSubmitTask()
		a.SubmitTask = &APIAutomationSubmitTask{TargetStrategy: automationEnumName(automationTargets, s.GetTargetStrategy()), OnConflict: automationEnumName(automationConflicts, s.GetConflictStrategy()), Description: s.GetDescription()}
		err := a.SubmitTask.Operation.FromProto(s.GetOperation())
		if err != nil {
			return err
		}
	case p.GetSendAlert() != nil:
		a.SendAlert = &APIAutomationSendAlert{Severity: automationEnumName(automationSeverities, p.GetSendAlert().GetSeverity()), Message: p.GetSendAlert().GetMessage()}
	case p.GetNoop() != nil:
		a.NoAction = &APIAutomationNoAction{Reason: p.GetNoop().GetReason()}
	default:
		return fmt.Errorf("unsupported event action")
	}
	// Flow responses can contain newer enum values outside the REST write contract.
	return nil
}

// APIAutomationActions validates action membership and stable names.
type APIAutomationActions []APIAutomationAction

// Validate checks the REST contract before conversion or side effects.
func (a APIAutomationActions) Validate() error {
	err := validation.Validate([]APIAutomationAction(a), validation.Required, validation.Each())
	if err != nil {
		return err
	}
	names := make(map[string]bool, len(a))
	for _, action := range a {
		if names[action.Name] {
			return validation.Errors{"actions": fmt.Errorf("duplicate action name %q", action.Name)}
		}
		names[action.Name] = true
	}
	return nil
}

// ToProto maps validated REST values to the corresponding Flow request.
func (a APIAutomationActions) ToProto() []*flowv1.EventRuleAction {
	out := make([]*flowv1.EventRuleAction, 0, len(a))
	for _, v := range a {
		out = append(out, v.ToProto())
	}
	return out
}

// FromProto replaces the receiver with the structured Flow representation.
func (a *APIAutomationActions) FromProto(actions []*flowv1.EventRuleAction) error {
	*a = make(APIAutomationActions, 0, len(actions))
	for _, v := range actions {
		var action APIAutomationAction
		err := action.FromProto(v)
		if err != nil {
			return err
		}
		*a = append(*a, action)
	}
	return nil
}

// APIAutomationRule is a reusable rule definition, including its initial or current state.
type APIAutomationRule struct {
	ID          string               `json:"id"`
	Name        string               `json:"name"`
	Description string               `json:"description"`
	Trigger     string               `json:"trigger"`
	Enabled     bool                 `json:"enabled"`
	ReadOnly    bool                 `json:"readOnly"`
	Actions     APIAutomationActions `json:"actions"`
	Created     *time.Time           `json:"created"`
	Updated     *time.Time           `json:"updated"`
}

// FromProto replaces the receiver with the structured Flow representation.
func (p *APIAutomationRule) FromProto(v *flowv1.EventRule) error {
	if v == nil || v.GetId().GetId() == "" || v.GetEventType() == "" || len(v.GetActions()) == 0 {
		return fmt.Errorf("missing automation rule")
	}
	*p = APIAutomationRule{ID: v.GetId().GetId(), Name: v.GetName(), Description: v.GetDescription(), Trigger: automationTriggerName(v.GetEventType()), Enabled: v.GetEnabled(), ReadOnly: v.GetReadOnly(), Created: timePtrFromProto(v.GetCreatedAt()), Updated: timePtrFromProto(v.GetUpdatedAt())}
	return p.Actions.FromProto(v.GetActions())
}

// APIAutomationRuleCreateRequest creates a rule, enabled by default.
type APIAutomationRuleCreateRequest struct {
	SiteID      string               `json:"siteId"`
	Name        string               `json:"name"`
	Description string               `json:"description"`
	Trigger     string               `json:"trigger"`
	Enabled     *bool                `json:"enabled"`
	Actions     APIAutomationActions `json:"actions"`
}

// Validate checks the REST contract before conversion or side effects.
func (r APIAutomationRuleCreateRequest) Validate() error {
	return validation.ValidateStruct(&r,
		validation.Field(&r.SiteID, validation.Required, validationis.UUID),
		validation.Field(&r.Name, validation.By(func(value any) error {
			return flowvalidation.ValidateEventRuleName(value.(string))
		})),
		validation.Field(&r.Description, validation.Length(0, flowvalidation.MaxEventRuleDescriptionBytes), automationTextRule),
		validation.Field(&r.Trigger, validation.Required, validation.In(AutomationTriggerHardwareLeak)),
		validation.Field(&r.Actions),
	)
}

// ToProto maps validated REST values to the corresponding Flow request.
func (r APIAutomationRuleCreateRequest) ToProto() *flowv1.CreateEventRuleRequest {
	enabled := true
	if r.Enabled != nil {
		enabled = *r.Enabled
	}
	return &flowv1.CreateEventRuleRequest{Name: r.Name, Description: r.Description, EventType: AutomationTrigger(r.Trigger).ToProto(), Enabled: &enabled, Actions: r.Actions.ToProto()}
}

// APIAutomationRuleUpdateProperties contains mutable rule properties.
// Omitted or null fields preserve their values; an empty description clears it.
type APIAutomationRuleUpdateProperties struct {
	Description *string `json:"description"`
}

// Validate requires at least one non-null property and validates its value.
func (p APIAutomationRuleUpdateProperties) Validate() error {
	if p.Description == nil {
		return fmt.Errorf("supply at least one property to update")
	}

	return validation.ValidateStruct(&p,
		validation.Field(&p.Description, validation.Length(0, flowvalidation.MaxEventRuleDescriptionBytes), automationTextRule),
	)
}

// ToProto maps validated properties to the corresponding Flow update.
func (p APIAutomationRuleUpdateProperties) ToProto() *flowv1.EventRuleMetadataUpdate {
	return &flowv1.EventRuleMetadataUpdate{Description: *p.Description}
}

// APIAutomationRuleUpdateRequest changes rule properties or enabled state.
// Names, triggers, and actions are immutable. Supply exactly one update group.
type APIAutomationRuleUpdateRequest struct {
	SiteID     string                             `json:"siteId"`
	Enabled    *bool                              `json:"enabled"`
	Properties *APIAutomationRuleUpdateProperties `json:"properties"`
}

// Validate requires one supported update before side effects.
func (r APIAutomationRuleUpdateRequest) Validate() error {
	err := validation.ValidateStruct(&r,
		validation.Field(&r.SiteID, validation.Required, validationis.UUID),
		validation.Field(&r.Properties),
	)
	if err != nil {
		return err
	}
	if (r.Enabled == nil) == (r.Properties == nil) {
		return validation.Errors{"update": fmt.Errorf("supply exactly one of enabled or properties")}
	}
	return nil
}

// APIAutomationBindingRevision is a positive signed-64-bit revision encoded losslessly in JSON.
type APIAutomationBindingRevision string

// Validate checks canonical decimal notation and the signed-64-bit range.
func (r APIAutomationBindingRevision) Validate() error {
	value, err := strconv.ParseInt(string(r), 10, 64)
	if err != nil || value <= 0 || strconv.FormatInt(value, 10) != string(r) {
		return fmt.Errorf("revision must be a decimal integer from 1 to 9223372036854775807")
	}
	return nil
}

// ToProto converts a validated revision, preserving an omitted precondition.
func (r *APIAutomationBindingRevision) ToProto() *int64 {
	if r == nil {
		return nil
	}
	value, _ := strconv.ParseInt(string(*r), 10, 64)
	return &value
}

// APIAutomationRuleBindingCreateRequest creates an assignment of an existing rule to a Site or Rack.
type APIAutomationRuleBindingCreateRequest struct {
	SiteID    string `json:"siteId"`
	Trigger   string `json:"trigger"`
	RuleID    string `json:"ruleId"`
	ScopeType string `json:"scopeType"`
	RackID    string `json:"rackId"`
}

// Validate checks routing, the trigger, and the scope selector before side effects.
func (r APIAutomationRuleBindingCreateRequest) Validate() error {
	return validation.ValidateStruct(&r,
		validation.Field(&r.SiteID, validation.Required, validationis.UUID),
		validation.Field(&r.Trigger, validation.Required, validation.In(AutomationTriggerHardwareLeak)),
		validation.Field(&r.RuleID, validation.Required, validationis.UUID, validation.NotIn(uuid.Nil.String())),
		validation.Field(&r.ScopeType, validation.Required, validation.In("Site", "Rack")),
		validation.Field(&r.RackID, validation.When(r.ScopeType == "Rack", validation.Required).Else(validation.Empty), automationExternalIDRule),
	)
}

// ToProto creates an assignment only in an empty scope.
func (r APIAutomationRuleBindingCreateRequest) ToProto() *flowv1.CreateEventRuleBindingRequest {
	return &flowv1.CreateEventRuleBindingRequest{RuleId: &flowv1.UUID{Id: r.RuleID}, EventType: automationTriggerFilter(&r.Trigger), Scope: AutomationScope(r.RackID)}
}

// APIAutomationRuleBindingUpdateRequest updates an assignment at its observed revision.
type APIAutomationRuleBindingUpdateRequest struct {
	SiteID           string                       `json:"siteId"`
	Trigger          string                       `json:"trigger"`
	ScopeType        string                       `json:"scopeType"`
	RackID           string                       `json:"rackId"`
	ExpectedRevision APIAutomationBindingRevision `json:"expectedRevision"`
	RuleID           string                       `json:"ruleId"`
}

// Validate requires a complete selector, destination rule, and observed revision.
func (r APIAutomationRuleBindingUpdateRequest) Validate() error {
	request := APIAutomationRuleBindingCreateRequest{SiteID: r.SiteID, Trigger: r.Trigger, RuleID: r.RuleID, ScopeType: r.ScopeType, RackID: r.RackID}
	err := request.Validate()
	if err != nil {
		return err
	}

	return validation.ValidateStruct(&r, validation.Field(&r.ExpectedRevision, validation.Required))
}

// ToProto conditionally replaces the assignment at its observed revision.
func (r APIAutomationRuleBindingUpdateRequest) ToProto() *flowv1.ReplaceEventRuleBindingRequest {
	return &flowv1.ReplaceEventRuleBindingRequest{ExpectedRevision: r.ExpectedRevision.ToProto(), EventType: AutomationTrigger(r.Trigger).ToProto(), RuleId: &flowv1.UUID{Id: r.RuleID}, Scope: AutomationScope(r.RackID)}
}

// APIAutomationRuleBinding reports an explicit assignment, including disabled rules.
type APIAutomationRuleBinding struct {
	Revision  APIAutomationBindingRevision `json:"revision"`
	Trigger   string                       `json:"trigger"`
	RuleID    string                       `json:"ruleId"`
	ScopeType string                       `json:"scopeType"`
	RackID    *string                      `json:"rackId"`
}

// FromProto replaces the receiver with the structured Flow representation.
func (b *APIAutomationRuleBinding) FromProto(p *flowv1.EventRuleBinding) error {
	if p == nil || p.GetRuleId().GetId() == "" || p.GetEventType() == "" || p.GetRevision() <= 0 {
		return fmt.Errorf("missing explicit automation rule binding")
	}
	if p.GetScope().GetType() != flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE && p.GetScope().GetType() != flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK {
		return fmt.Errorf("unsupported automation rule binding scope")
	}
	b.Revision = APIAutomationBindingRevision(strconv.FormatInt(p.GetRevision(), 10))
	b.Trigger = automationTriggerName(p.GetEventType())
	b.RuleID = p.GetRuleId().GetId()
	b.ScopeType = "Site"
	b.RackID = nil
	if p.GetScope().GetType() == flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK {
		b.ScopeType = "Rack"
		if p.GetRackExternalId() != "" {
			id := p.GetRackExternalId()
			b.RackID = &id
		}
	}
	return nil
}

// AutomationScope maps external Rack identifiers onto Flow's scope.
// UUID-shaped values remain external identifiers.
func AutomationScope(rackID string) *flowv1.EventRuleScope {
	if rackID != "" {
		return &flowv1.EventRuleScope{
			Type:           flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK,
			RackExternalId: &rackID,
		}
	}

	return &flowv1.EventRuleScope{
		Type: flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE,
	}
}

// APIAutomationRuleGetRequest selects the Site for a rule read.
// The rule UUID is supplied in the URL path.
type APIAutomationRuleGetRequest struct {
	SiteID string `query:"siteId"`
}

// Validate checks the Site routing selector.
func (q APIAutomationRuleGetRequest) Validate() error {
	return validation.ValidateStruct(&q,
		validation.Field(&q.SiteID, validation.Required, validationis.UUID),
	)
}

// APIAutomationRuleDeleteRequest selects the Site for deleting an unbound rule.
// The rule UUID is supplied in the URL path.
type APIAutomationRuleDeleteRequest struct {
	SiteID string `query:"siteId"`
}

// Validate checks the Site routing selector.
func (q APIAutomationRuleDeleteRequest) Validate() error {
	return validation.ValidateStruct(&q,
		validation.Field(&q.SiteID, validation.Required, validationis.UUID),
	)
}

// APIAutomationRuleQuery filters the reusable rule catalog.
type APIAutomationRuleQuery struct {
	SiteID  string  `query:"siteId"`
	Name    *string `query:"name"`
	Trigger *string `query:"trigger"`
	Enabled *bool   `query:"enabled"`
	Bound   *bool   `query:"bound"`
}

// Validate checks the rule catalog selectors.
func (q APIAutomationRuleQuery) Validate() error {
	return validation.ValidateStruct(&q,
		validation.Field(&q.Name, validation.By(func(value any) error {
			name := value.(*string)
			if name == nil {
				return nil
			}
			return flowvalidation.ValidateEventRuleName(*name)
		})),
		validation.Field(&q.SiteID, validation.Required, validationis.UUID),
		validation.Field(&q.Trigger, validation.When(q.Trigger != nil, validation.Required), validation.In(AutomationTriggerHardwareLeak)),
	)
}

// ToProto builds Flow's rule query from validated filters and pagination.
// A nil page leaves protobuf pagination unset.
func (q APIAutomationRuleQuery) ToProto(page *pagination.PageRequest) *flowv1.ListEventRulesRequest {
	return &flowv1.ListEventRulesRequest{Name: q.Name, EventType: automationTriggerFilter(q.Trigger), Enabled: q.Enabled, Bound: q.Bound, Pagination: AutomationPagination(page)}
}

// APIAutomationRuleBindingListRequest filters the explicit binding collection.
// Filters combine with AND; omitted filters include all assignments.
type APIAutomationRuleBindingListRequest struct {
	SiteID    string  `query:"siteId"`
	Trigger   *string `query:"trigger"`
	ScopeType *string `query:"scopeType"`
	RackID    *string `query:"rackId"`
	RuleID    *string `query:"ruleId"`
}

// Validate checks routing, optional filters, and incompatible scope selectors.
func (q APIAutomationRuleBindingListRequest) Validate() error {
	err := validation.ValidateStruct(&q,
		validation.Field(&q.SiteID, validation.Required, validationis.UUID),
		validation.Field(&q.Trigger, validation.When(q.Trigger != nil, validation.Required), validation.In(AutomationTriggerHardwareLeak)),
		validation.Field(&q.ScopeType, validation.When(q.ScopeType != nil, validation.Required), validation.In("Site", "Rack")),
		validation.Field(&q.RuleID, validation.When(q.RuleID != nil, validation.Required), validationis.UUID, validation.NotIn(uuid.Nil.String())),
		validation.Field(&q.RackID, validation.When(q.RackID != nil, validation.Required), automationExternalIDRule),
	)
	if err != nil {
		return err
	}
	if q.ScopeType != nil && *q.ScopeType == "Site" && q.RackID != nil {
		return validation.Errors{"rackId": fmt.Errorf("rackId cannot be combined with Site scope")}
	}
	return nil
}

// ToProto builds Flow's binding query from validated filters and pagination.
// A nil page leaves protobuf pagination unset.
func (q APIAutomationRuleBindingListRequest) ToProto(page *pagination.PageRequest) *flowv1.ListEventRuleBindingsRequest {
	request := &flowv1.ListEventRuleBindingsRequest{EventType: automationTriggerFilter(q.Trigger), RackId: q.RackID, Pagination: AutomationPagination(page)}
	if q.RuleID != nil {
		request.RuleId = &flowv1.UUID{Id: *q.RuleID}
	}
	if q.ScopeType != nil {
		if *q.ScopeType == "Site" {
			request.ScopeType = flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE
		} else {
			request.ScopeType = flowv1.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK
		}
	}
	return request
}

// APIRackAutomationRuleQuery selects the Site and trigger for an effective rule lookup.
// The Rack identifier is supplied in the URL path.
type APIRackAutomationRuleQuery struct {
	SiteID  string `query:"siteId"`
	Trigger string `query:"trigger"`
}

// Validate requires a Site and supported trigger for effective rule selection.
func (q APIRackAutomationRuleQuery) Validate() error {
	return validation.ValidateStruct(&q,
		validation.Field(&q.SiteID, validation.Required, validationis.UUID),
		validation.Field(&q.Trigger, validation.Required, validation.In(AutomationTriggerHardwareLeak)),
	)
}

// APIAutomationRuleBindingDeleteRequest selects an assignment and its revision.
type APIAutomationRuleBindingDeleteRequest struct {
	ExpectedRevision APIAutomationBindingRevision `json:"expectedRevision"`
	SiteID           string                       `json:"siteId"`
	Trigger          string                       `json:"trigger"`
	RuleID           string                       `json:"ruleId"`
	ScopeType        string                       `json:"scopeType"`
	RackID           string                       `json:"rackId"`
}

// Validate requires a complete selector and the observed revision.
func (q APIAutomationRuleBindingDeleteRequest) Validate() error {
	request := APIAutomationRuleBindingUpdateRequest{SiteID: q.SiteID, Trigger: q.Trigger, ScopeType: q.ScopeType, RackID: q.RackID, ExpectedRevision: q.ExpectedRevision, RuleID: q.RuleID}
	return request.Validate()
}

// ToProto builds a conditional deletion for the selected scope.
func (q APIAutomationRuleBindingDeleteRequest) ToProto() *flowv1.DeleteEventRuleBindingRequest {
	return &flowv1.DeleteEventRuleBindingRequest{ExpectedRevision: q.ExpectedRevision.ToProto(), EventType: AutomationTrigger(q.Trigger).ToProto(), Scope: AutomationScope(q.RackID), ExpectedRuleId: &flowv1.UUID{Id: q.RuleID}}
}

// APIAutomationExecutionQuery filters executions by their captured trigger associations.
type APIAutomationExecutionQuery struct {
	AllowPartial bool    `query:"allowPartial"`
	SiteID       string  `query:"siteId"`
	Trigger      *string `query:"trigger"`
	RuleID       *string `query:"ruleId"`
	RackID       *string `query:"rackId"`
	SourceType   *string `query:"sourceType"`
	SourceID     *string `query:"sourceId"`
}

// Validate checks optional filters and requires exact source selectors as a pair.
func (q APIAutomationExecutionQuery) Validate() error {
	err := validation.ValidateStruct(&q,
		validation.Field(&q.SiteID, validation.Required, validationis.UUID),
		validation.Field(&q.Trigger, validation.When(q.Trigger != nil, validation.Required), validation.In(AutomationTriggerHardwareLeak)),
		validation.Field(&q.RuleID, validation.When(q.RuleID != nil, validation.Required), validationis.UUID, validation.NotIn(uuid.Nil.String())),
		validation.Field(&q.RackID, validation.When(q.RackID != nil, validation.Required), automationExternalIDRule),
		validation.Field(&q.SourceType, validation.When(q.SourceType != nil, validation.Required), validation.In("Component", "Rack")),
		validation.Field(&q.SourceID, validation.When(q.SourceID != nil, validation.Required), automationExternalIDRule),
	)
	if err != nil {
		return err
	}
	if (q.SourceType == nil) != (q.SourceID == nil) {
		return validation.Errors{"source": fmt.Errorf("sourceType and sourceId must be supplied together")}
	}
	return nil
}

// ToProto builds the automation execution query from validated filters and pagination.
// A nil page leaves protobuf pagination unset.
func (q APIAutomationExecutionQuery) ToProto(page *pagination.PageRequest) *flowv1.ListEventHandlingsRequest {
	p := &flowv1.EventHandlingFilter{EventType: automationTriggerFilter(q.Trigger), RackId: q.RackID}
	if q.RuleID != nil {
		p.PolicyId = &flowv1.UUID{Id: *q.RuleID}
	}
	if q.SourceType != nil {
		if *q.SourceType == "Rack" {
			p.Source = &flowv1.EventHandlingSourceFilter{Type: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_RACK, Id: *q.SourceID}
		} else {
			p.Source = &flowv1.EventHandlingSourceFilter{Type: flowv1.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, Id: *q.SourceID}
		}
	}
	return &flowv1.ListEventHandlingsRequest{Filter: p, Pagination: AutomationPagination(page)}
}

// AutomationPagination converts a validated REST page into Flow's offset-based page.
// A nil page leaves protobuf pagination unset.
func AutomationPagination(page *pagination.PageRequest) *flowv1.Pagination {
	if page == nil {
		return nil
	}
	return &flowv1.Pagination{Offset: int32(*page.Offset), Limit: int32(*page.Limit)}
}

// APIAutomationExecutionStatus describes dispatch and Task progress for an automation trigger.
type APIAutomationExecutionStatus string

const (
	APIAutomationExecutionStatusUnknown   APIAutomationExecutionStatus = "Unknown"
	APIAutomationExecutionStatusNoAction  APIAutomationExecutionStatus = "NoAction"
	APIAutomationExecutionStatusStarting  APIAutomationExecutionStatus = "Starting"
	APIAutomationExecutionStatusRetrying  APIAutomationExecutionStatus = "Retrying"
	APIAutomationExecutionStatusSkipped   APIAutomationExecutionStatus = "Skipped"
	APIAutomationExecutionStatusRunning   APIAutomationExecutionStatus = "Running"
	APIAutomationExecutionStatusCompleted APIAutomationExecutionStatus = "Completed"
	APIAutomationExecutionStatusFailed    APIAutomationExecutionStatus = "Failed"
)

// FromProto maps Flow's authoritative result into automation status names.
// Unspecified and unrecognized values map to Unknown without recomputation.
func (s *APIAutomationExecutionStatus) FromProto(status flowv1.EventHandlingStatus) {
	*s = enumOr(map[flowv1.EventHandlingStatus]APIAutomationExecutionStatus{
		flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_NO_ACTION: APIAutomationExecutionStatusNoAction,
		flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_STARTING:  APIAutomationExecutionStatusStarting,
		flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_RETRYING:  APIAutomationExecutionStatusRetrying,
		flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_RUNNING:   APIAutomationExecutionStatusRunning,
		flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_COMPLETED: APIAutomationExecutionStatusCompleted,
		flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_SKIPPED:   APIAutomationExecutionStatusSkipped,
		flowv1.EventHandlingStatus_EVENT_HANDLING_STATUS_FAILED:    APIAutomationExecutionStatusFailed,
	}, status, APIAutomationExecutionStatusUnknown)
}

// APIAutomationExecutionReason is a bounded automation execution diagnostic code.
// Its zero value represents the absence of a recognized reason.
type APIAutomationExecutionReason string

const (
	APIAutomationExecutionReasonNoTargets          APIAutomationExecutionReason = "NoTargets"
	APIAutomationExecutionReasonAttemptFailed      APIAutomationExecutionReason = "AttemptFailed"
	APIAutomationExecutionReasonAttemptInterrupted APIAutomationExecutionReason = "AttemptInterrupted"
	APIAutomationExecutionReasonRetryScheduled     APIAutomationExecutionReason = "RetryScheduled"
	APIAutomationExecutionReasonActionFailed       APIAutomationExecutionReason = "ActionFailed"
	APIAutomationExecutionReasonTaskFailed         APIAutomationExecutionReason = "TaskFailed"
	APIAutomationExecutionReasonIncompleteState    APIAutomationExecutionReason = "IncompleteState"
)

// FromProto clears the receiver for unspecified or unrecognized reasons.
func (r *APIAutomationExecutionReason) FromProto(reason flowv1.EventHandlingReason) {
	*r = map[flowv1.EventHandlingReason]APIAutomationExecutionReason{
		flowv1.EventHandlingReason_EVENT_HANDLING_REASON_NO_TARGETS:          APIAutomationExecutionReasonNoTargets,
		flowv1.EventHandlingReason_EVENT_HANDLING_REASON_ATTEMPT_FAILED:      APIAutomationExecutionReasonAttemptFailed,
		flowv1.EventHandlingReason_EVENT_HANDLING_REASON_ATTEMPT_INTERRUPTED: APIAutomationExecutionReasonAttemptInterrupted,
		flowv1.EventHandlingReason_EVENT_HANDLING_REASON_RETRY_SCHEDULED:     APIAutomationExecutionReasonRetryScheduled,
		flowv1.EventHandlingReason_EVENT_HANDLING_REASON_ACTION_FAILED:       APIAutomationExecutionReasonActionFailed,
		flowv1.EventHandlingReason_EVENT_HANDLING_REASON_TASK_FAILED:         APIAutomationExecutionReasonTaskFailed,
		flowv1.EventHandlingReason_EVENT_HANDLING_REASON_INCOMPLETE_STATE:    APIAutomationExecutionReasonIncompleteState,
	}[reason]
}

// APIAutomationTrigger describes a trigger, its source, and the associated resource.
type APIAutomationTrigger struct {
	Type            string          `json:"type"`
	FirstObservedAt *time.Time      `json:"firstObservedAt"`
	SourceName      string          `json:"sourceName"`
	SourceKey       string          `json:"sourceKey"`
	ResourceID      string          `json:"resourceId"`
	ResourceType    string          `json:"resourceType"`
	Payload         json.RawMessage `json:"payload"`
	RawPayload      *string         `json:"rawPayload"`
}

// APIAutomationAppliedRule is the immutable selected action snapshot.
type APIAutomationAppliedRule struct {
	ID      string               `json:"id"`
	Actions APIAutomationActions `json:"actions"`
}

// APIAutomationExecutionTask identifies a created Task and its current public status.
type APIAutomationExecutionTask struct {
	ID     string `json:"id"`
	Status string `json:"status"`
}

// APIAutomationExecution reports Flow's authoritative aggregate for an automation trigger.
type APIAutomationExecution struct {
	// ID is the opaque execution UUID, stable across retries and status updates.
	ID          string                        `json:"id"`
	Trigger     APIAutomationTrigger          `json:"trigger"`
	AppliedRule APIAutomationAppliedRule      `json:"appliedRule"`
	Reason      *APIAutomationExecutionReason `json:"reason"`
	Message     string                        `json:"message"`
	Status      APIAutomationExecutionStatus  `json:"status"`
	Tasks       []APIAutomationExecutionTask  `json:"tasks"`
	HandledAt   time.Time                     `json:"handledAt"`
}

// FromProto replaces the receiver with the structured Flow representation.
func (h *APIAutomationExecution) FromProto(p *flowv1.EventHandling) error {
	if p == nil || p.GetAppliedPolicy() == nil {
		return fmt.Errorf("missing captured automation rule")
	}

	var payload json.RawMessage
	var rawPayload *string
	if payloadJSON := p.GetPayloadJson(); payloadJSON != "" {
		payload = json.RawMessage(payloadJSON)
		if !json.Valid(payload) {
			rawPayload = &payloadJSON
			payload = nil
		}
	}

	*h = APIAutomationExecution{
		Trigger: APIAutomationTrigger{
			Type:            automationTriggerName(p.GetEventType()),
			FirstObservedAt: timePtrFromProto(p.GetEventFirstObservedAt()),
			SourceName:      p.GetSourceName(),
			SourceKey:       p.GetSourceKey(),
			ResourceID:      p.GetResourceId(),
			ResourceType:    automationEnumName(automationResourceKinds, p.GetResourceType()),
			Payload:         payload,
			RawPayload:      rawPayload,
		},
		Message: p.GetMessage(),
		Tasks:   make([]APIAutomationExecutionTask, 0, len(p.GetTasks())),
	}
	h.ID = p.GetId().GetId()
	h.AppliedRule.ID = p.GetAppliedRuleId().GetId()
	err := h.AppliedRule.Actions.FromProto(p.GetAppliedPolicy().GetActions())
	if err != nil {
		return err
	}
	h.Status.FromProto(p.GetHandlingStatus())
	var reason APIAutomationExecutionReason
	reason.FromProto(p.GetReason())
	if reason != "" {
		h.Reason = &reason
	}
	for _, task := range p.GetTasks() {
		h.Tasks = append(h.Tasks, APIAutomationExecutionTask{ID: task.GetId().GetId(), Status: enumOr(ProtoToAPITaskStatusName, task.GetStatus(), "Unknown")})
	}
	if p.GetHandledAt() != nil {
		h.HandledAt = p.GetHandledAt().AsTime().UTC()
	}
	return nil
}
