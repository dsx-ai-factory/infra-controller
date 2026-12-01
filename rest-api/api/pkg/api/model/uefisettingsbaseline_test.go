// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/types/known/structpb"
	"google.golang.org/protobuf/types/known/timestamppb"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	testUefiSettingsSiteID        = "00000000-0000-0000-0000-000000000001"
	testUefiSettingsHardwareClass = "lenovo_thinksystem-sr675-v3"
	testUefiSettingsVersion       = "V2-T1789147200000000"
)

func decodeUefiSettings(t *testing.T, body string) APIUefiSettings {
	t.Helper()
	var settings APIUefiSettings
	require.NoError(t, json.Unmarshal([]byte(body), &settings))
	return settings
}

func TestAPIUefiSettings_Validate(t *testing.T) {
	cases := []struct {
		name      string
		body      string
		wantError string
	}{
		{name: "string, boolean and integer", body: `{"Memory_NUMANodesPerSocket":"NPS4","Processors_SMT":false,"CStateLimit":2}`},
		{name: "negative integer", body: `{"Offset":-2}`},
		{name: "largest exact integer", body: `{"Limit":9007199254740991}`},
		{name: "longest string", body: `{"Name":"` + strings.Repeat("a", maxUefiSettingStringBytes) + `"}`},
		{name: "longest name", body: `{"` + strings.Repeat("N", maxUefiSettingNameBytes) + `":true}`},
		{name: "fraction", body: `{"Ratio":1.5}`, wantError: "Ratio: number must be an integer"},
		{name: "integer beyond exact range", body: `{"Limit":9007199254740992}`, wantError: "Limit: number must be an integer"},
		{name: "null", body: `{"Turbo":null}`, wantError: "Turbo: value must be a string, a boolean or an integer"},
		{name: "list", body: `{"Turbo":[true]}`, wantError: "Turbo: value must be a string, a boolean or an integer"},
		{name: "object", body: `{"Turbo":{"enabled":true}}`, wantError: "Turbo: value must be a string, a boolean or an integer"},
		{name: "string too long", body: `{"Name":"` + strings.Repeat("a", maxUefiSettingStringBytes+1) + `"}`, wantError: "Name: string value must be at most 256 bytes"},
		{name: "empty name", body: `{"":true}`, wantError: "setting name must be 1 to 128 bytes"},
		{name: "name too long", body: `{"` + strings.Repeat("N", maxUefiSettingNameBytes+1) + `":true}`, wantError: "setting name must be 1 to 128 bytes"},
		{name: "name with space", body: `{"Has Space":true}`, wantError: "Has Space: setting name must not contain whitespace or control characters"},
		{name: "name with control character", body: `{"Tab\tName":true}`, wantError: "setting name must not contain whitespace or control characters"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := decodeUefiSettings(t, tc.body).Validate()
			if tc.wantError != "" {
				require.ErrorContains(t, err, tc.wantError)
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestAPIUefiSettings_ToProto(t *testing.T) {
	cases := []struct {
		name string
		body string
		want map[string]*structpb.Value
	}{
		{
			name: "each value kind",
			body: `{"Memory_NUMANodesPerSocket":"NPS4","Processors_SMT":false,"CStateLimit":2}`,
			want: map[string]*structpb.Value{
				"Memory_NUMANodesPerSocket": structpb.NewStringValue("NPS4"),
				"Processors_SMT":            structpb.NewBoolValue(false),
				"CStateLimit":               structpb.NewNumberValue(2),
			},
		},
		{name: "empty", body: `{}`, want: map[string]*structpb.Value{}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := decodeUefiSettings(t, tc.body).ToProto()
			require.Len(t, got, len(tc.want))
			for name, value := range tc.want {
				assert.Equal(t, value.AsInterface(), got[name].AsInterface(), name)
			}
		})
	}
}

func TestAPIUefiSettings_FromProto(t *testing.T) {
	cases := []struct {
		name     string
		settings map[string]*structpb.Value
		want     APIUefiSettings
		wantJSON string
	}{
		{
			name: "each value kind",
			settings: map[string]*structpb.Value{
				"Memory_NUMANodesPerSocket": structpb.NewStringValue("NPS4"),
				"Processors_SMT":            structpb.NewBoolValue(false),
				"CStateLimit":               structpb.NewNumberValue(2),
			},
			want:     APIUefiSettings{"Memory_NUMANodesPerSocket": "NPS4", "Processors_SMT": false, "CStateLimit": float64(2)},
			wantJSON: `{"CStateLimit":2,"Memory_NUMANodesPerSocket":"NPS4","Processors_SMT":false}`,
		},
		{name: "nil clears", settings: nil, want: nil, wantJSON: `null`},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := APIUefiSettings{"Stale": true}
			got.FromProto(tc.settings)
			assert.Equal(t, tc.want, got)
			data, err := json.Marshal(got)
			require.NoError(t, err)
			assert.JSONEq(t, tc.wantJSON, string(data))
		})
	}
}

func TestValidateUefiSettingsBaselineHardwareClass(t *testing.T) {
	cases := []struct {
		name          string
		hardwareClass string
		wantError     string
	}{
		{name: "manufacturer and model", hardwareClass: testUefiSettingsHardwareClass},
		{name: "unidentified class is refused by Core", hardwareClass: "unknown_nomodel"},
		{name: "missing", hardwareClass: "", wantError: "hardwareClass: a value is required"},
		{name: "any", hardwareClass: "any", wantError: "hardwareClass: must be <manufacturer>_<model>"},
		{name: "uppercase", hardwareClass: "Lenovo_SR675", wantError: "hardwareClass: must be <manufacturer>_<model>"},
		{name: "three fields", hardwareClass: "a_b_c", wantError: "hardwareClass: must be <manufacturer>_<model>"},
		{name: "empty model", hardwareClass: "lenovo_", wantError: "hardwareClass: must be <manufacturer>_<model>"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := ValidateUefiSettingsBaselineHardwareClass(tc.hardwareClass)
			if tc.wantError != "" {
				require.ErrorContains(t, err, tc.wantError)
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestAPIUefiSettingsBaselineCreateRequest_Validate(t *testing.T) {
	tooMany := make(map[string]bool, maxUefiSettings+1)
	for i := range maxUefiSettings + 1 {
		tooMany[fmt.Sprintf("Setting%d", i)] = true
	}
	tooManyJSON, err := json.Marshal(tooMany)
	require.NoError(t, err)

	cases := []struct {
		name      string
		body      string
		wantError string
	}{
		{
			name: "valid",
			body: `{"siteId":"` + testUefiSettingsSiteID + `","hardwareClass":"` + testUefiSettingsHardwareClass + `","settings":{"Memory_NUMANodesPerSocket":"NPS4","Processors_SMT":false,"CStateLimit":2}}`,
		},
		{
			name:      "missing site",
			body:      `{"hardwareClass":"` + testUefiSettingsHardwareClass + `","settings":{"Processors_SMT":false}}`,
			wantError: "siteId: a value is required",
		},
		{
			name:      "invalid site",
			body:      `{"siteId":"site","hardwareClass":"` + testUefiSettingsHardwareClass + `","settings":{"Processors_SMT":false}}`,
			wantError: "siteId: must be a valid UUID",
		},
		{
			name:      "invalid hardware class",
			body:      `{"siteId":"` + testUefiSettingsSiteID + `","hardwareClass":"any","settings":{"Processors_SMT":false}}`,
			wantError: "hardwareClass: must be <manufacturer>_<model>",
		},
		{
			name:      "missing settings",
			body:      `{"siteId":"` + testUefiSettingsSiteID + `","hardwareClass":"` + testUefiSettingsHardwareClass + `"}`,
			wantError: "settings: a value is required",
		},
		{
			name:      "empty settings",
			body:      `{"siteId":"` + testUefiSettingsSiteID + `","hardwareClass":"` + testUefiSettingsHardwareClass + `","settings":{}}`,
			wantError: "settings: a value is required",
		},
		{
			name:      "invalid setting",
			body:      `{"siteId":"` + testUefiSettingsSiteID + `","hardwareClass":"` + testUefiSettingsHardwareClass + `","settings":{"Ratio":1.5}}`,
			wantError: "settings: (Ratio: number must be an integer",
		},
		{
			name:      "too many settings",
			body:      `{"siteId":"` + testUefiSettingsSiteID + `","hardwareClass":"` + testUefiSettingsHardwareClass + `","settings":` + string(tooManyJSON) + `}`,
			wantError: "settings: the length must be between 1 and 512",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var req APIUefiSettingsBaselineCreateRequest
			require.NoError(t, json.Unmarshal([]byte(tc.body), &req))
			err := req.Validate()
			if tc.wantError != "" {
				require.ErrorContains(t, err, tc.wantError)
				return
			}
			require.NoError(t, err)
			protoReq := req.ToProto()
			assert.Equal(t, testUefiSettingsHardwareClass, protoReq.GetHardwareClass())
			assert.Equal(t, "NPS4", protoReq.GetSettings()["Memory_NUMANodesPerSocket"].GetStringValue())
			assert.False(t, protoReq.GetSettings()["Processors_SMT"].GetBoolValue())
			assert.Equal(t, float64(2), protoReq.GetSettings()["CStateLimit"].GetNumberValue())
		})
	}
}

func TestAPIUefiSettingsBaselineUpdateRequest_Validate(t *testing.T) {
	cases := []struct {
		name          string
		body          string
		hardwareClass string
		wantVersion   *string
		wantError     string
	}{
		{
			name:          "without version",
			body:          `{"siteId":"` + testUefiSettingsSiteID + `","settings":{"Memory_NUMANodesPerSocket":"NPS1"}}`,
			hardwareClass: testUefiSettingsHardwareClass,
		},
		{
			name:          "null version",
			body:          `{"siteId":"` + testUefiSettingsSiteID + `","settings":{"Memory_NUMANodesPerSocket":"NPS1"},"ifVersionMatch":null}`,
			hardwareClass: testUefiSettingsHardwareClass,
		},
		{
			name:          "with version",
			body:          `{"siteId":"` + testUefiSettingsSiteID + `","settings":{"Memory_NUMANodesPerSocket":"NPS1"},"ifVersionMatch":"` + testUefiSettingsVersion + `"}`,
			hardwareClass: testUefiSettingsHardwareClass,
			wantVersion:   cutil.GetPtr(testUefiSettingsVersion),
		},
		{
			name:          "hardware class in body is ignored",
			body:          `{"siteId":"` + testUefiSettingsSiteID + `","hardwareClass":"dell-inc_poweredge-r750","settings":{"Memory_NUMANodesPerSocket":"NPS1"}}`,
			hardwareClass: testUefiSettingsHardwareClass,
		},
		{
			name:          "empty version",
			body:          `{"siteId":"` + testUefiSettingsSiteID + `","settings":{"Memory_NUMANodesPerSocket":"NPS1"},"ifVersionMatch":""}`,
			hardwareClass: testUefiSettingsHardwareClass,
			wantError:     "ifVersionMatch: version must use V<counter>-T<microseconds> format",
		},
		{
			name:          "malformed version",
			body:          `{"siteId":"` + testUefiSettingsSiteID + `","settings":{"Memory_NUMANodesPerSocket":"NPS1"},"ifVersionMatch":"2"}`,
			hardwareClass: testUefiSettingsHardwareClass,
			wantError:     "ifVersionMatch: version must use V<counter>-T<microseconds> format",
		},
		{
			name:          "invalid path hardware class",
			body:          `{"siteId":"` + testUefiSettingsSiteID + `","settings":{"Memory_NUMANodesPerSocket":"NPS1"}}`,
			hardwareClass: "unknown",
			wantError:     "hardwareClass: must be <manufacturer>_<model>",
		},
		{
			name:          "missing settings",
			body:          `{"siteId":"` + testUefiSettingsSiteID + `"}`,
			hardwareClass: testUefiSettingsHardwareClass,
			wantError:     "settings: a value is required",
		},
		{
			name:          "missing site",
			body:          `{"settings":{"Memory_NUMANodesPerSocket":"NPS1"}}`,
			hardwareClass: testUefiSettingsHardwareClass,
			wantError:     "siteId: a value is required",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var req APIUefiSettingsBaselineUpdateRequest
			require.NoError(t, json.Unmarshal([]byte(tc.body), &req))
			req.HardwareClass = tc.hardwareClass
			err := req.Validate()
			if tc.wantError != "" {
				require.ErrorContains(t, err, tc.wantError)
				return
			}
			require.NoError(t, err)
			protoReq := req.ToProto()
			assert.Equal(t, tc.hardwareClass, protoReq.GetHardwareClass())
			assert.Equal(t, "NPS1", protoReq.GetSettings()["Memory_NUMANodesPerSocket"].GetStringValue())
			assert.Equal(t, tc.wantVersion, protoReq.IfVersionMatch)
		})
	}
}

func TestAPIUefiSettingsBaselineDeleteRequest_Validate(t *testing.T) {
	cases := []struct {
		name          string
		hardwareClass string
		version       *string
		wantError     string
	}{
		{name: "without version", hardwareClass: testUefiSettingsHardwareClass},
		{name: "with version", hardwareClass: testUefiSettingsHardwareClass, version: cutil.GetPtr(testUefiSettingsVersion)},
		{name: "empty version", hardwareClass: testUefiSettingsHardwareClass, version: cutil.GetPtr(""), wantError: "ifVersionMatch: version must use"},
		{name: "zero counter", hardwareClass: testUefiSettingsHardwareClass, version: cutil.GetPtr("V0-T1"), wantError: "ifVersionMatch: version counter must not be zero"},
		{name: "invalid hardware class", hardwareClass: "Dell", wantError: "hardwareClass: must be <manufacturer>_<model>"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			req := APIUefiSettingsBaselineDeleteRequest{HardwareClass: tc.hardwareClass, IfVersionMatch: tc.version}
			err := req.Validate()
			if tc.wantError != "" {
				require.ErrorContains(t, err, tc.wantError)
				return
			}
			require.NoError(t, err)
			protoReq := req.ToProto()
			assert.Equal(t, tc.hardwareClass, protoReq.GetHardwareClass())
			assert.Equal(t, tc.version, protoReq.IfVersionMatch)
		})
	}
}

func TestAPIUefiSettingsBaseline_FromProto(t *testing.T) {
	updated := time.Date(2026, 11, 30, 12, 0, 0, 0, time.UTC)
	cases := []struct {
		name     string
		baseline *corev1.UefiSettingsBaseline
		want     APIUefiSettingsBaseline
	}{
		{
			name: "baseline",
			baseline: &corev1.UefiSettingsBaseline{
				HardwareClass: testUefiSettingsHardwareClass,
				Version:       testUefiSettingsVersion,
				Settings: map[string]*structpb.Value{
					"Memory_NUMANodesPerSocket": structpb.NewStringValue("NPS4"),
					"CStateLimit":               structpb.NewNumberValue(2),
				},
				UpdatedAt: timestamppb.New(updated),
				UpdatedBy: "spiffe-service-id/elektra-site-agent",
			},
			want: APIUefiSettingsBaseline{
				HardwareClass: testUefiSettingsHardwareClass,
				Version:       testUefiSettingsVersion,
				Settings:      APIUefiSettings{"Memory_NUMANodesPerSocket": "NPS4", "CStateLimit": float64(2)},
				Updated:       updated,
				UpdatedBy:     "spiffe-service-id/elektra-site-agent",
			},
		},
		{
			name:     "nil keeps the receiver",
			baseline: nil,
			want:     APIUefiSettingsBaseline{HardwareClass: "kept"},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := APIUefiSettingsBaseline{HardwareClass: "kept"}
			got.FromProto(tc.baseline)
			assert.Equal(t, tc.want, got)
		})
	}
}

func TestAPIUefiSettingsBaselines_FromProto(t *testing.T) {
	cases := []struct {
		name      string
		baselines []*corev1.UefiSettingsBaseline
		want      []string
	}{
		{
			name: "two baselines",
			baselines: []*corev1.UefiSettingsBaseline{
				{HardwareClass: "dell-inc_poweredge-r750", Settings: map[string]*structpb.Value{"CStateLimit": structpb.NewNumberValue(2)}},
				{HardwareClass: testUefiSettingsHardwareClass, Settings: map[string]*structpb.Value{"Processors_SMT": structpb.NewBoolValue(false)}},
			},
			want: []string{"dell-inc_poweredge-r750", testUefiSettingsHardwareClass},
		},
		{name: "none", baselines: nil, want: []string{}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var got APIUefiSettingsBaselines
			got.FromProto(tc.baselines)
			require.NotNil(t, got)
			classes := make([]string, 0, len(got))
			for _, baseline := range got {
				classes = append(classes, baseline.HardwareClass)
			}
			assert.Equal(t, tc.want, classes)
			data, err := json.Marshal(got)
			require.NoError(t, err)
			assert.True(t, strings.HasPrefix(string(data), "["))
		})
	}
}

func TestAPIUefiSettingsFixedSettings_FromProto(t *testing.T) {
	pattern := func(kind corev1.UefiSettingPatternKind, value string) *corev1.UefiSettingPattern {
		return &corev1.UefiSettingPattern{Kind: kind, Value: value}
	}
	cases := []struct {
		name    string
		fixed   *corev1.UefiSettingsFixedSettings
		want    APIUefiSettingsFixedSettings
		wantErr string
	}{
		{
			name: "every kind",
			fixed: &corev1.UefiSettingsFixedSettings{
				HardwareClass: testUefiSettingsHardwareClass,
				Settings: []*corev1.UefiSettingPattern{
					pattern(corev1.UefiSettingPatternKind_UEFI_SETTING_PATTERN_KIND_EXACT, "BootModes_SystemBootMode"),
					pattern(corev1.UefiSettingPatternKind_UEFI_SETTING_PATTERN_KIND_CONTAINS, "OptionRom"),
					pattern(corev1.UefiSettingPatternKind_UEFI_SETTING_PATTERN_KIND_PREFIX, "PendingOperation"),
				},
			},
			want: APIUefiSettingsFixedSettings{
				HardwareClass: testUefiSettingsHardwareClass,
				Settings: []APIUefiSettingPattern{
					{Kind: UefiSettingPatternKindExact, Value: "BootModes_SystemBootMode"},
					{Kind: UefiSettingPatternKindContains, Value: "OptionRom"},
					{Kind: UefiSettingPatternKindPrefix, Value: "PendingOperation"},
				},
			},
		},
		{
			name:  "none",
			fixed: &corev1.UefiSettingsFixedSettings{HardwareClass: testUefiSettingsHardwareClass},
			want:  APIUefiSettingsFixedSettings{HardwareClass: testUefiSettingsHardwareClass, Settings: []APIUefiSettingPattern{}},
		},
		{
			name: "unspecified kind",
			fixed: &corev1.UefiSettingsFixedSettings{
				HardwareClass: testUefiSettingsHardwareClass,
				Settings:      []*corev1.UefiSettingPattern{pattern(corev1.UefiSettingPatternKind_UEFI_SETTING_PATTERN_KIND_UNSPECIFIED, "Unknown")},
			},
			wantErr: `UEFI setting pattern "Unknown" has unknown kind UEFI_SETTING_PATTERN_KIND_UNSPECIFIED`,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var got APIUefiSettingsFixedSettings
			err := got.FromProto(tc.fixed)
			if tc.wantErr != "" {
				assert.EqualError(t, err, tc.wantErr)
				return
			}
			require.NoError(t, err)
			assert.Equal(t, tc.want, got)
			data, err := json.Marshal(got)
			require.NoError(t, err)
			assert.Contains(t, string(data), `"settings":[`)
		})
	}
}
