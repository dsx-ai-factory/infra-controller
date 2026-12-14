// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"errors"
	"fmt"
	"math"
	"regexp"
	"strings"
	"time"
	"unicode"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	validationis "github.com/go-ozzo/ozzo-validation/v4/is"
	"google.golang.org/protobuf/types/known/structpb"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	maxUefiSettings            = 512
	maxUefiSettingNameBytes    = 128
	maxUefiSettingStringBytes  = 256
	maxUefiSettingExactInteger = 1 << 53
)

var uefiSettingsHardwareClassRegexp = regexp.MustCompile(`^[a-z0-9-]+_[a-z0-9-]+$`)

// APIUefiSettings maps vendor UEFI setting names to string, boolean or integer values.
type APIUefiSettings map[string]any

// Validate checks each setting name and value.
func (s APIUefiSettings) Validate() error {
	errs := validation.Errors{}
	for name, value := range s {
		err := validateUefiSettingName(name)
		if err == nil {
			err = validateUefiSettingValue(value)
		}
		if err != nil {
			errs[name] = err
		}
	}
	return errs.Filter()
}

// ToProto converts validated settings to Core values.
func (s APIUefiSettings) ToProto() map[string]*structpb.Value {
	settings := make(map[string]*structpb.Value, len(s))
	for name, value := range s {
		switch typed := value.(type) {
		case bool:
			settings[name] = structpb.NewBoolValue(typed)
		case string:
			settings[name] = structpb.NewStringValue(typed)
		case float64:
			settings[name] = structpb.NewNumberValue(typed)
		}
	}
	return settings
}

// FromProto replaces the settings with Core values; nil clears them.
func (s *APIUefiSettings) FromProto(settings map[string]*structpb.Value) {
	if settings == nil {
		*s = nil
		return
	}
	result := make(APIUefiSettings, len(settings))
	for name, value := range settings {
		result[name] = value.AsInterface()
	}
	*s = result
}

func validateUefiSettingName(name string) error {
	if len(name) == 0 || len(name) > maxUefiSettingNameBytes {
		return fmt.Errorf("setting name must be 1 to %d bytes", maxUefiSettingNameBytes)
	}
	if strings.IndexFunc(name, isUefiSettingNameSeparator) >= 0 {
		return errors.New("setting name must not contain whitespace or control characters")
	}
	return nil
}

func isUefiSettingNameSeparator(character rune) bool {
	return unicode.IsSpace(character) || unicode.IsControl(character)
}

func validateUefiSettingValue(value any) error {
	switch typed := value.(type) {
	case bool:
		return nil
	case string:
		if len(typed) > maxUefiSettingStringBytes {
			return fmt.Errorf("string value must be at most %d bytes", maxUefiSettingStringBytes)
		}
		return nil
	case float64:
		if typed != math.Trunc(typed) || math.Abs(typed) >= maxUefiSettingExactInteger {
			return errors.New("number must be an integer with magnitude below 2^53")
		}
		return nil
	default:
		return errors.New("value must be a string, a boolean or an integer")
	}
}

func uefiSettingsHardwareClassRules() []validation.Rule {
	return []validation.Rule{
		validation.Required.Error(validationErrorValueRequired),
		validation.Match(uefiSettingsHardwareClassRegexp).
			Error("must be <manufacturer>_<model>, each made of lowercase letters, digits and '-'"),
	}
}

func uefiSettingsRules() []validation.Rule {
	return []validation.Rule{
		validation.Required.Error(validationErrorValueRequired),
		validation.Length(1, maxUefiSettings),
	}
}

func validateCoreConfigVersionMatch(value interface{}) error {
	version, _ := value.(*string)
	if version == nil {
		return nil
	}
	_, err := parseCoreConfigVersion(*version)
	return err
}

// ValidateUefiSettingsBaselineHardwareClass checks a hardware class named in a request path.
func ValidateUefiSettingsBaselineHardwareClass(hardwareClass string) error {
	return validation.Errors{
		"hardwareClass": validation.Validate(hardwareClass, uefiSettingsHardwareClassRules()...),
	}.Filter()
}

// APIUefiSettingsBaselineCreateRequest creates the UEFI settings baseline of a hardware class.
type APIUefiSettingsBaselineCreateRequest struct {
	SiteID        string          `json:"siteId"`
	HardwareClass string          `json:"hardwareClass"`
	Settings      APIUefiSettings `json:"settings"`
}

// Validate checks a baseline creation request.
func (r *APIUefiSettingsBaselineCreateRequest) Validate() error {
	return validation.ValidateStruct(r,
		validation.Field(&r.SiteID, validation.Required.Error(validationErrorValueRequired), validationis.UUID.Error(validationErrorInvalidUUID)),
		validation.Field(&r.HardwareClass, uefiSettingsHardwareClassRules()...),
		validation.Field(&r.Settings, uefiSettingsRules()...),
	)
}

// ToProto converts a validated baseline creation request to its Core message.
func (r *APIUefiSettingsBaselineCreateRequest) ToProto() *corev1.CreateUefiSettingsBaselineRequest {
	return &corev1.CreateUefiSettingsBaselineRequest{
		HardwareClass: r.HardwareClass,
		Settings:      r.Settings.ToProto(),
	}
}

// APIUefiSettingsBaselineUpdateRequest replaces the settings of a UEFI settings baseline.
type APIUefiSettingsBaselineUpdateRequest struct {
	SiteID         string          `json:"siteId"`
	Settings       APIUefiSettings `json:"settings"`
	IfVersionMatch *string         `json:"ifVersionMatch"`
	HardwareClass  string          `json:"-"`
}

// Validate checks a baseline update request, starting with the hardware class from the path.
func (r *APIUefiSettingsBaselineUpdateRequest) Validate() error {
	err := ValidateUefiSettingsBaselineHardwareClass(r.HardwareClass)
	if err != nil {
		return err
	}
	return validation.ValidateStruct(r,
		validation.Field(&r.SiteID, validation.Required.Error(validationErrorValueRequired), validationis.UUID.Error(validationErrorInvalidUUID)),
		validation.Field(&r.Settings, uefiSettingsRules()...),
		validation.Field(&r.IfVersionMatch, validation.By(validateCoreConfigVersionMatch)),
	)
}

// ToProto converts a validated baseline update request to its Core message.
func (r *APIUefiSettingsBaselineUpdateRequest) ToProto() *corev1.UpdateUefiSettingsBaselineRequest {
	return &corev1.UpdateUefiSettingsBaselineRequest{
		HardwareClass:  r.HardwareClass,
		Settings:       r.Settings.ToProto(),
		IfVersionMatch: r.IfVersionMatch,
	}
}

// APIUefiSettingsBaselineDeleteRequest deletes the UEFI settings baseline of a hardware class.
type APIUefiSettingsBaselineDeleteRequest struct {
	HardwareClass  string  `json:"-"`
	IfVersionMatch *string `json:"-"`
}

// Validate checks the hardware class and optional version of a deletion.
func (r *APIUefiSettingsBaselineDeleteRequest) Validate() error {
	return validation.Errors{
		"hardwareClass":  validation.Validate(r.HardwareClass, uefiSettingsHardwareClassRules()...),
		"ifVersionMatch": validation.Validate(r.IfVersionMatch, validation.By(validateCoreConfigVersionMatch)),
	}.Filter()
}

// ToProto converts a validated baseline deletion request to its Core message.
func (r *APIUefiSettingsBaselineDeleteRequest) ToProto() *corev1.DeleteUefiSettingsBaselineRequest {
	return &corev1.DeleteUefiSettingsBaselineRequest{
		HardwareClass:  r.HardwareClass,
		IfVersionMatch: r.IfVersionMatch,
	}
}

// APIUefiSettingsBaseline is the UEFI settings baseline of a hardware class.
type APIUefiSettingsBaseline struct {
	HardwareClass string          `json:"hardwareClass"`
	Version       string          `json:"version"`
	Settings      APIUefiSettings `json:"settings"`
	Updated       time.Time       `json:"updated"`
	UpdatedBy     string          `json:"updatedBy"`
}

// FromProto converts a Core UEFI settings baseline.
func (r *APIUefiSettingsBaseline) FromProto(baseline *corev1.UefiSettingsBaseline) {
	if baseline == nil {
		return
	}
	*r = APIUefiSettingsBaseline{
		HardwareClass: baseline.GetHardwareClass(),
		Version:       baseline.GetVersion(),
		Updated:       baseline.GetUpdatedAt().AsTime().UTC(),
		UpdatedBy:     baseline.GetUpdatedBy(),
	}
	r.Settings.FromProto(baseline.GetSettings())
}

// APIUefiSettingsBaselines is a list of UEFI settings baselines.
type APIUefiSettingsBaselines []APIUefiSettingsBaseline

// FromProto converts Core UEFI settings baselines.
func (r *APIUefiSettingsBaselines) FromProto(baselines []*corev1.UefiSettingsBaseline) {
	result := make(APIUefiSettingsBaselines, len(baselines))
	for i, baseline := range baselines {
		result[i].FromProto(baseline)
	}
	*r = result
}

// UEFI setting pattern kinds.
const (
	UefiSettingPatternKindExact    = "exact"
	UefiSettingPatternKindPrefix   = "prefix"
	UefiSettingPatternKindContains = "contains"
)

// APIUefiSettingPattern names one UEFI setting, or every setting whose name starts with or contains Value.
type APIUefiSettingPattern struct {
	Kind  string `json:"kind"`
	Value string `json:"value"`
}

// APIUefiSettingsFixedSettings holds the UEFI settings NICo's drivers set themselves on a hardware class.
type APIUefiSettingsFixedSettings struct {
	HardwareClass string                  `json:"hardwareClass"`
	Settings      []APIUefiSettingPattern `json:"settings"`
}

// FromProto converts Core fixed settings and rejects a pattern kind this API does not know.
func (r *APIUefiSettingsFixedSettings) FromProto(fixed *corev1.UefiSettingsFixedSettings) error {
	settings := make([]APIUefiSettingPattern, 0, len(fixed.GetSettings()))
	for _, setting := range fixed.GetSettings() {
		var kind string
		switch setting.GetKind() {
		case corev1.UefiSettingPatternKind_UEFI_SETTING_PATTERN_KIND_EXACT:
			kind = UefiSettingPatternKindExact
		case corev1.UefiSettingPatternKind_UEFI_SETTING_PATTERN_KIND_PREFIX:
			kind = UefiSettingPatternKindPrefix
		case corev1.UefiSettingPatternKind_UEFI_SETTING_PATTERN_KIND_CONTAINS:
			kind = UefiSettingPatternKindContains
		default:
			return fmt.Errorf("UEFI setting pattern %q has unknown kind %s", setting.GetValue(), setting.GetKind())
		}
		settings = append(settings, APIUefiSettingPattern{Kind: kind, Value: setting.GetValue()})
	}
	*r = APIUefiSettingsFixedSettings{HardwareClass: fixed.GetHardwareClass(), Settings: settings}
	return nil
}
