// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/types/known/structpb"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestAPIMachineBiosSettingsCreateOrUpdateRequest_Validate(t *testing.T) {
	tests := []struct {
		name     string
		settings MachineBiosSettingValues
		wantErr  bool
	}{
		{name: "strings, numbers and booleans", settings: MachineBiosSettingValues{"Mode": "Max", "Cores": float64(48), "Smt": false}},
		{name: "an empty map clears the settings", settings: MachineBiosSettingValues{}},
		{name: "missing settings", settings: nil, wantErr: true},
		{name: "a setting without a name", settings: MachineBiosSettingValues{" ": "Max"}, wantErr: true},
		{name: "a null value", settings: MachineBiosSettingValues{"Mode": nil}, wantErr: true},
		{name: "an object value", settings: MachineBiosSettingValues{"Mode": map[string]interface{}{"a": "b"}}, wantErr: true},
		{name: "a list value", settings: MachineBiosSettingValues{"Mode": []interface{}{"a"}}, wantErr: true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			req := APIMachineBiosSettingsCreateOrUpdateRequest{MachineID: "machine-1", Settings: tt.settings}
			err := req.Validate()
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestAPIMachineBiosSettingsCreateOrUpdateRequest_ToProto(t *testing.T) {
	tests := []struct {
		name     string
		settings MachineBiosSettingValues
		want     map[string]*structpb.Value
	}{
		{
			name:     "values keep their JSON type",
			settings: MachineBiosSettingValues{"Mode": "Max", "Cores": float64(48), "Smt": false},
			want: map[string]*structpb.Value{
				"Mode":  structpb.NewStringValue("Max"),
				"Cores": structpb.NewNumberValue(48),
				"Smt":   structpb.NewBoolValue(false),
			},
		},
		{
			name:     "an empty map clears the settings",
			settings: MachineBiosSettingValues{},
			want:     map[string]*structpb.Value{},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			req := APIMachineBiosSettingsCreateOrUpdateRequest{MachineID: "machine-1", Settings: tt.settings}
			got := req.ToProto()
			assert.Equal(t, "machine-1", got.GetMachineId().GetId())
			require.Len(t, got.GetSettings(), len(tt.want))
			for name, value := range tt.want {
				assert.Equal(t, value.AsInterface(), got.GetSettings()[name].AsInterface(), name)
			}
		})
	}
}

func TestNewAPIMachineBiosSettings(t *testing.T) {
	desiredVersion := "V2-T1"
	appliedVersion := "V1-T1"
	message := "the BIOS takes it at the next host restart"
	tests := []struct {
		name  string
		proto *corev1.MachineBiosSettings
		want  *APIMachineBiosSettings
	}{
		{name: "no response", proto: nil, want: nil},
		{
			name:  "settings never set",
			proto: &corev1.MachineBiosSettings{},
			want:  &APIMachineBiosSettings{Settings: []APIMachineBiosSetting{}},
		},
		{
			name: "every state and an unread value",
			proto: &corev1.MachineBiosSettings{
				DesiredVersion: &desiredVersion,
				AppliedVersion: &appliedVersion,
				Settings: []*corev1.MachineBiosSetting{
					{Name: "Mode", Desired: structpb.NewStringValue("Max"), Current: structpb.NewStringValue("Min"), State: corev1.MachineBiosSettingState_MACHINE_BIOS_SETTING_STATE_PENDING, Message: &message},
					{Name: "Cores", Desired: structpb.NewNumberValue(48), Current: structpb.NewNumberValue(48), State: corev1.MachineBiosSettingState_MACHINE_BIOS_SETTING_STATE_APPLIED},
					{Name: "Smt", Desired: structpb.NewBoolValue(false), State: corev1.MachineBiosSettingState_MACHINE_BIOS_SETTING_STATE_NOT_APPLIED},
					{Name: "SerialComm", Current: structpb.NewStringValue("OnConRedir"), State: corev1.MachineBiosSettingState_MACHINE_BIOS_SETTING_STATE_APPLIED, Owned: true},
				},
			},
			want: &APIMachineBiosSettings{
				DesiredVersion: cutil.GetPtr(desiredVersion),
				AppliedVersion: cutil.GetPtr(appliedVersion),
				Settings: []APIMachineBiosSetting{
					{Name: "Mode", Desired: "Max", Current: "Min", State: MachineBiosSettingStatePending, Message: &message},
					{Name: "Cores", Desired: float64(48), Current: float64(48), State: MachineBiosSettingStateApplied},
					{Name: "Smt", Desired: false, Current: nil, State: MachineBiosSettingStateNotApplied},
					{Name: "SerialComm", Desired: nil, Current: "OnConRedir", State: MachineBiosSettingStateApplied, Owned: true},
				},
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			assert.Equal(t, tt.want, NewAPIMachineBiosSettings(tt.proto))
		})
	}
}
