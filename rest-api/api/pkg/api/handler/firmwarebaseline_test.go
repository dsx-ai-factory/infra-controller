// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
	"cmp"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	tmocks "go.temporal.io/sdk/mocks"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

func TestCreateOrUpdateFirmwareBaselineHandler_Handle(t *testing.T) {
	db := common.TestInitDB(t)
	t.Cleanup(db.Close)
	common.TestSetupSchema(t, db)

	const org = "provider-org"
	admin := common.TestBuildUser(t, db, uuid.NewString(), org, []string{authz.ProviderAdminRole})
	viewer := common.TestBuildUser(t, db, uuid.NewString(), org, []string{authz.ProviderViewerRole})
	provider := common.TestBuildInfrastructureProvider(t, db, "Provider", org, admin)
	site := common.TestBuildSite(t, db, provider, "Site", admin)
	_, err := cdbm.NewSiteDAO(db).Update(t.Context(), nil, cdbm.SiteUpdateInput{
		SiteID: site.ID,
		Status: new(cdbm.SiteStatusRegistered),
	})
	require.NoError(t, err)
	pending := common.TestBuildSite(t, db, provider, "Pending", admin)
	otherAdmin := common.TestBuildUser(t, db, uuid.NewString(), "other-org", []string{authz.ProviderAdminRole})
	otherProvider := common.TestBuildInfrastructureProvider(t, db, "Other Provider", "other-org", otherAdmin)
	otherSite := common.TestBuildSite(t, db, otherProvider, "Other Site", otherAdmin)

	const manifest = `{
		"ProductName":"GB200NVL_72x1",
		"Milestones":[{"Name":" M1 ","BoardSKUs":[
			{"Type":"Compute Node","Components":{"Firmware":[{"Component":"BMC","Version":"1.0","Type":"Prod"}]}}
		]}]
	}`
	const baselineID = "GB200NVL_72x1_M1"
	bodyWith := func(siteID uuid.UUID, manifest string) string {
		return fmt.Sprintf(`{"siteId":%q,"manifest":%q,"scope":{"rackId":"rack-1"}}`, siteID.String(), manifest)
	}
	body := func(siteID uuid.UUID) string {
		return bodyWith(siteID, manifest)
	}
	valid := body(site.ID)
	// Accepted by validation, but large enough that escaping could push the
	// proxy request past Temporal's payload limit.
	largeManifest := `{"pad":"` + strings.Repeat("x", model.FirmwareBaselineManifestLargeBytes) + `"}`
	const sizeHint = "its size may be the cause"
	warnings := []string{"board A: unsupported type", "board B: no component has a version"}
	tests := []struct {
		name         string
		user         *cdbm.User
		body         string
		manifest     string
		coreErr      error
		change       corev1.FirmwareBaselineAssignmentChange
		warnings     []string
		wantStatus   int
		wantError    string
		wantSizeHint bool
		wantChange   model.FirmwareBaselineAssignmentChange
		wantLogLevel string
	}{
		{
			name: "accepted with warnings", user: admin, body: valid,
			change: corev1.FirmwareBaselineAssignmentChange_FIRMWARE_BASELINE_ASSIGNMENT_CHANGE_SET, warnings: warnings,
			wantStatus: http.StatusOK, wantChange: model.FirmwareBaselineAssignmentChangeSet, wantLogLevel: "warn",
		},
		{
			name: "same content already assigned", user: admin, body: valid,
			change:     corev1.FirmwareBaselineAssignmentChange_FIRMWARE_BASELINE_ASSIGNMENT_CHANGE_UNCHANGED,
			wantStatus: http.StatusOK, wantChange: model.FirmwareBaselineAssignmentChangeUnchanged, wantLogLevel: "info",
		},
		{
			name: "same baseline ID with different content", user: admin, body: valid,
			coreErr:    status.Error(codes.AlreadyExists, "firmware baseline already exists: "+baselineID),
			wantStatus: http.StatusConflict, wantError: "firmware baseline already exists: " + baselineID,
		},
		{
			name: "Core rejects manifest", user: admin, body: valid,
			coreErr:    status.Error(codes.InvalidArgument, "no versioned components"),
			wantStatus: http.StatusBadRequest, wantError: "no versioned components",
		},
		{
			// The rack is named in the request body, so Core's NotFound is a 400.
			name: "Core cannot find rack", user: admin, body: valid,
			coreErr:    status.Error(codes.NotFound, "rack not found: rack-1"),
			wantStatus: http.StatusBadRequest, wantError: "rack not found: rack-1",
		},
		{
			name: "unclassified proxy failure", user: admin, body: valid,
			coreErr:    status.Error(codes.Internal, "boom"),
			wantStatus: http.StatusInternalServerError, wantError: "boom",
		},
		{
			name: "unclassified proxy failure with a large manifest", user: admin, body: bodyWith(site.ID, largeManifest), manifest: largeManifest,
			coreErr:    status.Error(codes.Internal, "boom"),
			wantStatus: http.StatusInternalServerError, wantError: "boom", wantSizeHint: true,
		},
		{
			name: "classified failure with a large manifest", user: admin, body: bodyWith(site.ID, largeManifest), manifest: largeManifest,
			coreErr:    status.Error(codes.InvalidArgument, "no versioned components"),
			wantStatus: http.StatusBadRequest, wantError: "no versioned components",
		},
		{
			name: "manifest over the size limit", user: admin,
			body:       bodyWith(site.ID, strings.Repeat("x", model.FirmwareBaselineManifestMaxBytes+1)),
			wantStatus: http.StatusBadRequest, wantError: "must not exceed 1700000 bytes",
		},
		{name: "malformed JSON", user: admin, body: "{", wantStatus: http.StatusBadRequest, wantError: "Failed to parse request data"},
		{name: "missing scope", user: admin, body: fmt.Sprintf(`{"siteId":%q,"manifest":%q}`, site.ID.String(), manifest), wantStatus: http.StatusBadRequest, wantError: "scope"},
		{name: "missing user", body: valid, wantStatus: http.StatusInternalServerError, wantError: "Failed to retrieve current user"},
		{name: "provider viewer", user: viewer, body: valid, wantStatus: http.StatusForbidden, wantError: "Provider Admin"},
		{name: "not an org member", user: otherAdmin, body: valid, wantStatus: http.StatusForbidden, wantError: "membership"},
		{name: "another provider's site", user: admin, body: body(otherSite.ID), wantStatus: http.StatusForbidden, wantError: "doesn't belong"},
		{name: "unregistered site", user: admin, body: body(pending.ID), wantStatus: http.StatusBadRequest, wantError: "not in Registered state"},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			client := &tmocks.Client{}
			pool := sc.NewClientPool(nil)
			pool.IDClientMap[site.ID.String()] = client
			proxied := tc.coreErr != nil || tc.wantStatus == http.StatusOK
			if proxied {
				run := &tmocks.WorkflowRun{}
				if tc.coreErr != nil {
					run.On("Get", mock.Anything, mock.Anything).Return(swe.WrapErr(tc.coreErr)).Once()
				} else {
					id := &corev1.FirmwareBaselineId{Id: baselineID}
					reply, err := protojson.Marshal(&corev1.SetFirmwareBaselineResponse{
						BaselineId: id,
						Assignments: []*corev1.FirmwareBaselineAssignmentResult{{
							DeviceType: corev1.RackCapabilityType_RACK_CAPABILITY_TYPE_COMPUTE,
							Change:     tc.change,
							BaselineId: id,
						}},
						Warnings: tc.warnings,
					})
					require.NoError(t, err)
					run.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
						args.Get(1).(*grpcproxy.Response).ResponseJSON = reply
					}).Return(nil).Once()
				}
				t.Cleanup(func() { run.AssertExpectations(t) })
				client.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
					Run(func(args mock.Arguments) {
						proxy := args.Get(3).(grpcproxy.Request)
						assert.Equal(t, corev1.Forge_SetFirmwareBaseline_FullMethodName, proxy.FullMethod)
						assert.Empty(t, proxy.EncryptedSecrets)
						var req corev1.SetFirmwareBaselineRequest
						require.NoError(t, protojson.Unmarshal(proxy.RequestJSON, &req))
						assert.Equal(t, cmp.Or(tc.manifest, manifest), req.GetManifest())
						assert.Equal(t, "rack-1", req.GetScope().GetRackId().GetId())
					}).Return(run, nil).Once()
			}

			var logs bytes.Buffer
			previousLogger := log.Logger
			log.Logger = zerolog.New(zerolog.SyncWriter(&logs))
			t.Cleanup(func() { log.Logger = previousLogger })

			req := httptest.NewRequest(http.MethodPut, "/firmware/baseline", strings.NewReader(tc.body))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()
			c := echo.New().NewContext(req, rec)
			c.SetParamNames("orgName")
			c.SetParamValues(org)
			if tc.user != nil {
				c.Set("user", tc.user)
			}
			require.NoError(t, NewCreateOrUpdateFirmwareBaselineHandler(db, pool).Handle(c))
			require.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			client.AssertExpectations(t)
			assert.NotContains(t, logs.String(), "BoardSKUs")
			if !proxied {
				assert.Empty(t, client.Calls)
				assert.Contains(t, rec.Body.String(), tc.wantError)
				return
			}
			if tc.coreErr != nil {
				var apiErr cutil.APIError
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &apiErr))
				assert.Contains(t, apiErr.Message, tc.wantError)
				if tc.wantSizeHint {
					assert.Contains(t, apiErr.Message, sizeHint)
				} else {
					assert.NotContains(t, apiErr.Message, sizeHint)
				}
				assert.Nil(t, apiErr.Data)
				assert.NotContains(t, logs.String(), "Firmware Baseline accepted")
				return
			}

			var resp model.APIFirmwareBaselineResponse
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &resp))
			assert.Equal(t, baselineID, resp.BaselineID)
			require.Len(t, resp.Assignments, 1)
			assert.Equal(t, tc.wantChange, resp.Assignments[0].Change)
			assert.Equal(t, append([]string{}, tc.warnings...), resp.Warnings)

			accepted := 0
			for line := range bytes.Lines(logs.Bytes()) {
				var event struct {
					Level      string
					BaselineID string
					SiteID     string
					Scope      model.APIFirmwareBaselineScope
					Warnings   []string
				}
				require.NoError(t, json.Unmarshal(line, &event))
				if event.BaselineID == "" {
					continue
				}
				accepted++
				assert.Equal(t, tc.wantLogLevel, event.Level)
				assert.Equal(t, baselineID, event.BaselineID)
				assert.Equal(t, site.ID.String(), event.SiteID)
				assert.Equal(t, new("rack-1"), event.Scope.RackID)
				assert.Equal(t, tc.warnings, event.Warnings)
			}
			assert.Equal(t, 1, accepted)
		})
	}
}
