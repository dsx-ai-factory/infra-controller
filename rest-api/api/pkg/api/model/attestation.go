// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"errors"
	"fmt"
	"regexp"
	"slices"
	"strings"
	"time"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"
	"github.com/google/uuid"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// Attestation validation messages shared by several rules.
const (
	validationErrorPrintableASCII = "must be nonempty printable ASCII"
	validationErrorNotEmpty       = "must not be empty"
	validationErrorNoNUL          = "must not contain U+0000"
)

// Rule sets shared by the attestation request DTOs.
var (
	requiredUUIDRules          = []validation.Rule{validation.Required.Error(validationErrorValueRequired), validationis.UUID.Error(validationErrorInvalidUUID)}
	requiredHardwareClassRules = []validation.Rule{validation.Required.Error(validationErrorValueRequired), validation.By(validateHardwareClass)}
	requiredVersionRules       = []validation.Rule{validation.Required.Error(validationErrorValueRequired), validation.By(validateNoNUL)}
)

// oneOf returns an In rule whose message lists the accepted values.
func oneOf[T ~string](values ...T) validation.InRule {
	in := make([]interface{}, len(values))
	names := make([]string, len(values))
	for i, v := range values {
		in[i], names[i] = v, string(v)
	}
	return validation.In(in...).Error("must be one of " + strings.Join(names, ", "))
}

// errAttestationMachineID is the machineId validation failure.
var errAttestationMachineID = errors.New(validationErrorPrintableASCII)

// validateAttestationMachineID accepts a nonempty ID of printable ASCII
// (0x20-0x7E), which also rules out invalid UTF-8. Core owns the full machine
// ID syntax.
func validateAttestationMachineID(value interface{}) error {
	id, _ := value.(string)
	if id == "" {
		return errAttestationMachineID
	}
	for i := range len(id) {
		if id[i] < 0x20 || id[i] > 0x7E {
			return errAttestationMachineID
		}
	}
	return nil
}

// validateNoNUL rejects strings containing U+0000, which Core cannot store in
// JSONB and the audit log cannot distinguish from a literal "\u0000".
func validateNoNUL(value interface{}) error {
	v, _ := validation.Indirect(value)
	s, _ := v.(string)
	if strings.ContainsRune(s, 0) {
		return errors.New(validationErrorNoNUL)
	}
	return nil
}

// uint32PtrRange bounds a present value inclusively. ozzo's Min skips zero as
// empty, so an explicit zero needs this rule to be rejected.
func uint32PtrRange(lo, hi uint32) validation.RuleFunc {
	return func(value interface{}) error {
		v, _ := validation.Indirect(value)
		n, ok := v.(uint32)
		if ok && (n < lo || n > hi) {
			return fmt.Errorf("must be between %d and %d", lo, hi)
		}
		return nil
	}
}

// requiredTime converts a Core timestamp that must be present and valid.
func requiredTime(ts *timestamppb.Timestamp) (time.Time, bool) {
	if ts.CheckValid() != nil { // a nil timestamp is invalid
		return time.Time{}, false
	}
	return ts.AsTime().UTC(), true
}

// optionalTime converts a Core timestamp that may be absent.
func optionalTime(ts *timestamppb.Timestamp) (*time.Time, bool) {
	if ts == nil {
		return nil, true
	}
	t, ok := requiredTime(ts)
	return &t, ok
}

// APIAttestationSiteQuery selects the Site for a site-scoped read.
type APIAttestationSiteQuery struct {
	// SiteID is the Site to read from
	SiteID string `query:"siteId"`
}

// Validate requires a Site UUID.
func (q *APIAttestationSiteQuery) Validate() error {
	return validation.Errors{
		"siteId": validation.Validate(q.SiteID, requiredUUIDRules...),
	}.Filter()
}

// AttestationStatus aggregates the attestation results of a set of devices.
// An unfinished device takes precedence over a failed one, then a waived one;
// Passed means every device passed.
type AttestationStatus string

// Attestation statuses.
const (
	AttestationStatusInProgress AttestationStatus = "InProgress"
	AttestationStatusWaived     AttestationStatus = "Waived"
	AttestationStatusPassed     AttestationStatus = "Passed"
	AttestationStatusFailed     AttestationStatus = "Failed"
)

// attestationStatuses lists every accepted status filter value.
var attestationStatuses = []AttestationStatus{AttestationStatusInProgress, AttestationStatusWaived, AttestationStatusPassed, AttestationStatusFailed}

// FromProto sets the status from Core, failing for unknown numbers. The
// deprecated CANCELLED alias has Waived's number and maps to Waived.
func (s *AttestationStatus) FromProto(p corev1.SpdmAttestationStatus) error {
	switch p {
	case corev1.SpdmAttestationStatus_SPDM_ATT_IN_PROGRESS:
		*s = AttestationStatusInProgress
	case corev1.SpdmAttestationStatus_SPDM_ATT_WAIVED:
		*s = AttestationStatusWaived
	case corev1.SpdmAttestationStatus_SPDM_ATT_PASSED:
		*s = AttestationStatusPassed
	case corev1.SpdmAttestationStatus_SPDM_ATT_FAILED:
		*s = AttestationStatusFailed
	default:
		return fmt.Errorf("unknown attestation status %d", p)
	}
	return nil
}

// ToProto converts a validated status.
func (s AttestationStatus) ToProto() corev1.SpdmAttestationStatus {
	switch s {
	case AttestationStatusWaived:
		return corev1.SpdmAttestationStatus_SPDM_ATT_WAIVED
	case AttestationStatusPassed:
		return corev1.SpdmAttestationStatus_SPDM_ATT_PASSED
	case AttestationStatusFailed:
		return corev1.SpdmAttestationStatus_SPDM_ATT_FAILED
	default:
		return corev1.SpdmAttestationStatus_SPDM_ATT_IN_PROGRESS
	}
}

// AttesterSelectionMode chooses which of a machine's SPDM attesters a profile
// requires.
type AttesterSelectionMode string

// Attester selection modes.
const (
	AttesterSelectionModeNone      AttesterSelectionMode = "None"
	AttesterSelectionModeAll       AttesterSelectionMode = "All"
	AttesterSelectionModeAllowlist AttesterSelectionMode = "Allowlist"
	AttesterSelectionModeDenylist  AttesterSelectionMode = "Denylist"
)

// attesterSelectionModes lists every accepted mode.
var attesterSelectionModes = []AttesterSelectionMode{AttesterSelectionModeNone, AttesterSelectionModeAll, AttesterSelectionModeAllowlist, AttesterSelectionModeDenylist}

// ToProto converts a validated mode.
func (m AttesterSelectionMode) ToProto() corev1.AttesterSelectionMode {
	switch m {
	case AttesterSelectionModeNone:
		return corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_NONE
	case AttesterSelectionModeAll:
		return corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_ALL
	case AttesterSelectionModeAllowlist:
		return corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_ALLOWLIST
	case AttesterSelectionModeDenylist:
		return corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_DENYLIST
	default:
		return corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_UNSPECIFIED
	}
}

// FromProto sets the mode from a Core value, failing for the unset sentinel
// and numbers this REST does not know.
func (m *AttesterSelectionMode) FromProto(p corev1.AttesterSelectionMode) error {
	switch p {
	case corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_NONE:
		*m = AttesterSelectionModeNone
	case corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_ALL:
		*m = AttesterSelectionModeAll
	case corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_ALLOWLIST:
		*m = AttesterSelectionModeAllowlist
	case corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_DENYLIST:
		*m = AttesterSelectionModeDenylist
	default:
		return fmt.Errorf("unknown attester selection mode %d", p)
	}
	return nil
}

// AttestationAnyHardwareClass names the reserved fallback profile that applies
// to every hardware class without a profile of its own.
const AttestationAnyHardwareClass = "any"

// AttestationProfileOrderByHardwareClassAsc is the only supported, and the
// default, order for listing attestation profiles.
const AttestationProfileOrderByHardwareClassAsc = "HARDWARE_CLASS_ASC"

// AttestationProfileOrderByFields lists the orderBy fields accepted by the
// profile list.
var AttestationProfileOrderByFields = []string{"hardware_class"}

// attestationHardwareClassRegex matches <manufacturer>_<model>, mirroring
// Core's validate_hardware_class.
var attestationHardwareClassRegex = regexp.MustCompile(`^[a-z0-9-]+_[a-z0-9-]+$`)

// validateHardwareClass checks a class against Core's naming rule.
func validateHardwareClass(value interface{}) error {
	class, _ := value.(string)
	if class == AttestationAnyHardwareClass || attestationHardwareClassRegex.MatchString(class) {
		return nil
	}
	return fmt.Errorf("must be %q or <manufacturer>_<model>, each part made of lowercase letters, digits, and '-'", AttestationAnyHardwareClass)
}

// APIComponentIDMatch matches ComponentIntegrity IDs case-sensitively, either
// in full or by prefix. Exactly one of the two is set.
type APIComponentIDMatch struct {
	// Exact matches one ID in full
	Exact *string `json:"exact"`
	// Prefix matches every ID starting with the given string
	Prefix *string `json:"prefix"`
}

// Validate requires exactly one nonempty, NUL-free arm.
func (m APIComponentIDMatch) Validate() error {
	if (m.Exact == nil) == (m.Prefix == nil) {
		return validation.Errors{
			"exact":  errors.New("exactly one of exact or prefix must be set"),
			"prefix": errors.New("exactly one of exact or prefix must be set"),
		}
	}
	return validation.Errors{
		"exact":  validation.Validate(m.Exact, validation.NilOrNotEmpty.Error(validationErrorNotEmpty), validation.By(validateNoNUL)),
		"prefix": validation.Validate(m.Prefix, validation.NilOrNotEmpty.Error(validationErrorNotEmpty), validation.By(validateNoNUL)),
	}.Filter()
}

// ToProto converts a validated matcher.
func (m APIComponentIDMatch) ToProto() *corev1.ComponentIdMatch {
	if m.Exact != nil {
		return &corev1.ComponentIdMatch{Pattern: &corev1.ComponentIdMatch_Exact{Exact: *m.Exact}}
	}
	return &corev1.ComponentIdMatch{Pattern: &corev1.ComponentIdMatch_Prefix{Prefix: *m.Prefix}}
}

// FromProto sets the matcher from Core, failing when no nonempty arm is set.
func (m *APIComponentIDMatch) FromProto(p *corev1.ComponentIdMatch) error {
	switch pattern := p.GetPattern().(type) {
	case *corev1.ComponentIdMatch_Exact:
		if pattern.Exact == "" {
			return errors.New("component ID matcher has an empty exact pattern")
		}
		*m = APIComponentIDMatch{Exact: &pattern.Exact}
	case *corev1.ComponentIdMatch_Prefix:
		if pattern.Prefix == "" {
			return errors.New("component ID matcher has an empty prefix pattern")
		}
		*m = APIComponentIDMatch{Prefix: &pattern.Prefix}
	default:
		return errors.New("component ID matcher has no pattern")
	}
	return nil
}

// APIAttesterSelection is the policy a profile applies to its hardware class.
type APIAttesterSelection struct {
	// Mode chooses which attesters are required
	Mode AttesterSelectionMode `json:"mode"`
	// ComponentIDs are required for Allowlist and Denylist and must be empty
	// for All and None
	ComponentIDs []APIComponentIDMatch `json:"componentIds"`
}

// Validate checks the mode, every matcher, and that matchers appear exactly
// when the mode needs them.
func (s APIAttesterSelection) Validate() error {
	return validation.Errors{
		"mode":         validation.Validate(s.Mode, validation.Required.Error(validationErrorValueRequired), oneOf(attesterSelectionModes...)),
		"componentIds": validation.Validate(s.ComponentIDs, validation.By(s.validateComponentIDCount)),
	}.Filter()
}

// validateComponentIDCount enforces Core's cardinality rule for the mode.
func (s APIAttesterSelection) validateComponentIDCount(any) error {
	switch s.Mode {
	case AttesterSelectionModeAllowlist, AttesterSelectionModeDenylist:
		if len(s.ComponentIDs) == 0 {
			return fmt.Errorf("at least one matcher is required for mode %s", s.Mode)
		}
	case AttesterSelectionModeNone, AttesterSelectionModeAll:
		if len(s.ComponentIDs) > 0 {
			return fmt.Errorf("must be empty for mode %s", s.Mode)
		}
	}
	return nil
}

// ToProto converts a validated selection.
func (s APIAttesterSelection) ToProto() *corev1.AttesterSelection {
	matchers := make([]*corev1.ComponentIdMatch, 0, len(s.ComponentIDs))
	for _, m := range s.ComponentIDs {
		matchers = append(matchers, m.ToProto())
	}
	return &corev1.AttesterSelection{Mode: s.Mode.ToProto(), ComponentIds: matchers}
}

// FromProto sets the selection from Core, failing on a missing selection, an
// unknown mode, or an invalid matcher.
func (s *APIAttesterSelection) FromProto(p *corev1.AttesterSelection) error {
	if p == nil {
		return errors.New("attester selection is missing")
	}
	var out APIAttesterSelection
	err := out.Mode.FromProto(p.GetMode())
	if err != nil {
		return err
	}
	out.ComponentIDs = make([]APIComponentIDMatch, 0, len(p.GetComponentIds()))
	for _, pm := range p.GetComponentIds() {
		var m APIComponentIDMatch
		err = m.FromProto(pm)
		if err != nil {
			return err
		}
		out.ComponentIDs = append(out.ComponentIDs, m)
	}
	err = out.validateComponentIDCount(nil)
	if err != nil {
		return fmt.Errorf("componentIds: %w", err)
	}
	*s = out
	return nil
}

// APIAttestationProfileCreateRequest creates the profile for a hardware class.
type APIAttestationProfileCreateRequest struct {
	// SiteID is the Site to create the profile on
	SiteID string `json:"siteId"`
	// HardwareClass is the class the profile applies to
	HardwareClass string `json:"hardwareClass"`
	// Selection is the attester policy
	Selection *APIAttesterSelection `json:"selection"`
}

// Validate checks the request before any lookup.
func (r *APIAttestationProfileCreateRequest) Validate() error {
	return validation.Errors{
		"siteId":        validation.Validate(r.SiteID, requiredUUIDRules...),
		"hardwareClass": validation.Validate(r.HardwareClass, requiredHardwareClassRules...),
		"selection":     validation.Validate(r.Selection, validation.NotNil.Error(validationErrorValueRequired)),
	}.Filter()
}

// ToProto converts a validated request.
func (r *APIAttestationProfileCreateRequest) ToProto() *corev1.CreateAttestationProfileRequest {
	return &corev1.CreateAttestationProfileRequest{HardwareClass: r.HardwareClass, Selection: r.Selection.ToProto()}
}

// APIAttestationProfileUpdateRequest replaces a profile's selection when its
// version still matches.
type APIAttestationProfileUpdateRequest struct {
	// SiteID is the Site holding the profile
	SiteID string `json:"siteId"`
	// HardwareClass comes from the request path
	HardwareClass string `json:"-"`
	// Selection replaces the stored selection
	Selection *APIAttesterSelection `json:"selection"`
	// Version is the profile version the caller read, forwarded verbatim
	Version *string `json:"version"`
	// AcknowledgeFallbackImpact must be true to set the "any" profile to None
	AcknowledgeFallbackImpact bool `json:"acknowledgeFallbackImpact"`
}

// Validate checks the request before any lookup.
func (r *APIAttestationProfileUpdateRequest) Validate() error {
	return validation.Errors{
		"siteId":                    validation.Validate(r.SiteID, requiredUUIDRules...),
		"hardwareClass":             validation.Validate(r.HardwareClass, requiredHardwareClassRules...),
		"selection":                 validation.Validate(r.Selection, validation.NotNil.Error(validationErrorValueRequired)),
		"version":                   validation.Validate(r.Version, requiredVersionRules...),
		"acknowledgeFallbackImpact": r.fallbackAcknowledgementError(),
	}.Filter()
}

// fallbackAcknowledgementError guards disabling attestation for every class
// that has no profile of its own.
func (r *APIAttestationProfileUpdateRequest) fallbackAcknowledgementError() error {
	if r.HardwareClass == AttestationAnyHardwareClass && r.Selection != nil && r.Selection.Mode == AttesterSelectionModeNone && !r.AcknowledgeFallbackImpact {
		return errors.New("must be true to set the any profile to None, which disables attestation for every class without its own profile")
	}
	return nil
}

// ToProto converts a validated request.
func (r *APIAttestationProfileUpdateRequest) ToProto() *corev1.UpdateAttestationProfileRequest {
	return &corev1.UpdateAttestationProfileRequest{
		HardwareClass:  r.HardwareClass,
		Selection:      r.Selection.ToProto(),
		IfVersionMatch: r.Version,
	}
}

// APIAttestationProfileDeleteRequest deletes a profile when its version still
// matches.
type APIAttestationProfileDeleteRequest struct {
	// SiteID is the Site holding the profile
	SiteID string `query:"siteId" json:"-"`
	// HardwareClass comes from the request path
	HardwareClass string `json:"-"`
	// Version is the profile version the caller read, forwarded verbatim
	Version *string `query:"version" json:"-"`
	// AcknowledgeFallbackImpact must be true to delete the "any" profile
	AcknowledgeFallbackImpact bool `query:"acknowledgeFallbackImpact" json:"-"`
}

// Validate checks the request before any lookup.
func (r *APIAttestationProfileDeleteRequest) Validate() error {
	return validation.Errors{
		"siteId":                    validation.Validate(r.SiteID, requiredUUIDRules...),
		"hardwareClass":             validation.Validate(r.HardwareClass, requiredHardwareClassRules...),
		"version":                   validation.Validate(r.Version, requiredVersionRules...),
		"acknowledgeFallbackImpact": r.fallbackAcknowledgementError(),
	}.Filter()
}

// fallbackAcknowledgementError guards removing the site-wide fallback.
func (r *APIAttestationProfileDeleteRequest) fallbackAcknowledgementError() error {
	if r.HardwareClass == AttestationAnyHardwareClass && !r.AcknowledgeFallbackImpact {
		return errors.New("must be true to delete the any profile, which removes the fallback for every class without its own profile")
	}
	return nil
}

// ToProto converts a validated request.
func (r *APIAttestationProfileDeleteRequest) ToProto() *corev1.DeleteAttestationProfileRequest {
	return &corev1.DeleteAttestationProfileRequest{HardwareClass: r.HardwareClass, IfVersionMatch: r.Version}
}

// APIAttestationProfileListRequest lists a Site's profiles one numbered page
// at a time.
type APIAttestationProfileListRequest struct {
	// Site selects the Site to read from
	Site APIAttestationSiteQuery
	// Page selects the page; orderBy accepts only HARDWARE_CLASS_ASC
	Page pagination.PageRequest
}

// Validate checks the Site selection.
func (r *APIAttestationProfileListRequest) Validate() error {
	return r.Site.Validate()
}

// ValidatePage defaults orderBy to HARDWARE_CLASS_ASC, the only supported
// order, and validates paging. A present page number or size below 1 is
// rejected here because PageRequest.Validate treats 0 as omitted and
// substitutes the default.
func (r *APIAttestationProfileListRequest) ValidatePage() error {
	if r.Page.OrderByStr != nil && *r.Page.OrderByStr != AttestationProfileOrderByHardwareClassAsc {
		return validation.Errors{"orderBy": fmt.Errorf("only %s is supported", AttestationProfileOrderByHardwareClassAsc)}
	}
	if r.Page.PageNumber != nil && *r.Page.PageNumber < 1 {
		return validation.Errors{"pageNumber": errors.New("must be greater than 0")}
	}
	if r.Page.PageSize != nil && *r.Page.PageSize < 1 {
		return validation.Errors{"pageSize": errors.New("must be greater than 0")}
	}
	if r.Page.OrderByStr == nil {
		orderBy := AttestationProfileOrderByHardwareClassAsc
		r.Page.OrderByStr = &orderBy
	}
	return r.Page.Validate(AttestationProfileOrderByFields)
}

// APIAttestationProfileGetRequest reads one profile.
type APIAttestationProfileGetRequest struct {
	// SiteID is the Site to read from
	SiteID string `query:"siteId"`
	// HardwareClass comes from the request path
	HardwareClass string `json:"-"`
}

// Validate checks the request before any lookup.
func (r *APIAttestationProfileGetRequest) Validate() error {
	return validation.Errors{
		"siteId":        validation.Validate(r.SiteID, requiredUUIDRules...),
		"hardwareClass": validation.Validate(r.HardwareClass, requiredHardwareClassRules...),
	}.Filter()
}

// ToProto converts a validated request.
func (r *APIAttestationProfileGetRequest) ToProto() *corev1.GetAttestationProfileRequest {
	return &corev1.GetAttestationProfileRequest{HardwareClass: r.HardwareClass}
}

// APIAttestationProfile is the policy stored for one hardware class.
type APIAttestationProfile struct {
	// HardwareClass is the class the profile applies to
	HardwareClass string `json:"hardwareClass"`
	// Version identifies this revision; pass it back to update or delete the profile
	Version string `json:"version"`
	// Selection is the attester policy
	Selection APIAttesterSelection `json:"selection"`
	// UpdatedAt is when this revision was written
	UpdatedAt time.Time `json:"updatedAt"`
	// UpdatedBy is the principal Core recorded for this revision
	UpdatedBy string `json:"updatedBy"`
}

// FromProto sets the profile from Core. It fails unless the reply carries a
// class, a version, a valid selection and update time, so an empty reply
// cannot confirm a write.
func (m *APIAttestationProfile) FromProto(p *corev1.AttestationProfile) error {
	if p == nil {
		return errors.New("attestation profile is missing")
	}
	if p.GetHardwareClass() == "" {
		return errors.New("attestation profile has no hardware class")
	}
	if p.GetVersion() == "" {
		return errors.New("attestation profile has no version")
	}
	updatedAt, ok := requiredTime(p.GetUpdatedAt())
	if !ok {
		return errors.New("attestation profile has no valid update time")
	}
	var selection APIAttesterSelection
	err := selection.FromProto(p.GetSelection())
	if err != nil {
		return err
	}
	*m = APIAttestationProfile{
		HardwareClass: p.GetHardwareClass(),
		Version:       p.GetVersion(),
		Selection:     selection,
		UpdatedAt:     updatedAt,
		UpdatedBy:     p.GetUpdatedBy(),
	}
	return nil
}

// FromProtoForClass is FromProto that also requires the reply to describe
// the requested class.
func (m *APIAttestationProfile) FromProtoForClass(hardwareClass string, p *corev1.AttestationProfile) error {
	var out APIAttestationProfile
	err := out.FromProto(p)
	if err != nil {
		return err
	}
	if out.HardwareClass != hardwareClass {
		return fmt.Errorf("attestation profile reply is for class %q, not %q", out.HardwareClass, hardwareClass)
	}
	*m = out
	return nil
}

// AttestationCoverageReason says which profile would supply a hardware class's
// policy, or why none would.
type AttestationCoverageReason string

// Attestation coverage reasons.
const (
	AttestationCoverageOwnProfile       AttestationCoverageReason = "OwnProfile"
	AttestationCoverageAnyFallback      AttestationCoverageReason = "AnyFallback"
	AttestationCoverageNoProfile        AttestationCoverageReason = "NoProfile"
	AttestationCoverageClassNotRecorded AttestationCoverageReason = "ClassNotRecorded"
)

// FromProto sets the reason from Core, failing for the unset sentinel and
// unknown numbers.
func (r *AttestationCoverageReason) FromProto(p corev1.AttestationCoverage) error {
	switch p {
	case corev1.AttestationCoverage_ATTESTATION_COVERAGE_OWN_PROFILE:
		*r = AttestationCoverageOwnProfile
	case corev1.AttestationCoverage_ATTESTATION_COVERAGE_ANY_FALLBACK:
		*r = AttestationCoverageAnyFallback
	case corev1.AttestationCoverage_ATTESTATION_COVERAGE_NO_PROFILE:
		*r = AttestationCoverageNoProfile
	case corev1.AttestationCoverage_ATTESTATION_COVERAGE_CLASS_NOT_RECORDED:
		*r = AttestationCoverageClassNotRecorded
	default:
		return fmt.Errorf("unknown attestation coverage %d", p)
	}
	return nil
}

// APIAttesterSet is one distinct set of SPDM attesters recorded for a class.
type APIAttesterSet struct {
	// Digest identifies the set's membership
	Digest string `json:"digest"`
	// ReportingEndpoints counts explored endpoints of the class last reporting this set
	ReportingEndpoints int32 `json:"reportingEndpoints"`
	// Attesters counts the set's members
	Attesters int32 `json:"attesters"`
}

// APIAttestationCoverageEntry reports coverage for one recorded hardware class.
type APIAttestationCoverageEntry struct {
	// HardwareClass is empty for explored endpoints that have no recorded class
	HardwareClass string `json:"hardwareClass"`
	// ExploredEndpoints counts explored endpoints carrying the class
	ExploredEndpoints int32 `json:"exploredEndpoints"`
	// Coverage says which profile would apply, or why none would
	Coverage AttestationCoverageReason `json:"coverage"`
	// Mode is the applying profile's mode; null when no profile would apply
	Mode *AttesterSelectionMode `json:"mode"`
	// AttesterSets are the distinct recorded attester sets, ordered by digest
	AttesterSets []APIAttesterSet `json:"attesterSets"`
}

// APIAttestationCoverage reports, per recorded hardware class, which profile
// would decide attestation.
type APIAttestationCoverage struct {
	// Entries are ordered by class, with endpoints carrying no class last
	Entries []APIAttestationCoverageEntry `json:"entries"`
	// AnyProfileMode is the mode of the "any" profile; null when none is stored
	AnyProfileMode *AttesterSelectionMode `json:"anyProfileMode"`
}

// FromProto sets the report from Core, preserving Core's order and every
// entry. It fails on an unknown enum number or a negative count.
func (m *APIAttestationCoverage) FromProto(p *corev1.GetAttestationCoverageResponse) error {
	if p == nil {
		return errors.New("attestation coverage is missing")
	}
	out := APIAttestationCoverage{Entries: make([]APIAttestationCoverageEntry, 0, len(p.GetEntries()))}
	if p.AnyProfileMode != nil {
		var mode AttesterSelectionMode
		err := mode.FromProto(p.GetAnyProfileMode())
		if err != nil {
			return err
		}
		out.AnyProfileMode = &mode
	}
	for _, pe := range p.GetEntries() {
		entry := APIAttestationCoverageEntry{
			HardwareClass:     pe.GetHardwareClass(),
			ExploredEndpoints: pe.GetExploredEndpoints(),
			AttesterSets:      make([]APIAttesterSet, 0, len(pe.GetAttesterSets())),
		}
		if entry.ExploredEndpoints < 0 {
			return fmt.Errorf("coverage entry %q has a negative endpoint count", entry.HardwareClass)
		}
		err := entry.Coverage.FromProto(pe.GetCoverage())
		if err != nil {
			return err
		}
		if pe.Mode != nil {
			var mode AttesterSelectionMode
			err = mode.FromProto(pe.GetMode())
			if err != nil {
				return err
			}
			entry.Mode = &mode
		}
		applies := entry.Coverage == AttestationCoverageOwnProfile || entry.Coverage == AttestationCoverageAnyFallback
		if applies != (entry.Mode != nil) {
			return fmt.Errorf("coverage entry %q has a mode that does not match %s", entry.HardwareClass, entry.Coverage)
		}
		for _, ps := range pe.GetAttesterSets() {
			if ps.GetDigest() == "" || ps.GetReportingEndpoints() < 0 || ps.GetAttesters() < 0 {
				return fmt.Errorf("coverage entry %q has an invalid attester set", entry.HardwareClass)
			}
			entry.AttesterSets = append(entry.AttesterSets, APIAttesterSet{
				Digest:             ps.GetDigest(),
				ReportingEndpoints: ps.GetReportingEndpoints(),
				Attesters:          ps.GetAttesters(),
			})
		}
		out.Entries = append(out.Entries, entry)
	}
	*m = out
	return nil
}

// AttestationJobOrderByJobIDAsc is the only supported, and the default, order
// for listing attestation jobs.
const AttestationJobOrderByJobIDAsc = "JOB_ID_ASC"

// APIAttestationJobListRequest lists a Site's retained attestation jobs by
// aggregate status, one cursor page at a time.
type APIAttestationJobListRequest struct {
	// SiteID is the Site to read from
	SiteID string `query:"siteId" json:"siteId"`
	// Status selects jobs by aggregate status; InProgress when omitted
	Status *AttestationStatus `query:"status" json:"status"`
	// PageSize caps the page; the Site's limit (default 100) when omitted
	PageSize *uint32 `query:"pageSize" json:"pageSize"`
	// PageToken continues from a previous page's nextPageToken
	PageToken string `query:"pageToken" json:"pageToken"`
	// OrderBy accepts only JOB_ID_ASC, the default
	OrderBy *string `query:"orderBy" json:"orderBy"`
}

// Validate checks the request before any lookup.
func (r *APIAttestationJobListRequest) Validate() error {
	return validation.Errors{
		"siteId":   validation.Validate(r.SiteID, requiredUUIDRules...),
		"status":   validation.Validate(r.Status, validation.NilOrNotEmpty.Error(validationErrorNotEmpty), oneOf(attestationStatuses...)),
		"pageSize": validation.Validate(r.PageSize, validation.By(uint32PtrRange(1, pagination.MaxPageSize))),
		"orderBy":  validation.Validate(r.OrderBy, validation.NilOrNotEmpty.Error(validationErrorNotEmpty), validation.In(AttestationJobOrderByJobIDAsc).Error(fmt.Sprintf("must be %s", AttestationJobOrderByJobIDAsc))),
	}.Filter()
}

// ToProto converts a validated request.
func (r *APIAttestationJobListRequest) ToProto() *corev1.SpdmListAttestationRequest {
	selector := corev1.SpdmListAttestationRequestSelector_SPDM_LIST_IN_PROGRESS
	if r.Status != nil {
		switch *r.Status {
		case AttestationStatusWaived:
			selector = corev1.SpdmListAttestationRequestSelector_SPDM_LIST_WAIVED
		case AttestationStatusFailed:
			selector = corev1.SpdmListAttestationRequestSelector_SPDM_LIST_FAILED
		case AttestationStatusPassed:
			selector = corev1.SpdmListAttestationRequestSelector_SPDM_LIST_PASSED
		}
	}
	out := &corev1.SpdmListAttestationRequest{Selector: selector, PageToken: r.PageToken}
	if r.PageSize != nil {
		out.PageSize = *r.PageSize
	}
	return out
}

// APIAttestationJobSummary is one retained job's aggregate status.
type APIAttestationJobSummary struct {
	// JobID identifies the job
	JobID string `json:"jobId"`
	// MachineIDs are the distinct machines the job affects
	MachineIDs []string `json:"machineIds"`
	// AttestationStatus aggregates the job's devices
	AttestationStatus AttestationStatus `json:"attestationStatus"`
}

// APIAttestationJobList is one cursor page of jobs.
type APIAttestationJobList struct {
	// Jobs are ordered by ascending job ID
	Jobs []APIAttestationJobSummary `json:"jobs"`
	// NextPageToken continues the listing; empty on the last page
	NextPageToken string `json:"nextPageToken"`
}

// FromProto sets the page from Core, failing on a missing ID or unknown status.
func (m *APIAttestationJobList) FromProto(p *corev1.SpdmListAttestationResponse) error {
	out := APIAttestationJobList{Jobs: make([]APIAttestationJobSummary, 0, len(p.GetStatuses())), NextPageToken: p.GetNextPageToken()}
	for _, ps := range p.GetStatuses() {
		jobID, err := uuid.Parse(ps.GetJobId().GetValue())
		if err != nil {
			return errors.New("attestation job has no valid job ID")
		}
		job := APIAttestationJobSummary{JobID: jobID.String(), MachineIDs: make([]string, 0, len(ps.GetMachineIds()))}
		err = job.AttestationStatus.FromProto(ps.GetAttestationStatus())
		if err != nil {
			return err
		}
		for _, mid := range ps.GetMachineIds() {
			if mid.GetId() == "" {
				return errors.New("attestation job lists an empty machine ID")
			}
			job.MachineIDs = append(job.MachineIDs, mid.GetId())
		}
		out.Jobs = append(out.Jobs, job)
	}
	*m = out
	return nil
}

// APIAttestationJobRequest names one retained job on a Site.
type APIAttestationJobRequest struct {
	// SiteID is the Site holding the job
	SiteID string `query:"siteId" json:"siteId"`
	// JobID comes from the request path
	JobID string `json:"-"`
}

// Validate checks the request before any lookup.
func (r *APIAttestationJobRequest) Validate() error {
	return validation.Errors{
		"siteId": validation.Validate(r.SiteID, requiredUUIDRules...),
		"jobId":  validation.Validate(r.JobID, requiredUUIDRules...),
	}.Filter()
}

// ToProto converts a validated request.
func (r *APIAttestationJobRequest) ToProto() *corev1.UUID {
	return &corev1.UUID{Value: r.JobID}
}

// AttestationDevicePhase is a device's attestation progress, projected from
// Core's internal state without its task IDs or failure payloads.
type AttestationDevicePhase string

// Device phases. Unknown covers states this REST does not recognize.
const (
	AttestationDevicePhaseFetchMetadata             AttestationDevicePhase = "FetchMetadata"
	AttestationDevicePhaseFetchCertificate          AttestationDevicePhase = "FetchCertificate"
	AttestationDevicePhaseTriggerEvidenceCollection AttestationDevicePhase = "TriggerEvidenceCollection"
	AttestationDevicePhasePollEvidenceCollection    AttestationDevicePhase = "PollEvidenceCollection"
	AttestationDevicePhaseWaitForTaskCancellation   AttestationDevicePhase = "WaitForTaskCancellation"
	AttestationDevicePhaseNrasVerification          AttestationDevicePhase = "NrasVerification"
	AttestationDevicePhaseApplyAppraisalPolicy      AttestationDevicePhase = "ApplyAppraisalPolicy"
	AttestationDevicePhasePassed                    AttestationDevicePhase = "Passed"
	AttestationDevicePhaseFailed                    AttestationDevicePhase = "Failed"
	AttestationDevicePhaseWaived                    AttestationDevicePhase = "Waived"
	AttestationDevicePhaseUnknown                   AttestationDevicePhase = "Unknown"
)

var knownAttestationDevicePhases = []AttestationDevicePhase{
	AttestationDevicePhaseFetchMetadata,
	AttestationDevicePhaseFetchCertificate,
	AttestationDevicePhaseTriggerEvidenceCollection,
	AttestationDevicePhasePollEvidenceCollection,
	AttestationDevicePhaseWaitForTaskCancellation,
	AttestationDevicePhaseNrasVerification,
	AttestationDevicePhaseApplyAppraisalPolicy,
	AttestationDevicePhasePassed,
	AttestationDevicePhaseFailed,
	AttestationDevicePhaseWaived,
}

// FromCoreState projects Core's debug-formatted state onto its variant name,
// such as "PollEvidenceCollection" from `PollEvidenceCollection { task_id: ... }`.
// Anything else becomes Unknown so no task ID or failure text is exposed.
func (p *AttestationDevicePhase) FromCoreState(state string) {
	name := state
	cut := strings.IndexAny(name, "( {")
	if cut >= 0 {
		name = name[:cut]
	}
	for _, known := range knownAttestationDevicePhases {
		if string(known) == name {
			*p = known
			return
		}
	}
	*p = AttestationDevicePhaseUnknown
}

// AttestationCancellationTarget is the latest operator request for a job.
type AttestationCancellationTarget string

// Cancellation targets.
const (
	AttestationCancellationTargetWaive AttestationCancellationTarget = "Waive"
	AttestationCancellationTargetFail  AttestationCancellationTarget = "Fail"
)

// APIAttestationDevice is one device row of a retained job.
type APIAttestationDevice struct {
	// MachineID is the machine the device belongs to
	MachineID string `json:"machineId"`
	// DeviceID is the device's ComponentIntegrity ID
	DeviceID string `json:"deviceId"`
	// Phase is the device's attestation progress or result
	Phase AttestationDevicePhase `json:"phase"`
	// StartedAt is when the device was scheduled
	StartedAt time.Time `json:"startedAt"`
	// CompletedAt is when the device finished; null while unfinished
	CompletedAt *time.Time `json:"completedAt"`
	// CancellationRequestedAt is the latest waive or fail request; null when none
	CancellationRequestedAt *time.Time `json:"cancellationRequestedAt"`
	// CancellationTarget is the latest waive or fail request's target; null when none
	CancellationTarget *AttestationCancellationTarget `json:"cancellationTarget"`
}

// APIAttestationJob is one retained job's devices.
type APIAttestationJob struct {
	// JobID identifies the job
	JobID string `json:"jobId"`
	// Devices are the job's device rows, in no particular order
	Devices []APIAttestationDevice `json:"devices"`
}

// FromProto sets the job from Core. A successful reply for a retained job
// always has at least one device; an empty one cannot be told apart from a
// broken reply, so it fails.
func (m *APIAttestationJob) FromProto(jobID string, p *corev1.SpdmGetAttestationResponse) error {
	if len(p.GetAttestationsDetails()) == 0 {
		return errors.New("attestation job reply has no devices")
	}
	devices := make([]APIAttestationDevice, 0, len(p.GetAttestationsDetails()))
	for _, pd := range p.GetAttestationsDetails() {
		if pd.GetMachineId().GetId() == "" || pd.GetDeviceId() == "" {
			return errors.New("attestation device has no machine or device ID")
		}
		startedAt, ok := requiredTime(pd.GetStartedAt())
		if !ok {
			return errors.New("attestation device has no valid start time")
		}
		device := APIAttestationDevice{
			MachineID: pd.GetMachineId().GetId(),
			DeviceID:  pd.GetDeviceId(),
			StartedAt: startedAt,
		}
		device.Phase.FromCoreState(pd.GetState())
		device.CompletedAt, ok = optionalTime(pd.GetCompletedAt())
		if !ok {
			return errors.New("attestation device has an invalid completion time")
		}
		device.CancellationRequestedAt, ok = optionalTime(pd.GetCancelledAt())
		if !ok {
			return errors.New("attestation device has an invalid cancellation time")
		}
		if pd.CancellationTarget != nil {
			var target AttestationCancellationTarget
			switch pd.GetCancellationTarget() {
			case corev1.SpdmCancellationTarget_SPDM_CANCELLATION_TARGET_WAIVE:
				target = AttestationCancellationTargetWaive
			case corev1.SpdmCancellationTarget_SPDM_CANCELLATION_TARGET_FAIL:
				target = AttestationCancellationTargetFail
			default:
				return fmt.Errorf("attestation device has unknown cancellation target %d", pd.GetCancellationTarget())
			}
			device.CancellationTarget = &target
		}
		devices = append(devices, device)
	}
	*m = APIAttestationJob{JobID: jobID, Devices: devices}
	return nil
}

// attestationCancellationTargets lists every accepted job action.
var attestationCancellationTargets = []AttestationCancellationTarget{AttestationCancellationTargetWaive, AttestationCancellationTargetFail}

// APIAttestationJobActionRequest asks Core to waive or fail every retained
// device of one attestation job.
type APIAttestationJobActionRequest struct {
	// SiteID is the Site holding the job
	SiteID string `json:"siteId"`
	// Action selects whether every retained device ends as Waived or Failed
	Action AttestationCancellationTarget `json:"action"`
	// JobID comes from the request path
	JobID string `json:"-"`
}

// Validate checks the request before any lookup.
func (r *APIAttestationJobActionRequest) Validate() error {
	return validation.Errors{
		"siteId": validation.Validate(r.SiteID, requiredUUIDRules...),
		"action": validation.Validate(r.Action, validation.Required.Error(validationErrorValueRequired), oneOf(attestationCancellationTargets...)),
		"jobId":  validation.Validate(r.JobID, requiredUUIDRules...),
	}.Filter()
}

// ToProto converts a validated request.
func (r *APIAttestationJobActionRequest) ToProto() *corev1.UUID {
	return &corev1.UUID{Value: r.JobID}
}

// AttestationStatusOrderByMachineIDAsc is the only supported, and the default,
// order for listing fleet attestation statuses.
const AttestationStatusOrderByMachineIDAsc = "MACHINE_ID_ASC"

// AttestationMachineType selects which machines a fleet listing covers.
type AttestationMachineType string

// Fleet machine types.
const (
	AttestationMachineTypeHost AttestationMachineType = "Host"
	AttestationMachineTypeDpu  AttestationMachineType = "Dpu"
)

// attestationMachineTypes lists every accepted machine type filter value.
var attestationMachineTypes = []AttestationMachineType{AttestationMachineTypeHost, AttestationMachineTypeDpu}

// APIAttestationFleetRequest lists a Site's predicted attestation status per
// machine, one cursor page at a time.
type APIAttestationFleetRequest struct {
	// SiteID is the Site to read from
	SiteID string `query:"siteId" json:"siteId"`
	// Status keeps machines whose latest controller job has this status
	Status *AttestationStatus `query:"status" json:"status"`
	// MachineType keeps hosts or DPUs; every type when omitted
	MachineType *AttestationMachineType `query:"machineType" json:"machineType"`
	// PageSize caps the page; the Site's limit (default 100) when omitted
	PageSize *uint32 `query:"pageSize" json:"pageSize"`
	// PageToken continues from a previous page's nextPageToken
	PageToken string `query:"pageToken" json:"pageToken"`
	// OrderBy accepts only MACHINE_ID_ASC, the default
	OrderBy *string `query:"orderBy" json:"orderBy"`
}

// Validate checks the request before any lookup.
func (r *APIAttestationFleetRequest) Validate() error {
	return validation.Errors{
		"siteId":      validation.Validate(r.SiteID, requiredUUIDRules...),
		"status":      validation.Validate(r.Status, validation.NilOrNotEmpty.Error(validationErrorNotEmpty), oneOf(attestationStatuses...)),
		"machineType": validation.Validate(r.MachineType, validation.NilOrNotEmpty.Error(validationErrorNotEmpty), oneOf(attestationMachineTypes...)),
		"pageSize":    validation.Validate(r.PageSize, validation.By(uint32PtrRange(1, pagination.MaxPageSize))),
		"orderBy":     validation.Validate(r.OrderBy, validation.NilOrNotEmpty.Error(validationErrorNotEmpty), validation.In(AttestationStatusOrderByMachineIDAsc).Error(fmt.Sprintf("must be %s", AttestationStatusOrderByMachineIDAsc))),
	}.Filter()
}

// ToProto converts a validated request.
func (r *APIAttestationFleetRequest) ToProto() *corev1.ListMachineAttestationStatusesRequest {
	fleet := &corev1.SpdmMachineAttestationFleetRequest{PageToken: r.PageToken}
	if r.PageSize != nil {
		fleet.PageSize = *r.PageSize
	}
	if r.Status != nil {
		status := r.Status.ToProto()
		fleet.AttestationStatus = &status
	}
	if r.MachineType != nil {
		machineType := corev1.MachineType_HOST
		if *r.MachineType == AttestationMachineTypeDpu {
			machineType = corev1.MachineType_DPU
		}
		fleet.MachineType = &machineType
	}
	return &corev1.ListMachineAttestationStatusesRequest{
		Target: &corev1.ListMachineAttestationStatusesRequest_Fleet{Fleet: fleet},
	}
}

// APIAttestationFleetPage is one cursor page of fleet attestation statuses.
type APIAttestationFleetPage struct {
	// Statuses are ordered by ascending machine ID
	Statuses []APIMachineAttestationStatus `json:"statuses"`
	// NextPageToken continues the listing; empty on the last page
	NextPageToken string `json:"nextPageToken"`
}

// FromProto sets the page from Core. Fleet rows are predictions, so a
// selection reason must be absent.
func (m *APIAttestationFleetPage) FromProto(p *corev1.ListMachineAttestationStatusesResponse) error {
	out := APIAttestationFleetPage{Statuses: make([]APIMachineAttestationStatus, 0, len(p.GetStatuses())), NextPageToken: p.GetNextPageToken()}
	for _, ps := range p.GetStatuses() {
		var row APIMachineAttestationStatus
		err := row.fromProto(ps)
		if err != nil {
			return err
		}
		if row.AttesterSelectionStatus != nil {
			return fmt.Errorf("fleet attestation status for %s has a live selection status", row.MachineID)
		}
		out.Statuses = append(out.Statuses, row)
	}
	*m = out
	return nil
}

const (
	// MachineAttestationTriggerMaxRedfishTimeoutSecs bounds a trigger's Redfish
	// waits so scheduling finishes inside the proxy's activity deadline.
	MachineAttestationTriggerMaxRedfishTimeoutSecs = 10
	// MachineAttestationStatusMaxRedfishTimeoutSecs bounds a live assessment so
	// it finishes inside the proxy's activity deadline.
	MachineAttestationStatusMaxRedfishTimeoutSecs = 35
)

// AttestationSchedulingOutcome says why a trigger scheduled what it did.
type AttestationSchedulingOutcome string

// Scheduling outcomes reported by the profile-based trigger.
const (
	AttestationSchedulingOutcomeScheduled            AttestationSchedulingOutcome = "Scheduled"
	AttestationSchedulingOutcomeAttestationDisabled  AttestationSchedulingOutcome = "AttestationDisabled"
	AttestationSchedulingOutcomeNoAttestersFound     AttestationSchedulingOutcome = "NoAttestersFound"
	AttestationSchedulingOutcomePolicyMatchedNothing AttestationSchedulingOutcome = "PolicyMatchedNothing"
	AttestationSchedulingOutcomeClassNotRecorded     AttestationSchedulingOutcome = "ClassNotRecorded"
	AttestationSchedulingOutcomeNoProfile            AttestationSchedulingOutcome = "NoProfile"
	AttestationSchedulingOutcomePartiallySatisfied   AttestationSchedulingOutcome = "PartiallySatisfied"
)

// APIMachineAttestationTriggerRequest schedules profile-based attestation of
// one machine's devices.
type APIMachineAttestationTriggerRequest struct {
	// MachineID comes from the request path
	MachineID string `json:"-"`
	// RedfishTimeoutSecs bounds each Redfish wait while discovering attesters
	RedfishTimeoutSecs *uint32 `json:"redfishTimeoutSecs"`
}

// Validate checks the request before any lookup.
func (r *APIMachineAttestationTriggerRequest) Validate() error {
	return validation.Errors{
		"machineId": validation.Validate(r.MachineID, validation.By(validateAttestationMachineID)),
		"redfishTimeoutSecs": validation.Validate(r.RedfishTimeoutSecs,
			validation.NotNil.Error(validationErrorValueRequired),
			validation.By(uint32PtrRange(1, MachineAttestationTriggerMaxRedfishTimeoutSecs)),
		),
	}.Filter()
}

// ToProto converts a validated request. No attester override is sent: this
// route schedules only what the machine's profile selects.
func (r *APIMachineAttestationTriggerRequest) ToProto() *corev1.SpdmMachineAttestationTriggerRequest {
	return &corev1.SpdmMachineAttestationTriggerRequest{
		MachineId:          &corev1.MachineId{Id: r.MachineID},
		RedfishTimeoutSecs: *r.RedfishTimeoutSecs,
	}
}

// APIMachineAttestationTrigger is the scheduling receipt for one trigger.
type APIMachineAttestationTrigger struct {
	// MachineID is the machine the receipt describes
	MachineID string `json:"machineId"`
	// Outcome says why the trigger scheduled what it did
	Outcome AttestationSchedulingOutcome `json:"outcome"`
	// ResolvedHardwareClass is the class recorded for the machine's BMC; empty when none is recorded
	ResolvedHardwareClass string `json:"resolvedHardwareClass"`
	// UsedAnyFallback is true when the "any" profile supplied the policy
	UsedAnyFallback bool `json:"usedAnyFallback"`
	// ProfileVersion is the version of the profile that decided this trigger; null when no profile applied
	ProfileVersion *string `json:"profileVersion"`
	// DevicesUnderAttestation counts the devices scheduled by this trigger
	DevicesUnderAttestation int32 `json:"devicesUnderAttestation"`
	// JobID identifies the scheduled job; null when nothing was scheduled
	JobID *string `json:"jobId"`
	// StartedAt is when the scheduled devices were written; null when nothing was scheduled
	StartedAt *time.Time `json:"startedAt"`
	// AttesterIDs are the scheduled attesters in ascending order
	AttesterIDs []string `json:"attesterIds"`
}

// FromProto sets the receipt from Core for the requested machine, failing
// when the receipt contradicts itself or the profile-only request.
func (m *APIMachineAttestationTrigger) FromProto(machineID string, p *corev1.SpdmMachineAttestationTriggerResponse) error {
	if p == nil {
		return errors.New("trigger receipt is missing")
	}
	if p.GetMachineId().GetId() != machineID {
		return errors.New("trigger receipt is for a different machine")
	}
	if p.AttesterIdRegex != nil {
		return errors.New("trigger receipt reports an attester override that was not requested")
	}
	out := APIMachineAttestationTrigger{
		MachineID:               machineID,
		ResolvedHardwareClass:   p.GetResolvedHardwareClass(),
		UsedAnyFallback:         p.GetUsedAnyFallback(),
		ProfileVersion:          p.ProfileVersion,
		DevicesUnderAttestation: p.GetDevicesUnderAttestation(),
		AttesterIDs:             slices.Clone(p.GetAttesterIds()),
	}
	if out.AttesterIDs == nil {
		out.AttesterIDs = []string{}
	}

	scheduled := false
	versioned := true
	switch p.GetOutcome() {
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_SCHEDULED:
		out.Outcome, scheduled = AttestationSchedulingOutcomeScheduled, true
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_PARTIALLY_SATISFIED:
		out.Outcome, scheduled = AttestationSchedulingOutcomePartiallySatisfied, true
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_ATTESTATION_DISABLED:
		out.Outcome = AttestationSchedulingOutcomeAttestationDisabled
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_NO_ATTESTERS_FOUND:
		out.Outcome = AttestationSchedulingOutcomeNoAttestersFound
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_POLICY_MATCHED_NOTHING:
		out.Outcome = AttestationSchedulingOutcomePolicyMatchedNothing
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_CLASS_NOT_RECORDED:
		out.Outcome, versioned = AttestationSchedulingOutcomeClassNotRecorded, false
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_NO_PROFILE:
		out.Outcome, versioned = AttestationSchedulingOutcomeNoProfile, false
	default:
		return fmt.Errorf("trigger receipt has unsupported outcome %d", p.GetOutcome())
	}

	if versioned && p.GetProfileVersion() == "" {
		return fmt.Errorf("trigger receipt with outcome %s has no profile version", out.Outcome)
	}
	if !versioned && (p.ProfileVersion != nil || out.UsedAnyFallback) {
		return fmt.Errorf("trigger receipt with outcome %s names a deciding profile", out.Outcome)
	}

	if !scheduled {
		if out.DevicesUnderAttestation != 0 || len(out.AttesterIDs) != 0 || p.StartedAt != nil || p.JobId != nil {
			return fmt.Errorf("trigger receipt with outcome %s reports scheduled work", out.Outcome)
		}
		*m = out
		return nil
	}

	if out.DevicesUnderAttestation <= 0 || int(out.DevicesUnderAttestation) != len(out.AttesterIDs) {
		return errors.New("trigger receipt device count does not match its attesters")
	}
	if !slices.IsSorted(out.AttesterIDs) || slices.Contains(out.AttesterIDs, "") {
		return errors.New("trigger receipt attesters are not sorted nonempty IDs")
	}
	startedAt, ok := requiredTime(p.GetStartedAt())
	if !ok {
		return errors.New("trigger receipt has no valid start time")
	}
	out.StartedAt = &startedAt
	jobID, err := uuid.Parse(p.GetJobId().GetValue())
	if err != nil || jobID == uuid.Nil {
		return errors.New("trigger receipt has no valid job ID")
	}
	jobIDStr := jobID.String()
	out.JobID = &jobIDStr
	*m = out
	return nil
}

// AttesterSelectionStatus says why current policy and inventory select the
// attesters a live assessment covers.
type AttesterSelectionStatus string

// Attester selection statuses.
const (
	AttesterSelectionStatusSelected             AttesterSelectionStatus = "Selected"
	AttesterSelectionStatusPartiallySatisfied   AttesterSelectionStatus = "PartiallySatisfied"
	AttesterSelectionStatusDisabled             AttesterSelectionStatus = "Disabled"
	AttesterSelectionStatusNoAttestersFound     AttesterSelectionStatus = "NoAttestersFound"
	AttesterSelectionStatusPolicyMatchedNothing AttesterSelectionStatus = "PolicyMatchedNothing"
	AttesterSelectionStatusClassNotRecorded     AttesterSelectionStatus = "ClassNotRecorded"
	AttesterSelectionStatusNoProfile            AttesterSelectionStatus = "NoProfile"
)

// FromProto sets the selection status from Core, failing for the unset
// sentinel and numbers this REST does not know.
func (s *AttesterSelectionStatus) FromProto(p corev1.SpdmAttesterSelectionStatus) error {
	switch p {
	case corev1.SpdmAttesterSelectionStatus_SPDM_ATTESTER_SELECTION_STATUS_SELECTED:
		*s = AttesterSelectionStatusSelected
	case corev1.SpdmAttesterSelectionStatus_SPDM_ATTESTER_SELECTION_STATUS_PARTIALLY_SATISFIED:
		*s = AttesterSelectionStatusPartiallySatisfied
	case corev1.SpdmAttesterSelectionStatus_SPDM_ATTESTER_SELECTION_STATUS_DISABLED:
		*s = AttesterSelectionStatusDisabled
	case corev1.SpdmAttesterSelectionStatus_SPDM_ATTESTER_SELECTION_STATUS_NO_ATTESTERS_FOUND:
		*s = AttesterSelectionStatusNoAttestersFound
	case corev1.SpdmAttesterSelectionStatus_SPDM_ATTESTER_SELECTION_STATUS_POLICY_MATCHED_NOTHING:
		*s = AttesterSelectionStatusPolicyMatchedNothing
	case corev1.SpdmAttesterSelectionStatus_SPDM_ATTESTER_SELECTION_STATUS_CLASS_NOT_RECORDED:
		*s = AttesterSelectionStatusClassNotRecorded
	case corev1.SpdmAttesterSelectionStatus_SPDM_ATTESTER_SELECTION_STATUS_NO_PROFILE:
		*s = AttesterSelectionStatusNoProfile
	default:
		return fmt.Errorf("unknown attester selection status %d", p)
	}
	return nil
}

// APIMachineAttestationStatusRequest assesses one machine live.
type APIMachineAttestationStatusRequest struct {
	// MachineID comes from the request path
	MachineID string `json:"-"`
	// RedfishTimeoutSecs bounds the whole assessment; Core uses 30 when omitted
	RedfishTimeoutSecs *uint32 `query:"redfishTimeoutSecs" json:"-"`
}

// Validate checks the request before any lookup.
func (r *APIMachineAttestationStatusRequest) Validate() error {
	return validation.Errors{
		"machineId": validation.Validate(r.MachineID, validation.By(validateAttestationMachineID)),
		"redfishTimeoutSecs": validation.Validate(r.RedfishTimeoutSecs,
			validation.By(uint32PtrRange(1, MachineAttestationStatusMaxRedfishTimeoutSecs)),
		),
	}.Filter()
}

// ToProto converts a validated request.
func (r *APIMachineAttestationStatusRequest) ToProto() *corev1.ListMachineAttestationStatusesRequest {
	return &corev1.ListMachineAttestationStatusesRequest{
		Target: &corev1.ListMachineAttestationStatusesRequest_Machine{
			Machine: &corev1.SpdmMachineAttestationMachineRequest{
				MachineId:          &corev1.MachineId{Id: r.MachineID},
				RedfishTimeoutSecs: r.RedfishTimeoutSecs,
			},
		},
	}
}

// APIMachineAttestationStatus is one machine's attestation status.
type APIMachineAttestationStatus struct {
	// MachineID is the machine the status describes
	MachineID string `json:"machineId"`
	// AttestationStatus aggregates the covered devices; null when unknown or when no attester is selected
	AttestationStatus *AttestationStatus `json:"attestationStatus"`
	// AttesterSelectionStatus explains the live selection; null for fleet predictions
	AttesterSelectionStatus *AttesterSelectionStatus `json:"attesterSelectionStatus"`
}

// fromProto sets the row from Core, validating present enums.
func (m *APIMachineAttestationStatus) fromProto(p *corev1.SpdmMachineAttestationStatus) error {
	if p.GetMachineId().GetId() == "" {
		return errors.New("attestation status has no machine ID")
	}
	out := APIMachineAttestationStatus{MachineID: p.GetMachineId().GetId()}
	if p.AttestationStatus != nil {
		var status AttestationStatus
		err := status.FromProto(p.GetAttestationStatus())
		if err != nil {
			return err
		}
		out.AttestationStatus = &status
	}
	if p.AttesterSelectionStatus != nil {
		var selection AttesterSelectionStatus
		err := selection.FromProto(p.GetAttesterSelectionStatus())
		if err != nil {
			return err
		}
		out.AttesterSelectionStatus = &selection
	}
	*m = out
	return nil
}

// FromProto sets the live assessment for the requested machine. Core must
// return exactly that machine, with a selection reason and no continuation.
func (m *APIMachineAttestationStatus) FromProto(machineID string, p *corev1.ListMachineAttestationStatusesResponse) error {
	if p == nil || len(p.GetStatuses()) != 1 || p.GetNextPageToken() != "" {
		return errors.New("live attestation status must contain exactly one machine")
	}
	var out APIMachineAttestationStatus
	err := out.fromProto(p.GetStatuses()[0])
	if err != nil {
		return err
	}
	if out.MachineID != machineID {
		return errors.New("live attestation status is for a different machine")
	}
	if out.AttesterSelectionStatus == nil {
		return errors.New("live attestation status has no attester selection status")
	}
	*m = out
	return nil
}
