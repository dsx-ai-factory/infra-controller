// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	temporalCommon "go.temporal.io/api/common/v1"
	temporalFailure "go.temporal.io/api/failure/v1"
	tmocks "go.temporal.io/sdk/mocks"
	tp "go.temporal.io/sdk/temporal"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/structpb"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

const (
	testUefiSettingsBaselineClass     = "lenovo_thinksystem-sr675-v3"
	testUefiSettingsBaselineVersion   = "V2-T1789147200000000"
	testUefiSettingsUnresolvedDrivers = "cannot tell which UEFI settings NICo's drivers own on hardware class " +
		"'lenovo_thinksystem-sr675-v3': NICo cannot resolve a driver for console on BMC 192.0.2.20 " +
		"(vendor Acme, model unknown): ambiguous console selection at precedence DeploymentOverride: " +
		"[\"site-console-a\", \"site-console-b\"]. Add a bmc_driver_rules entry that selects a driver for console; " +
		"`nico-admin-cli site-explorer drivers 192.0.2.20` shows how each driver was chosen"
	testUefiSettingsLibredfish = "UEFI settings baselines are not supported on this site: it uses the libredfish " +
		"BMC backend; set bmc_backend = \"drivers\""
)

func TestCreateUefiSettingsBaselineHandler_Handle(t *testing.T) {
	cases := []struct {
		name        string
		roles       []string
		body        func(siteID string) any
		coreErr     error
		wantStatus  int
		wantMessage string
		wantProxied bool
	}{
		{
			name: "created",
			body: func(siteID string) any {
				return map[string]any{
					"siteId":        siteID,
					"hardwareClass": testUefiSettingsBaselineClass,
					"settings":      map[string]any{"Memory_NUMANodesPerSocket": "NPS4", "Processors_SMT": false, "CStateLimit": 2},
				}
			},
			wantStatus:  http.StatusCreated,
			wantProxied: true,
		},
		{
			name:        "malformed body",
			body:        func(string) any { return "invalid" },
			wantStatus:  http.StatusBadRequest,
			wantMessage: "Failed to parse request data, potentially invalid structure",
		},
		{
			name: "fractional setting",
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "hardwareClass": testUefiSettingsBaselineClass, "settings": map[string]any{"Ratio": 1.5}}
			},
			wantStatus:  http.StatusBadRequest,
			wantMessage: "Error validating UEFI Settings Baseline creation request data",
		},
		{
			name:  "tenant admin",
			roles: []string{authz.TenantAdminRole},
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "hardwareClass": testUefiSettingsBaselineClass, "settings": map[string]any{"Processors_SMT": false}}
			},
			wantStatus:  http.StatusForbidden,
			wantMessage: "User does not have Provider Admin role with org",
		},
		{
			name: "baseline exists",
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "hardwareClass": testUefiSettingsBaselineClass, "settings": map[string]any{"Processors_SMT": false}}
			},
			coreErr:     uefiSettingsBaselineCoreError(codes.AlreadyExists, "UEFI settings baseline already exists: "+testUefiSettingsBaselineClass),
			wantStatus:  http.StatusConflict,
			wantMessage: "UEFI settings baseline already exists: " + testUefiSettingsBaselineClass,
			wantProxied: true,
		},
		{
			name: "driver-owned setting",
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "hardwareClass": testUefiSettingsBaselineClass, "settings": map[string]any{"BootModes_SecureBoot": "Enabled"}}
			},
			coreErr:     uefiSettingsBaselineCoreError(codes.InvalidArgument, "NICo's drivers own BootModes_SecureBoot"),
			wantStatus:  http.StatusBadRequest,
			wantMessage: "NICo's drivers own BootModes_SecureBoot",
			wantProxied: true,
		},
		{
			name: "unresolved drivers",
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "hardwareClass": testUefiSettingsBaselineClass, "settings": map[string]any{"Processors_SMT": false}}
			},
			coreErr:     uefiSettingsBaselineCoreError(codes.FailedPrecondition, testUefiSettingsUnresolvedDrivers),
			wantStatus:  http.StatusPreconditionFailed,
			wantMessage: testUefiSettingsUnresolvedDrivers,
			wantProxied: true,
		},
		{
			name: "libredfish site",
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "hardwareClass": testUefiSettingsBaselineClass, "settings": map[string]any{"Processors_SMT": false}}
			},
			coreErr:     uefiSettingsBaselineCoreError(codes.Unimplemented, testUefiSettingsLibredfish),
			wantStatus:  http.StatusNotImplemented,
			wantMessage: testUefiSettingsLibredfish,
			wantProxied: true,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			fixture := newUefiSettingsBaselineHandlerFixture(t, tc.roles, testUefiSettingsBaselineProto(), tc.coreErr)
			handler := NewCreateUefiSettingsBaselineHandler(fixture.dbSession, fixture.scp)

			rec := fixture.request(t, handler.Handle, http.MethodPost, "/", "", tc.body(fixture.siteID))

			assert.Equal(t, tc.wantStatus, rec.Code)
			if !tc.wantProxied {
				assert.Empty(t, fixture.proxiedReq.FullMethod)
				assertUefiSettingsBaselineErrorMessage(t, rec, tc.wantMessage)
				return
			}
			assert.Equal(t, corev1.Forge_CreateUefiSettingsBaseline_FullMethodName, fixture.proxiedReq.FullMethod)
			var coreReq corev1.CreateUefiSettingsBaselineRequest
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReq.RequestJSON, &coreReq))
			assert.Equal(t, testUefiSettingsBaselineClass, coreReq.GetHardwareClass())
			if tc.coreErr != nil {
				assert.Contains(t, uefiSettingsBaselineErrorMessage(t, rec), tc.wantMessage)
				assert.NotContains(t, rec.Body.String(), "activity failed")
				return
			}
			assert.Equal(t, "NPS4", coreReq.GetSettings()["Memory_NUMANodesPerSocket"].GetStringValue())
			assert.IsType(t, &structpb.Value_BoolValue{}, coreReq.GetSettings()["Processors_SMT"].GetKind())
			assert.Equal(t, float64(2), coreReq.GetSettings()["CStateLimit"].GetNumberValue())
			assertUefiSettingsBaselineResponse(t, rec)
		})
	}
}

func TestGetAllUefiSettingsBaselineHandler_Handle(t *testing.T) {
	cases := []struct {
		name        string
		roles       []string
		response    *corev1.ListUefiSettingsBaselinesResponse
		omitSite    bool
		wantStatus  int
		wantClasses []string
		wantProxied bool
	}{
		{
			name: "baselines",
			response: &corev1.ListUefiSettingsBaselinesResponse{Baselines: []*corev1.UefiSettingsBaseline{
				{HardwareClass: "dell-inc_poweredge-r750", Version: "V1-T1789147200000000", Settings: map[string]*structpb.Value{"CStateLimit": structpb.NewNumberValue(2)}},
				testUefiSettingsBaselineProto(),
			}},
			wantStatus:  http.StatusOK,
			wantClasses: []string{"dell-inc_poweredge-r750", testUefiSettingsBaselineClass},
			wantProxied: true,
		},
		{
			name:        "no baselines",
			response:    &corev1.ListUefiSettingsBaselinesResponse{},
			wantStatus:  http.StatusOK,
			wantClasses: []string{},
			wantProxied: true,
		},
		{
			name:       "missing site",
			omitSite:   true,
			wantStatus: http.StatusBadRequest,
		},
		{
			name:       "tenant admin",
			roles:      []string{authz.TenantAdminRole},
			wantStatus: http.StatusForbidden,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			fixture := newUefiSettingsBaselineHandlerFixture(t, tc.roles, tc.response, nil)
			handler := NewGetAllUefiSettingsBaselineHandler(fixture.dbSession, fixture.scp)
			target := "/?siteId=" + fixture.siteID
			if tc.omitSite {
				target = "/"
			}

			rec := fixture.request(t, handler.Handle, http.MethodGet, target, "", nil)

			assert.Equal(t, tc.wantStatus, rec.Code)
			if !tc.wantProxied {
				assert.Empty(t, fixture.proxiedReq.FullMethod)
				return
			}
			assert.Equal(t, corev1.Forge_ListUefiSettingsBaselines_FullMethodName, fixture.proxiedReq.FullMethod)
			var resp []model.APIUefiSettingsBaseline
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &resp))
			require.NotNil(t, resp)
			classes := make([]string, 0, len(resp))
			for _, baseline := range resp {
				classes = append(classes, baseline.HardwareClass)
			}
			assert.Equal(t, tc.wantClasses, classes)
		})
	}
}

func TestGetUefiSettingsBaselineHandler_Handle(t *testing.T) {
	cases := []struct {
		name          string
		roles         []string
		hardwareClass string
		coreErr       error
		wantStatus    int
		wantMessage   string
		wantProxied   bool
	}{
		{
			name:          "found",
			hardwareClass: testUefiSettingsBaselineClass,
			wantStatus:    http.StatusOK,
			wantProxied:   true,
		},
		{
			name:          "invalid hardware class",
			hardwareClass: "Lenovo",
			wantStatus:    http.StatusBadRequest,
			wantMessage:   "Error validating UEFI Settings Baseline retrieval request data",
		},
		{
			name:          "tenant admin",
			roles:         []string{authz.TenantAdminRole},
			hardwareClass: testUefiSettingsBaselineClass,
			wantStatus:    http.StatusForbidden,
			wantMessage:   "User does not have Provider Admin role with org",
		},
		{
			name:          "not found",
			hardwareClass: "dell-inc_poweredge-r750",
			coreErr:       uefiSettingsBaselineCoreError(codes.NotFound, "UEFI settings baseline not found: dell-inc_poweredge-r750"),
			wantStatus:    http.StatusNotFound,
			wantMessage:   "UEFI settings baseline not found: dell-inc_poweredge-r750",
			wantProxied:   true,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			fixture := newUefiSettingsBaselineHandlerFixture(t, tc.roles, testUefiSettingsBaselineProto(), tc.coreErr)
			handler := NewGetUefiSettingsBaselineHandler(fixture.dbSession, fixture.scp)

			rec := fixture.request(t, handler.Handle, http.MethodGet, "/?siteId="+fixture.siteID, tc.hardwareClass, nil)

			assert.Equal(t, tc.wantStatus, rec.Code)
			if !tc.wantProxied {
				assert.Empty(t, fixture.proxiedReq.FullMethod)
				assertUefiSettingsBaselineErrorMessage(t, rec, tc.wantMessage)
				return
			}
			assert.Equal(t, corev1.Forge_GetUefiSettingsBaseline_FullMethodName, fixture.proxiedReq.FullMethod)
			var coreReq corev1.GetUefiSettingsBaselineRequest
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReq.RequestJSON, &coreReq))
			assert.Equal(t, tc.hardwareClass, coreReq.GetHardwareClass())
			if tc.coreErr != nil {
				assert.Contains(t, uefiSettingsBaselineErrorMessage(t, rec), tc.wantMessage)
				return
			}
			assertUefiSettingsBaselineResponse(t, rec)
		})
	}
}

func TestGetUefiSettingsFixedSettingsHandler_Handle(t *testing.T) {
	fixed := &corev1.UefiSettingsFixedSettings{
		HardwareClass: testUefiSettingsBaselineClass,
		Settings: []*corev1.UefiSettingPattern{
			{Kind: corev1.UefiSettingPatternKind_UEFI_SETTING_PATTERN_KIND_EXACT, Value: "BootModes_SystemBootMode"},
			{Kind: corev1.UefiSettingPatternKind_UEFI_SETTING_PATTERN_KIND_CONTAINS, Value: "OptionRom"},
			{Kind: corev1.UefiSettingPatternKind_UEFI_SETTING_PATTERN_KIND_PREFIX, Value: "PendingOperation"},
		},
	}
	unknownKind := &corev1.UefiSettingsFixedSettings{
		HardwareClass: testUefiSettingsBaselineClass,
		Settings:      []*corev1.UefiSettingPattern{{Kind: corev1.UefiSettingPatternKind(9), Value: "Future"}},
	}
	cases := []struct {
		name          string
		roles         []string
		hardwareClass string
		response      *corev1.UefiSettingsFixedSettings
		coreErr       error
		wantStatus    int
		wantMessage   string
		wantProxied   bool
	}{
		{
			name:          "found",
			hardwareClass: testUefiSettingsBaselineClass,
			response:      fixed,
			wantStatus:    http.StatusOK,
			wantProxied:   true,
		},
		{
			name:          "invalid hardware class",
			hardwareClass: "unknown",
			wantStatus:    http.StatusBadRequest,
			wantMessage:   "Error validating UEFI Settings fixed settings request data",
		},
		{
			name:          "tenant admin",
			roles:         []string{authz.TenantAdminRole},
			hardwareClass: testUefiSettingsBaselineClass,
			wantStatus:    http.StatusForbidden,
			wantMessage:   "User does not have Provider Admin role with org",
		},
		{
			name:          "unexplored hardware class",
			hardwareClass: "dell-inc_poweredge-r750",
			coreErr:       uefiSettingsBaselineCoreError(codes.NotFound, "no explored endpoint reports hardware class 'dell-inc_poweredge-r750'"),
			wantStatus:    http.StatusNotFound,
			wantMessage:   "no explored endpoint reports hardware class 'dell-inc_poweredge-r750'",
			wantProxied:   true,
		},
		{
			name:          "unresolved drivers",
			hardwareClass: testUefiSettingsBaselineClass,
			coreErr:       uefiSettingsBaselineCoreError(codes.FailedPrecondition, testUefiSettingsUnresolvedDrivers),
			wantStatus:    http.StatusPreconditionFailed,
			wantMessage:   testUefiSettingsUnresolvedDrivers,
			wantProxied:   true,
		},
		{
			name:          "libredfish site",
			hardwareClass: testUefiSettingsBaselineClass,
			coreErr:       uefiSettingsBaselineCoreError(codes.Unimplemented, testUefiSettingsLibredfish),
			wantStatus:    http.StatusNotImplemented,
			wantMessage:   testUefiSettingsLibredfish,
			wantProxied:   true,
		},
		{
			name:          "unknown pattern kind",
			hardwareClass: testUefiSettingsBaselineClass,
			response:      unknownKind,
			wantStatus:    http.StatusInternalServerError,
			wantMessage:   "Site returned invalid fixed UEFI settings",
			wantProxied:   true,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			fixture := newUefiSettingsBaselineHandlerFixture(t, tc.roles, tc.response, tc.coreErr)
			handler := NewGetUefiSettingsFixedSettingsHandler(fixture.dbSession, fixture.scp)

			rec := fixture.request(t, handler.Handle, http.MethodGet, "/?siteId="+fixture.siteID, tc.hardwareClass, nil)

			assert.Equal(t, tc.wantStatus, rec.Code)
			if !tc.wantProxied {
				assert.Empty(t, fixture.proxiedReq.FullMethod)
				assertUefiSettingsBaselineErrorMessage(t, rec, tc.wantMessage)
				return
			}
			assert.Equal(t, corev1.Forge_GetUefiSettingsFixedSettings_FullMethodName, fixture.proxiedReq.FullMethod)
			var coreReq corev1.GetUefiSettingsFixedSettingsRequest
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReq.RequestJSON, &coreReq))
			assert.Equal(t, tc.hardwareClass, coreReq.GetHardwareClass())
			if tc.wantMessage != "" {
				assert.Contains(t, uefiSettingsBaselineErrorMessage(t, rec), tc.wantMessage)
				return
			}
			var resp map[string]any
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &resp))
			assert.Equal(t, map[string]any{
				"hardwareClass": testUefiSettingsBaselineClass,
				"settings": []any{
					map[string]any{"kind": "exact", "value": "BootModes_SystemBootMode"},
					map[string]any{"kind": "contains", "value": "OptionRom"},
					map[string]any{"kind": "prefix", "value": "PendingOperation"},
				},
			}, resp)
		})
	}
}

func TestUpdateUefiSettingsBaselineHandler_Handle(t *testing.T) {
	cases := []struct {
		name        string
		roles       []string
		body        func(siteID string) any
		coreErr     error
		wantStatus  int
		wantMessage string
		wantVersion *string
		wantProxied bool
	}{
		{
			name: "with version",
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "settings": map[string]any{"Memory_NUMANodesPerSocket": "NPS1"}, "ifVersionMatch": testUefiSettingsBaselineVersion}
			},
			wantStatus:  http.StatusOK,
			wantVersion: cutil.GetPtr(testUefiSettingsBaselineVersion),
			wantProxied: true,
		},
		{
			name: "without version, body hardware class ignored",
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "hardwareClass": "dell-inc_poweredge-r750", "settings": map[string]any{"Memory_NUMANodesPerSocket": "NPS1"}}
			},
			wantStatus:  http.StatusOK,
			wantProxied: true,
		},
		{
			name: "malformed version",
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "settings": map[string]any{"Memory_NUMANodesPerSocket": "NPS1"}, "ifVersionMatch": "2"}
			},
			wantStatus:  http.StatusBadRequest,
			wantMessage: "Error validating UEFI Settings Baseline update request data",
		},
		{
			name:  "tenant admin",
			roles: []string{authz.TenantAdminRole},
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "settings": map[string]any{"Memory_NUMANodesPerSocket": "NPS1"}}
			},
			wantStatus:  http.StatusForbidden,
			wantMessage: "User does not have Provider Admin role with org",
		},
		{
			name: "stale version",
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "settings": map[string]any{"Memory_NUMANodesPerSocket": "NPS1"}, "ifVersionMatch": "V1-T1789147100000000"}
			},
			coreErr:     uefiSettingsBaselineCoreError(codes.FailedPrecondition, "UEFI settings baseline was modified concurrently"),
			wantStatus:  http.StatusPreconditionFailed,
			wantMessage: "UEFI settings baseline was modified concurrently",
			wantVersion: cutil.GetPtr("V1-T1789147100000000"),
			wantProxied: true,
		},
		{
			name: "unresolved drivers",
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "settings": map[string]any{"Memory_NUMANodesPerSocket": "NPS1"}}
			},
			coreErr:     uefiSettingsBaselineCoreError(codes.FailedPrecondition, testUefiSettingsUnresolvedDrivers),
			wantStatus:  http.StatusPreconditionFailed,
			wantMessage: testUefiSettingsUnresolvedDrivers,
			wantProxied: true,
		},
		{
			name: "libredfish site",
			body: func(siteID string) any {
				return map[string]any{"siteId": siteID, "settings": map[string]any{"Memory_NUMANodesPerSocket": "NPS1"}}
			},
			coreErr:     uefiSettingsBaselineCoreError(codes.Unimplemented, testUefiSettingsLibredfish),
			wantStatus:  http.StatusNotImplemented,
			wantMessage: testUefiSettingsLibredfish,
			wantProxied: true,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			fixture := newUefiSettingsBaselineHandlerFixture(t, tc.roles, testUefiSettingsBaselineProto(), tc.coreErr)
			handler := NewUpdateUefiSettingsBaselineHandler(fixture.dbSession, fixture.scp)

			rec := fixture.request(t, handler.Handle, http.MethodPatch, "/", testUefiSettingsBaselineClass, tc.body(fixture.siteID))

			assert.Equal(t, tc.wantStatus, rec.Code)
			if !tc.wantProxied {
				assert.Empty(t, fixture.proxiedReq.FullMethod)
				assertUefiSettingsBaselineErrorMessage(t, rec, tc.wantMessage)
				return
			}
			assert.Equal(t, corev1.Forge_UpdateUefiSettingsBaseline_FullMethodName, fixture.proxiedReq.FullMethod)
			var coreReq corev1.UpdateUefiSettingsBaselineRequest
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReq.RequestJSON, &coreReq))
			assert.Equal(t, testUefiSettingsBaselineClass, coreReq.GetHardwareClass())
			assert.Equal(t, "NPS1", coreReq.GetSettings()["Memory_NUMANodesPerSocket"].GetStringValue())
			assert.Equal(t, tc.wantVersion, coreReq.IfVersionMatch)
			if tc.coreErr != nil {
				assert.Contains(t, uefiSettingsBaselineErrorMessage(t, rec), tc.wantMessage)
				return
			}
			assertUefiSettingsBaselineResponse(t, rec)
		})
	}
}

func TestDeleteUefiSettingsBaselineHandler_Handle(t *testing.T) {
	cases := []struct {
		name          string
		roles         []string
		hardwareClass string
		query         string
		coreErr       error
		wantStatus    int
		wantMessage   string
		wantVersion   *string
		wantProxied   bool
	}{
		{
			name:          "with version",
			hardwareClass: testUefiSettingsBaselineClass,
			query:         "&ifVersionMatch=" + testUefiSettingsBaselineVersion,
			wantStatus:    http.StatusNoContent,
			wantVersion:   cutil.GetPtr(testUefiSettingsBaselineVersion),
			wantProxied:   true,
		},
		{
			name:          "without version",
			hardwareClass: testUefiSettingsBaselineClass,
			wantStatus:    http.StatusNoContent,
			wantProxied:   true,
		},
		{
			name:          "empty version",
			hardwareClass: testUefiSettingsBaselineClass,
			query:         "&ifVersionMatch=",
			wantStatus:    http.StatusBadRequest,
			wantMessage:   "Error validating UEFI Settings Baseline deletion request data",
		},
		{
			name:          "invalid hardware class",
			hardwareClass: "any",
			wantStatus:    http.StatusBadRequest,
			wantMessage:   "Error validating UEFI Settings Baseline deletion request data",
		},
		{
			name:          "tenant admin",
			roles:         []string{authz.TenantAdminRole},
			hardwareClass: testUefiSettingsBaselineClass,
			wantStatus:    http.StatusForbidden,
			wantMessage:   "User does not have Provider Admin role with org",
		},
		{
			name:          "allocated instances",
			hardwareClass: testUefiSettingsBaselineClass,
			coreErr:       uefiSettingsBaselineCoreError(codes.FailedPrecondition, "hardware class '"+testUefiSettingsBaselineClass+"' has allocated instances"),
			wantStatus:    http.StatusPreconditionFailed,
			wantMessage:   "hardware class '" + testUefiSettingsBaselineClass + "' has allocated instances",
			wantProxied:   true,
		},
		{
			name:          "libredfish site",
			hardwareClass: testUefiSettingsBaselineClass,
			coreErr:       uefiSettingsBaselineCoreError(codes.Unimplemented, testUefiSettingsLibredfish),
			wantStatus:    http.StatusNotImplemented,
			wantMessage:   testUefiSettingsLibredfish,
			wantProxied:   true,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			fixture := newUefiSettingsBaselineHandlerFixture(t, tc.roles, nil, tc.coreErr)
			handler := NewDeleteUefiSettingsBaselineHandler(fixture.dbSession, fixture.scp)

			rec := fixture.request(t, handler.Handle, http.MethodDelete, "/?siteId="+fixture.siteID+tc.query, tc.hardwareClass, nil)

			assert.Equal(t, tc.wantStatus, rec.Code)
			if !tc.wantProxied {
				assert.Empty(t, fixture.proxiedReq.FullMethod)
				assertUefiSettingsBaselineErrorMessage(t, rec, tc.wantMessage)
				return
			}
			assert.Equal(t, corev1.Forge_DeleteUefiSettingsBaseline_FullMethodName, fixture.proxiedReq.FullMethod)
			var coreReq corev1.DeleteUefiSettingsBaselineRequest
			require.NoError(t, protojson.Unmarshal(fixture.proxiedReq.RequestJSON, &coreReq))
			assert.Equal(t, tc.hardwareClass, coreReq.GetHardwareClass())
			assert.Equal(t, tc.wantVersion, coreReq.IfVersionMatch)
			if tc.coreErr != nil {
				assert.Contains(t, uefiSettingsBaselineErrorMessage(t, rec), tc.wantMessage)
				return
			}
			assert.Empty(t, rec.Body.Bytes())
		})
	}
}

func testUefiSettingsBaselineProto() *corev1.UefiSettingsBaseline {
	return &corev1.UefiSettingsBaseline{
		HardwareClass: testUefiSettingsBaselineClass,
		Version:       testUefiSettingsBaselineVersion,
		Settings: map[string]*structpb.Value{
			"Memory_NUMANodesPerSocket": structpb.NewStringValue("NPS4"),
			"Processors_SMT":            structpb.NewBoolValue(false),
			"CStateLimit":               structpb.NewNumberValue(2),
		},
		UpdatedAt: timestamppb.New(time.Date(2026, 11, 30, 12, 0, 0, 0, time.UTC)),
		UpdatedBy: "spiffe-service-id/elektra-site-agent",
	}
}

func assertUefiSettingsBaselineResponse(t *testing.T, rec *httptest.ResponseRecorder) {
	t.Helper()
	var resp map[string]any
	require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &resp))
	assert.Equal(t, map[string]any{
		"hardwareClass": testUefiSettingsBaselineClass,
		"version":       testUefiSettingsBaselineVersion,
		"settings":      map[string]any{"Memory_NUMANodesPerSocket": "NPS4", "Processors_SMT": false, "CStateLimit": float64(2)},
		"updated":       "2026-11-30T12:00:00Z",
		"updatedBy":     "spiffe-service-id/elektra-site-agent",
	}, resp)
}

func assertUefiSettingsBaselineErrorMessage(t *testing.T, rec *httptest.ResponseRecorder, want string) {
	t.Helper()
	assert.Equal(t, want, uefiSettingsBaselineErrorMessage(t, rec))
}

func uefiSettingsBaselineErrorMessage(t *testing.T, rec *httptest.ResponseRecorder) string {
	t.Helper()
	var apiErr struct {
		Message string `json:"message"`
	}
	require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &apiErr))
	return apiErr.Message
}

func uefiSettingsBaselineCoreError(code codes.Code, message string) error {
	converter := tp.GetDefaultFailureConverter()
	return converter.FailureToError(&temporalFailure.Failure{
		Message: "activity failed",
		Cause:   converter.ErrorToFailure(swe.WrapErr(status.Error(code, message))),
		FailureInfo: &temporalFailure.Failure_ActivityFailureInfo{
			ActivityFailureInfo: &temporalFailure.ActivityFailureInfo{
				ActivityType: &temporalCommon.ActivityType{Name: "InvokeCoreGRPCOnSite"},
			},
		},
	})
}

type uefiSettingsBaselineHandlerFixture struct {
	dbSession  *cdb.Session
	scp        *sc.ClientPool
	org        string
	siteID     string
	user       *cdbm.User
	proxiedReq *grpcproxy.Request
}

func newUefiSettingsBaselineHandlerFixture(t *testing.T, roles []string, response proto.Message, getErr error) uefiSettingsBaselineHandlerFixture {
	t.Helper()

	dbSession := common.TestInitDB(t)
	t.Cleanup(dbSession.Close)
	common.TestSetupSchema(t, dbSession)

	if roles == nil {
		roles = []string{authz.ProviderAdminRole}
	}
	org := "test-org"
	user := common.TestBuildUser(t, dbSession, "test-starfleet-id", org, roles)
	ip := common.TestBuildInfrastructureProvider(t, dbSession, "Test Infrastructure Provider", org, user)
	site := common.TestBuildSite(t, dbSession, ip, "Test Site", user)
	sDAO := cdbm.NewSiteDAO(dbSession)
	_, err := sDAO.Update(context.Background(), nil, cdbm.SiteUpdateInput{SiteID: site.ID, Status: cutil.GetPtr(cdbm.SiteStatusRegistered)})
	require.NoError(t, err)

	proxiedReq := &grpcproxy.Request{}
	wrun := &tmocks.WorkflowRun{}
	wrun.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		if response == nil || getErr != nil {
			return
		}
		responseJSON, err := protojson.Marshal(response)
		require.NoError(t, err)
		args.Get(1).(*grpcproxy.Response).ResponseJSON = responseJSON
	}).Return(getErr)

	tsc := &tmocks.Client{}
	tsc.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.MatchedBy(func(req grpcproxy.Request) bool {
		*proxiedReq = req
		return true
	})).Return(wrun, nil)

	scp := sc.NewClientPool(nil)
	scp.IDClientMap[site.ID.String()] = tsc

	return uefiSettingsBaselineHandlerFixture{
		dbSession: dbSession, scp: scp, org: org, siteID: site.ID.String(), user: user, proxiedReq: proxiedReq,
	}
}

func (f uefiSettingsBaselineHandlerFixture) request(t *testing.T, handler func(echo.Context) error, method, target, hardwareClass string, body any) *httptest.ResponseRecorder {
	t.Helper()

	var requestBody []byte
	if body != nil {
		data, err := json.Marshal(body)
		require.NoError(t, err)
		requestBody = data
	}
	req := httptest.NewRequest(method, target, bytes.NewReader(requestBody))
	req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
	rec := httptest.NewRecorder()
	e := echo.New()
	ec := e.NewContext(req, rec)
	ec.SetParamNames("orgName", "hardwareClass")
	ec.SetParamValues(f.org, hardwareClass)
	ec.Set("user", f.user)

	require.NoError(t, handler(ec))
	return rec
}
