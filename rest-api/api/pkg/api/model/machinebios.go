// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"errors"
	"fmt"
	"strings"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	"google.golang.org/protobuf/types/known/structpb"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	MachineBiosSettingStatePending    MachineBiosSettingState = "Pending"
	MachineBiosSettingStateApplied    MachineBiosSettingState = "Applied"
	MachineBiosSettingStateNotApplied MachineBiosSettingState = "NotApplied"
)

type MachineBiosSettingState string

func (s *MachineBiosSettingState) FromProto(state corev1.MachineBiosSettingState) {
	switch state {
	case corev1.MachineBiosSettingState_MACHINE_BIOS_SETTING_STATE_APPLIED:
		*s = MachineBiosSettingStateApplied
	case corev1.MachineBiosSettingState_MACHINE_BIOS_SETTING_STATE_NOT_APPLIED:
		*s = MachineBiosSettingStateNotApplied
	default:
		*s = MachineBiosSettingStatePending
	}
}

type MachineBiosSettingValues map[string]interface{}

func (v MachineBiosSettingValues) Validate() error {
	for name, value := range v {
		if strings.TrimSpace(name) == "" {
			return errors.New("a setting needs a name")
		}
		switch value.(type) {
		case string, bool, float64:
		default:
			return fmt.Errorf("setting %s must be a string, a number or a boolean", name)
		}
	}
	return nil
}

func (v MachineBiosSettingValues) ToProto() map[string]*structpb.Value {
	settings := make(map[string]*structpb.Value, len(v))
	for name, value := range v {
		switch typed := value.(type) {
		case string:
			settings[name] = structpb.NewStringValue(typed)
		case bool:
			settings[name] = structpb.NewBoolValue(typed)
		case float64:
			settings[name] = structpb.NewNumberValue(typed)
		}
	}
	return settings
}

type APIMachineBiosSettingsCreateOrUpdateRequest struct {
	MachineID string                   `json:"-"`
	Settings  MachineBiosSettingValues `json:"settings"`
}

func (r *APIMachineBiosSettingsCreateOrUpdateRequest) Validate() error {
	return validation.ValidateStruct(r,
		validation.Field(&r.Settings, validation.NotNil.Error(validationErrorValueRequired)),
	)
}

func (r *APIMachineBiosSettingsCreateOrUpdateRequest) ToProto() *corev1.SetMachineBiosSettingsRequest {
	return &corev1.SetMachineBiosSettingsRequest{
		MachineId: &corev1.MachineId{Id: r.MachineID},
		Settings:  r.Settings.ToProto(),
	}
}

type APIMachineBiosSetting struct {
	Name    string                  `json:"name"`
	Desired interface{}             `json:"desired"`
	Current interface{}             `json:"current"`
	State   MachineBiosSettingState `json:"state"`
	Message *string                 `json:"message"`
	Owned   bool                    `json:"owned"`
}

func (s *APIMachineBiosSetting) FromProto(setting *corev1.MachineBiosSetting) {
	s.Name = setting.GetName()
	s.Desired = nil
	if setting.Desired != nil {
		s.Desired = setting.GetDesired().AsInterface()
	}
	s.Current = nil
	if setting.Current != nil {
		s.Current = setting.GetCurrent().AsInterface()
	}
	s.State.FromProto(setting.GetState())
	s.Message = setting.Message
	s.Owned = setting.GetOwned()
}

type APIMachineBiosSettings struct {
	DesiredVersion *string                 `json:"desiredVersion"`
	AppliedVersion *string                 `json:"appliedVersion"`
	Settings       []APIMachineBiosSetting `json:"settings"`
}

func NewAPIMachineBiosSettings(settings *corev1.MachineBiosSettings) *APIMachineBiosSettings {
	if settings == nil {
		return nil
	}
	api := &APIMachineBiosSettings{
		DesiredVersion: settings.DesiredVersion,
		AppliedVersion: settings.AppliedVersion,
		Settings:       make([]APIMachineBiosSetting, len(settings.GetSettings())),
	}
	for i, setting := range settings.GetSettings() {
		api.Settings[i].FromProto(setting)
	}
	return api
}
