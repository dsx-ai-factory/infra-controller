// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbu "github.com/NVIDIA/infra-controller/rest-api/db/pkg/util"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun/extra/bundebug"
	temporalEnums "go.temporal.io/api/enums/v1"
	tClient "go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
	tp "go.temporal.io/sdk/temporal"
	"google.golang.org/protobuf/proto"
)

const testTrayNvosPortsJSON = `[{"mac":"00:11:22:33:44:55","servicePort":22,"addresses":[{"addressFamily":"ADDRESS_FAMILY_V4","address":"192.0.2.20"}],"isPrimary":true}]`
const testTrayNvosDescription = `{"nvos_ports":` + testTrayNvosPortsJSON + `,"nvos_ip":"192.0.2.20","operator":"keep"}`
const testTrayAPINvosPortsJSON = `[{"mac":"00:11:22:33:44:55","servicePort":22,"addresses":[{"addressFamily":"IPv4","address":"192.0.2.20"}],"isPrimary":true}]`

func testTrayInitDB(t *testing.T) *cdb.Session {
	dbSession := cdbu.GetTestDBSession(t, false)
	dbSession.DB.AddQueryHook(bundebug.NewQueryHook(
		bundebug.WithEnabled(false),
		bundebug.FromEnv("BUNDEBUG"),
	))

	ctx := context.Background()

	// Reset required tables in dependency order
	err := dbSession.DB.ResetModel(ctx, (*cdbm.User)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.InfrastructureProvider)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.Tenant)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.Site)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.TenantSite)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.TenantAccount)(nil))
	assert.Nil(t, err)

	return dbSession
}

func testTraySetupTestData(t *testing.T, dbSession *cdb.Session, org string) (*cdbm.InfrastructureProvider, *cdbm.Site, *cdbm.Tenant) {
	ctx := context.Background()

	// Create infrastructure provider
	ip := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "test-provider",
		Org:  org,
	}
	_, err := dbSession.DB.NewInsert().Model(ip).Exec(ctx)
	assert.Nil(t, err)

	// Create site with Flow enabled
	site := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "test-site",
		Org:                      org,
		InfrastructureProviderID: ip.ID,
		Status:                   cdbm.SiteStatusRegistered,
		Config:                   &cdbm.SiteConfig{Flow: true},
	}
	_, err = dbSession.DB.NewInsert().Model(site).Exec(ctx)
	assert.Nil(t, err)

	// Create tenant with TargetedInstanceCreation enabled (privileged tenant)
	tenant := &cdbm.Tenant{
		ID:        uuid.New(),
		Org:       org,
		CreatedBy: uuid.New(),
	}
	_, err = dbSession.DB.NewInsert().Model(tenant).Exec(ctx)
	assert.Nil(t, err)

	// Create tenant account for privileged tenant
	ta := &cdbm.TenantAccount{
		ID:                       uuid.New(),
		TenantID:                 &tenant.ID,
		InfrastructureProviderID: ip.ID,
		Status:                   cdbm.TenantAccountStatusReady,
		Config:                   cdbm.TenantAccountConfig{TargetedInstanceCreation: true},
	}
	_, err = dbSession.DB.NewInsert().Model(ta).Exec(ctx)
	assert.Nil(t, err)

	return ip, site, tenant
}

func testTrayBuildUser(t *testing.T, dbSession *cdb.Session, starfleetID string, org string, roles []string) *cdbm.User {
	uDAO := cdbm.NewUserDAO(dbSession)

	OrgData := cdbm.OrgData{}
	OrgData[org] = cdbm.Org{
		ID:          123,
		Name:        org,
		DisplayName: org,
		OrgType:     "ENTERPRISE",
		Roles:       roles,
	}
	u, err := uDAO.Create(
		context.Background(),
		nil,
		cdbm.UserCreateInput{
			AuxiliaryID: nil,
			StarfleetID: &starfleetID,
			Email:       cutil.GetPtr("test@test.com"),
			FirstName:   cutil.GetPtr("Test"),
			LastName:    cutil.GetPtr("User"),
			OrgData:     OrgData,
		},
	)
	assert.Nil(t, err)

	return u
}

// createMockComponent creates a mock Flow Component for testing
func createMockComponent(id, name, manufacturer, modelStr, componentID string, compType flowv1.ComponentType, rackID string) *flowv1.Component {
	comp := &flowv1.Component{
		Type:        compType,
		ComponentId: componentID,
		Info: &flowv1.DeviceInfo{
			Id:           &flowv1.UUID{Id: id},
			Name:         name,
			Manufacturer: manufacturer,
			Model:        &modelStr,
		},
	}
	if rackID != "" {
		comp.RackId = &flowv1.UUID{Id: uuid.NewString()}
		comp.RackExternalId = rackID
	}
	return comp
}

func TestGetTrayHandler_Handle(t *testing.T) {
	// Setup
	dbSession := testTrayInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site, _ := testTraySetupTestData(t, dbSession, org)

	// Create a site without Flow enabled
	siteNoRLA := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "test-site-no-flow",
		Org:                      org,
		InfrastructureProviderID: site.InfrastructureProviderID,
		Status:                   cdbm.SiteStatusRegistered,
		Config:                   &cdbm.SiteConfig{},
	}
	_, err := dbSession.DB.NewInsert().Model(siteNoRLA).Exec(context.Background())
	assert.Nil(t, err)

	// Create provider user
	providerUser := testTrayBuildUser(t, dbSession, "provider-user-tray-get", org, []string{authz.ProviderAdminRole})

	// Create tenant user (no provider role, no site access)
	tenantUser := testTrayBuildUser(t, dbSession, "tenant-user-tray-get", org, []string{authz.TenantAdminRole})

	handler := NewGetTrayHandler(dbSession, nil, scp, cfg)

	trayID := "nico-machine-001"

	// Create mock component for success cases
	mockComponent := createMockComponent(
		uuid.NewString(), "compute-tray-1", "NVIDIA", "GB200", trayID,
		flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, "rack-id-1",
	)

	mockComponent.Bmcs = []*flowv1.BMCInfo{{MacAddress: "d8:ab:cd:ef:00:01"}}
	trayMAC := model.NewAPITray(mockComponent).BMCs[0].MacAddress

	switchComponent := createMockComponent(
		uuid.NewString(), "switch-tray-1", "NVIDIA", "NVL-Switch", "core-switch-1",
		flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH, "rack-id-1",
	)
	switchComponent.Info.Description = cutil.GetPtr(testTrayNvosDescription)

	ctx := context.Background()

	percentLabelComponent := createMockComponent(
		uuid.NewString(), "compute-tray-percent", "NVIDIA", "GB200", "unit%label",
		flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, "rack-id-1",
	)
	encodedSlashComponent := createMockComponent(
		uuid.NewString(), "compute-tray-encoded-slash", "NVIDIA", "GB200", "unit%2Flabel",
		flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, "rack-id-1",
	)

	tests := []struct {
		name               string
		reqOrg             string
		user               *cdbm.User
		trayID             string
		expectedTrayID     string
		expectedResponseID string
		checkResponse      func(*testing.T, *model.APITray)
		queryParams        map[string]string
		mockComponent      *flowv1.Component
		expectedStatus     int
		expectedMessage    string
		wantErr            bool
	}{
		{
			name:            "failure - malformed siteId",
			reqOrg:          org,
			user:            providerUser,
			trayID:          trayID,
			queryParams:     map[string]string{"siteId": "invalid-uuid"},
			expectedStatus:  http.StatusBadRequest,
			wantErr:         true,
			expectedMessage: "Failed to validate Site specified in request: invalid ID",
		},
		{
			name:   "success - get tray by ID",
			reqOrg: org,
			user:   providerUser,
			trayID: trayID,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
			},
			mockComponent:  mockComponent,
			expectedStatus: http.StatusOK,
			wantErr:        false,
		},
		{
			name:               "success - get NVSwitch ports outside description",
			reqOrg:             org,
			user:               providerUser,
			trayID:             "core-switch-1",
			expectedResponseID: "core-switch-1",
			queryParams: map[string]string{
				"siteId": site.ID.String(),
			},
			mockComponent:  switchComponent,
			expectedStatus: http.StatusOK,
			checkResponse: func(t *testing.T, tray *model.APITray) {
				assert.Equal(t, "NVSwitch", tray.Type)
				assert.JSONEq(t, `{"nvos_ip":"192.0.2.20","operator":"keep"}`, tray.Description)
				ports, err := json.Marshal(tray.NvosPorts)
				require.NoError(t, err)
				assert.JSONEq(t, testTrayAPINvosPortsJSON, string(ports))
			},
		},
		{
			name:           "success - get tray by response MAC",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayMAC,
			queryParams:    map[string]string{"siteId": site.ID.String()},
			mockComponent:  mockComponent,
			expectedStatus: http.StatusOK,
		},
		{
			name:           "success - get tray by percent-encoded response MAC",
			reqOrg:         org,
			user:           providerUser,
			trayID:         strings.ReplaceAll(trayMAC, ":", "%3A"),
			expectedTrayID: trayMAC,
			queryParams:    map[string]string{"siteId": site.ID.String()},
			mockComponent:  mockComponent,
			expectedStatus: http.StatusOK,
		},
		{
			name:               "success - percent-encoded percent sign decoded once",
			reqOrg:             org,
			user:               providerUser,
			trayID:             "unit%25label",
			expectedTrayID:     "unit%label",
			expectedResponseID: "unit%label",
			queryParams:        map[string]string{"siteId": site.ID.String()},
			mockComponent:      percentLabelComponent,
			expectedStatus:     http.StatusOK,
		},
		{
			name:               "success - percent-encoded slash sequence decoded once",
			reqOrg:             org,
			user:               providerUser,
			trayID:             "unit%252Flabel",
			expectedTrayID:     "unit%2Flabel",
			expectedResponseID: "unit%2Flabel",
			queryParams:        map[string]string{"siteId": site.ID.String()},
			mockComponent:      encodedSlashComponent,
			expectedStatus:     http.StatusOK,
		},
		{
			name:   "failure - Flow not enabled on site",
			reqOrg: org,
			user:   providerUser,
			trayID: trayID,
			queryParams: map[string]string{
				"siteId": siteNoRLA.ID.String(),
			},
			expectedStatus: http.StatusPreconditionFailed,
			wantErr:        true,
		},
		{
			name:        "failure - missing siteId",
			reqOrg:      org,
			user:        providerUser,
			trayID:      trayID,
			queryParams: map[string]string{
				// no siteId
			},
			expectedStatus: http.StatusBadRequest,
			wantErr:        true,
		},
		{
			name:   "failure - invalid siteId",
			reqOrg: org,
			user:   providerUser,
			trayID: trayID,
			queryParams: map[string]string{
				"siteId": uuid.New().String(), // non-existent site
			},
			expectedStatus: http.StatusBadRequest,
			wantErr:        true,
		},
		{
			name:   "failure - tray not found (nil component)",
			reqOrg: org,
			user:   providerUser,
			trayID: trayID,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
			},
			mockComponent:  nil,
			expectedStatus: http.StatusNotFound,
			wantErr:        true,
		},
		{
			name:   "failure - tenant access denied (no site access)",
			reqOrg: org,
			user:   tenantUser,
			trayID: trayID,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
			},
			expectedStatus: http.StatusForbidden,
			wantErr:        true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			// Setup mock Temporal client
			mockTemporalClient := &tmocks.Client{}
			mockWorkflowRun := &tmocks.WorkflowRun{}
			mockWorkflowRun.On("GetID").Return("test-workflow-id")
			testFlowProxyReply(t, mockWorkflowRun, &flowv1.GetComponentInfoResponse{Component: tt.mockComponent})
			testFlowProxyMethodDispatch(t, mockTemporalClient, mockWorkflowRun, flowv1.Flow_GetComponentInfoByID_FullMethodName, func(args mock.Arguments) {
				var request flowv1.GetComponentInfoByIDRequest
				testFlowProxyRequest(t, args, &request)
				expectedTrayID := tt.trayID
				if tt.expectedTrayID != "" {
					expectedTrayID = tt.expectedTrayID
				}
				assert.Equal(t, expectedTrayID, request.GetId().GetId())
			})
			scp.IDClientMap[site.ID.String()] = mockTemporalClient

			// Build query string
			q := url.Values{}
			for k, v := range tt.queryParams {
				q.Set(k, v)
			}
			path := fmt.Sprintf("/v2/org/%s/nico/tray/%s?%s", tt.reqOrg, tt.trayID, q.Encode())

			req := httptest.NewRequest(http.MethodGet, path, nil)
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			e := echo.New()
			e.Use(func(next echo.HandlerFunc) echo.HandlerFunc {
				return func(c echo.Context) error {
					c.Set("user", tt.user)
					return next(c)
				}
			})
			e.GET("/v2/org/:orgName/nico/tray/:id", handler.Handle)
			e.ServeHTTP(rec, req.WithContext(ctx))
			if tt.expectedStatus != rec.Code {
				t.Errorf("GetTrayHandler.Handle() status = %v, want %v, response: %v", rec.Code, tt.expectedStatus, rec.Body.String())
			}

			require.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedMessage != "" {
				var response map[string]any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tt.expectedMessage, response["message"])
			}
			if tt.expectedStatus != http.StatusOK {
				return
			}

			// Verify response
			var apiTray model.APITray
			err = json.Unmarshal(rec.Body.Bytes(), &apiTray)
			assert.NoError(t, err)
			expectedResponseID := trayID
			if tt.expectedResponseID != "" {
				expectedResponseID = tt.expectedResponseID
			}
			assert.Equal(t, expectedResponseID, apiTray.ID)
			if tt.checkResponse != nil {
				tt.checkResponse(t, &apiTray)
			}
			if tt.expectedResponseID != "" {
				return
			}
			assert.Equal(t, "Compute", apiTray.Type)
			assert.Equal(t, "NVIDIA", apiTray.Manufacturer)
			require.Len(t, apiTray.BMCs, 1)
			assert.Equal(t, "d8:ab:cd:ef:00:01", apiTray.BMCs[0].MacAddress)
		})
	}
}

func TestGetAllTrayHandler_Handle(t *testing.T) {
	// Setup
	e := echo.New()
	dbSession := testTrayInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site, _ := testTraySetupTestData(t, dbSession, org)

	// Create a site without Flow enabled
	siteNoRLA := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "test-site-no-flow",
		Org:                      org,
		InfrastructureProviderID: site.InfrastructureProviderID,
		Status:                   cdbm.SiteStatusRegistered,
		Config:                   &cdbm.SiteConfig{},
	}
	_, err := dbSession.DB.NewInsert().Model(siteNoRLA).Exec(context.Background())
	assert.Nil(t, err)

	// Create provider user
	providerUser := testTrayBuildUser(t, dbSession, "provider-user-tray", org, []string{authz.ProviderAdminRole})

	// Create tenant user (no provider role, no site access)
	tenantUser := testTrayBuildUser(t, dbSession, "tenant-user-tray", org, []string{authz.TenantAdminRole})

	handler := NewGetAllTrayHandler(dbSession, nil, scp, cfg)

	rackID := uuid.New().String()

	// Helper to create mock Flow response
	createMockRLAResponse := func(components []*flowv1.Component, total int32) *flowv1.GetComponentsResponse {
		return &flowv1.GetComponentsResponse{
			Components: components,
			Total:      total,
		}
	}

	// Create test components (trays)
	testComponents := []*flowv1.Component{
		createMockComponent("tray-1", "Compute-001", "NVIDIA", "GB200", "comp-1", flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, rackID),
		createMockComponent("tray-2", "Compute-002", "NVIDIA", "GB200", "comp-2", flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, rackID),
		createMockComponent("tray-3", "Switch-001", "NVIDIA", "NVL-Switch", "comp-3", flowv1.ComponentType_COMPONENT_TYPE_NVSWITCH, rackID),
		createMockComponent("tray-4", "Power-001", "NVIDIA", "PowerShelf", "comp-4", flowv1.ComponentType_COMPONENT_TYPE_POWERSHELF, rackID),
		createMockComponent("tray-5", "ToRSwitch-001", "Dell", "S5248", "comp-5", flowv1.ComponentType_COMPONENT_TYPE_TORSWITCH, rackID),
	}

	testComponents[2].Info.Description = cutil.GetPtr(testTrayNvosDescription)

	ctx := context.Background()

	tests := []struct {
		name            string
		reqOrg          string
		user            *cdbm.User
		queryParams     map[string]string
		mockResponse    *flowv1.GetComponentsResponse
		expectedStatus  int
		expectedMessage string
		expectedCount   int
		expectedTotal   *int
		wantErr         bool
	}{
		{
			name:            "failure - malformed siteId",
			reqOrg:          org,
			user:            providerUser,
			queryParams:     map[string]string{"siteId": "invalid-uuid"},
			expectedStatus:  http.StatusBadRequest,
			wantErr:         true,
			expectedMessage: "Failed to validate Site specified in request: invalid ID",
		},
		{
			name:   "success - get all trays",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
			},
			mockResponse:   createMockRLAResponse(testComponents, int32(len(testComponents))),
			expectedStatus: http.StatusOK,
			expectedCount:  len(testComponents),
			expectedTotal:  cutil.GetPtr(len(testComponents)),
			wantErr:        false,
		},
		{
			name:   "success - filter by rackId",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
				"rackId": rackID,
			},
			mockResponse:   createMockRLAResponse(testComponents, int32(len(testComponents))),
			expectedStatus: http.StatusOK,
			expectedCount:  len(testComponents),
			expectedTotal:  cutil.GetPtr(len(testComponents)),
			wantErr:        false,
		},
		{
			name:   "success - filter by type compute",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
				"type":   "Compute",
			},
			mockResponse:   createMockRLAResponse(testComponents[:2], 2),
			expectedStatus: http.StatusOK,
			expectedCount:  2,
			expectedTotal:  cutil.GetPtr(2),
			wantErr:        false,
		},
		{
			name:   "success - filter by rackName",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId":   site.ID.String(),
				"rackName": "Rack-001",
			},
			mockResponse:   createMockRLAResponse(testComponents, int32(len(testComponents))),
			expectedStatus: http.StatusOK,
			expectedCount:  len(testComponents),
			expectedTotal:  cutil.GetPtr(len(testComponents)),
			wantErr:        false,
		},
		{
			name:   "success - pagination",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId":     site.ID.String(),
				"pageNumber": "1",
				"pageSize":   "2",
			},
			mockResponse:   createMockRLAResponse(testComponents[:2], int32(len(testComponents))),
			expectedStatus: http.StatusOK,
			expectedCount:  2,
			expectedTotal:  cutil.GetPtr(len(testComponents)),
			wantErr:        false,
		},
		{
			name:   "success - orderBy name ASC",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId":  site.ID.String(),
				"orderBy": "NAME_ASC",
			},
			mockResponse:   createMockRLAResponse(testComponents, int32(len(testComponents))),
			expectedStatus: http.StatusOK,
			expectedCount:  len(testComponents),
			expectedTotal:  cutil.GetPtr(len(testComponents)),
			wantErr:        false,
		},
		{
			name:   "success - orderBy manufacturer DESC",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId":  site.ID.String(),
				"orderBy": "MANUFACTURER_DESC",
			},
			mockResponse:   createMockRLAResponse(testComponents, int32(len(testComponents))),
			expectedStatus: http.StatusOK,
			expectedCount:  len(testComponents),
			expectedTotal:  cutil.GetPtr(len(testComponents)),
			wantErr:        false,
		},
		{
			name:   "failure - Flow not enabled on site",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": siteNoRLA.ID.String(),
			},
			mockResponse:   nil,
			expectedStatus: http.StatusPreconditionFailed,
			wantErr:        true,
		},
		{
			name:        "failure - missing siteId",
			reqOrg:      org,
			user:        providerUser,
			queryParams: map[string]string{
				// no siteId
			},
			mockResponse:   nil,
			expectedStatus: http.StatusBadRequest,
			wantErr:        true,
		},
		{
			name:   "failure - tenant access denied",
			reqOrg: org,
			user:   tenantUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
			},
			mockResponse:   nil,
			expectedStatus: http.StatusForbidden,
			wantErr:        true,
		},
		{
			name:   "failure - invalid orderBy",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId":  site.ID.String(),
				"orderBy": "INVALID_FIELD_ASC",
			},
			expectedStatus: http.StatusBadRequest,
			wantErr:        true,
		},
		{
			name:   "failure - invalid pagination (negative pageNumber)",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId":     site.ID.String(),
				"pageNumber": "-1",
			},
			mockResponse:   nil,
			expectedStatus: http.StatusBadRequest,
			wantErr:        true,
		},
		{
			name:   "failure - invalid type",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
				"type":   "invalid-type",
			},
			mockResponse:   nil,
			expectedStatus: http.StatusBadRequest,
			wantErr:        true,
		},
		{
			name:   "failure - componentId is not a supported query parameter",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId":      site.ID.String(),
				"componentId": "comp-1",
			},
			mockResponse:   nil,
			expectedStatus: http.StatusBadRequest,
			wantErr:        true,
		},
		{
			name:   "failure - rackId and rackName mutually exclusive",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId":   site.ID.String(),
				"rackId":   rackID,
				"rackName": "Rack-001",
			},
			mockResponse:   nil,
			expectedStatus: http.StatusBadRequest,
			wantErr:        true,
		},
		{
			name:   "failure - rackId conflicts with id (rack vs component targeting)",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
				"rackId": rackID,
				"id":     uuid.New().String(),
			},
			mockResponse:   nil,
			expectedStatus: http.StatusBadRequest,
			wantErr:        true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			// Setup mock Temporal client
			mockTemporalClient := &tmocks.Client{}
			mockWorkflowRun := &tmocks.WorkflowRun{}
			mockWorkflowRun.On("GetID").Return("test-workflow-id")
			// Always set up Get mock, even for error cases, as handler may still call it
			if tt.mockResponse != nil {
				testFlowProxyReply(t, mockWorkflowRun, &flowv1.GetComponentsResponse{
					Components: tt.mockResponse.Components,
					Total:      tt.mockResponse.Total,
				})
			} else {
				// For error cases, reply with an empty response
				testFlowProxyReply(t, mockWorkflowRun, &flowv1.GetComponentsResponse{})
			}
			testFlowProxyMethodDispatch(t, mockTemporalClient, mockWorkflowRun, flowv1.Flow_GetComponents_FullMethodName, func(args mock.Arguments) {
				var req flowv1.GetComponentsRequest
				testFlowProxyRequest(t, args, &req)
				orderBy := tt.queryParams["orderBy"]
				if orderBy == "" {
					orderBy = model.TrayDefaultOrderBy
				}
				parts := strings.Split(orderBy, "_")
				expected := model.GetProtoTrayOrderByFromQueryParam(strings.ToLower(strings.Join(parts[:len(parts)-1], "_")), parts[len(parts)-1])
				assert.True(t, proto.Equal(expected, req.OrderBy))
			})
			scp.IDClientMap[site.ID.String()] = mockTemporalClient

			// Build query string
			q := url.Values{}
			for k, v := range tt.queryParams {
				q.Set(k, v)
			}
			path := fmt.Sprintf("/v2/org/%s/nico/tray?%s", tt.reqOrg, q.Encode())

			req := httptest.NewRequest(http.MethodGet, path, nil)
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			ec.SetParamNames("orgName")
			ec.SetParamValues(tt.reqOrg)
			ec.Set("user", tt.user)

			ec.SetRequest(ec.Request().WithContext(ctx))

			err := handler.Handle(ec)
			// In Echo, c.JSON() returns nil on success, so err can be nil even when returning error response
			// Check status code instead of err for error cases
			if tt.expectedStatus != rec.Code {
				t.Errorf("GetAllTrayHandler.Handle() status = %v, want %v, response: %v, err: %v", rec.Code, tt.expectedStatus, rec.Body.String(), err)
			}

			require.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedMessage != "" {
				var response map[string]any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tt.expectedMessage, response["message"])
			}
			if tt.expectedStatus != http.StatusOK {
				return
			}

			// Verify response
			var apiTrays []*model.APITray
			err = json.Unmarshal(rec.Body.Bytes(), &apiTrays)
			assert.NoError(t, err)
			assert.Equal(t, tt.expectedCount, len(apiTrays))
			for _, tray := range apiTrays {
				if tray.Type != "NVSwitch" {
					assert.Nil(t, tray.NvosPorts)
					continue
				}
				assert.JSONEq(t, `{"nvos_ip":"192.0.2.20","operator":"keep"}`, tray.Description)
				ports, err := json.Marshal(tray.NvosPorts)
				require.NoError(t, err)
				assert.JSONEq(t, testTrayAPINvosPortsJSON, string(ports))
			}

			// Verify pagination header
			ph := rec.Header().Get(pagination.ResponseHeaderName)
			assert.NotEmpty(t, ph)

			pr := &pagination.PageResponse{}
			err = json.Unmarshal([]byte(ph), pr)
			assert.NoError(t, err)

			if tt.expectedTotal != nil {
				assert.Equal(t, *tt.expectedTotal, pr.Total)
			}
			expectedOrderBy := tt.queryParams["orderBy"]
			if expectedOrderBy == "" {
				expectedOrderBy = model.TrayDefaultOrderBy
			}
			require.NotNil(t, pr.OrderBy)
			assert.Equal(t, expectedOrderBy, *pr.OrderBy)
		})
	}
}

func TestValidateTrayHandler_Handle(t *testing.T) {
	e := echo.New()
	dbSession := testTrayInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site, _ := testTraySetupTestData(t, dbSession, org)

	// Create a site without Flow enabled
	siteNoRLA := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "test-site-no-flow",
		Org:                      org,
		InfrastructureProviderID: site.InfrastructureProviderID,
		Status:                   cdbm.SiteStatusRegistered,
		Config:                   &cdbm.SiteConfig{},
	}
	_, err := dbSession.DB.NewInsert().Model(siteNoRLA).Exec(context.Background())
	assert.Nil(t, err)

	providerUser := testTrayBuildUser(t, dbSession, "provider-user-validate-tray", org, []string{authz.ProviderAdminRole})
	tenantUser := testTrayBuildUser(t, dbSession, "tenant-user-validate-tray", org, []string{authz.TenantAdminRole})

	handler := NewValidateTrayHandler(dbSession, nil, scp, cfg)

	ctx := context.Background()

	trayID := uuid.NewString()

	tests := []struct {
		name            string
		reqOrg          string
		user            *cdbm.User
		trayID          string
		queryParams     map[string]string
		mockResponse    *flowv1.ValidateComponentsResponse
		expectedStatus  int
		expectedMessage string
	}{
		{
			name:            "failure - malformed siteId",
			reqOrg:          org,
			user:            providerUser,
			trayID:          trayID,
			queryParams:     map[string]string{"siteId": "invalid-uuid"},
			expectedStatus:  http.StatusBadRequest,
			expectedMessage: "Failed to validate Site specified in request: invalid ID",
		},
		{
			name:   "success - validate tray with no diffs",
			reqOrg: org,
			user:   providerUser,
			trayID: trayID,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
			},
			mockResponse: &flowv1.ValidateComponentsResponse{
				Diffs:           []*flowv1.ComponentDiff{},
				TotalDiffs:      0,
				MissingCount:    0,
				UnexpectedCount: 0,
				MismatchCount:   0,
				MatchCount:      1,
			},
			expectedStatus: http.StatusOK,
		},
		{
			name:   "success - validate tray with diffs",
			reqOrg: org,
			user:   providerUser,
			trayID: trayID,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
			},
			mockResponse: &flowv1.ValidateComponentsResponse{
				Diffs: []*flowv1.ComponentDiff{
					{
						Type:        flowv1.DiffType_DIFF_TYPE_MISMATCH,
						ComponentId: "comp-1",
						FieldDiffs: []*flowv1.FieldDiff{
							{
								FieldName:     "firmware_version",
								ExpectedValue: "1.0.0",
								ActualValue:   "2.0.0",
							},
						},
					},
				},
				TotalDiffs:      1,
				MissingCount:    0,
				UnexpectedCount: 0,
				MismatchCount:   1,
				MatchCount:      0,
			},
			expectedStatus: http.StatusOK,
		},
		{
			name:   "failure - Flow not enabled on site",
			reqOrg: org,
			user:   providerUser,
			trayID: trayID,
			queryParams: map[string]string{
				"siteId": siteNoRLA.ID.String(),
			},
			expectedStatus: http.StatusPreconditionFailed,
		},
		{
			name:   "failure - tenant user forbidden",
			reqOrg: org,
			user:   tenantUser,
			trayID: trayID,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
			},
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "failure - missing siteId",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			queryParams:    map[string]string{},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:   "failure - invalid siteId",
			reqOrg: org,
			user:   providerUser,
			trayID: trayID,
			queryParams: map[string]string{
				"siteId": uuid.NewString(),
			},
			expectedStatus: http.StatusBadRequest,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mockTemporalClient := &tmocks.Client{}
			mockWorkflowRun := &tmocks.WorkflowRun{}
			mockWorkflowRun.On("GetID").Return("test-workflow-id")
			if tt.mockResponse != nil {
				testFlowProxyReply(t, mockWorkflowRun, &flowv1.ValidateComponentsResponse{
					Diffs:           tt.mockResponse.Diffs,
					TotalDiffs:      tt.mockResponse.TotalDiffs,
					MissingCount:    tt.mockResponse.MissingCount,
					UnexpectedCount: tt.mockResponse.UnexpectedCount,
					MismatchCount:   tt.mockResponse.MismatchCount,
					MatchCount:      tt.mockResponse.MatchCount,
				})
			} else {
				testFlowProxyReply(t, mockWorkflowRun, &flowv1.ValidateComponentsResponse{})
			}
			testFlowProxyDispatch(t, mockTemporalClient, mockWorkflowRun, flowv1.Flow_ValidateComponents_FullMethodName, nil)
			scp.IDClientMap[site.ID.String()] = mockTemporalClient

			q := url.Values{}
			for k, v := range tt.queryParams {
				q.Set(k, v)
			}
			path := fmt.Sprintf("/v2/org/%s/nico/tray/%s/validation?%s", tt.reqOrg, tt.trayID, q.Encode())

			req := httptest.NewRequest(http.MethodGet, path, nil)
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			ec.SetParamNames("orgName", "id")
			ec.SetParamValues(tt.reqOrg, tt.trayID)
			ec.Set("user", tt.user)

			ec.SetRequest(ec.Request().WithContext(ctx))

			err := handler.Handle(ec)
			if tt.expectedStatus != rec.Code {
				t.Errorf("ValidateTrayHandler.Handle() status = %v, want %v, response: %v, err: %v", rec.Code, tt.expectedStatus, rec.Body.String(), err)
			}

			require.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedMessage != "" {
				var response map[string]any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tt.expectedMessage, response["message"])
			}
			if tt.expectedStatus != http.StatusOK {
				return
			}

			var apiResult model.APIRackValidationResult
			err = json.Unmarshal(rec.Body.Bytes(), &apiResult)
			assert.NoError(t, err)
			assert.Equal(t, tt.mockResponse.TotalDiffs, apiResult.TotalDiffs)
			assert.Equal(t, tt.mockResponse.MatchCount, apiResult.MatchCount)
			assert.Equal(t, len(tt.mockResponse.Diffs), len(apiResult.Diffs))
		})
	}
}

func TestValidateTraysHandler_Handle(t *testing.T) {
	e := echo.New()
	dbSession := testTrayInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site, _ := testTraySetupTestData(t, dbSession, org)

	// Create a site without Flow enabled
	siteNoRLA := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "test-site-no-flow",
		Org:                      org,
		InfrastructureProviderID: site.InfrastructureProviderID,
		Status:                   cdbm.SiteStatusRegistered,
		Config:                   &cdbm.SiteConfig{},
	}
	_, err := dbSession.DB.NewInsert().Model(siteNoRLA).Exec(context.Background())
	assert.Nil(t, err)

	providerUser := testTrayBuildUser(t, dbSession, "provider-user-validate-trays", org, []string{authz.ProviderAdminRole})
	tenantUser := testTrayBuildUser(t, dbSession, "tenant-user-validate-trays", org, []string{authz.TenantAdminRole})

	handler := NewValidateTraysHandler(dbSession, nil, scp, cfg)

	ctx := context.Background()

	rackID := uuid.NewString()

	tests := []struct {
		name            string
		reqOrg          string
		user            *cdbm.User
		queryParams     map[string]string
		mockResponse    *flowv1.ValidateComponentsResponse
		expectedStatus  int
		expectedMessage string
	}{
		{
			name:            "failure - malformed siteId",
			reqOrg:          org,
			user:            providerUser,
			queryParams:     map[string]string{"siteId": "invalid-uuid"},
			expectedStatus:  http.StatusBadRequest,
			expectedMessage: "Failed to validate Site specified in request: invalid ID",
		},
		{
			name:   "success - validate all trays (no filter)",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
			},
			mockResponse: &flowv1.ValidateComponentsResponse{
				Diffs:           []*flowv1.ComponentDiff{},
				TotalDiffs:      0,
				MissingCount:    0,
				UnexpectedCount: 0,
				MismatchCount:   0,
				MatchCount:      10,
			},
			expectedStatus: http.StatusOK,
		},
		{
			name:   "success - validate with name filter",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
				"name":   "Tray-001",
			},
			mockResponse: &flowv1.ValidateComponentsResponse{
				Diffs:      []*flowv1.ComponentDiff{},
				TotalDiffs: 0,
				MatchCount: 3,
			},
			expectedStatus: http.StatusOK,
		},
		{
			name:   "success - validate with type filter",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
				"type":   "Compute",
			},
			mockResponse: &flowv1.ValidateComponentsResponse{
				Diffs:      []*flowv1.ComponentDiff{},
				TotalDiffs: 0,
				MatchCount: 5,
			},
			expectedStatus: http.StatusOK,
		},
		{
			name:   "success - validate with rackId scope",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
				"rackId": rackID,
			},
			mockResponse: &flowv1.ValidateComponentsResponse{
				Diffs:      []*flowv1.ComponentDiff{},
				TotalDiffs: 0,
				MatchCount: 4,
			},
			expectedStatus: http.StatusOK,
		},
		{
			name:   "success - validate with rackName scope",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId":   site.ID.String(),
				"rackName": "Rack-001",
			},
			mockResponse: &flowv1.ValidateComponentsResponse{
				Diffs:      []*flowv1.ComponentDiff{},
				TotalDiffs: 0,
				MatchCount: 4,
			},
			expectedStatus: http.StatusOK,
		},
		{
			name:   "success - validate with rackId and type filter combined",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
				"rackId": rackID,
				"type":   "Compute",
			},
			mockResponse: &flowv1.ValidateComponentsResponse{
				Diffs:      []*flowv1.ComponentDiff{},
				TotalDiffs: 0,
				MatchCount: 2,
			},
			expectedStatus: http.StatusOK,
		},
		{
			name:   "success - validate with id and type",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
				"id":     "ext-comp-1",
				"type":   "Compute",
			},
			mockResponse: &flowv1.ValidateComponentsResponse{
				Diffs:      []*flowv1.ComponentDiff{},
				TotalDiffs: 0,
				MatchCount: 1,
			},
			expectedStatus: http.StatusOK,
		},
		{
			name:   "failure - rackId and rackName mutually exclusive",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId":   site.ID.String(),
				"rackId":   rackID,
				"rackName": "Rack-001",
			},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:   "failure - rackId and id mutually exclusive",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
				"rackId": rackID,
				"id":     "ext-comp-1",
				"type":   "Compute",
			},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:   "success - validate with id without type",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
				"id":     "ext-comp-1",
			},
			mockResponse: &flowv1.ValidateComponentsResponse{
				Diffs:      []*flowv1.ComponentDiff{},
				TotalDiffs: 0,
				MatchCount: 1,
			},
			expectedStatus: http.StatusOK,
		},
		{
			name:   "failure - Flow not enabled on site",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": siteNoRLA.ID.String(),
			},
			expectedStatus: http.StatusPreconditionFailed,
		},
		{
			name:   "failure - tenant user forbidden",
			reqOrg: org,
			user:   tenantUser,
			queryParams: map[string]string{
				"siteId": site.ID.String(),
			},
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "failure - missing siteId",
			reqOrg:         org,
			user:           providerUser,
			queryParams:    map[string]string{},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:   "failure - invalid siteId",
			reqOrg: org,
			user:   providerUser,
			queryParams: map[string]string{
				"siteId": uuid.NewString(),
			},
			expectedStatus: http.StatusBadRequest,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mockTemporalClient := &tmocks.Client{}
			mockWorkflowRun := &tmocks.WorkflowRun{}
			mockWorkflowRun.On("GetID").Return("test-workflow-id")
			if tt.mockResponse != nil {
				testFlowProxyReply(t, mockWorkflowRun, &flowv1.ValidateComponentsResponse{
					Diffs:           tt.mockResponse.Diffs,
					TotalDiffs:      tt.mockResponse.TotalDiffs,
					MissingCount:    tt.mockResponse.MissingCount,
					UnexpectedCount: tt.mockResponse.UnexpectedCount,
					MismatchCount:   tt.mockResponse.MismatchCount,
					MatchCount:      tt.mockResponse.MatchCount,
				})
			} else {
				testFlowProxyReply(t, mockWorkflowRun, &flowv1.ValidateComponentsResponse{})
			}
			testFlowProxyDispatch(t, mockTemporalClient, mockWorkflowRun, flowv1.Flow_ValidateComponents_FullMethodName, nil)
			scp.IDClientMap[site.ID.String()] = mockTemporalClient

			q := url.Values{}
			for k, v := range tt.queryParams {
				q.Set(k, v)
			}
			path := fmt.Sprintf("/v2/org/%s/nico/tray/validation?%s", tt.reqOrg, q.Encode())

			req := httptest.NewRequest(http.MethodGet, path, nil)
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			ec.SetParamNames("orgName")
			ec.SetParamValues(tt.reqOrg)
			ec.Set("user", tt.user)

			ec.SetRequest(ec.Request().WithContext(ctx))

			err := handler.Handle(ec)
			if tt.expectedStatus != rec.Code {
				t.Errorf("ValidateTraysHandler.Handle() status = %v, want %v, response: %v, err: %v", rec.Code, tt.expectedStatus, rec.Body.String(), err)
			}

			require.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedMessage != "" {
				var response map[string]any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tt.expectedMessage, response["message"])
			}
			if tt.expectedStatus != http.StatusOK {
				return
			}

			var apiResult model.APIRackValidationResult
			err = json.Unmarshal(rec.Body.Bytes(), &apiResult)
			assert.NoError(t, err)
			assert.Equal(t, tt.mockResponse.TotalDiffs, apiResult.TotalDiffs)
			assert.Equal(t, tt.mockResponse.MatchCount, apiResult.MatchCount)
			assert.Equal(t, len(tt.mockResponse.Diffs), len(apiResult.Diffs))
		})
	}
}

// TestValidateTraysHandler_SlotFilter covers the slotId branch, which resolves
// trays through a second Flow call before validating them. Flow has no by-slot
// target shape, so this resolution is the only place a slot filter is applied,
// and it also decides what the endpoint reports when the site does not answer.
func TestValidateTraysHandler_SlotFilter(t *testing.T) {
	e := echo.New()
	dbSession := testTrayInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site, _ := testTraySetupTestData(t, dbSession, org)
	providerUser := testTrayBuildUser(t, dbSession, "provider-user-validate-trays-slot", org, []string{authz.ProviderAdminRole})

	handler := NewValidateTraysHandler(dbSession, nil, scp, cfg)

	const wantedSlot = 3
	matchedID := uuid.NewString()
	componentAt := func(slotID int32, id string) *flowv1.Component {
		return &flowv1.Component{
			Type:        flowv1.ComponentType_COMPONENT_TYPE_COMPUTE,
			ComponentId: id,
			Position:    &flowv1.RackPosition{SlotId: slotID},
			Info:        &flowv1.DeviceInfo{Id: &flowv1.UUID{Id: uuid.NewString()}},
		}
	}

	tests := []struct {
		name           string
		components     []*flowv1.Component
		resolveErr     error
		expectedStatus int
		expectedIDs    []string
	}{
		{
			name:           "trays at the slot are validated by component id",
			components:     []*flowv1.Component{componentAt(wantedSlot, matchedID), componentAt(7, uuid.NewString())},
			expectedStatus: http.StatusOK,
			expectedIDs:    []string{matchedID},
		},
		{
			// Flow rejects an empty component target, so the handler answers
			// without a validation call at all.
			name:           "no tray at the slot short circuits to an empty result",
			components:     []*flowv1.Component{componentAt(7, uuid.NewString())},
			expectedStatus: http.StatusOK,
		},
		{
			// The resolution runs inside the same request, so its timeout is
			// the endpoint's timeout. Reporting 500 here would contradict both
			// the 504 the spec declares and what the same endpoint answers when
			// no slot filter is set.
			name:           "a resolution timeout stays a gateway timeout",
			resolveErr:     tp.NewTimeoutError(temporalEnums.TIMEOUT_TYPE_START_TO_CLOSE, nil),
			expectedStatus: http.StatusGatewayTimeout,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mockTemporalClient := &tmocks.Client{}

			resolveRun := &tmocks.WorkflowRun{}
			resolveRun.On("GetID").Return("test-workflow-id")
			if tt.resolveErr != nil {
				resolveRun.Mock.On("Get", mock.Anything, mock.Anything).Return(tt.resolveErr)
			} else {
				testFlowProxyReply(t, resolveRun, &flowv1.GetComponentsResponse{Components: tt.components})
			}
			testFlowProxyMethodDispatch(t, mockTemporalClient, resolveRun, flowv1.Flow_GetComponents_FullMethodName, nil)

			validateRun := &tmocks.WorkflowRun{}
			validateRun.On("GetID").Return("test-workflow-id")
			testFlowProxyReply(t, validateRun, &flowv1.ValidateComponentsResponse{MatchCount: 1})
			var validated flowv1.ValidateComponentsRequest
			testFlowProxyMethodDispatch(t, mockTemporalClient, validateRun, flowv1.Flow_ValidateComponents_FullMethodName,
				func(args mock.Arguments) { testFlowProxyRequest(t, args, &validated) })

			scp.IDClientMap[site.ID.String()] = mockTemporalClient

			q := url.Values{}
			q.Set("siteId", site.ID.String())
			q.Set("rackId", uuid.NewString())
			q.Set("slotId", strconv.Itoa(wantedSlot))
			q.Set("type", "Compute")
			path := fmt.Sprintf("/v2/org/%s/nico/tray/validation?%s", org, q.Encode())

			req := httptest.NewRequest(http.MethodGet, path, nil)
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			ec.SetParamNames("orgName")
			ec.SetParamValues(org)
			ec.Set("user", providerUser)

			require.NoError(t, handler.Handle(ec))
			require.Equal(t, tt.expectedStatus, rec.Code, "body=%s", rec.Body.String())
			if tt.expectedStatus != http.StatusOK {
				return
			}

			var apiResult model.APIRackValidationResult
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &apiResult))

			if len(tt.expectedIDs) == 0 {
				assert.Nil(t, validated.GetTargetSpec(), "validation ran despite no tray matching the slot")
				assert.Zero(t, apiResult.MatchCount)
				return
			}

			var gotIDs []string
			for _, target := range validated.GetTargetSpec().GetComponents().GetTargets() {
				gotIDs = append(gotIDs, target.GetExternal().GetId())
				assert.Equal(t, flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, target.GetExternal().GetType())
			}
			assert.Equal(t, tt.expectedIDs, gotIDs)
			assert.Equal(t, int32(1), apiResult.MatchCount)
		})
	}
}

func TestUpdateTrayPowerStateHandler_Handle(t *testing.T) {
	e := echo.New()
	dbSession := testTrayInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site, _ := testTraySetupTestData(t, dbSession, org)

	providerUser := testTrayBuildUser(t, dbSession, "provider-user-pc-tray", org, []string{authz.ProviderAdminRole})
	tenantUser := testTrayBuildUser(t, dbSession, "tenant-user-pc-tray", org, []string{authz.TenantAdminRole})

	handler := NewUpdateTrayPowerStateHandler(dbSession, nil, scp, cfg)
	e.PATCH("/v2/org/:orgName/nico/tray/:id/power", handler.Handle)

	trayID := uuid.New().String()

	ctx := context.Background()

	tests := []struct {
		expectedDevice    bool
		name              string
		reqOrg            string
		user              *cdbm.User
		trayID            string
		expectedTrayID    string
		expectedRawPath   string
		malformedEncoding bool
		body              string
		mockTaskIDs       []*flowv1.UUID
		mockResultErr     error
		expectedStatus    int
		expectedMessage   string
	}{
		{
			name:           "success - forwards protected device credentials",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"on","overrideReadinessCheck":true,"deviceCredentialOverrides":{"bmc":{"username":"operator","password":"device-secret"}}}`, site.ID.String()),
			expectedDevice: true,
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:            "failure - unknown device login field",
			reqOrg:          org,
			user:            providerUser,
			trayID:          trayID,
			body:            fmt.Sprintf(`{"siteId":"%s","state":"on","deviceCredentialOverrides":{"bmc":{"token":"device-secret"}}}`, site.ID.String()),
			expectedStatus:  http.StatusBadRequest,
			expectedMessage: `device login contains unknown field "token"`,
		},
		{
			name:            "failure - malformed siteId",
			reqOrg:          org,
			user:            providerUser,
			trayID:          trayID,
			body:            `{"siteId":"invalid-uuid","state":"on"}`,
			expectedStatus:  http.StatusBadRequest,
			expectedMessage: "Failed to validate Site specified in request: invalid ID",
		},
		{
			name:           "failure - Flow rejects operation",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"on"}`, site.ID.String()),
			mockResultErr:  tp.NewNonRetryableApplicationError("operation rejected", swe.ErrTypeNICoFailedPrecondition, nil),
			expectedStatus: http.StatusPreconditionFailed,
		},
		{
			name:           "success - power on tray",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			expectedTrayID: trayID,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"on"}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:            "encoded MAC",
			reqOrg:          org,
			user:            providerUser,
			trayID:          "d8%3Aab%3Acd%3Aef%3A00%3A01",
			expectedTrayID:  "d8:ab:cd:ef:00:01",
			expectedRawPath: "/v2/org/" + org + "/nico/tray/d8%3Aab%3Acd%3Aef%3A00%3A01/power",
			mockTaskIDs:     []*flowv1.UUID{{Id: uuid.NewString()}},
			body:            fmt.Sprintf(`{"siteId":"%s","state":"on"}`, site.ID.String()),
			expectedStatus:  http.StatusOK,
		},
		{
			name:           "decoded once",
			reqOrg:         org,
			user:           providerUser,
			trayID:         "unit%252Flabel",
			expectedTrayID: "unit%2Flabel",
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			body:           fmt.Sprintf(`{"siteId":"%s","state":"on"}`, site.ID.String()),
			expectedStatus: http.StatusOK,
		},
		{
			name:            "decoded once with RawPath",
			reqOrg:          org,
			user:            providerUser,
			trayID:          "unit%3Along%252Flabel",
			expectedTrayID:  "unit:long%2Flabel",
			expectedRawPath: "/v2/org/" + org + "/nico/tray/unit%3Along%252Flabel/power",
			mockTaskIDs:     []*flowv1.UUID{{Id: uuid.NewString()}},
			body:            fmt.Sprintf(`{"siteId":"%s","state":"on"}`, site.ID.String()),
			expectedStatus:  http.StatusOK,
		},
		{
			name:              "malformed encoding",
			reqOrg:            org,
			user:              providerUser,
			trayID:            "d8%ZZ",
			malformedEncoding: true,
			expectedRawPath:   "/v2/org/" + org + "/nico/tray/d8%ZZ/power",
			body:              fmt.Sprintf(`{"siteId":"%s","state":"on"}`, site.ID.String()),
			expectedStatus:    http.StatusBadRequest,
		},
		{
			name:           "success - power off tray",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"off"}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:           "success - force power cycle tray",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"forcecycle"}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:           "success - AC power cycle tray",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"acpowercycle"}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:           "failure - invalid state",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"reboot"}`, site.ID.String()),
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "failure - missing siteId",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           `{"state":"on"}`,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "failure - tenant access denied",
			reqOrg:         org,
			user:           tenantUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"on"}`, site.ID.String()),
			expectedStatus: http.StatusForbidden,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mockTemporalClient := &tmocks.Client{}
			mockWorkflowRun := &tmocks.WorkflowRun{}
			mockWorkflowRun.On("GetID").Return("test-workflow-id")
			if tt.mockResultErr != nil {
				testFlowProxyFailure(mockWorkflowRun, tt.mockResultErr)
			} else {
				testFlowProxyReply(t, mockWorkflowRun, &flowv1.SubmitTaskResponse{TaskIds: tt.mockTaskIDs})
			}
			var started tClient.StartWorkflowOptions
			var powerOnRequest flowv1.PowerOnRackRequest
			mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything).
				Run(func(args mock.Arguments) {
					if tt.expectedDevice {
						var power flowv1.PowerOnRackRequest
						testFlowProxyRequestWithSecrets(t, args, site.ID.String(), "device-secret", &power)
						require.Equal(t, "device-secret", power.GetDeviceCredentialOverrides().GetBmc().GetPassword())
						require.True(t, power.GetOverrideReadinessCheck())
						return
					}
					if tt.expectedTrayID != "" {
						started = args.Get(1).(tClient.StartWorkflowOptions)
						testFlowProxyRequest(t, args, &powerOnRequest)
					}
				}).Return(mockWorkflowRun, nil)
			scp.IDClientMap[site.ID.String()] = mockTemporalClient

			path := fmt.Sprintf("/v2/org/%s/nico/tray/%s/power", tt.reqOrg, tt.trayID)

			if tt.malformedEncoding {
				path = fmt.Sprintf("/v2/org/%s/nico/tray/safe/power", tt.reqOrg)
			}

			req := httptest.NewRequest(http.MethodPatch, path, strings.NewReader(tt.body))
			if tt.malformedEncoding {
				req.URL.RawPath = fmt.Sprintf("/v2/org/%s/nico/tray/%s/power", tt.reqOrg, tt.trayID)
			}
			require.Equal(t, tt.expectedRawPath, req.URL.RawPath, "request RawPath")
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			e.Router().Find(http.MethodPatch, echo.GetPath(req), ec)
			ec.Set("user", tt.user)

			ec.SetRequest(ec.Request().WithContext(ctx))

			err := handler.Handle(ec)

			if tt.expectedStatus != rec.Code {
				t.Errorf("UpdateTrayPowerStateHandler.Handle() status = %v, want %v, response: %v, err: %v", rec.Code, tt.expectedStatus, rec.Body.String(), err)
			}

			require.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedDevice {
				mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
			}
			if tt.expectedMessage != "" {
				var response map[string]any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tt.expectedMessage, response["message"])
			}
			if tt.malformedEncoding {
				var response map[string]any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, "Tray identifier in URL is invalid", response["message"])
				mockTemporalClient.AssertNotCalled(t, "ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything)
			}
			if tt.expectedTrayID != "" {
				mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
				targets := powerOnRequest.GetTargetSpec().GetComponents().GetTargets()
				require.Len(t, targets, 1)
				assert.Equal(t, tt.expectedTrayID, targets[0].GetExternal().GetId())
				assert.Equal(t, "tray-power-state-update-on-"+tt.expectedTrayID, started.ID)
			}
			if tt.mockResultErr != nil {
				assertSingleFlowProxyErrorResponse(t, ec, rec, err, tt.mockResultErr)
				mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
				return
			}
			if tt.expectedStatus != http.StatusOK {
				return
			}

			var apiResp model.APIUpdatePowerStateResponse
			err = json.Unmarshal(rec.Body.Bytes(), &apiResp)
			assert.NoError(t, err)
			assert.NotEmpty(t, apiResp.TaskIDs)
		})
	}
}

func TestBatchUpdateTrayPowerStateHandler_Handle(t *testing.T) {
	e := echo.New()
	dbSession := testTrayInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site, _ := testTraySetupTestData(t, dbSession, org)

	providerUser := testTrayBuildUser(t, dbSession, "provider-user-pc-tray-batch", org, []string{authz.ProviderAdminRole})
	tenantUser := testTrayBuildUser(t, dbSession, "tenant-user-pc-tray-batch", org, []string{authz.TenantAdminRole})

	handler := NewBatchUpdateTrayPowerStateHandler(dbSession, nil, scp, cfg)

	ctx := context.Background()

	rackID := uuid.NewString()

	tests := []struct {
		expectedDevice  bool
		name            string
		reqOrg          string
		user            *cdbm.User
		body            string
		mockTaskIDs     []*flowv1.UUID
		mockResultErr   error
		lookupErr       error
		noMatches       bool
		expectedStatus  int
		expectedMessage string
	}{
		{
			name:           "success - forwards protected device credentials",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"on","overrideReadinessCheck":true,"deviceCredentialOverrides":{"bmc":{"username":"operator","password":"device-secret"}}}`, site.ID.String()),
			expectedDevice: true,
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:            "failure - unknown device login field",
			reqOrg:          org,
			user:            providerUser,
			body:            fmt.Sprintf(`{"siteId":"%s","state":"on","deviceCredentialOverrides":{"bmc":{"token":"device-secret"}}}`, site.ID.String()),
			expectedStatus:  http.StatusBadRequest,
			expectedMessage: `device login contains unknown field "token"`,
		},
		{
			name:            "failure - malformed siteId",
			reqOrg:          org,
			user:            providerUser,
			body:            `{"siteId":"invalid-uuid","state":"on"}`,
			expectedStatus:  http.StatusBadRequest,
			expectedMessage: "Failed to validate Site specified in request: invalid ID",
		},
		{
			name:      "success - no matching trays",
			reqOrg:    org,
			user:      providerUser,
			body:      fmt.Sprintf(`{"siteId":"%s","state":"on"}`, site.ID.String()),
			noMatches: true, expectedStatus: http.StatusOK,
		},
		{
			name:           "failure - inventory lookup",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"on"}`, site.ID.String()),
			lookupErr:      tp.NewNonRetryableApplicationError("inventory unavailable", swe.ErrTypeNICoFailedPrecondition, nil),
			expectedStatus: http.StatusPreconditionFailed,
		},
		{
			name:           "failure - Flow rejects operation",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","filter":{"rackId":"rack-1"},"state":"on"}`, site.ID.String()),
			mockResultErr:  tp.NewNonRetryableApplicationError("operation rejected", swe.ErrTypeNICoFailedPrecondition, nil),
			expectedStatus: http.StatusPreconditionFailed,
		},
		{
			name:           "success - power on all trays (no filter)",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"on"}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}, {Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:           "success - power cycle with rackId filter",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","filter":{"rackId":"%s"},"state":"cycle"}`, site.ID.String(), rackID),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:           "success - AC power cycle all trays",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"acpowercycle"}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:           "failure - missing siteId",
			reqOrg:         org,
			user:           providerUser,
			body:           `{"state":"on"}`,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "failure - invalid state",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"unknown"}`, site.ID.String()),
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "failure - tenant access denied",
			reqOrg:         org,
			user:           tenantUser,
			body:           fmt.Sprintf(`{"siteId":"%s","state":"on"}`, site.ID.String()),
			expectedStatus: http.StatusForbidden,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mockTemporalClient := &tmocks.Client{}
			componentID := uuid.NewString()
			lookupRun := &tmocks.WorkflowRun{}
			lookupRun.On("GetID").Return("tray-inventory")
			if tt.lookupErr != nil {
				testFlowProxyFailure(lookupRun, tt.lookupErr)
			} else {
				inventory := &flowv1.GetComponentsResponse{}
				if !tt.noMatches {
					inventory.Components = []*flowv1.Component{{Type: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, Info: &flowv1.DeviceInfo{Id: &flowv1.UUID{Id: componentID}}}}
					inventory.Total = 1
				}
				testFlowProxyReply(t, lookupRun, inventory)
			}
			var lookupDeadline time.Time
			testFlowProxyMethodDispatch(t, mockTemporalClient, lookupRun, flowv1.Flow_GetComponents_FullMethodName, func(args mock.Arguments) {
				var req flowv1.GetComponentsRequest
				testFlowProxyRequest(t, args, &req)
				assert.Nil(t, req.TargetSpec)
				assert.Positive(t, req.GetPagination().GetLimit())
				assert.Equal(t, "ASC", req.GetOrderBy().GetDirection())
				var input struct {
					Filter *model.TrayFilter `json:"filter"`
				}
				require.NoError(t, json.Unmarshal([]byte(tt.body), &input))
				types := model.ValidTrayTypeNames()
				if input.Filter != nil && input.Filter.Type != nil {
					types = []string{*input.Filter.Type}
				}
				require.Len(t, req.Filters, 1)
				assert.ElementsMatch(t, types, req.Filters[0].GetQueryInfo().GetPatterns())
				var ok bool
				lookupDeadline, ok = args.Get(0).(context.Context).Deadline()
				require.True(t, ok)
			})

			mockWorkflowRun := &tmocks.WorkflowRun{}
			mockWorkflowRun.On("GetID").Return("test-workflow-id")
			if tt.mockResultErr != nil {
				testFlowProxyFailure(mockWorkflowRun, tt.mockResultErr)
			} else {
				testFlowProxyReply(t, mockWorkflowRun, &flowv1.SubmitTaskResponse{TaskIds: tt.mockTaskIDs})
			}
			mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything).
				Run(func(args mock.Arguments) {
					if tt.expectedDevice {
						var power flowv1.PowerOnRackRequest
						testFlowProxyRequestWithSecrets(t, args, site.ID.String(), "device-secret", &power)
						require.Equal(t, "device-secret", power.GetDeviceCredentialOverrides().GetBmc().GetPassword())
						require.True(t, power.GetOverrideReadinessCheck())
						return
					}
					if lookupDeadline.IsZero() {
						return
					}
					var req flowv1.PowerOnRackRequest
					testFlowProxyRequest(t, args, &req)
					targets := req.GetTargetSpec().GetComponents().GetTargets()
					require.Len(t, targets, 1)
					assert.Equal(t, componentID, targets[0].GetId().GetId())
					deadline, ok := args.Get(0).(context.Context).Deadline()
					require.True(t, ok)
					assert.Equal(t, lookupDeadline, deadline)
				}).Return(mockWorkflowRun, nil)
			scp.IDClientMap[site.ID.String()] = mockTemporalClient

			path := fmt.Sprintf("/v2/org/%s/nico/tray/power", tt.reqOrg)

			req := httptest.NewRequest(http.MethodPatch, path, strings.NewReader(tt.body))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			ec.SetParamNames("orgName")
			ec.SetParamValues(tt.reqOrg)
			ec.Set("user", tt.user)

			ec.SetRequest(ec.Request().WithContext(ctx))

			err := handler.Handle(ec)

			if tt.expectedStatus != rec.Code {
				t.Errorf("BatchUpdateTrayPowerStateHandler.Handle() status = %v, want %v, response: %v, err: %v", rec.Code, tt.expectedStatus, rec.Body.String(), err)
			}

			require.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedDevice {
				mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 2)
			}
			if tt.expectedMessage != "" {
				var response map[string]any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tt.expectedMessage, response["message"])
			}
			if tt.lookupErr != nil {
				assertSingleFlowProxyErrorResponse(t, ec, rec, err, tt.lookupErr)
				mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
				return
			}

			if tt.mockResultErr != nil {
				assertSingleFlowProxyErrorResponse(t, ec, rec, err, tt.mockResultErr)
				mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
				return
			}
			if tt.expectedStatus != http.StatusOK {
				return
			}

			var apiResp model.APIUpdatePowerStateResponse
			err = json.Unmarshal(rec.Body.Bytes(), &apiResp)
			assert.NoError(t, err)
			assert.Equal(t, rec.Code, ec.Response().Status)
			var raw map[string]json.RawMessage
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &raw))
			require.Contains(t, raw, "taskIds")
			if tt.noMatches {
				assert.JSONEq(t, `[]`, string(raw["taskIds"]))
				mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
			} else {
				expected := make([]string, 0, len(tt.mockTaskIDs))
				for _, id := range tt.mockTaskIDs {
					expected = append(expected, id.GetId())
				}
				assert.Equal(t, expected, apiResp.TaskIDs)
			}
		})
	}
}

func TestUpdateTrayFirmwareHandler_Handle(t *testing.T) {
	e := echo.New()
	dbSession := testTrayInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site, _ := testTraySetupTestData(t, dbSession, org)

	providerUser := testTrayBuildUser(t, dbSession, "provider-user-fw-tray", org, []string{authz.ProviderAdminRole})
	tenantUser := testTrayBuildUser(t, dbSession, "tenant-user-fw-tray", org, []string{authz.TenantAdminRole})

	handler := NewUpdateTrayFirmwareHandler(dbSession, nil, scp, cfg)

	trayID := uuid.New().String()

	ctx := context.Background()

	tests := []struct {
		name            string
		reqOrg          string
		user            *cdbm.User
		trayID          string
		body            string
		mockTaskIDs     []*flowv1.UUID
		mockResultErr   error
		expectedDevice  bool
		expectedAuth    string
		expectedError   string
		expectedStatus  int
		expectedMessage string
	}{
		{
			name:            "failure - malformed siteId",
			reqOrg:          org,
			user:            providerUser,
			trayID:          trayID,
			body:            `{"siteId":"invalid-uuid"}`,
			expectedStatus:  http.StatusBadRequest,
			expectedMessage: "Failed to validate Site specified in request: invalid ID",
		},
		{
			name:           "failure - Flow rejects operation",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s"}`, site.ID.String()),
			mockResultErr:  tp.NewNonRetryableApplicationError("operation rejected", swe.ErrTypeNICoFailedPrecondition, nil),
			expectedStatus: http.StatusPreconditionFailed,
		},
		{
			name:           "success - firmware update with authentication data",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s","version":"24.11.0","authenticationData":{"shared":"tray-token"},"overrideVersionCheck":true}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedAuth:   "tray-token",
			expectedStatus: http.StatusOK,
		},
		{
			name:           "success - firmware update with device and download credentials",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s","version":"24.11.0","downloadCredentials":{"shared":"tray-token"},"overrideReadinessCheck":true,"deviceCredentialOverrides":{"bmc":{"username":"operator","password":"device-secret"}},"overrideVersionCheck":true}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedDevice: true,
			expectedAuth:   "tray-token",
			expectedStatus: http.StatusOK,
		},
		{
			name:           "success - firmware update without version",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s"}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:           "failure - unknown per-component authentication field",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s","authenticationData":{"perComponent":{"switch":"tray-token"}}}`, site.ID.String()),
			expectedError:  `authenticationData.perComponent contains unknown field \"switch\"`,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "failure - missing siteId",
			reqOrg:         org,
			user:           providerUser,
			trayID:         trayID,
			body:           `{}`,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "failure - tenant access denied",
			reqOrg:         org,
			user:           tenantUser,
			trayID:         trayID,
			body:           fmt.Sprintf(`{"siteId":"%s"}`, site.ID.String()),
			expectedStatus: http.StatusForbidden,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mockTemporalClient := &tmocks.Client{}
			mockWorkflowRun := &tmocks.WorkflowRun{}
			mockWorkflowRun.On("GetID").Return("test-workflow-id")
			if tt.mockResultErr != nil {
				testFlowProxyFailure(mockWorkflowRun, tt.mockResultErr)
			} else {
				testFlowProxyReply(t, mockWorkflowRun, &flowv1.SubmitTaskResponse{TaskIds: tt.mockTaskIDs})
			}
			mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything).
				Run(func(args mock.Arguments) {
					if tt.expectedAuth == "" {
						return
					}
					flowReq := &flowv1.UpgradeFirmwareRequest{}
					testFlowProxyRequestWithSecrets(t, args, site.ID.String(), tt.expectedAuth, flowReq)
					assert.Equal(t, tt.expectedAuth, flowReq.GetAuthenticationData().GetShared())
					if tt.expectedDevice {
						require.Equal(t, "device-secret", flowReq.GetDeviceCredentialOverrides().GetBmc().GetPassword())
						require.True(t, flowReq.GetOverrideReadinessCheck())
					}
					assert.True(t, flowReq.GetOverrideVersionCheck())
				}).
				Return(mockWorkflowRun, nil)
			scp.IDClientMap[site.ID.String()] = mockTemporalClient

			path := fmt.Sprintf("/v2/org/%s/nico/tray/%s/firmware", tt.reqOrg, tt.trayID)

			req := httptest.NewRequest(http.MethodPatch, path, strings.NewReader(tt.body))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			ec.SetParamNames("orgName", "id")
			ec.SetParamValues(tt.reqOrg, tt.trayID)
			ec.Set("user", tt.user)

			ec.SetRequest(ec.Request().WithContext(ctx))

			err := handler.Handle(ec)

			if tt.expectedStatus != rec.Code {
				t.Errorf("UpdateTrayFirmwareHandler.Handle() status = %v, want %v, response: %v, err: %v", rec.Code, tt.expectedStatus, rec.Body.String(), err)
			}

			require.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedMessage != "" {
				var response map[string]any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tt.expectedMessage, response["message"])
			}
			if tt.mockResultErr != nil {
				assertSingleFlowProxyErrorResponse(t, ec, rec, err, tt.mockResultErr)
				mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
				return
			}
			if tt.expectedStatus != http.StatusOK {
				assert.Contains(t, rec.Body.String(), tt.expectedError)
				mockTemporalClient.AssertNotCalled(t, "ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything)
				return
			}

			var apiResp model.APIUpdateFirmwareResponse
			err = json.Unmarshal(rec.Body.Bytes(), &apiResp)
			assert.NoError(t, err)
			assert.NotEmpty(t, apiResp.TaskIDs)
		})
	}
}

func TestBatchUpdateTrayFirmwareHandler_Handle(t *testing.T) {
	e := echo.New()
	dbSession := testTrayInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site, _ := testTraySetupTestData(t, dbSession, org)

	providerUser := testTrayBuildUser(t, dbSession, "provider-user-fw-tray-batch", org, []string{authz.ProviderAdminRole})
	tenantUser := testTrayBuildUser(t, dbSession, "tenant-user-fw-tray-batch", org, []string{authz.TenantAdminRole})

	handler := NewBatchUpdateTrayFirmwareHandler(dbSession, nil, scp, cfg)

	ctx := context.Background()

	fwRackID := uuid.NewString()

	tests := []struct {
		name            string
		reqOrg          string
		user            *cdbm.User
		body            string
		mockTaskIDs     []*flowv1.UUID
		mockResultErr   error
		lookupErr       error
		noMatches       bool
		expectedDevice  bool
		expectedAuth    string
		expectedError   string
		expectedStatus  int
		expectedMessage string
	}{
		{
			name:            "failure - malformed siteId",
			reqOrg:          org,
			user:            providerUser,
			body:            `{"siteId":"invalid-uuid"}`,
			expectedStatus:  http.StatusBadRequest,
			expectedMessage: "Failed to validate Site specified in request: invalid ID",
		},
		{
			name:           "success - empty filter",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","filter":{},"targets":["dpu"]}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:           "success - type-only filter",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","filter":{"type":"Compute"},"targets":["dpu"]}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:      "success - no matching trays",
			reqOrg:    org,
			user:      providerUser,
			body:      fmt.Sprintf(`{"siteId":"%s","targets":["dpu"]}`, site.ID.String()),
			noMatches: true, expectedStatus: http.StatusOK,
		},
		{
			name:           "failure - inventory lookup",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","targets":["dpu"]}`, site.ID.String()),
			lookupErr:      tp.NewNonRetryableApplicationError("inventory unavailable", swe.ErrTypeNICoFailedPrecondition, nil),
			expectedStatus: http.StatusPreconditionFailed,
		},
		{
			name:           "success - DPU target without filter or version",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","targets":["dpu"]}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:           "failure - Flow rejects operation",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","filter":{"rackId":"rack-1"}}`, site.ID.String()),
			mockResultErr:  tp.NewNonRetryableApplicationError("operation rejected", swe.ErrTypeNICoFailedPrecondition, nil),
			expectedStatus: http.StatusPreconditionFailed,
		},
		{
			name:           "success - firmware update all trays with authentication data",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","authenticationData":{"shared":"batch-tray-token"}}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}, {Id: uuid.NewString()}},
			expectedAuth:   "batch-tray-token",
			expectedStatus: http.StatusOK,
		},
		{
			name:           "success - firmware update all trays with device and download credentials",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","downloadCredentials":{"shared":"batch-tray-token"},"overrideReadinessCheck":true,"deviceCredentialOverrides":{"bmc":{"username":"operator","password":"device-secret"}}}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}, {Id: uuid.NewString()}},
			expectedDevice: true,
			expectedAuth:   "batch-tray-token",
			expectedStatus: http.StatusOK,
		},
		{
			name:           "success - firmware update rack-filtered trays with device and download credentials",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","filter":{"rackId":"rack-1"},"downloadCredentials":{"shared":"batch-tray-token"},"overrideReadinessCheck":true,"deviceCredentialOverrides":{"bmc":{"username":"operator","password":"device-secret"}}}`, site.ID.String()),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}, {Id: uuid.NewString()}},
			expectedDevice: true,
			expectedAuth:   "batch-tray-token",
			expectedStatus: http.StatusOK,
		},
		{
			name:           "success - firmware update with rackId filter and version",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","filter":{"rackId":"%s"},"version":"24.11.0"}`, site.ID.String(), fwRackID),
			mockTaskIDs:    []*flowv1.UUID{{Id: uuid.NewString()}},
			expectedStatus: http.StatusOK,
		},
		{
			name:           "failure - unknown per-component authentication field",
			reqOrg:         org,
			user:           providerUser,
			body:           fmt.Sprintf(`{"siteId":"%s","authenticationData":{"perComponent":{"switch":"batch-tray-token"}}}`, site.ID.String()),
			expectedError:  `authenticationData.perComponent contains unknown field \"switch\"`,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "failure - missing siteId",
			reqOrg:         org,
			user:           providerUser,
			body:           `{}`,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "failure - tenant access denied",
			reqOrg:         org,
			user:           tenantUser,
			body:           fmt.Sprintf(`{"siteId":"%s"}`, site.ID.String()),
			expectedStatus: http.StatusForbidden,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mockTemporalClient := &tmocks.Client{}
			componentID := uuid.NewString()
			lookupRun := &tmocks.WorkflowRun{}
			lookupRun.On("GetID").Return("tray-inventory")
			if tt.lookupErr != nil {
				testFlowProxyFailure(lookupRun, tt.lookupErr)
			} else {
				inventory := &flowv1.GetComponentsResponse{}
				if !tt.noMatches {
					inventory.Components = []*flowv1.Component{{Type: flowv1.ComponentType_COMPONENT_TYPE_COMPUTE, Info: &flowv1.DeviceInfo{Id: &flowv1.UUID{Id: componentID}}}}
					inventory.Total = 1
				}
				testFlowProxyReply(t, lookupRun, inventory)
			}
			var lookupDeadline time.Time
			testFlowProxyMethodDispatch(t, mockTemporalClient, lookupRun, flowv1.Flow_GetComponents_FullMethodName, func(args mock.Arguments) {
				var req flowv1.GetComponentsRequest
				testFlowProxyRequest(t, args, &req)
				assert.Nil(t, req.TargetSpec)
				assert.Positive(t, req.GetPagination().GetLimit())
				assert.Equal(t, "ASC", req.GetOrderBy().GetDirection())
				var input struct {
					Filter *model.TrayFilter `json:"filter"`
				}
				require.NoError(t, json.Unmarshal([]byte(tt.body), &input))
				types := model.ValidTrayTypeNames()
				if input.Filter != nil && input.Filter.Type != nil {
					types = []string{*input.Filter.Type}
				}
				require.Len(t, req.Filters, 1)
				assert.ElementsMatch(t, types, req.Filters[0].GetQueryInfo().GetPatterns())
				var ok bool
				lookupDeadline, ok = args.Get(0).(context.Context).Deadline()
				require.True(t, ok)
			})

			mockWorkflowRun := &tmocks.WorkflowRun{}
			mockWorkflowRun.On("GetID").Return("test-workflow-id")
			if tt.mockResultErr != nil {
				testFlowProxyFailure(mockWorkflowRun, tt.mockResultErr)
			} else {
				testFlowProxyReply(t, mockWorkflowRun, &flowv1.SubmitTaskResponse{TaskIds: tt.mockTaskIDs})
			}
			mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything).
				Run(func(args mock.Arguments) {
					var request flowv1.UpgradeFirmwareRequest
					if tt.expectedAuth != "" {
						testFlowProxyRequestWithSecrets(t, args, site.ID.String(), tt.expectedAuth, &request)
					} else {
						testFlowProxyRequest(t, args, &request)
					}
					if !lookupDeadline.IsZero() {
						targets := request.GetTargetSpec().GetComponents().GetTargets()
						require.Len(t, targets, 1)
						assert.Equal(t, componentID, targets[0].GetId().GetId())
						deadline, ok := args.Get(0).(context.Context).Deadline()
						require.True(t, ok)
						assert.Equal(t, lookupDeadline, deadline)
					}

					if tt.expectedAuth == "" {
						return
					}
					assert.Equal(t, tt.expectedAuth, request.GetAuthenticationData().GetShared())
				}).
				Return(mockWorkflowRun, nil)
			scp.IDClientMap[site.ID.String()] = mockTemporalClient

			path := fmt.Sprintf("/v2/org/%s/nico/tray/firmware", tt.reqOrg)

			req := httptest.NewRequest(http.MethodPatch, path, strings.NewReader(tt.body))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			ec.SetParamNames("orgName")
			ec.SetParamValues(tt.reqOrg)
			ec.Set("user", tt.user)

			ec.SetRequest(ec.Request().WithContext(ctx))

			err := handler.Handle(ec)

			if tt.expectedStatus != rec.Code {
				t.Errorf("BatchUpdateTrayFirmwareHandler.Handle() status = %v, want %v, response: %v, err: %v", rec.Code, tt.expectedStatus, rec.Body.String(), err)
			}

			require.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedMessage != "" {
				var response map[string]any
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tt.expectedMessage, response["message"])
			}
			if tt.lookupErr != nil {
				assertSingleFlowProxyErrorResponse(t, ec, rec, err, tt.lookupErr)
				mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
				return
			}

			if tt.mockResultErr != nil {
				assertSingleFlowProxyErrorResponse(t, ec, rec, err, tt.mockResultErr)
				mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
				return
			}
			if tt.expectedStatus != http.StatusOK {
				assert.Contains(t, rec.Body.String(), tt.expectedError)
				mockTemporalClient.AssertNotCalled(t, "ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything)
				return
			}

			var apiResp model.APIUpdateFirmwareResponse
			err = json.Unmarshal(rec.Body.Bytes(), &apiResp)
			assert.NoError(t, err)
			assert.Equal(t, rec.Code, ec.Response().Status)
			var raw map[string]json.RawMessage
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &raw))
			require.Contains(t, raw, "taskIds")
			if tt.noMatches {
				assert.JSONEq(t, `[]`, string(raw["taskIds"]))
				mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
			} else {
				expected := make([]string, 0, len(tt.mockTaskIDs))
				for _, id := range tt.mockTaskIDs {
					expected = append(expected, id.GetId())
				}
				assert.Equal(t, expected, apiResp.TaskIDs)
			}
		})
	}
}

func TestResolveBatchTrayTargetSpec(t *testing.T) {
	tests := []struct {
		name         string
		pageSizes    []int
		total        int32
		lastError    error
		expectedCode int
		cancel       bool
	}{
		{name: "all pages including final partial page", pageSizes: []int{100, 1}, total: 101},
		{name: "exact final boundary", pageSizes: []int{100}, total: 100},
		{name: "inventory shrinks between pages", pageSizes: []int{100, 0}, total: 101},
		{name: "second page fails", pageSizes: []int{100, 0}, total: 101,
			lastError: tp.NewNonRetryableApplicationError("inventory unavailable", swe.ErrTypeNICoFailedPrecondition, nil), expectedCode: http.StatusPreconditionFailed},
		{name: "second page times out", pageSizes: []int{100, 0}, total: 101,
			lastError: tp.NewTimeoutError(temporalEnums.TIMEOUT_TYPE_START_TO_CLOSE, nil), expectedCode: http.StatusGatewayTimeout},
		{name: "caller deadline exhausted before second page completes", pageSizes: []int{100, 0}, total: 101,
			lastError: context.DeadlineExceeded, expectedCode: http.StatusGatewayTimeout, cancel: true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), cutil.WorkflowContextTimeout)
			defer cancel()
			deadline, _ := ctx.Deadline()
			client := &tmocks.Client{}
			var want []string
			offset := int32(0)
			for i, count := range tt.pageSizes {
				run := &tmocks.WorkflowRun{}
				run.On("GetID").Return(fmt.Sprintf("page-%d", i))
				resp := &flowv1.GetComponentsResponse{Total: tt.total}
				for range count {
					id := uuid.NewString()
					want = append(want, id)
					resp.Components = append(resp.Components, &flowv1.Component{Info: &flowv1.DeviceInfo{Id: &flowv1.UUID{Id: id}}})
				}
				if i == len(tt.pageSizes)-1 && tt.lastError != nil {
					if tt.cancel {
						run.On("Get", mock.Anything, mock.Anything).Run(func(mock.Arguments) { cancel() }).Return(tt.lastError)
					} else {
						testFlowProxyFailure(run, tt.lastError)
					}
				} else {
					testFlowProxyReply(t, run, resp)
				}
				pageOffset := offset
				client.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Flow.WorkflowName, mock.Anything).
					Run(func(args mock.Arguments) {
						assert.Equal(t, flowv1.Flow_GetComponents_FullMethodName, args.Get(3).(grpcproxy.Request).FullMethod)
						var req flowv1.GetComponentsRequest
						testFlowProxyRequest(t, args, &req)
						assert.Equal(t, pageOffset, req.GetPagination().GetOffset())
						assert.EqualValues(t, 100, req.GetPagination().GetLimit())
						pageDeadline, ok := args.Get(0).(context.Context).Deadline()
						require.True(t, ok)
						assert.Equal(t, deadline, pageDeadline)
					}).Return(run, nil).Once()
				offset += int32(count)
			}
			spec, apiErr := resolveBatchTrayTargetSpec(ctx, client, nil)
			if tt.expectedCode != 0 {
				require.NotNil(t, apiErr)
				assert.Equal(t, tt.expectedCode, apiErr.Code)
				assert.Nil(t, spec, "a failed page must discard partial selection")
			} else {
				require.Nil(t, apiErr)
				var got []string
				for _, target := range spec.GetComponents().GetTargets() {
					got = append(got, target.GetId().GetId())
				}
				assert.Equal(t, want, got)
			}
			client.AssertExpectations(t)
		})
	}
}
