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

// cancellationTargetFromProto converts an optional operator request, failing
// for numbers this REST does not know.
func cancellationTargetFromProto(p *corev1.SpdmCancellationTarget) (*AttestationCancellationTarget, error) {
	if p == nil {
		return nil, nil
	}
	var target AttestationCancellationTarget
	switch *p {
	case corev1.SpdmCancellationTarget_SPDM_CANCELLATION_TARGET_WAIVE:
		target = AttestationCancellationTargetWaive
	case corev1.SpdmCancellationTarget_SPDM_CANCELLATION_TARGET_FAIL:
		target = AttestationCancellationTargetFail
	default:
		return nil, fmt.Errorf("unknown cancellation target %d", *p)
	}
	return &target, nil
}

// AttestationFailureCategory says what kind of failure an attester had. The
// list is fixed, so a client can handle every value.
type AttestationFailureCategory string

// Failure categories.
const (
	AttestationFailureCategoryAttester          AttestationFailureCategory = "Attester"
	AttestationFailureCategoryVerifier          AttestationFailureCategory = "Verifier"
	AttestationFailureCategoryEvidence          AttestationFailureCategory = "Evidence"
	AttestationFailureCategoryAttestationResult AttestationFailureCategory = "AttestationResult"
	AttestationFailureCategoryOperator          AttestationFailureCategory = "Operator"
	AttestationFailureCategoryUnknown           AttestationFailureCategory = "Unknown"
)

// FromProto sets the category from Core, failing for the unset sentinel and
// numbers this REST does not know.
func (c *AttestationFailureCategory) FromProto(p corev1.SpdmFailureCategory) error {
	switch p {
	case corev1.SpdmFailureCategory_SPDM_FAILURE_CATEGORY_ATTESTER:
		*c = AttestationFailureCategoryAttester
	case corev1.SpdmFailureCategory_SPDM_FAILURE_CATEGORY_VERIFIER:
		*c = AttestationFailureCategoryVerifier
	case corev1.SpdmFailureCategory_SPDM_FAILURE_CATEGORY_EVIDENCE:
		*c = AttestationFailureCategoryEvidence
	case corev1.SpdmFailureCategory_SPDM_FAILURE_CATEGORY_ATTESTATION_RESULT:
		*c = AttestationFailureCategoryAttestationResult
	case corev1.SpdmFailureCategory_SPDM_FAILURE_CATEGORY_OPERATOR:
		*c = AttestationFailureCategoryOperator
	case corev1.SpdmFailureCategory_SPDM_FAILURE_CATEGORY_UNKNOWN:
		*c = AttestationFailureCategoryUnknown
	default:
		return fmt.Errorf("unknown failure category %d", p)
	}
	return nil
}

// AttestationFailureReason says why an attester failed. The list can grow;
// a client acts on the category for a reason it does not know.
type AttestationFailureReason string

// Failure reasons, grouped by category.
const (
	AttestationFailureReasonCertificateLinkMissing     AttestationFailureReason = "CertificateLinkMissing"
	AttestationFailureReasonEvidenceLinkMissing        AttestationFailureReason = "EvidenceLinkMissing"
	AttestationFailureReasonFirmwareVersionUnavailable AttestationFailureReason = "FirmwareVersionUnavailable"
	AttestationFailureReasonEvidenceCollectionFailed   AttestationFailureReason = "EvidenceCollectionFailed"
	AttestationFailureReasonRedfishRetriesExhausted    AttestationFailureReason = "RedfishRetriesExhausted"
	AttestationFailureReasonVerifierRetriesExhausted   AttestationFailureReason = "VerifierRetriesExhausted"
	AttestationFailureReasonVerifierRequestRejected    AttestationFailureReason = "VerifierRequestRejected"
	AttestationFailureReasonVerifierRejectedEvidence   AttestationFailureReason = "VerifierRejectedEvidence"
	AttestationFailureReasonNonceMismatch              AttestationFailureReason = "NonceMismatch"
	AttestationFailureReasonResultSignatureInvalid     AttestationFailureReason = "ResultSignatureInvalid"
	AttestationFailureReasonResultExpired              AttestationFailureReason = "ResultExpired"
	AttestationFailureReasonResultIssuerMismatch       AttestationFailureReason = "ResultIssuerMismatch"
	AttestationFailureReasonResultMalformed            AttestationFailureReason = "ResultMalformed"
	AttestationFailureReasonFailedByOperator           AttestationFailureReason = "FailedByOperator"
)

// attestationFailureReasons maps each Core reason this REST knows.
var attestationFailureReasons = map[corev1.SpdmFailureReason]AttestationFailureReason{
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_CERTIFICATE_LINK_MISSING:     AttestationFailureReasonCertificateLinkMissing,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_EVIDENCE_LINK_MISSING:        AttestationFailureReasonEvidenceLinkMissing,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_FIRMWARE_VERSION_UNAVAILABLE: AttestationFailureReasonFirmwareVersionUnavailable,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_EVIDENCE_COLLECTION_FAILED:   AttestationFailureReasonEvidenceCollectionFailed,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_REDFISH_RETRIES_EXHAUSTED:    AttestationFailureReasonRedfishRetriesExhausted,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_VERIFIER_RETRIES_EXHAUSTED:   AttestationFailureReasonVerifierRetriesExhausted,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_VERIFIER_REQUEST_REJECTED:    AttestationFailureReasonVerifierRequestRejected,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_VERIFIER_REJECTED_EVIDENCE:   AttestationFailureReasonVerifierRejectedEvidence,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_NONCE_MISMATCH:               AttestationFailureReasonNonceMismatch,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_RESULT_SIGNATURE_INVALID:     AttestationFailureReasonResultSignatureInvalid,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_RESULT_EXPIRED:               AttestationFailureReasonResultExpired,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_RESULT_ISSUER_MISMATCH:       AttestationFailureReasonResultIssuerMismatch,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_RESULT_MALFORMED:             AttestationFailureReasonResultMalformed,
	corev1.SpdmFailureReason_SPDM_FAILURE_REASON_FAILED_BY_OPERATOR:           AttestationFailureReasonFailedByOperator,
}

// failureFromProto converts an optional failure category and reason. A reason
// needs a category. A reason this REST does not know becomes null, which
// leaves the client to act on the category, as it would for category Unknown.
func failureFromProto(category *corev1.SpdmFailureCategory, reason *corev1.SpdmFailureReason) (*AttestationFailureCategory, *AttestationFailureReason, error) {
	if category == nil {
		if reason != nil {
			return nil, nil, errors.New("failure reason has no category")
		}
		return nil, nil, nil
	}
	var c AttestationFailureCategory
	err := c.FromProto(*category)
	if err != nil {
		return nil, nil, err
	}
	if reason == nil {
		return &c, nil, nil
	}
	r, known := attestationFailureReasons[*reason]
	if !known {
		return &c, nil, nil
	}
	return &c, &r, nil
}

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
	// FailureCategory says what kind of failure the device had; null when it did not fail
	FailureCategory *AttestationFailureCategory `json:"failureCategory"`
	// FailureReason says why the device failed; null when it did not fail or no reason is known
	FailureReason *AttestationFailureReason `json:"failureReason"`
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
		var err error
		device.CancellationTarget, err = cancellationTargetFromProto(pd.CancellationTarget)
		if err != nil {
			return fmt.Errorf("attestation device: %w", err)
		}
		device.FailureCategory, device.FailureReason, err = failureFromProto(pd.FailureCategory, pd.FailureReason)
		if err != nil {
			return fmt.Errorf("attestation device: %w", err)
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
	// The attester override outcomes appear only in a Machine's stored
	// scheduling decision, never in a profile-based trigger receipt.
	AttestationSchedulingOutcomeAttesterOverrideMatchedNothing AttestationSchedulingOutcome = "AttesterOverrideMatchedNothing"
	AttestationSchedulingOutcomeAttesterOverrideScheduled      AttestationSchedulingOutcome = "AttesterOverrideScheduled"
)

// FromProto sets the outcome from Core, failing for the unset sentinel and
// numbers this REST does not know.
func (o *AttestationSchedulingOutcome) FromProto(p corev1.SpdmSchedulingOutcome) error {
	switch p {
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_SCHEDULED:
		*o = AttestationSchedulingOutcomeScheduled
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_PARTIALLY_SATISFIED:
		*o = AttestationSchedulingOutcomePartiallySatisfied
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_ATTESTATION_DISABLED:
		*o = AttestationSchedulingOutcomeAttestationDisabled
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_NO_ATTESTERS_FOUND:
		*o = AttestationSchedulingOutcomeNoAttestersFound
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_POLICY_MATCHED_NOTHING:
		*o = AttestationSchedulingOutcomePolicyMatchedNothing
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_CLASS_NOT_RECORDED:
		*o = AttestationSchedulingOutcomeClassNotRecorded
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_NO_PROFILE:
		*o = AttestationSchedulingOutcomeNoProfile
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_ATTESTER_OVERRIDE_MATCHED_NOTHING:
		*o = AttestationSchedulingOutcomeAttesterOverrideMatchedNothing
	case corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_ATTESTER_OVERRIDE_SCHEDULED:
		*o = AttestationSchedulingOutcomeAttesterOverrideScheduled
	default:
		return fmt.Errorf("unsupported outcome %d", p)
	}
	return nil
}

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

	err := out.Outcome.FromProto(p.GetOutcome())
	if err != nil {
		return fmt.Errorf("trigger receipt: %w", err)
	}
	scheduled := false
	versioned := true
	switch out.Outcome {
	case AttestationSchedulingOutcomeScheduled, AttestationSchedulingOutcomePartiallySatisfied:
		scheduled = true
	case AttestationSchedulingOutcomeClassNotRecorded, AttestationSchedulingOutcomeNoProfile:
		versioned = false
	case AttestationSchedulingOutcomeAttesterOverrideMatchedNothing, AttestationSchedulingOutcomeAttesterOverrideScheduled:
		return fmt.Errorf("trigger receipt has unsupported outcome %s", out.Outcome)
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
	jobID, parseErr := uuid.Parse(p.GetJobId().GetValue())
	if parseErr != nil || jobID == uuid.Nil {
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

// AttestationStandingWaiverMaxReasonLength bounds a standing waiver's reason,
// in characters. Core stores the reason unbounded and repeats it in every
// failure alert message of the Machine.
const AttestationStandingWaiverMaxReasonLength = 1024

// APIAttestationMachineRequest names one Machine from the request path.
type APIAttestationMachineRequest struct {
	// MachineID comes from the request path
	MachineID string `json:"-"`
}

// Validate checks the request before any lookup.
func (r *APIAttestationMachineRequest) Validate() error {
	return validation.Errors{
		"machineId": validation.Validate(r.MachineID, validation.By(validateAttestationMachineID)),
	}.Filter()
}

// ToProto converts a validated request.
func (r *APIAttestationMachineRequest) ToProto() *corev1.MachineId {
	return &corev1.MachineId{Id: r.MachineID}
}

// APIAttestationStandingWaiverRequest sets a Machine's standing waiver.
type APIAttestationStandingWaiverRequest struct {
	// MachineID comes from the request path
	MachineID string `json:"-"`
	// Reason says why the Machine's attestation failures are waived
	Reason string `json:"reason"`
}

// Validate checks the request before any lookup.
func (r *APIAttestationStandingWaiverRequest) Validate() error {
	return validation.Errors{
		"machineId": validation.Validate(r.MachineID, validation.By(validateAttestationMachineID)),
		"reason": validation.Validate(r.Reason,
			validation.Required.Error(validationErrorValueRequired),
			validation.RuneLength(1, AttestationStandingWaiverMaxReasonLength),
			validation.By(validateNoNUL),
		),
	}.Filter()
}

// ToProto converts a validated request.
func (r *APIAttestationStandingWaiverRequest) ToProto() *corev1.SetAttestationStandingWaiverRequest {
	return &corev1.SetAttestationStandingWaiverRequest{
		MachineId: &corev1.MachineId{Id: r.MachineID},
		Reason:    r.Reason,
	}
}

// APIAttestationStandingWaiver is an admin's waiver of a Machine's
// attestation failures, in effect until it is cleared.
type APIAttestationStandingWaiver struct {
	// SetBy is the name the Site recorded for the caller who set the waiver
	SetBy string `json:"setBy"`
	// SetAt is when the waiver was set
	SetAt time.Time `json:"setAt"`
	// Reason says why the failures are waived
	Reason string `json:"reason"`
}

// FromProto sets the waiver from Core, failing without a valid set time or a
// reason, which Core never stores empty.
func (m *APIAttestationStandingWaiver) FromProto(p *corev1.AttestationStandingWaiver) error {
	if p == nil {
		return errors.New("standing waiver is missing")
	}
	setAt, ok := requiredTime(p.GetSetAt())
	if !ok {
		return errors.New("standing waiver has no valid set time")
	}
	if p.GetReason() == "" {
		return errors.New("standing waiver has no reason")
	}
	*m = APIAttestationStandingWaiver{SetBy: p.GetSetBy(), SetAt: setAt, Reason: p.GetReason()}
	return nil
}

// MachineAttestationStateStatus is a Machine's attestation status in its
// attestation state. It adds NotAttested and SpdmDisabled to
// AttestationStatus; the job and fleet APIs never return those.
type MachineAttestationStateStatus string

// Machine attestation state statuses.
const (
	MachineAttestationStateStatusInProgress   MachineAttestationStateStatus = "InProgress"
	MachineAttestationStateStatusWaived       MachineAttestationStateStatus = "Waived"
	MachineAttestationStateStatusPassed       MachineAttestationStateStatus = "Passed"
	MachineAttestationStateStatusFailed       MachineAttestationStateStatus = "Failed"
	MachineAttestationStateStatusNotAttested  MachineAttestationStateStatus = "NotAttested"
	MachineAttestationStateStatusSpdmDisabled MachineAttestationStateStatus = "SpdmDisabled"
)

// FromProto sets the status from Core, failing for numbers this REST does not
// know. The deprecated CANCELLED alias has Waived's number and maps to Waived.
func (s *MachineAttestationStateStatus) FromProto(p corev1.SpdmAttestationStatus) error {
	switch p {
	case corev1.SpdmAttestationStatus_SPDM_ATT_IN_PROGRESS:
		*s = MachineAttestationStateStatusInProgress
	case corev1.SpdmAttestationStatus_SPDM_ATT_WAIVED:
		*s = MachineAttestationStateStatusWaived
	case corev1.SpdmAttestationStatus_SPDM_ATT_PASSED:
		*s = MachineAttestationStateStatusPassed
	case corev1.SpdmAttestationStatus_SPDM_ATT_FAILED:
		*s = MachineAttestationStateStatusFailed
	case corev1.SpdmAttestationStatus_SPDM_ATT_NOT_ATTESTED:
		*s = MachineAttestationStateStatusNotAttested
	case corev1.SpdmAttestationStatus_SPDM_ATT_SPDM_DISABLED:
		*s = MachineAttestationStateStatusSpdmDisabled
	default:
		return fmt.Errorf("unknown attestation status %d", p)
	}
	return nil
}

// AttestationNotAttestedReason says why a Machine is not attested.
type AttestationNotAttestedReason string

// Not-attested reasons.
const (
	AttestationNotAttestedReasonMachineRemoved       AttestationNotAttestedReason = "MachineRemoved"
	AttestationNotAttestedReasonNoDecision           AttestationNotAttestedReason = "NoDecision"
	AttestationNotAttestedReasonNoProfile            AttestationNotAttestedReason = "NoProfile"
	AttestationNotAttestedReasonClassNotRecorded     AttestationNotAttestedReason = "ClassNotRecorded"
	AttestationNotAttestedReasonAttestationDisabled  AttestationNotAttestedReason = "AttestationDisabled"
	AttestationNotAttestedReasonNoAttestersFound     AttestationNotAttestedReason = "NoAttestersFound"
	AttestationNotAttestedReasonPolicyMatchedNothing AttestationNotAttestedReason = "PolicyMatchedNothing"
	AttestationNotAttestedReasonPartiallySatisfied   AttestationNotAttestedReason = "PartiallySatisfied"
	AttestationNotAttestedReasonNoResult             AttestationNotAttestedReason = "NoResult"
)

// attestationNotAttestedReasons maps each Core reason this REST knows.
var attestationNotAttestedReasons = map[corev1.AttestationNotAttestedReason]AttestationNotAttestedReason{
	corev1.AttestationNotAttestedReason_ATTESTATION_NOT_ATTESTED_REASON_MACHINE_REMOVED:        AttestationNotAttestedReasonMachineRemoved,
	corev1.AttestationNotAttestedReason_ATTESTATION_NOT_ATTESTED_REASON_NO_DECISION:            AttestationNotAttestedReasonNoDecision,
	corev1.AttestationNotAttestedReason_ATTESTATION_NOT_ATTESTED_REASON_NO_PROFILE:             AttestationNotAttestedReasonNoProfile,
	corev1.AttestationNotAttestedReason_ATTESTATION_NOT_ATTESTED_REASON_CLASS_NOT_RECORDED:     AttestationNotAttestedReasonClassNotRecorded,
	corev1.AttestationNotAttestedReason_ATTESTATION_NOT_ATTESTED_REASON_ATTESTATION_DISABLED:   AttestationNotAttestedReasonAttestationDisabled,
	corev1.AttestationNotAttestedReason_ATTESTATION_NOT_ATTESTED_REASON_NO_ATTESTERS_FOUND:     AttestationNotAttestedReasonNoAttestersFound,
	corev1.AttestationNotAttestedReason_ATTESTATION_NOT_ATTESTED_REASON_POLICY_MATCHED_NOTHING: AttestationNotAttestedReasonPolicyMatchedNothing,
	corev1.AttestationNotAttestedReason_ATTESTATION_NOT_ATTESTED_REASON_PARTIALLY_SATISFIED:    AttestationNotAttestedReasonPartiallySatisfied,
	corev1.AttestationNotAttestedReason_ATTESTATION_NOT_ATTESTED_REASON_NO_RESULT:              AttestationNotAttestedReasonNoResult,
}

// notAttestedReasonFromProto converts the reason of a NotAttested Machine.
// Core can add reasons; a missing or unknown one becomes NoResult, as the
// attestation events design tells consumers to treat it: not attested.
func notAttestedReasonFromProto(p *corev1.AttestationNotAttestedReason) AttestationNotAttestedReason {
	if p != nil {
		reason, known := attestationNotAttestedReasons[*p]
		if known {
			return reason
		}
	}
	return AttestationNotAttestedReasonNoResult
}

// AttestationChangeKind names the change behind a Machine's attestation state.
type AttestationChangeKind string

// Change kinds. Unknown covers kinds this REST does not recognize.
const (
	AttestationChangeKindJobStarted            AttestationChangeKind = "JobStarted"
	AttestationChangeKindJobFinished           AttestationChangeKind = "JobFinished"
	AttestationChangeKindJobWaived             AttestationChangeKind = "JobWaived"
	AttestationChangeKindOperatorFailed        AttestationChangeKind = "OperatorFailed"
	AttestationChangeKindStandingWaiverSet     AttestationChangeKind = "StandingWaiverSet"
	AttestationChangeKindStandingWaiverCleared AttestationChangeKind = "StandingWaiverCleared"
	AttestationChangeKindSpdmDisabled          AttestationChangeKind = "SpdmDisabled"
	AttestationChangeKindSpdmEnabled           AttestationChangeKind = "SpdmEnabled"
	AttestationChangeKindMachineRemoved        AttestationChangeKind = "MachineRemoved"
	AttestationChangeKindNotScheduled          AttestationChangeKind = "NotScheduled"
	AttestationChangeKindUnknown               AttestationChangeKind = "Unknown"
)

// attestationChangeKinds maps each Core change kind this REST knows.
var attestationChangeKinds = map[corev1.AttestationChangeKind]AttestationChangeKind{
	corev1.AttestationChangeKind_ATTESTATION_CHANGE_KIND_JOB_STARTED:             AttestationChangeKindJobStarted,
	corev1.AttestationChangeKind_ATTESTATION_CHANGE_KIND_JOB_FINISHED:            AttestationChangeKindJobFinished,
	corev1.AttestationChangeKind_ATTESTATION_CHANGE_KIND_JOB_WAIVED:              AttestationChangeKindJobWaived,
	corev1.AttestationChangeKind_ATTESTATION_CHANGE_KIND_OPERATOR_FAILED:         AttestationChangeKindOperatorFailed,
	corev1.AttestationChangeKind_ATTESTATION_CHANGE_KIND_STANDING_WAIVER_SET:     AttestationChangeKindStandingWaiverSet,
	corev1.AttestationChangeKind_ATTESTATION_CHANGE_KIND_STANDING_WAIVER_CLEARED: AttestationChangeKindStandingWaiverCleared,
	corev1.AttestationChangeKind_ATTESTATION_CHANGE_KIND_SPDM_DISABLED:           AttestationChangeKindSpdmDisabled,
	corev1.AttestationChangeKind_ATTESTATION_CHANGE_KIND_SPDM_ENABLED:            AttestationChangeKindSpdmEnabled,
	corev1.AttestationChangeKind_ATTESTATION_CHANGE_KIND_MACHINE_REMOVED:         AttestationChangeKindMachineRemoved,
	corev1.AttestationChangeKind_ATTESTATION_CHANGE_KIND_NOT_SCHEDULED:           AttestationChangeKindNotScheduled,
}

// APIAttestationChange is the change behind a Machine's attestation state.
type APIAttestationChange struct {
	// Kind names the change
	Kind AttestationChangeKind `json:"kind"`
	// JobID is the job the change is about; null when it is not about a job
	JobID *string `json:"jobId"`
}

// fromProto sets the change from Core. A kind this REST does not know becomes
// Unknown, because it only describes why the state was rebuilt.
func (m *APIAttestationChange) fromProto(p *corev1.AttestationChange) error {
	kind, known := attestationChangeKinds[p.GetKind()]
	if !known {
		kind = AttestationChangeKindUnknown
	}
	jobID, err := optionalJobID(p.GetJobId())
	if err != nil {
		return fmt.Errorf("attestation change: %w", err)
	}
	*m = APIAttestationChange{Kind: kind, JobID: jobID}
	return nil
}

// requiredJobID converts a Core job UUID that must be present and non-nil.
func requiredJobID(p *corev1.UUID) (string, error) {
	id, err := uuid.Parse(p.GetValue())
	if err != nil || id == uuid.Nil {
		return "", errors.New("has no valid job ID")
	}
	return id.String(), nil
}

// optionalJobID converts a Core job UUID that may be absent.
func optionalJobID(p *corev1.UUID) (*string, error) {
	if p == nil {
		return nil, nil
	}
	id, err := requiredJobID(p)
	if err != nil {
		return nil, err
	}
	return &id, nil
}

// APIAttestationSchedulingDecision is a Machine's latest scheduling decision.
type APIAttestationSchedulingDecision struct {
	// Outcome says why the decision scheduled what it did
	Outcome AttestationSchedulingOutcome `json:"outcome"`
	// HardwareClass is the class recorded for the Machine's BMC; null when none was recorded
	HardwareClass *string `json:"hardwareClass"`
	// UsedAnyFallback is true when the "any" profile supplied the policy
	UsedAnyFallback bool `json:"usedAnyFallback"`
	// ProfileVersion is the version of the deciding profile; null when none applied
	ProfileVersion *string `json:"profileVersion"`
	// UnsatisfiedAllowlistPatterns matched no eligible attester; null when none went unsatisfied
	UnsatisfiedAllowlistPatterns []APIComponentIDMatch `json:"unsatisfiedAllowlistPatterns"`
	// DenylistExcludedEverything is true when a denylist removed every attester the BMC offered
	DenylistExcludedEverything bool `json:"denylistExcludedEverything"`
	// AttesterOverride lists the attesters an attester override selected; empty when a profile did
	AttesterOverride []string `json:"attesterOverride"`
	// JobID is the job the decision created; null when it created none
	JobID *string `json:"jobId"`
}

// fromProto sets the decision from Core.
func (m *APIAttestationSchedulingDecision) fromProto(p *corev1.AttestationSchedulingDecision) error {
	out := APIAttestationSchedulingDecision{
		HardwareClass:    p.HardwareClass,
		UsedAnyFallback:  p.GetUsedAnyFallback(),
		ProfileVersion:   p.ProfileVersion,
		AttesterOverride: slices.Clone(p.GetAttesterOverride()),
	}
	if out.AttesterOverride == nil {
		out.AttesterOverride = []string{}
	}
	err := out.Outcome.FromProto(p.GetOutcome())
	if err != nil {
		return fmt.Errorf("scheduling decision: %w", err)
	}
	switch unsatisfied := p.GetUnsatisfied().(type) {
	case nil:
	case *corev1.AttestationSchedulingDecision_UnsatisfiedAllowlistPatterns:
		patterns := unsatisfied.UnsatisfiedAllowlistPatterns.GetPatterns()
		if len(patterns) == 0 {
			return errors.New("scheduling decision has no unsatisfied allowlist patterns")
		}
		out.UnsatisfiedAllowlistPatterns = make([]APIComponentIDMatch, len(patterns))
		for i, pattern := range patterns {
			err = out.UnsatisfiedAllowlistPatterns[i].FromProto(pattern)
			if err != nil {
				return fmt.Errorf("scheduling decision: %w", err)
			}
		}
	case *corev1.AttestationSchedulingDecision_DenylistExcludedEverything:
		out.DenylistExcludedEverything = true
	default:
		return errors.New("scheduling decision has an unknown unsatisfied requirement")
	}
	out.JobID, err = optionalJobID(p.GetJobId())
	if err != nil {
		return fmt.Errorf("scheduling decision %w", err)
	}
	*m = out
	return nil
}

// AttesterOutcome is the outcome of an attester's result.
type AttesterOutcome string

// Attester outcomes.
const (
	AttesterOutcomePassed AttesterOutcome = "Passed"
	AttesterOutcomeFailed AttesterOutcome = "Failed"
	AttesterOutcomeWaived AttesterOutcome = "Waived"
)

// APIAttesterResult is an attester's newest result that counts.
type APIAttesterResult struct {
	// JobID is the job that produced the result
	JobID string `json:"jobId"`
	// StartedAt is when the job started the attester
	StartedAt time.Time `json:"startedAt"`
	// CompletedAt is when the attester finished; null when not recorded
	CompletedAt *time.Time `json:"completedAt"`
	// Outcome is the result
	Outcome AttesterOutcome `json:"outcome"`
	// FailureCategory is set when the outcome is Failed
	FailureCategory *AttestationFailureCategory `json:"failureCategory"`
	// FailureReason is set when the outcome is Failed and a reason is known
	FailureReason *AttestationFailureReason `json:"failureReason"`
	// FailureText describes the failure for people; null unless the outcome is Failed
	FailureText *string `json:"failureText"`
	// OperatorRequest is the operator's waive or fail request on the job; null when none
	OperatorRequest *AttestationCancellationTarget `json:"operatorRequest"`
}

// fromProto sets the result from Core. Failure details must be present
// exactly when the outcome is Failed.
func (m *APIAttesterResult) fromProto(p *corev1.AttesterResult) error {
	jobID, err := requiredJobID(p.GetJobId())
	if err != nil {
		return fmt.Errorf("attester result %w", err)
	}
	startedAt, ok := requiredTime(p.GetStartedAt())
	if !ok {
		return errors.New("attester result has no valid start time")
	}
	out := APIAttesterResult{JobID: jobID, StartedAt: startedAt, FailureText: p.FailureText}
	out.CompletedAt, ok = optionalTime(p.GetCompletedAt())
	if !ok {
		return errors.New("attester result has an invalid completion time")
	}
	switch p.GetOutcome() {
	case corev1.AttesterOutcome_ATTESTER_OUTCOME_PASSED:
		out.Outcome = AttesterOutcomePassed
	case corev1.AttesterOutcome_ATTESTER_OUTCOME_FAILED:
		out.Outcome = AttesterOutcomeFailed
	case corev1.AttesterOutcome_ATTESTER_OUTCOME_WAIVED:
		out.Outcome = AttesterOutcomeWaived
	default:
		return fmt.Errorf("attester result has unknown outcome %d", p.GetOutcome())
	}
	out.FailureCategory, out.FailureReason, err = failureFromProto(p.FailureCategory, p.FailureReason)
	if err != nil {
		return fmt.Errorf("attester result: %w", err)
	}
	failed := out.Outcome == AttesterOutcomeFailed
	if failed != (out.FailureCategory != nil) || failed != (out.FailureText != nil) {
		return fmt.Errorf("attester result with outcome %s has mismatched failure details", out.Outcome)
	}
	out.OperatorRequest, err = cancellationTargetFromProto(p.OperatorRequest)
	if err != nil {
		return fmt.Errorf("attester result: %w", err)
	}
	*m = out
	return nil
}

// APIAttesterUnfinishedJob is a job newer than an attester's result that has
// not finished the attester.
type APIAttesterUnfinishedJob struct {
	// JobID identifies the job
	JobID string `json:"jobId"`
	// StartedAt is when the job started the attester
	StartedAt time.Time `json:"startedAt"`
}

// APIAttesterState is one selected attester of a Machine.
type APIAttesterState struct {
	// AttesterID is the attester's ComponentIntegrity ID
	AttesterID string `json:"attesterId"`
	// FirmwareVersion is the attester's firmware version; null when unknown
	FirmwareVersion *string `json:"firmwareVersion"`
	// Result is the attester's newest result that counts; null when it has none
	Result *APIAttesterResult `json:"result"`
	// UnfinishedJob is a newer job that has not finished the attester; null when none
	UnfinishedJob *APIAttesterUnfinishedJob `json:"unfinishedJob"`
}

// fromProto sets the attester from Core.
func (m *APIAttesterState) fromProto(p *corev1.AttesterState) error {
	if p.GetAttesterId() == "" {
		return errors.New("attester has no ID")
	}
	out := APIAttesterState{AttesterID: p.GetAttesterId(), FirmwareVersion: p.FirmwareVersion}
	if p.Result != nil {
		out.Result = &APIAttesterResult{}
		err := out.Result.fromProto(p.GetResult())
		if err != nil {
			return fmt.Errorf("attester %s: %w", out.AttesterID, err)
		}
	}
	if p.UnfinishedJob != nil {
		jobID, err := requiredJobID(p.GetUnfinishedJob().GetJobId())
		if err != nil {
			return fmt.Errorf("attester %s unfinished job %w", out.AttesterID, err)
		}
		startedAt, ok := requiredTime(p.GetUnfinishedJob().GetStartedAt())
		if !ok {
			return fmt.Errorf("attester %s unfinished job has no valid start time", out.AttesterID)
		}
		out.UnfinishedJob = &APIAttesterUnfinishedJob{JobID: jobID, StartedAt: startedAt}
	}
	*m = out
	return nil
}

// APIMachineAttestationState is a Machine's attestation state. The read does
// not contact the BMC.
type APIMachineAttestationState struct {
	// MachineID is the Machine the state describes
	MachineID string `json:"machineId"`
	// MachineCreatedAt changes when the Machine is removed and found again; its revision then starts over
	MachineCreatedAt time.Time `json:"machineCreatedAt"`
	// Revision goes up by one with each change for the Machine; 0 when it has none yet
	Revision uint64 `json:"revision"`
	// UpdatedAt is when the state was built; null with revision 0
	UpdatedAt *time.Time `json:"updatedAt"`
	// WhatChanged is the change behind the state; null with revision 0
	WhatChanged *APIAttestationChange `json:"whatChanged"`
	// Status is the Machine's attestation status
	Status MachineAttestationStateStatus `json:"status"`
	// NotAttestedReason says why the Machine is not attested; null unless Status is NotAttested
	NotAttestedReason *AttestationNotAttestedReason `json:"notAttestedReason"`
	// StandingWaiver is the Machine's standing waiver; null when none is set
	StandingWaiver *APIAttestationStandingWaiver `json:"standingWaiver"`
	// SchedulingDecision is the Machine's latest scheduling decision; null when the Machine has none
	SchedulingDecision *APIAttestationSchedulingDecision `json:"schedulingDecision"`
	// HealthAlerts are the Machine's attestation health alerts, which allocation follows
	HealthAlerts []APIHealthProbeAlert `json:"healthAlerts"`
	// Attesters are the selected attesters, ordered by attester ID
	Attesters []APIAttesterState `json:"attesters"`
}

// FromProto sets the state of the requested Machine from Core.
func (m *APIMachineAttestationState) FromProto(machineID string, p *corev1.MachineAttestationState) error {
	if p == nil {
		return errors.New("attestation state is missing")
	}
	if p.GetMachineId().GetId() != machineID {
		return errors.New("attestation state is for a different machine")
	}
	createdAt, ok := requiredTime(p.GetMachineCreatedAt())
	if !ok {
		return errors.New("attestation state has no valid machine creation time")
	}
	out := APIMachineAttestationState{
		MachineID:        machineID,
		MachineCreatedAt: createdAt,
		Revision:         p.GetRevision(),
		HealthAlerts:     make([]APIHealthProbeAlert, 0, len(p.GetHealthAlerts())),
		Attesters:        make([]APIAttesterState, len(p.GetAttesters())),
	}
	out.UpdatedAt, ok = optionalTime(p.GetUpdatedAt())
	if !ok {
		return errors.New("attestation state has an invalid update time")
	}
	if p.WhatChanged != nil {
		out.WhatChanged = &APIAttestationChange{}
		err := out.WhatChanged.fromProto(p.GetWhatChanged())
		if err != nil {
			return err
		}
	}
	if (out.Revision == 0) != (out.UpdatedAt == nil) || (out.Revision == 0) != (out.WhatChanged == nil) {
		return errors.New("attestation state revision does not match its update time and change")
	}

	err := out.Status.FromProto(p.GetStatus())
	if err != nil {
		return fmt.Errorf("attestation state: %w", err)
	}
	if out.Status == MachineAttestationStateStatusNotAttested {
		reason := notAttestedReasonFromProto(p.NotAttestedReason)
		out.NotAttestedReason = &reason
	} else if p.NotAttestedReason != nil {
		return fmt.Errorf("attestation state with status %s has a not-attested reason", out.Status)
	}

	if p.StandingWaiver != nil {
		out.StandingWaiver = &APIAttestationStandingWaiver{}
		err = out.StandingWaiver.FromProto(p.GetStandingWaiver())
		if err != nil {
			return err
		}
	}
	if p.SchedulingDecision != nil {
		out.SchedulingDecision = &APIAttestationSchedulingDecision{}
		err = out.SchedulingDecision.fromProto(p.GetSchedulingDecision())
		if err != nil {
			return err
		}
	}
	for _, alert := range p.GetHealthAlerts() {
		if alert == nil {
			continue
		}
		var converted APIHealthProbeAlert
		converted.FromProto(alert)
		out.HealthAlerts = append(out.HealthAlerts, converted)
	}
	for i, attester := range p.GetAttesters() {
		err = out.Attesters[i].fromProto(attester)
		if err != nil {
			return err
		}
	}
	if !slices.IsSortedFunc(out.Attesters, func(a, b APIAttesterState) int {
		return strings.Compare(a.AttesterID, b.AttesterID)
	}) {
		return errors.New("attestation state attesters are not ordered by attester ID")
	}
	*m = out
	return nil
}
