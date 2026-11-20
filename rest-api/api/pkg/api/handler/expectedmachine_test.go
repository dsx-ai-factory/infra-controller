// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/api/internal/config"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cdbu "github.com/NVIDIA/infra-controller/rest-api/db/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swutil "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/util"
	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
	"github.com/uptrace/bun/extra/bundebug"
	tclient "go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
)

// testExpectedMachineInitDB initializes a test database session
func testExpectedMachineInitDB(t *testing.T) *cdb.Session {
	dbSession := cdbu.GetTestDBSession(t, false)
	dbSession.DB.AddQueryHook(bundebug.NewQueryHook(
		bundebug.WithEnabled(false),
		bundebug.FromEnv("BUNDEBUG"),
	))

	// Reset required tables in dependency order
	ctx := context.Background()

	// First reset parent tables
	err := dbSession.DB.ResetModel(ctx, (*cdbm.User)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.InfrastructureProvider)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.Tenant)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.Site)(nil))
	assert.Nil(t, err)

	// Then reset child tables that depend on parent tables
	err = dbSession.DB.ResetModel(ctx, (*cdbm.TenantAccount)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.TenantSite)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.SKU)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.PendingExpectedMachine)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.InstanceType)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.Machine)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.ExpectedMachine)(nil))
	assert.Nil(t, err)
	err = dbSession.DB.ResetModel(ctx, (*cdbm.StatusDetail)(nil))
	assert.Nil(t, err)

	return dbSession
}

// testExpectedMachineSetupTestData creates test infrastructure provider and site
func testExpectedMachineSetupTestData(t *testing.T, dbSession *cdb.Session, org string) (*cdbm.InfrastructureProvider, *cdbm.Site) {
	ctx := context.Background()

	// Create infrastructure provider
	ip := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "test-provider",
		Org:  org,
	}
	_, err := dbSession.DB.NewInsert().Model(ip).Exec(ctx)
	assert.Nil(t, err)

	// Create site
	site := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "test-site",
		Org:                      org,
		InfrastructureProviderID: ip.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(site).Exec(ctx)
	assert.Nil(t, err)

	// Keep SKU 1 older than SKU 2 so later-SKU requests expose site-wide lookups limited to one result.
	sku1ID := "test-sku-uuid-1"
	sku1 := &cdbm.SKU{
		ID:      sku1ID,
		SiteID:  site.ID,
		Created: time.Date(2026, time.January, 1, 0, 0, 0, 0, time.UTC),
	}
	_, err = dbSession.DB.NewInsert().Model(sku1).Exec(ctx)
	assert.Nil(t, err)

	sku2ID := "test-sku-uuid-2"
	sku2 := &cdbm.SKU{
		ID:      sku2ID,
		SiteID:  site.ID,
		Created: time.Date(2026, time.January, 2, 0, 0, 0, 0, time.UTC),
	}
	_, err = dbSession.DB.NewInsert().Model(sku2).Exec(ctx)
	assert.Nil(t, err)

	return ip, site
}

// Bun hooks cannot return errors, so fail the SKU attachment lookup with a
// canceled child of the query context.
type testExpectedMachineSKULookupFailureHook struct {
	armed   bool
	fired   bool
	selects int
}

func (h *testExpectedMachineSKULookupFailureHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if !strings.HasPrefix(event.Query, "SELECT ") || !strings.Contains(event.Query, `FROM "sku"`) {
		return ctx
	}
	h.selects++
	if !h.armed || !strings.Contains(event.Query, "FOR KEY SHARE") {
		return ctx
	}
	h.armed = false
	h.fired = true
	canceled, cancel := context.WithCancel(ctx)
	cancel()
	return canceled
}

func (h *testExpectedMachineSKULookupFailureHook) AfterQuery(context.Context, *bun.QueryEvent) {}

func TestCreateExpectedMachineHandler_Handle(t *testing.T) {
	t.Run("pending batch identity conflict", func(t *testing.T) { testExpectedMachinePendingOverlap(t, "single create") })
	scenarios := []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "complete mutation conflict", run: func(t *testing.T) {
			testExpectedMachineMutationRejectsInventoryLock(t, expectedMachineMutationLockCase{mutation: "single create"})
		}},
		{name: "SKU recreated on another Site before attachment", run: func(t *testing.T) {
			testExpectedMachineRejectsRecreatedSKU(t, "single create")
		}},
		{name: "BMC credentials forwarded to workflow", run: testCreateExpectedMachineBmcCredentialsForwardedToWorkflow},
		{name: "DPF setting forwarded to workflow", run: testCreateExpectedMachineDpfEnabledForwardedToWorkflow},
	}
	for _, scenario := range scenarios {
		t.Run(scenario.name, scenario.run)
	}

	// Setup
	e := echo.New()

	// Initialize test database
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()

	// Prepare client pool for workflow calls
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	// Create test data first to get the site ID
	org := "test-org"
	infraProv, site := testExpectedMachineSetupTestData(t, dbSession, org)

	// Create an unmanaged site (different infrastructure provider)
	ctx := context.Background()
	unmanagedIP := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "unmanaged-provider",
		Org:  "other-org",
	}
	_, err := dbSession.DB.NewInsert().Model(unmanagedIP).Exec(ctx)
	assert.Nil(t, err)

	unmanagedSite := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "unmanaged-site",
		Org:                      "other-org",
		InfrastructureProviderID: unmanagedIP.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(unmanagedSite).Exec(ctx)
	assert.Nil(t, err)

	otherSite := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "other-managed-site",
		Org:                      org,
		InfrastructureProviderID: infraProv.ID,
		Status:                   cdbm.SiteStatusPending,
	}
	_, err = dbSession.DB.NewInsert().Model(otherSite).Exec(ctx)
	require.NoError(t, err)

	foreignSKU := &cdbm.SKU{ID: "foreign-site-sku", SiteID: otherSite.ID}
	_, err = dbSession.DB.NewInsert().Model(foreignSKU).Exec(ctx)
	require.NoError(t, err)

	// Create an existing Expected Machine with a specific MAC address
	// This will be used to test duplicate MAC address scenario
	emDAO := cdbm.NewExpectedMachineDAO(dbSession)
	existingMAC := "AA:BB:CC:DD:EE:11"
	_, err = emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   site.ID,
		BmcMacAddress:            existingMAC,
		ChassisSerialNumber:      "EXISTING-CHASSIS-001",
		FallbackDpuSerialNumbers: []string{"DPU999"},
		Labels:                   map[string]string{"env": "existing"},
	})
	assert.Nil(t, err)

	// Add mock temporal client for the site
	mockTemporalClient := &tmocks.Client{}
	mockWorkflowRun := &tmocks.WorkflowRun{}
	mockWorkflowRun.On("GetID").Return("test-workflow-id")
	mockWorkflowRun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)
	mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateExpectedMachine", mock.Anything).Return(mockWorkflowRun, nil)
	scp.IDClientMap[site.ID.String()] = mockTemporalClient

	handler := NewCreateExpectedMachineHandler(dbSession, scp, cfg)
	skuLookupFailure := &testExpectedMachineSKULookupFailureHook{}
	dbSession.DB.AddQueryHook(skuLookupFailure)

	// Helper function to create mock user
	createMockUser := func(org string) *cdbm.User {
		return &cdbm.User{
			StarfleetID: cutil.GetPtr("test-user"),
			OrgData: cdbm.OrgData{
				org: cdbm.Org{
					ID:          123,
					Name:        org,
					DisplayName: org,
					OrgType:     "ENTERPRISE",
					Roles:       []string{authz.ProviderAdminRole},
				},
			},
		}
	}

	// Test cases
	tests := []struct {
		name                     string
		requestBody              model.APIExpectedMachineCreateRequest
		requestBodyJSON          string
		setupContext             func(c echo.Context)
		expectedStatus           int
		expectedErrorMsg         *string
		rejectsMutation          bool
		failSKULookup            bool
		wantRetainBmcCredentials bool
		wantDpuPolicy            cdbm.ExpectedMachineDpuPolicy
	}{
		{
			name: "successful creation",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:                   site.ID.String(),
				BmcMacAddress:            "00:11:22:33:44:55",
				DefaultBmcUsername:       cutil.GetPtr("admin"),
				DefaultBmcPassword:       cutil.GetPtr("password"),
				ChassisSerialNumber:      "CHASSIS123",
				FallbackDPUSerialNumbers: []string{"DPU001", "DPU002"},
				Labels:                   map[string]string{"env": "test"},
				Interfaces: model.APIExpectedMachineInterfaces{{
					MacAddress: cutil.GetPtr("00:11:22:33:44:55"), Role: cutil.GetPtr(cdbm.ExpectedInterfaceRoleHostBmc),
					IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationPreserved),
				}},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusCreated,
		},
		{
			name: "successful creation with long BMC user and password",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:                   site.ID.String(),
				BmcMacAddress:            "00:11:22:33:44:72",
				DefaultBmcUsername:       cutil.GetPtr(strings.Repeat("u", 255)),
				DefaultBmcPassword:       cutil.GetPtr(strings.Repeat("p", 255)),
				ChassisSerialNumber:      "CHASSIS123",
				FallbackDPUSerialNumbers: []string{"DPU001", "DPU002"},
				Labels:                   map[string]string{"env": "test"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusCreated,
		},
		{
			name:            "successful creation with omitted collections",
			requestBodyJSON: fmt.Sprintf(`{"siteId":%q,"bmcMacAddress":"00:11:22:33:44:56","chassisSerialNumber":"CHASSIS-EMPTY"}`, site.ID.String()),
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusCreated,
		},
		{
			name: "successful creation with SKU",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:                   site.ID.String(),
				BmcMacAddress:            "00:11:22:33:44:66",
				DefaultBmcUsername:       cutil.GetPtr("admin"),
				DefaultBmcPassword:       cutil.GetPtr("password"),
				ChassisSerialNumber:      "CHASSIS124",
				FallbackDPUSerialNumbers: []string{"DPU001", "DPU002"},
				SkuID:                    cutil.GetPtr("test-sku-uuid-2"),
				Labels:                   map[string]string{"env": "test"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusCreated,
		},
		{
			name: "missing user context",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              site.ID.String(),
				BmcMacAddress:       "00:11:22:33:44:77",
				DefaultBmcUsername:  cutil.GetPtr("admin"),
				DefaultBmcPassword:  cutil.GetPtr("password"),
				ChassisSerialNumber: "CHASSIS125",
			},
			setupContext: func(c echo.Context) {
				// Don't set user in context - should cause error
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name: "invalid mac address length",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              site.ID.String(),
				BmcMacAddress:       "00:11:22:33:44", // Too short
				DefaultBmcUsername:  cutil.GetPtr("admin"),
				DefaultBmcPassword:  cutil.GetPtr("password"),
				ChassisSerialNumber: "CHASSIS126",
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name: "site not found",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              "12345678-1234-1234-1234-123456789099",
				BmcMacAddress:       "00:11:22:33:44:88",
				DefaultBmcUsername:  cutil.GetPtr("admin"),
				DefaultBmcPassword:  cutil.GetPtr("password"),
				ChassisSerialNumber: "CHASSIS127",
				SkuID:               cutil.GetPtr("missing-sku"),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus:   http.StatusBadRequest,
			expectedErrorMsg: cutil.GetPtr("Site specified in request data does not exist"),
			rejectsMutation:  true,
		},
		{
			name: "site ID is empty",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              "",
				BmcMacAddress:       "00:11:22:33:44:88",
				ChassisSerialNumber: "CHASSIS127",
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus:   http.StatusBadRequest,
			expectedErrorMsg: cutil.GetPtr("Site ID specified in request data is not valid"),
		},
		{
			name: "cannot create on unmanaged site",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              unmanagedSite.ID.String(),
				BmcMacAddress:       "00:11:22:33:44:99",
				DefaultBmcUsername:  cutil.GetPtr("admin"),
				DefaultBmcPassword:  cutil.GetPtr("password"),
				ChassisSerialNumber: "CHASSIS128",
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusForbidden,
		},
		{
			name: "SKU lookup failure returns 500 without mutation or dispatch",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              site.ID.String(),
				BmcMacAddress:       "00:11:22:33:44:A4",
				ChassisSerialNumber: "SKU-LOOKUP-FAILURE",
				SkuID:               cutil.GetPtr("test-sku-uuid-2"),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus:  http.StatusInternalServerError,
			rejectsMutation: true,
			failSKULookup:   true,
		},
		{
			name: "foreign Site SKU returns 422",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              site.ID.String(),
				BmcMacAddress:       "00:11:22:33:44:A1",
				ChassisSerialNumber: "SKU-VALIDATION",
				SkuID:               cutil.GetPtr(foreignSKU.ID),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus:   http.StatusUnprocessableEntity,
			expectedErrorMsg: cutil.GetPtr("SKU ID specified in request does not exist"),
			rejectsMutation:  true,
		},
		{
			name: "Site access precedes missing SKU lookup",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              unmanagedSite.ID.String(),
				BmcMacAddress:       "00:11:22:33:44:A2",
				ChassisSerialNumber: "SKU-VALIDATION",
				SkuID:               cutil.GetPtr("missing-sku"),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus:   http.StatusForbidden,
			expectedErrorMsg: cutil.GetPtr("User does not have access to Site"),
			rejectsMutation:  true,
			failSKULookup:    true,
		},
		{
			name: "Site access precedes existing SKU lookup",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              unmanagedSite.ID.String(),
				BmcMacAddress:       "00:11:22:33:44:A3",
				ChassisSerialNumber: "SKU-VALIDATION",
				SkuID:               cutil.GetPtr(foreignSKU.ID),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus:   http.StatusForbidden,
			expectedErrorMsg: cutil.GetPtr("User does not have access to Site"),
			rejectsMutation:  true,
		},
		{
			name: "invalid SKU takes precedence over duplicate MAC",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              site.ID.String(),
				BmcMacAddress:       existingMAC,
				DefaultBmcUsername:  cutil.GetPtr("admin"),
				DefaultBmcPassword:  cutil.GetPtr("password"),
				ChassisSerialNumber: "CHASSIS129",
				SkuID:               cutil.GetPtr("invalid-sku-id-that-does-not-exist"),
				Labels:              map[string]string{"env": "test"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus:   http.StatusUnprocessableEntity,
			expectedErrorMsg: cutil.GetPtr("SKU ID specified in request does not exist"),
			rejectsMutation:  true,
		},
		{
			name: "invalid SKU takes precedence over pending Site",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              otherSite.ID.String(),
				BmcMacAddress:       "00:11:22:33:44:AA",
				ChassisSerialNumber: "CHASSIS-PENDING-SITE",
				SkuID:               cutil.GetPtr("missing-sku"),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus:   http.StatusUnprocessableEntity,
			expectedErrorMsg: cutil.GetPtr("SKU ID specified in request does not exist"),
			rejectsMutation:  true,
		},
		{
			name: "successful creation with rackId",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              site.ID.String(),
				BmcMacAddress:       "00:11:22:33:44:BB",
				DefaultBmcUsername:  cutil.GetPtr("admin"),
				DefaultBmcPassword:  cutil.GetPtr("password"),
				ChassisSerialNumber: "CHASSIS-RACK-001",
				RackID:              cutil.GetPtr("test-rack-001"),
				BmcIpAddress:        cutil.GetPtr("192.168.1.10"),
				Labels:              map[string]string{"env": "rack-test"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusCreated,
		},
		{
			name: "successful creation with BMC credential retention",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:               site.ID.String(),
				BmcMacAddress:        "00:11:22:33:44:CC",
				DefaultBmcUsername:   cutil.GetPtr("admin"),
				DefaultBmcPassword:   cutil.GetPtr("password"),
				ChassisSerialNumber:  "CHASSIS-RETAIN-001",
				RetainBmcCredentials: cutil.GetPtr(true),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus:           http.StatusCreated,
			wantRetainBmcCredentials: true,
		},
		{
			name: "DPU policy Ignore is stored and sent to Core",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              site.ID.String(),
				BmcMacAddress:       "00:11:22:33:44:CD",
				DefaultBmcUsername:  cutil.GetPtr("admin"),
				DefaultBmcPassword:  cutil.GetPtr("password"),
				ChassisSerialNumber: "CHASSIS-DPU-IGNORE-001",
				DpuPolicy:           cutil.GetPtr(cdbm.ExpectedMachineDpuPolicyIgnore),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusCreated,
			wantDpuPolicy:  cdbm.ExpectedMachineDpuPolicyIgnore,
		},
		{
			name: "empty DPU policy is rejected on create",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              site.ID.String(),
				BmcMacAddress:       "00:11:22:33:44:CE",
				DefaultBmcUsername:  cutil.GetPtr("admin"),
				DefaultBmcPassword:  cutil.GetPtr("password"),
				ChassisSerialNumber: "CHASSIS-DPU-EMPTY-001",
				DpuPolicy:           cutil.GetPtr(cdbm.ExpectedMachineDpuPolicy("")),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus:  http.StatusBadRequest,
			rejectsMutation: true,
		},
		{
			name: "duplicate MAC address should return 409",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:                   site.ID.String(),
				BmcMacAddress:            existingMAC, // Using the same MAC as existing machine
				DefaultBmcUsername:       cutil.GetPtr("admin"),
				DefaultBmcPassword:       cutil.GetPtr("password"),
				ChassisSerialNumber:      "DUPLICATE-CHASSIS-999",
				FallbackDPUSerialNumbers: []string{"DPU888"},
				Labels:                   map[string]string{"env": "duplicate-test"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusConflict,
		},
	}

	_ = infraProv // Ensure infraProv is used to avoid compiler warning

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			skuLookupFailure.armed = tt.failSKULookup
			skuLookupFailure.fired = false
			skuLookupFailure.selects = 0
			wantSKUFailure := tt.failSKULookup && tt.expectedStatus == http.StatusInternalServerError
			workflowCallsBefore := len(mockTemporalClient.Calls)
			var logs bytes.Buffer
			if wantSKUFailure {
				previousLogger := log.Logger
				log.Logger = zerolog.New(zerolog.SyncWriter(&logs))
				t.Cleanup(func() { log.Logger = previousLogger })
			}
			var countBefore int
			if tt.rejectsMutation {
				countBefore, err = dbSession.DB.NewSelect().Model((*cdbm.ExpectedMachine)(nil)).Count(ctx)
				require.NoError(t, err)
			}

			// Create request
			reqBody, err := json.Marshal(tt.requestBody)
			require.NoError(t, err)
			if tt.requestBodyJSON != "" {
				reqBody = []byte(tt.requestBodyJSON)
			}
			req := httptest.NewRequest(http.MethodPost, "/v2/org/test-org/nico/expected-machine", bytes.NewReader(reqBody))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			req = req.WithContext(context.Background())

			rec := httptest.NewRecorder()
			c := e.NewContext(req, rec)

			// Setup context
			tt.setupContext(c)

			// Execute
			err = handler.Handle(c)

			// Assert
			assert.Nil(t, err)
			assert.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedStatus != rec.Code {
				t.Errorf("Response: %v", rec.Body.String())
			}
			if tt.failSKULookup {
				assert.Equal(t, wantSKUFailure, skuLookupFailure.fired, "Site authorization must precede the SKU attachment lookup")
			}
			if tt.expectedStatus == http.StatusForbidden {
				assert.Zero(t, skuLookupFailure.selects, "denied requests must not perform any SKU lookup")
			}
			if wantSKUFailure {
				assert.JSONEq(t, `{"source":"","message":"Failed to validate SKU ID in request data due to DB error","data":null}`, rec.Body.String())
				var lookupErrorLog map[string]any
				for _, line := range strings.Split(strings.TrimSpace(logs.String()), "\n") {
					var entry map[string]any
					require.NoError(t, json.Unmarshal([]byte(line), &entry))
					if entry["message"] == "error validating SKU ID in request data" {
						lookupErrorLog = entry
					}
				}
				require.NotNil(t, lookupErrorLog, "SKU lookup failure must be logged")
				assert.Equal(t, "error", lookupErrorLog["level"])
				assert.Equal(t, context.Canceled.Error(), lookupErrorLog["error"])
			}

			if tt.rejectsMutation {
				assert.Len(t, mockTemporalClient.Calls, workflowCallsBefore)
				countAfter, readErr := dbSession.DB.NewSelect().Model((*cdbm.ExpectedMachine)(nil)).Count(ctx)
				require.NoError(t, readErr)
				assert.Equal(t, countBefore, countAfter, "rejected request must not create an Expected Machine")
			}

			// For successful creations, verify labels and rackId are returned in response
			if tt.expectedStatus == http.StatusCreated {
				var response model.APIExpectedMachine
				err := json.Unmarshal(rec.Body.Bytes(), &response)
				assert.Nil(t, err)
				var fields map[string]json.RawMessage
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &fields))
				assert.Equal(t, "true", string(fields["isDpfEnabled"]))
				stored, err := emDAO.Get(ctx, nil, response.ID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, tt.requestBody.SkuID, response.SkuID)
				assert.Equal(t, tt.requestBody.SkuID, stored.SkuID)
				require.Len(t, mockTemporalClient.Calls, workflowCallsBefore+1)
				workflowRequest := mockTemporalClient.Calls[workflowCallsBefore].Arguments.Get(3).(*corev1.ExpectedMachine)
				if want := tt.requestBody.InterfacesToDBModel(); want != nil {
					require.Len(t, workflowRequest.HostNics, len(want))
					for i, declaration := range want {
						require.Equal(t, declaration.ToProto().IpAllocation, workflowRequest.HostNics[i].IpAllocation)
					}
					require.Equal(t, want, stored.Interfaces)
					require.Equal(t, model.NewAPIExpectedMachine(stored).Interfaces, response.Interfaces)
				}
				assert.Equal(t, tt.requestBody.SkuID, workflowRequest.SkuId)
				assert.Nil(t, stored.IsDpfEnabled, "response default must not change the stored optional value")
				assert.Equal(t, fmt.Sprint(tt.wantRetainBmcCredentials), string(fields["retainBmcCredentials"]))
				assert.Equal(t, cutil.GetPtr(tt.wantRetainBmcCredentials), stored.RetainBmcCredentials)
				assert.Equal(t, cutil.GetPtr(tt.wantRetainBmcCredentials), workflowRequest.BmcRetainCredentials)
				wantPolicy := tt.wantDpuPolicy
				if wantPolicy == "" {
					wantPolicy = cdbm.ExpectedMachineDpuPolicyInherit
				}
				assert.JSONEq(t, fmt.Sprintf("%q", wantPolicy), string(fields["dpuPolicy"]))
				assert.Equal(t, cutil.GetPtr(wantPolicy), stored.DpuPolicy)
				assert.Equal(t, cutil.GetPtr(wantPolicy.ToProto()), workflowRequest.DpuMode)
				if tt.requestBodyJSON != "" {
					assert.JSONEq(t, `{}`, string(fields["labels"]))
					assert.JSONEq(t, `[]`, string(fields["fallbackDPUSerialNumbers"]))
				}
				if tt.requestBody.Labels != nil {
					assert.NotNil(t, response.Labels, "Labels should not be nil in response")
					assert.Equal(t, tt.requestBody.Labels, map[string]string(response.Labels), "Labels in response should match request")
				}
				if tt.requestBody.RackID != nil {
					if assert.NotNil(t, response.RackID, "RackID should not be nil in response") {
						assert.Equal(t, *tt.requestBody.RackID, *response.RackID, "RackID in response should match request")
					}
				}
				if tt.requestBody.BmcIpAddress != nil {
					if assert.NotNil(t, response.BmcIpAddress, "BmcIpAddress should not be nil in response") {
						assert.Equal(t, *tt.requestBody.BmcIpAddress, *response.BmcIpAddress, "BmcIpAddress in response should match request")
					}
				}
			} else if tt.expectedErrorMsg != nil {
				assert.Contains(t, rec.Body.String(), *tt.expectedErrorMsg, "Expected: %s, got: %s", *tt.expectedErrorMsg, rec.Body.Bytes())
			}
		})
	}
}

func TestGetAllExpectedMachineHandler_Handle(t *testing.T) {
	// Setup
	e := echo.New()
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	ctx := context.Background()
	cfg := &config.Config{}
	handler := NewGetAllExpectedMachineHandler(dbSession, cfg)

	org := "test-org"
	infraProv, site := testExpectedMachineSetupTestData(t, dbSession, org)

	// Create an unmanaged site
	unmanagedIP := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "unmanaged-provider",
		Org:  "other-org",
	}
	_, err := dbSession.DB.NewInsert().Model(unmanagedIP).Exec(ctx)
	assert.Nil(t, err)

	unmanagedSite := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "unmanaged-site",
		Org:                      "other-org",
		InfrastructureProviderID: unmanagedIP.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(unmanagedSite).Exec(ctx)
	assert.Nil(t, err)

	foreignSKU := &cdbm.SKU{ID: "foreign-site-sku", SiteID: unmanagedSite.ID, Description: "private foreign SKU details"}
	_, err = dbSession.DB.NewInsert().Model(foreignSKU).Exec(ctx)
	require.NoError(t, err)

	// Create a Machine first
	mDAO := cdbm.NewMachineDAO(dbSession)
	machineID := uuid.NewString()
	managedEMMAC := "00:11:22:33:44:AA"
	createMachineInput := cdbm.MachineCreateInput{
		MachineID:                machineID,
		InfrastructureProviderID: infraProv.ID,
		SiteID:                   site.ID,
		ControllerMachineID:      machineID,
		Vendor:                   cutil.GetPtr("test-vendor"),
		ProductName:              cutil.GetPtr("test-product-name"),
		SerialNumber:             cutil.GetPtr(uuid.NewString()),
		DefaultMacAddress:        &managedEMMAC,
		Status:                   cdbm.MachineStatusReady,
	}
	machine, err := mDAO.Create(ctx, nil, createMachineInput)
	assert.Nil(t, err)
	assert.NotNil(t, machine)

	// Both Expected Machines reference `machine`. `unmanagedEM` deliberately
	// stores that reference across Sites so reads must omit its expansion.
	emDAO := cdbm.NewExpectedMachineDAO(dbSession)
	managedEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   site.ID,
		BmcMacAddress:            managedEMMAC,
		ChassisSerialNumber:      "MANAGED-CHASSIS",
		SkuID:                    &foreignSKU.ID,
		FallbackDpuSerialNumbers: []string{"DPU001"},
		MachineID:                &machineID,
	})
	assert.Nil(t, err)
	assert.NotNil(t, managedEM)

	unmanagedEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   unmanagedSite.ID,
		BmcMacAddress:            "00:11:22:33:44:BB",
		ChassisSerialNumber:      "UNMANAGED-CHASSIS",
		SkuID:                    &foreignSKU.ID,
		FallbackDpuSerialNumbers: []string{"DPU002"},
		MachineID:                &machineID,
	})
	assert.Nil(t, err)
	assert.NotNil(t, unmanagedEM)

	// Helper function to create mock user
	createMockUser := func(org string, roles ...string) *cdbm.User {
		if len(roles) == 0 {
			roles = []string{authz.ProviderViewerRole}
		}
		return &cdbm.User{
			StarfleetID: cutil.GetPtr("test-user"),
			OrgData: cdbm.OrgData{
				org: cdbm.Org{
					ID:          123,
					Name:        org,
					DisplayName: org,
					OrgType:     "ENTERPRISE",
					Roles:       roles,
				},
			},
		}
	}

	// Privileged tenant org: tenant-only caller with TargetedInstanceCreation and TenantSite access
	privilegedTenantOrg := "privileged-tenant-org"
	privilegedTenantUserID := uuid.New()
	privilegedTenant := &cdbm.Tenant{
		ID:             uuid.New(),
		Name:           "privileged-tenant",
		Org:            privilegedTenantOrg,
		OrgDisplayName: cutil.GetPtr("Privileged Tenant Org"),
		CreatedBy:      privilegedTenantUserID,
	}
	_, err = dbSession.DB.NewInsert().Model(privilegedTenant).Exec(ctx)
	assert.Nil(t, err)

	privilegedTenantSite := &cdbm.TenantSite{
		ID:        uuid.New(),
		TenantID:  privilegedTenant.ID,
		TenantOrg: privilegedTenantOrg,
		SiteID:    site.ID,
		CreatedBy: privilegedTenantUserID,
	}
	_, err = dbSession.DB.NewInsert().Model(privilegedTenantSite).Exec(ctx)
	assert.Nil(t, err)

	privilegedTenantUser := createMockUser(privilegedTenantOrg, authz.TenantAdminRole)
	_, err = dbSession.DB.NewInsert().Model(&cdbm.TenantAccount{
		ID:                        uuid.New(),
		AccountNumber:             common.GenerateAccountNumber(),
		TenantID:                  &privilegedTenant.ID,
		TenantOrg:                 privilegedTenantOrg,
		InfrastructureProviderID:  infraProv.ID,
		InfrastructureProviderOrg: org,
		Status:                    cdbm.TenantAccountStatusReady,
		Config:                    cdbm.TenantAccountConfig{TargetedInstanceCreation: true},
		CreatedBy:                 privilegedTenantUserID,
	}).Exec(ctx)
	assert.Nil(t, err)

	// Dual-role org: same org acts as both Infrastructure Provider and privileged Tenant
	dualRoleOrg := "dual-role-org"
	dualRoleUserID := uuid.New()
	dualRoleIP := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "dual-role-provider",
		Org:  dualRoleOrg,
	}
	_, err = dbSession.DB.NewInsert().Model(dualRoleIP).Exec(ctx)
	assert.Nil(t, err)

	dualRoleTenant := &cdbm.Tenant{
		ID:             uuid.New(),
		Name:           "dual-role-tenant",
		Org:            dualRoleOrg,
		OrgDisplayName: cutil.GetPtr("Dual Role Org"),
		CreatedBy:      dualRoleUserID,
	}
	_, err = dbSession.DB.NewInsert().Model(dualRoleTenant).Exec(ctx)
	assert.Nil(t, err)

	dualRoleSite := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "dual-role-site",
		Org:                      dualRoleOrg,
		InfrastructureProviderID: dualRoleIP.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(dualRoleSite).Exec(ctx)
	assert.Nil(t, err)

	dualRoleSiteNoTenant := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "dual-role-site-no-tenant",
		Org:                      dualRoleOrg,
		InfrastructureProviderID: dualRoleIP.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(dualRoleSiteNoTenant).Exec(ctx)
	assert.Nil(t, err)

	dualRoleTenantSite := &cdbm.TenantSite{
		ID:        uuid.New(),
		TenantID:  dualRoleTenant.ID,
		TenantOrg: dualRoleOrg,
		SiteID:    dualRoleSite.ID,
		CreatedBy: dualRoleUserID,
	}
	_, err = dbSession.DB.NewInsert().Model(dualRoleTenantSite).Exec(ctx)
	assert.Nil(t, err)

	// External site owned by a different provider; tenant access requires an
	// explicit per-site TargetedInstanceCreation override because the Ready
	// TenantAccount on the unmanaged provider has the capability disabled globally.
	siteOverrideTrue := true
	dualRoleExternalTenantSite := &cdbm.TenantSite{
		ID:        uuid.New(),
		TenantID:  dualRoleTenant.ID,
		TenantOrg: dualRoleOrg,
		SiteID:    unmanagedSite.ID,
		Config:    cdbm.TenantSiteConfig{TargetedInstanceCreation: &siteOverrideTrue},
		CreatedBy: dualRoleUserID,
	}
	_, err = dbSession.DB.NewInsert().Model(dualRoleExternalTenantSite).Exec(ctx)
	assert.Nil(t, err)

	_, err = dbSession.DB.NewInsert().Model(&cdbm.TenantAccount{
		ID:                        uuid.New(),
		AccountNumber:             common.GenerateAccountNumber(),
		TenantID:                  &dualRoleTenant.ID,
		TenantOrg:                 dualRoleOrg,
		InfrastructureProviderID:  dualRoleIP.ID,
		InfrastructureProviderOrg: dualRoleOrg,
		Status:                    cdbm.TenantAccountStatusReady,
		Config:                    cdbm.TenantAccountConfig{TargetedInstanceCreation: true},
		CreatedBy:                 dualRoleUserID,
	}).Exec(ctx)
	assert.Nil(t, err)
	// Ready account with the unmanaged provider has global capability disabled;
	// the external/unmanaged site is reachable via the explicit TenantSite override above.
	_, err = dbSession.DB.NewInsert().Model(&cdbm.TenantAccount{
		ID:                        uuid.New(),
		AccountNumber:             common.GenerateAccountNumber(),
		TenantID:                  &dualRoleTenant.ID,
		TenantOrg:                 dualRoleOrg,
		InfrastructureProviderID:  unmanagedIP.ID,
		InfrastructureProviderOrg: unmanagedIP.Org,
		Status:                    cdbm.TenantAccountStatusReady,
		Config:                    cdbm.TenantAccountConfig{TargetedInstanceCreation: false},
		CreatedBy:                 dualRoleUserID,
	}).Exec(ctx)
	assert.Nil(t, err)

	dualRoleEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   dualRoleSite.ID,
		BmcMacAddress:            "00:11:22:33:44:CC",
		ChassisSerialNumber:      "DUAL-ROLE-CHASSIS",
		FallbackDpuSerialNumbers: []string{"DPU003"},
	})
	assert.Nil(t, err)
	assert.NotNil(t, dualRoleEM)

	dualRoleEMNoTenantSite, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   dualRoleSiteNoTenant.ID,
		BmcMacAddress:            "00:11:22:33:44:DD",
		ChassisSerialNumber:      "DUAL-ROLE-NO-TENANT-CHASSIS",
		FallbackDpuSerialNumbers: []string{"DPU004"},
	})
	assert.Nil(t, err)
	assert.NotNil(t, dualRoleEMNoTenantSite)

	dualRoleUser := createMockUser(dualRoleOrg, authz.ProviderAdminRole, authz.TenantAdminRole)

	tests := []struct {
		name                 string
		orgName              string
		siteId               string
		includeRelations     []string
		setupContext         func(c echo.Context)
		expectedStatus       int
		checkResponseContent func(t *testing.T, body []byte)
	}{
		{
			name:   "successful GetAll without siteId (lists only managed sites)",
			siteId: "",
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				// Should only return the managed machine
				for _, em := range response {
					assert.NotEqual(t, unmanagedEM.ID, em.ID, "Unmanaged machine should not be in response")
				}
			},
		},
		{
			name:   "successful GetAll with valid siteId",
			siteId: site.ID.String(),
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				// Verify we get results from the specified site only
				for _, em := range response {
					assert.Equal(t, site.ID, em.SiteID, "All results should be from the specified site")
				}
			},
		},
		{
			name:             "successful GetAll with includeRelation=Site",
			siteId:           "",
			includeRelations: []string{"Site"},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				assert.Greater(t, len(response), 0, "Should return at least one expected machine")
				// Verify Site relation is loaded
				for _, em := range response {
					assert.NotNil(t, em.Site, "Site relation should be loaded")
					assert.Equal(t, em.SiteID.String(), em.Site.ID, "Site ID should match")
				}
			},
		},
		{
			name:             "includeRelation=Sku omits foreign Site details from stored mismatch",
			siteId:           "",
			includeRelations: []string{"Sku"},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				require.Len(t, response, 1)
				assert.Equal(t, managedEM.ID, response[0].ID)
				assert.Equal(t, &foreignSKU.ID, response[0].SkuID)
				assert.Nil(t, response[0].Sku)
				assert.NotContains(t, string(body), foreignSKU.Description)
				stored, err := emDAO.Get(ctx, nil, managedEM.ID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, managedEM, stored, "relation expansion must not rewrite stored associations")
			},
		},
		{
			name:             "successful GetAll with includeRelation=Site,Sku (both relations)",
			siteId:           "",
			includeRelations: []string{"Site", "Sku"},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				assert.Greater(t, len(response), 0, "Should return at least one expected machine")
				// Verify both Site and Sku relations can be loaded together
				for _, em := range response {
					assert.NotNil(t, em.Site, "Site relation should be loaded")
					assert.Equal(t, em.SiteID.String(), em.Site.ID, "Site ID should match")
					// Sku is optional, so we just verify no error occurred
				}
			},
		},
		{
			name:             "successful GetAll with includeRelation=Machine",
			siteId:           "",
			includeRelations: []string{"Machine"},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				assert.Greater(t, len(response), 0, "Should return at least one expected machine")
				// Verify Machine relation is loaded for the expected machine that has one
				foundWithMachine := false
				for _, em := range response {
					if em.Machine != nil {
						foundWithMachine = true
						assert.Equal(t, machineID, em.Machine.ID, "Machine ID should match")
						break
					}
				}
				assert.True(t, foundWithMachine, "Should find at least one expected machine with Machine relation loaded")
			},
		},
		{
			name:   "cannot retrieve from unmanaged site",
			siteId: unmanagedSite.ID.String(),
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusForbidden,
			checkResponseContent: func(t *testing.T, body []byte) {
				// Should return forbidden error
			},
		},
		{
			name:    "privileged Tenant GetAll without siteId succeeds (no spurious 400)",
			orgName: privilegedTenantOrg,
			siteId:  "",
			setupContext: func(c echo.Context) {
				c.Set("user", privilegedTenantUser)
				c.SetParamNames("orgName")
				c.SetParamValues(privilegedTenantOrg)
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				assert.Greater(t, len(response), 0, "Should return expected machines from TenantSite associations")
				for _, em := range response {
					assert.Equal(t, site.ID, em.SiteID, "All results should be from TenantSite-associated sites")
					assert.NotEqual(t, unmanagedEM.ID, em.ID, "Should not return machines from sites without TenantSite access")
				}
			},
		},
		{
			name:    "dual-role org GetAll without siteId succeeds (no spurious 400)",
			orgName: dualRoleOrg,
			siteId:  "",
			setupContext: func(c echo.Context) {
				c.Set("user", dualRoleUser)
				c.SetParamNames("orgName")
				c.SetParamValues(dualRoleOrg)
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				assert.GreaterOrEqual(t, len(response), 3, "Should return machines from provider and tenant site unions")
				responseIDs := make(map[uuid.UUID]bool, len(response))
				for _, em := range response {
					responseIDs[em.ID] = true
				}
				assert.True(t, responseIDs[dualRoleEM.ID], "Should include machine from shared provider/tenant site")
				assert.True(t, responseIDs[dualRoleEMNoTenantSite.ID], "Should include machine from provider-only site")
				assert.True(t, responseIDs[unmanagedEM.ID], "Should include machine from external TenantSite-associated site")
			},
		},
		{
			name:             "dual-role org GetAll with siteId on external site (tenant perspective succeeds)",
			orgName:          dualRoleOrg,
			siteId:           unmanagedSite.ID.String(),
			includeRelations: []string{"Sku"},
			setupContext: func(c echo.Context) {
				c.Set("user", dualRoleUser)
				c.SetParamNames("orgName")
				c.SetParamValues(dualRoleOrg)
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				require.NoError(t, err)
				require.Len(t, response, 1)
				assert.Equal(t, unmanagedEM.ID, response[0].ID)
				assert.Equal(t, unmanagedSite.ID, response[0].SiteID)
				require.NotNil(t, response[0].Sku)
				assert.Equal(t, foreignSKU.ID, response[0].Sku.ID)
				assert.Equal(t, unmanagedSite.ID.String(), response[0].Sku.SiteID)
			},
		},
		{
			name:             "includeRelation=Machine omits foreign Site details from stored mismatch",
			orgName:          dualRoleOrg,
			siteId:           unmanagedSite.ID.String(),
			includeRelations: []string{"Machine"},
			setupContext: func(c echo.Context) {
				c.Set("user", dualRoleUser)
				c.SetParamNames("orgName")
				c.SetParamValues(dualRoleOrg)
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				require.Len(t, response, 1)
				assert.Equal(t, unmanagedEM.ID, response[0].ID)
				assert.Equal(t, unmanagedEM.SiteID, response[0].SiteID)
				assert.Equal(t, unmanagedEM.SkuID, response[0].SkuID)
				assert.Equal(t, unmanagedEM.MachineID, response[0].MachineID)
				assert.Nil(t, response[0].Machine)
				var fields []map[string]json.RawMessage
				require.NoError(t, json.Unmarshal(body, &fields))
				assert.NotContains(t, fields[0], "machine")
				assert.NotContains(t, string(body), *machine.ProductName)
				stored, err := emDAO.Get(ctx, nil, unmanagedEM.ID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, unmanagedEM, stored, "relation expansion must not rewrite stored associations")
			},
		},
		{
			name:    "dual-role org GetAll with siteId on provider-only site succeeds",
			orgName: dualRoleOrg,
			siteId:  dualRoleSiteNoTenant.ID.String(),
			setupContext: func(c echo.Context) {
				c.Set("user", dualRoleUser)
				c.SetParamNames("orgName")
				c.SetParamValues(dualRoleOrg)
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				assert.Greater(t, len(response), 0, "Should return expected machines from provider-owned site")
				for _, em := range response {
					assert.Equal(t, dualRoleSiteNoTenant.ID, em.SiteID, "All results should be from the provider-only site")
				}
			},
		},
		{
			name:    "dual-role org GetAll with siteId on inaccessible site returns forbidden",
			orgName: dualRoleOrg,
			siteId:  site.ID.String(),
			setupContext: func(c echo.Context) {
				c.Set("user", dualRoleUser)
				c.SetParamNames("orgName")
				c.SetParamValues(dualRoleOrg)
			},
			expectedStatus: http.StatusForbidden,
		},
	}

	_ = infraProv // Ensure infraProv is used to avoid compiler warning

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			testOrg := org
			if tt.orgName != "" {
				testOrg = tt.orgName
			}
			url := "/v2/org/" + testOrg + "/nico/expected-machine"
			params := []string{}
			if tt.siteId != "" {
				params = append(params, "siteId="+tt.siteId)
			}
			for _, relation := range tt.includeRelations {
				params = append(params, "includeRelation="+relation)
			}
			if len(params) > 0 {
				url += "?" + params[0]
				for i := 1; i < len(params); i++ {
					url += "&" + params[i]
				}
			}
			req := httptest.NewRequest(http.MethodGet, url, nil)
			req = req.WithContext(context.Background())

			rec := httptest.NewRecorder()
			c := e.NewContext(req, rec)

			// Setup context
			tt.setupContext(c)

			// Execute
			err := handler.Handle(c)

			// Assert
			assert.Nil(t, err)
			assert.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedStatus != rec.Code {
				t.Errorf("Response: %v", rec.Body.String())
			}

			// Check response content if provided
			if tt.checkResponseContent != nil && rec.Code == http.StatusOK {
				tt.checkResponseContent(t, rec.Body.Bytes())
			}
		})
	}
}

func TestGetExpectedMachineHandler_Handle(t *testing.T) {
	// Setup
	e := echo.New()
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	ctx := context.Background()

	cfg := &config.Config{}
	handler := NewGetExpectedMachineHandler(dbSession, cfg)

	org := "test-org"
	infraProv, site := testExpectedMachineSetupTestData(t, dbSession, org)

	// Create an unmanaged site
	unmanagedIP := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "unmanaged-provider",
		Org:  "other-org",
	}
	_, err := dbSession.DB.NewInsert().Model(unmanagedIP).Exec(ctx)
	assert.Nil(t, err)

	unmanagedSite := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "unmanaged-site",
		Org:                      "other-org",
		InfrastructureProviderID: unmanagedIP.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(unmanagedSite).Exec(ctx)
	assert.Nil(t, err)

	foreignSKU := &cdbm.SKU{ID: "foreign-site-sku", SiteID: unmanagedSite.ID, Description: "private foreign SKU details"}
	_, err = dbSession.DB.NewInsert().Model(foreignSKU).Exec(ctx)
	require.NoError(t, err)

	// Create a Machine first
	mDAO := cdbm.NewMachineDAO(dbSession)
	testMachineID := uuid.NewString()
	testEMMAC := "00:11:22:33:44:55"
	createMachineInput := cdbm.MachineCreateInput{
		MachineID:                testMachineID,
		InfrastructureProviderID: infraProv.ID,
		SiteID:                   site.ID,
		ControllerMachineID:      testMachineID,
		Vendor:                   cutil.GetPtr("test-vendor"),
		ProductName:              cutil.GetPtr("test-product-name"),
		SerialNumber:             cutil.GetPtr(uuid.NewString()),
		DefaultMacAddress:        &testEMMAC,
		Status:                   cdbm.MachineStatusReady,
	}
	testMachine, err := mDAO.Create(ctx, nil, createMachineInput)
	assert.Nil(t, err)
	assert.NotNil(t, testMachine)
	foreignMachineID := uuid.NewString()
	foreignMachine, err := mDAO.Create(ctx, nil, cdbm.MachineCreateInput{
		MachineID:                foreignMachineID,
		InfrastructureProviderID: unmanagedIP.ID,
		SiteID:                   unmanagedSite.ID,
		ControllerMachineID:      foreignMachineID,
		ProductName:              cutil.GetPtr("private foreign Machine details"),
		Status:                   cdbm.MachineStatusReady,
	})
	require.NoError(t, err)

	// Create a test ExpectedMachine on managed site linked to the machine
	emDAO := cdbm.NewExpectedMachineDAO(dbSession)
	testEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   site.ID,
		BmcMacAddress:            testEMMAC,
		ChassisSerialNumber:      "TEST-CHASSIS-123",
		SkuID:                    cutil.GetPtr("test-sku-uuid-1"),
		FallbackDpuSerialNumbers: []string{"DPU001"},
		Labels:                   map[string]string{"env": "test"},
		MachineID:                &testMachineID,
	})
	assert.Nil(t, err)
	assert.NotNil(t, testEM)

	// Create a test ExpectedMachine on unmanaged site
	unmanagedEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   unmanagedSite.ID,
		BmcMacAddress:            "00:11:22:33:44:CC",
		ChassisSerialNumber:      "UNMANAGED-CHASSIS-456",
		FallbackDpuSerialNumbers: []string{"DPU002"},
		Labels:                   map[string]string{"env": "unmanaged"},
	})
	assert.Nil(t, err)
	assert.NotNil(t, unmanagedEM)

	legacyEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:   uuid.New(),
		SiteID:              site.ID,
		BmcMacAddress:       "00:11:22:33:44:AB",
		ChassisSerialNumber: "LEGACY-SITE-MISMATCH",
		SkuID:               &foreignSKU.ID,
		MachineID:           &foreignMachine.ID,
	})
	require.NoError(t, err)

	// Helper function to create mock user
	createMockUser := func(org string) *cdbm.User {
		return &cdbm.User{
			StarfleetID: cutil.GetPtr("test-user"),
			OrgData: cdbm.OrgData{
				org: cdbm.Org{
					ID:          123,
					Name:        org,
					DisplayName: org,
					OrgType:     "ENTERPRISE",
					Roles:       []string{authz.ProviderAdminRole},
				},
			},
		}
	}

	tests := []struct {
		name                 string
		id                   string
		setupContext         func(c echo.Context)
		expectedStatus       int
		includeRelation      string
		checkResponseContent func(t *testing.T, body []byte)
	}{
		{
			name: "invalid ID",
			id:   "invalid-id",
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, "invalid-id")
			},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name: "successful retrieval",
			id:   testEM.ID.String(),
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusOK,
		},
		{
			name:            "includeRelation=Sku expands same Site SKU",
			id:              testEM.ID.String(),
			includeRelation: "Sku",
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				require.NotNil(t, response.Sku)
				assert.Equal(t, *testEM.SkuID, response.Sku.ID)
				assert.Equal(t, site.ID.String(), response.Sku.SiteID)
			},
		},
		{
			name:            "includeRelation=Sku omits foreign Site details from stored mismatch",
			id:              legacyEM.ID.String(),
			includeRelation: "Sku",
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, legacyEM.ID.String())
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				assert.Equal(t, legacyEM.ID, response.ID)
				assert.Equal(t, &foreignSKU.ID, response.SkuID)
				assert.Nil(t, response.Sku)
				assert.NotContains(t, string(body), foreignSKU.Description)
				stored, err := emDAO.Get(ctx, nil, legacyEM.ID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, legacyEM, stored, "relation expansion must not rewrite stored associations")
			},
		},
		{
			name:            "includeRelation=Machine omits foreign Site details from stored mismatch",
			id:              legacyEM.ID.String(),
			includeRelation: "Machine",
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, legacyEM.ID.String())
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				assert.Equal(t, legacyEM.ID, response.ID)
				assert.Equal(t, legacyEM.SiteID, response.SiteID)
				assert.Equal(t, legacyEM.SkuID, response.SkuID)
				assert.Equal(t, legacyEM.MachineID, response.MachineID)
				assert.Nil(t, response.Machine)
				var fields map[string]json.RawMessage
				require.NoError(t, json.Unmarshal(body, &fields))
				assert.NotContains(t, fields, "machine")
				assert.NotContains(t, string(body), *foreignMachine.ProductName)
				stored, err := emDAO.Get(ctx, nil, legacyEM.ID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, legacyEM, stored, "relation expansion must not rewrite stored associations")
			},
		},
		{
			name: "machine not found",
			id:   "12345678-1234-1234-1234-123456789099",
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, "12345678-1234-1234-1234-123456789099")
			},
			expectedStatus: http.StatusNotFound,
		},
		{
			name: "cannot retrieve from unmanaged site",
			id:   unmanagedEM.ID.String(),
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, unmanagedEM.ID.String())
			},
			expectedStatus: http.StatusForbidden,
		},
	}

	_ = infraProv // Ensure infraProv is used to avoid compiler warning

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			url := "/v2/org/" + org + "/nico/expected-machine/" + tt.id
			if tt.includeRelation != "" {
				url += "?includeRelation=" + tt.includeRelation
			}
			req := httptest.NewRequest(http.MethodGet, url, nil)
			req = req.WithContext(context.Background())

			rec := httptest.NewRecorder()
			c := e.NewContext(req, rec)

			// Setup context
			tt.setupContext(c)

			// Execute
			err := handler.Handle(c)

			// Assert
			assert.Nil(t, err)
			assert.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedStatus != rec.Code {
				t.Errorf("Response: %v", rec.Body.String())
			}

			if tt.checkResponseContent != nil {
				tt.checkResponseContent(t, rec.Body.Bytes())
			}

			// For successful retrieval, verify labels are returned in response
			if tt.expectedStatus == http.StatusOK && tt.name == "successful retrieval" {
				var response model.APIExpectedMachine
				err := json.Unmarshal(rec.Body.Bytes(), &response)
				assert.Nil(t, err)
				assert.NotNil(t, response.Labels, "Labels should not be nil in response")
				assert.Equal(t, "test", response.Labels["env"], "Labels in response should contain the 'env' label with value 'test'")
			}
		})
	}

	// Test Get with includeRelation=Machine
	t.Run("successful retrieval with includeRelation=Machine", func(t *testing.T) {
		url := "/v2/org/" + org + "/nico/expected-machine/" + testEM.ID.String() + "?includeRelation=Machine"
		req := httptest.NewRequest(http.MethodGet, url, nil)
		req = req.WithContext(context.Background())

		rec := httptest.NewRecorder()
		c := e.NewContext(req, rec)

		// Setup context
		c.Set("user", &cdbm.User{
			StarfleetID: cutil.GetPtr("test-user"),
			OrgData: cdbm.OrgData{
				org: cdbm.Org{
					ID:          123,
					Name:        org,
					DisplayName: org,
					OrgType:     "ENTERPRISE",
					Roles:       []string{authz.ProviderAdminRole},
				},
			},
		})
		c.SetParamNames("orgName", "id")
		c.SetParamValues(org, testEM.ID.String())

		// Execute
		err := handler.Handle(c)

		// Assert
		assert.Nil(t, err)
		assert.Equal(t, http.StatusOK, rec.Code)
		if http.StatusOK != rec.Code {
			t.Errorf("Response: %v", rec.Body.String())
		}

		var response model.APIExpectedMachine
		err = json.Unmarshal(rec.Body.Bytes(), &response)
		assert.Nil(t, err)
		assert.NotNil(t, response.Machine, "Machine relation should be loaded")
		assert.Equal(t, testMachineID, response.Machine.ID, "Machine ID should match")
	})
}

func TestBmcMacUnchanged(t *testing.T) {
	stored := "00:11:22:33:44:DD"
	tests := []struct {
		name      string
		submitted *string
		expected  bool
	}{
		{
			name:     "omitted",
			expected: true,
		},
		{
			name:      "exact",
			submitted: cutil.GetPtr(stored),
			expected:  true,
		},
		{
			name:      "case and separator differ",
			submitted: cutil.GetPtr("00-11-22-33-44-dd"),
			expected:  true,
		},
		{
			name:      "dotted notation",
			submitted: cutil.GetPtr("0011.2233.44dd"),
			expected:  true,
		},
		{
			name:      "physical MAC differs",
			submitted: cutil.GetPtr("AA:BB:CC:DD:EE:FF"),
			expected:  false,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			assert.Equal(t, tt.expected, bmcMacUnchanged(stored, tt.submitted))
		})
	}
}

func TestUpdateExpectedMachineHandler_Handle(t *testing.T) {
	t.Run("pending batch identity conflict", func(t *testing.T) { testExpectedMachinePendingOverlap(t, "single update") })
	t.Run("complete mutation conflict", func(t *testing.T) {
		testExpectedMachineMutationRejectsInventoryLock(t, expectedMachineMutationLockCase{mutation: "single update"})
	})
	t.Run("SKU recreated on another Site before attachment", func(t *testing.T) {
		testExpectedMachineRejectsRecreatedSKU(t, "single update")
	})

	tests := []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "request validation and metadata", run: testUpdateExpectedMachineRequest},
		{name: "BMC address presence", run: testUpdateExpectedMachineBmcIpAddress},
		{name: "encrypted BMC credentials", run: testUpdateExpectedMachineBmcCredentials},
		{name: "loopback replacement intent", run: testUpdateExpectedMachineLoopbacks},
	}
	for _, test := range tests {
		t.Run(test.name, test.run)
	}
}

func testUpdateExpectedMachineRequest(t *testing.T) {
	// Setup
	e := echo.New()
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	ctx := context.Background()
	cfg := common.GetTestConfig()

	// Prepare client pool for workflow calls
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	infraProv, site := testExpectedMachineSetupTestData(t, dbSession, org)

	// Create an unmanaged site
	unmanagedIP := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "unmanaged-provider",
		Org:  "other-org",
	}
	_, err := dbSession.DB.NewInsert().Model(unmanagedIP).Exec(ctx)
	assert.Nil(t, err)

	unmanagedSite := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "unmanaged-site",
		Org:                      "other-org",
		InfrastructureProviderID: unmanagedIP.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(unmanagedSite).Exec(ctx)
	assert.Nil(t, err)

	otherSite := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "other-managed-site",
		Org:                      org,
		InfrastructureProviderID: infraProv.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(otherSite).Exec(ctx)
	require.NoError(t, err)

	foreignSKU := &cdbm.SKU{ID: "foreign-site-sku", SiteID: otherSite.ID}
	_, err = dbSession.DB.NewInsert().Model(foreignSKU).Exec(ctx)
	require.NoError(t, err)

	// Create a test ExpectedMachine on managed site
	emDAO := cdbm.NewExpectedMachineDAO(dbSession)
	testEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   site.ID,
		BmcMacAddress:            "00:11:22:33:44:DD",
		ChassisSerialNumber:      "UPDATE-CHASSIS-123",
		SkuID:                    cutil.GetPtr("test-sku-uuid-1"),
		FallbackDpuSerialNumbers: []string{"DPU001"},
		Labels:                   map[string]string{"env": "test"},
	})
	assert.Nil(t, err)
	assert.NotNil(t, testEM)

	// Create a test ExpectedMachine on unmanaged site
	unmanagedEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   unmanagedSite.ID,
		BmcMacAddress:            "00:11:22:33:44:EE",
		ChassisSerialNumber:      "UNMANAGED-UPDATE-456",
		FallbackDpuSerialNumbers: []string{"DPU002"},
		Labels:                   map[string]string{"env": "unmanaged"},
	})
	assert.Nil(t, err)
	assert.NotNil(t, unmanagedEM)

	// Add mock temporal client for the site
	mockTemporalClient := &tmocks.Client{}
	mockWorkflowRun := &tmocks.WorkflowRun{}
	var capturedRequest *corev1.ExpectedMachine
	mockWorkflowRun.On("GetID").Return("test-workflow-id")
	mockWorkflowRun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)
	scheduleCall := mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
		Run(func(args mock.Arguments) {
			patch := &corev1.PatchExpectedMachineRequest{}
			testDecodeExpectedComponentPatch(t, args.Get(3), site.ID.String(), patch)
			capturedRequest = patch.ExpectedMachine
			assert.Equal(t, corev1.Forge_PatchExpectedMachine_FullMethodName, args.Get(3).(grpcproxy.Request).FullMethod)
			assert.NotContains(t, patch.UpdateMask.Paths, "bmc_username")
			assert.NotContains(t, patch.UpdateMask.Paths, "bmc_password")
		}).
		Return(mockWorkflowRun, nil)
	scp.IDClientMap[site.ID.String()] = mockTemporalClient

	handler := NewUpdateExpectedMachineHandler(dbSession, scp, cfg)
	skuLookupFailure := &testExpectedMachineSKULookupFailureHook{}
	dbSession.DB.AddQueryHook(skuLookupFailure)

	// Helper function to create mock user
	createMockUser := func(org string) *cdbm.User {
		return &cdbm.User{
			StarfleetID: cutil.GetPtr("test-user"),
			OrgData: cdbm.OrgData{
				org: cdbm.Org{
					ID:          123,
					Name:        org,
					DisplayName: org,
					OrgType:     "ENTERPRISE",
					Roles:       []string{authz.ProviderAdminRole},
				},
			},
		}
	}

	checkDpuPolicy := func(t *testing.T, body []byte, wantPolicy cdbm.ExpectedMachineDpuPolicy, wantMode corev1.DpuMode) {
		var response model.APIExpectedMachine
		require.NoError(t, json.Unmarshal(body, &response))
		assert.Equal(t, string(wantPolicy), response.DpuPolicy)
		assert.Equal(t, cutil.GetPtr(wantMode), capturedRequest.DpuMode)
		stored, err := emDAO.Get(ctx, nil, testEM.ID, nil, false)
		require.NoError(t, err)
		assert.Equal(t, cutil.GetPtr(wantPolicy), stored.DpuPolicy)
	}

	tests := []struct {
		name                 string
		id                   string
		requestBody          model.APIExpectedMachineUpdateRequest
		setupContext         func(c echo.Context)
		expectedStatus       int
		scheduleErr          error
		expectedPaths        []string
		rejectsMutation      bool
		failSKULookup        bool
		checkResponseContent func(t *testing.T, body []byte)
	}{
		{
			name: "same Site SKU updates persisted and dispatched value",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				SkuID: cutil.GetPtr("test-sku-uuid-2"),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusOK,
			expectedPaths:  []string{"sku_id"},
		},
		{
			name: "metadata update excludes null BMC credentials",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				ChassisSerialNumber: cutil.GetPtr("UPDATED-CHASSIS-123"),
				Labels:              map[string]string{"env": "updated"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusOK,
			expectedPaths:  []string{"metadata.labels", "chassis_serial_number"},
		},
		{
			name: "BMC credential retention update reaches Core",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				RetainBmcCredentials: cutil.GetPtr(true),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusOK,
			expectedPaths:  []string{"bmc_retain_credentials"},
			checkResponseContent: func(t *testing.T, body []byte) {
				var response model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				assert.True(t, response.RetainBmcCredentials)
				assert.Equal(t, cutil.GetPtr(true), capturedRequest.BmcRetainCredentials)
				stored, err := emDAO.Get(ctx, nil, testEM.ID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, cutil.GetPtr(true), stored.RetainBmcCredentials)
			},
		},
		{
			name: "DPU policy Nic update reaches Core",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				DpuPolicy: cutil.GetPtr(cdbm.ExpectedMachineDpuPolicyNic),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusOK,
			expectedPaths:  []string{"dpu_mode"},
			checkResponseContent: func(t *testing.T, body []byte) {
				checkDpuPolicy(t, body, cdbm.ExpectedMachineDpuPolicyNic, corev1.DpuMode_NIC_MODE)
			},
		},
		{
			name: "omitted DPU policy leaves stored value and mask unchanged",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				Labels: map[string]string{"env": "dpu-omitted"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusOK,
			expectedPaths:  []string{"metadata.labels"},
			checkResponseContent: func(t *testing.T, body []byte) {
				var response model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				assert.Equal(t, "Nic", response.DpuPolicy)
				stored, err := emDAO.Get(ctx, nil, testEM.ID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, cutil.GetPtr(cdbm.ExpectedMachineDpuPolicyNic), stored.DpuPolicy)
			},
		},
		{
			name: "Inherit DPU policy resets a stored policy",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				DpuPolicy: cutil.GetPtr(cdbm.ExpectedMachineDpuPolicyInherit),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusOK,
			expectedPaths:  []string{"dpu_mode"},
			checkResponseContent: func(t *testing.T, body []byte) {
				checkDpuPolicy(t, body, cdbm.ExpectedMachineDpuPolicyInherit, corev1.DpuMode_DPU_MODE)
			},
		},
		{
			name: "empty DPU policy is rejected on update",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				DpuPolicy: cutil.GetPtr(cdbm.ExpectedMachineDpuPolicy("")),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus:  http.StatusBadRequest,
			rejectsMutation: true,
		},
		{
			name: "unknown DPU policy is rejected on update",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				DpuPolicy: cutil.GetPtr(cdbm.ExpectedMachineDpuPolicy("bogus")),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus:  http.StatusBadRequest,
			rejectsMutation: true,
		},
		{
			name: "empty BMC username rejects accompanying metadata before dispatch",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				DefaultBmcUsername: cutil.GetPtr(""),
				Labels:             map[string]string{"env": "must-not-change"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus:  http.StatusBadRequest,
			rejectsMutation: true,
			checkResponseContent: func(t *testing.T, body []byte) {
				assert.Contains(t, string(body), "defaultBmcUsername")
			},
		},
		{
			name: "unchanged MAC address spelling is accepted",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				BmcMacAddress: cutil.GetPtr("00-11-22-33-44-dd"),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusOK,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				assert.Equal(t, testEM.BmcMacAddress, response.BmcMacAddress,
					"an equivalent spelling must preserve the stored MAC")
			},
		},
		{
			name: "scheduling failure logs its cause and rolls back metadata",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				Labels: map[string]string{"env": "must-roll-back"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusInternalServerError,
			scheduleErr:    errors.New("temporal scheduling unavailable"),
		},
		{
			name: "BMC MAC address cannot be changed",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				BmcMacAddress: cutil.GetPtr("AA:BB:CC:DD:EE:FF"),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusBadRequest,
			checkResponseContent: func(t *testing.T, body []byte) {
				assert.Contains(t, string(body), "BMC MAC address cannot be changed after creation")
			},
		},
		{
			name: "body ID mismatch with URL should return 400",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				ID:                  cutil.GetPtr(uuid.New().String()), // different from URL
				ChassisSerialNumber: cutil.GetPtr("SHOULD-NOT-UPDATE"),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name: "site access is checked before BMC MAC identity",
			id:   unmanagedEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				BmcMacAddress: cutil.GetPtr("AA:BB:CC:DD:EE:FF"),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, unmanagedEM.ID.String())
			},
			expectedStatus: http.StatusForbidden,
			checkResponseContent: func(t *testing.T, body []byte) {
				assert.NotContains(t, string(body), "BMC MAC address cannot be changed")
			},
		},
		{
			name: "SKU lookup failure returns 500 without mutation or dispatch",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				SkuID:  cutil.GetPtr("test-sku-uuid-1"),
				Labels: map[string]string{"env": "must-not-change"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus:  http.StatusInternalServerError,
			rejectsMutation: true,
			failSKULookup:   true,
		},
		{
			name: "foreign Site SKU returns 422",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				SkuID:  cutil.GetPtr(foreignSKU.ID),
				Labels: map[string]string{"env": "must-not-change"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus:  http.StatusUnprocessableEntity,
			rejectsMutation: true,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response cutil.APIError
				require.NoError(t, json.Unmarshal(body, &response))
				assert.Equal(t, "SKU ID specified in request does not exist", response.Message)
			},
		},
		{
			name: "Site access precedes missing SKU lookup",
			id:   unmanagedEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				SkuID:  cutil.GetPtr("missing-sku"),
				Labels: map[string]string{"env": "must-not-change"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, unmanagedEM.ID.String())
			},
			expectedStatus:  http.StatusForbidden,
			rejectsMutation: true,
			failSKULookup:   true,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response cutil.APIError
				require.NoError(t, json.Unmarshal(body, &response))
				assert.Equal(t, "Current org is not associated with the Site of the Expected Machine", response.Message)
			},
		},
		{
			name: "Site access precedes existing SKU lookup",
			id:   unmanagedEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				SkuID:  cutil.GetPtr(foreignSKU.ID),
				Labels: map[string]string{"env": "must-not-change"},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, unmanagedEM.ID.String())
			},
			expectedStatus:  http.StatusForbidden,
			rejectsMutation: true,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response cutil.APIError
				require.NoError(t, json.Unmarshal(body, &response))
				assert.Equal(t, "Current org is not associated with the Site of the Expected Machine", response.Message)
			},
		},
		{
			name: "invalid SKU takes precedence over changed MAC",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				SkuID:         cutil.GetPtr("invalid-sku-id-for-update"),
				BmcMacAddress: cutil.GetPtr("AA:BB:CC:DD:EE:FF"),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus:  http.StatusUnprocessableEntity,
			rejectsMutation: true,
			checkResponseContent: func(t *testing.T, body []byte) {
				var response cutil.APIError
				require.NoError(t, json.Unmarshal(body, &response))
				assert.Equal(t, "SKU ID specified in request does not exist", response.Message)
			},
		},
		{
			name: "invalid BMC MAC address returns 400",
			id:   testEM.ID.String(),
			requestBody: model.APIExpectedMachineUpdateRequest{
				BmcMacAddress: cutil.GetPtr("INVALID-MAC"),
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusBadRequest,
		},
	}

	_ = infraProv // Ensure infraProv is used to avoid compiler warning

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			skuLookupFailure.armed = tt.failSKULookup
			skuLookupFailure.fired = false
			skuLookupFailure.selects = 0
			wantSKUFailure := tt.failSKULookup && tt.expectedStatus == http.StatusInternalServerError
			scheduleCall.Return(mockWorkflowRun, tt.scheduleErr)
			workflowCallsBefore := len(mockTemporalClient.Calls)
			var logs bytes.Buffer
			before, err := emDAO.Get(ctx, nil, uuid.MustParse(tt.id), nil, false)
			require.NoError(t, err)
			if wantSKUFailure {
				require.NotEqual(t, before.Labels["env"], tt.requestBody.Labels["env"], "failure case must request a label change")
			}
			if tt.scheduleErr != nil || wantSKUFailure {
				previousLogger := log.Logger
				log.Logger = zerolog.New(zerolog.SyncWriter(&logs))
				t.Cleanup(func() { log.Logger = previousLogger })
			}
			reqBody, _ := json.Marshal(tt.requestBody)
			url := "/v2/org/" + org + "/nico/expected-machine/" + tt.id
			req := httptest.NewRequest(http.MethodPatch, url, bytes.NewReader(reqBody))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			req = req.WithContext(context.Background())

			rec := httptest.NewRecorder()
			c := e.NewContext(req, rec)

			// Setup context
			tt.setupContext(c)

			// Execute
			err = handler.Handle(c)

			// Assert
			assert.Nil(t, err)
			assert.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedStatus != rec.Code {
				t.Errorf("Response: %v", rec.Body.String())
			}
			if tt.failSKULookup {
				assert.Equal(t, wantSKUFailure, skuLookupFailure.fired, "Site authorization must precede the SKU attachment lookup")
			}
			if tt.expectedStatus == http.StatusForbidden {
				assert.Zero(t, skuLookupFailure.selects, "denied requests must not perform any SKU lookup")
			}
			if wantSKUFailure {
				assert.JSONEq(t, `{"source":"","message":"Failed to validate SKU ID in request data due to DB error","data":null}`, rec.Body.String())
				var lookupErrorLog map[string]any
				for _, line := range strings.Split(strings.TrimSpace(logs.String()), "\n") {
					var entry map[string]any
					require.NoError(t, json.Unmarshal([]byte(line), &entry))
					if entry["message"] == "error validating SKU ID in request data" {
						lookupErrorLog = entry
					}
				}
				require.NotNil(t, lookupErrorLog, "SKU lookup failure must be logged")
				assert.Equal(t, "error", lookupErrorLog["level"])
				assert.Equal(t, context.Canceled.Error(), lookupErrorLog["error"])
			}
			if tt.scheduleErr != nil {
				assert.Contains(t, logs.String(), tt.scheduleErr.Error())
				assert.NotContains(t, rec.Body.String(), tt.scheduleErr.Error())
				after, readErr := emDAO.Get(ctx, nil, testEM.ID, nil, false)
				require.NoError(t, readErr)
				assert.Equal(t, before.Labels, after.Labels, "scheduling failure must roll back metadata")
			}
			if tt.rejectsMutation {
				assert.Len(t, mockTemporalClient.Calls, workflowCallsBefore)
				after, readErr := emDAO.Get(ctx, nil, before.ID, nil, false)
				require.NoError(t, readErr)
				assert.Equal(t, before, after, "rejected request must not mutate the REST row")
			}
			if tt.expectedPaths != nil {
				require.Len(t, mockTemporalClient.Calls, workflowCallsBefore+1)
				patch := &corev1.PatchExpectedMachineRequest{}
				testDecodeExpectedComponentPatch(t, mockTemporalClient.Calls[workflowCallsBefore].Arguments.Get(3), site.ID.String(), patch)
				assert.Equal(t, tt.expectedPaths, patch.UpdateMask.Paths)
			}

			if rec.Code == http.StatusOK {
				wantSKU := before.SkuID
				if tt.requestBody.SkuID != nil {
					wantSKU = tt.requestBody.SkuID
				}
				var response model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				after, readErr := emDAO.Get(ctx, nil, before.ID, nil, false)
				require.NoError(t, readErr)
				assert.Equal(t, wantSKU, response.SkuID)
				assert.Equal(t, wantSKU, after.SkuID)
				require.Len(t, mockTemporalClient.Calls, workflowCallsBefore+1)
				assert.Equal(t, wantSKU, capturedRequest.SkuId)
			}

			// Check response content if provided
			if tt.checkResponseContent != nil && rec.Code == tt.expectedStatus {
				tt.checkResponseContent(t, rec.Body.Bytes())
			}
		})
	}

	mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 8)
	require.NotNil(t, capturedRequest)
	assert.Equal(t, testEM.BmcMacAddress, capturedRequest.GetBmcMacAddress(),
		"Core must receive the stored BMC MAC spelling")
	stored, err := emDAO.Get(ctx, nil, testEM.ID, nil, false)
	require.NoError(t, err)
	assert.Equal(t, testEM.BmcMacAddress, stored.BmcMacAddress,
		"PATCH must never change the stored BMC MAC spelling or identity")
}

func testUpdateExpectedMachineBmcIpAddress(t *testing.T) {
	e := echo.New()
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)
	org := "test-org"
	_, site := testExpectedMachineSetupTestData(t, dbSession, org)
	ctx := context.Background()

	originalIP := "192.0.2.30"
	emDAO := cdbm.NewExpectedMachineDAO(dbSession)
	testEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:   uuid.New(),
		SiteID:              site.ID,
		BmcMacAddress:       "00:11:22:33:44:C1",
		ChassisSerialNumber: "BMC-IP-PATCH-001",
		BmcIpAddress:        &originalIP,
	})
	require.NoError(t, err)
	require.NotNil(t, testEM)

	var capturedRequests []*corev1.PatchExpectedMachineRequest
	mockTemporalClient := &tmocks.Client{}
	mockWorkflowRun := &tmocks.WorkflowRun{}
	mockWorkflowRun.On("GetID").Return("test-workflow-id")
	mockWorkflowRun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)
	mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
		Run(func(args mock.Arguments) {
			patch := &corev1.PatchExpectedMachineRequest{}
			testDecodeExpectedComponentPatch(t, args.Get(3), site.ID.String(), patch)
			assert.Equal(t, corev1.Forge_PatchExpectedMachine_FullMethodName, args.Get(3).(grpcproxy.Request).FullMethod)
			capturedRequests = append(capturedRequests, patch)
		}).
		Return(mockWorkflowRun, nil)
	scp.IDClientMap[site.ID.String()] = mockTemporalClient

	handler := NewUpdateExpectedMachineHandler(dbSession, scp, cfg)
	user := &cdbm.User{
		StarfleetID: cutil.GetPtr("test-user"),
		OrgData: cdbm.OrgData{
			org: cdbm.Org{
				ID:          123,
				Name:        org,
				DisplayName: org,
				OrgType:     "ENTERPRISE",
				Roles:       []string{authz.ProviderAdminRole},
			},
		},
	}
	t.Run("address-only changes keep the HostBmc declaration in sync", func(t *testing.T) {
		interfaces := []cdbm.ExpectedMachineInterface{
			{MacAddress: cutil.GetPtr("02:00:00:00:00:AA"), Role: cutil.GetPtr(cdbm.ExpectedInterfaceRoleHost), IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationPreserved)},
			{MacAddress: &testEM.BmcMacAddress, Role: cutil.GetPtr(cdbm.ExpectedInterfaceRoleHostBmc), IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationPreserved)},
		}
		_, err := emDAO.Update(ctx, nil, cdbm.ExpectedMachineUpdateInput{ExpectedMachineID: testEM.ID, Interfaces: interfaces})
		require.NoError(t, err)
		_, err = emDAO.Clear(ctx, nil, cdbm.ExpectedMachineClearInput{ExpectedMachineID: testEM.ID, BmcIpAddress: true})
		require.NoError(t, err)

		for _, address := range []string{"192.0.2.31", "192.0.2.32", ""} {
			before := len(capturedRequests)
			response := invokeExpectedInventoryMutationHandler(t, user, org, http.MethodPatch,
				"/v2/org/"+org+"/nico/expected-machine/"+testEM.ID.String(), fmt.Sprintf(`{"bmcIpAddress":%q}`, address), testEM.ID.String(), handler.Handle)
			require.Equal(t, http.StatusOK, response.Code, response.Body.String())
			require.Len(t, capturedRequests, before+1)
			patch := capturedRequests[before]
			require.Equal(t, &address, patch.ExpectedMachine.BmcIpAddress)
			if address == "" {
				require.Equal(t, []string{"bmc_ip_address"}, patch.GetUpdateMask().GetPaths())
			} else {
				require.Equal(t, []string{"bmc_ip_address", "bmc_ip_allocation"}, patch.GetUpdateMask().GetPaths())
				require.Equal(t, corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_AUTO, patch.ExpectedMachine.GetBmcIpAllocation())
			}

			wantIP := cutil.GetPtrIfNotZero(address)
			interfaces[1].FixedIP, interfaces[1].IPAllocation = wantIP, nil
			stored, err := emDAO.Get(ctx, nil, testEM.ID, nil, false)
			require.NoError(t, err)
			require.Equal(t, wantIP, stored.BmcIpAddress)
			require.Equal(t, interfaces, stored.Interfaces)
			var got model.APIExpectedMachine
			require.NoError(t, json.Unmarshal(response.Body.Bytes(), &got))
			require.Equal(t, wantIP, got.BmcIpAddress)
			require.Equal(t, model.NewAPIExpectedMachine(stored).Interfaces, got.Interfaces)
		}
	})
	emptyIP := ""
	nestedIP := "192.0.2.37"
	tests := []struct {
		name              string
		body              string
		wantStatus        int
		wantIP            *string
		wantWorkflowIP    *string
		wantPaths         []string
		wantPreservedMAC  string
		fixedHostBMC      bool
		fromPreserved     bool
		sharedHostPrimary *bool
		requests          int
	}{
		{
			name:       "omission preserves address",
			body:       `{"name":"preserved-address"}`,
			wantStatus: http.StatusOK,
			wantIP:     &originalIP,
			wantPaths:  []string{"metadata.name"},
		},
		{
			name:           "empty string clears address",
			body:           `{"bmcIpAddress":""}`,
			wantStatus:     http.StatusOK,
			wantWorkflowIP: &emptyIP,
			wantPaths:      []string{"bmc_ip_address"},
		},
		{
			name:         "nested Fixed changes the cached BMC address without selecting the compatibility field",
			body:         `{"interfaces":[{"role":"HostBmc","macAddress":"00:11:22:33:44:C1","fixedIp":"192.0.2.37","ipAllocation":"Fixed"}]}`,
			wantStatus:   http.StatusOK,
			wantIP:       &nestedIP,
			wantPaths:    []string{"host_nics"},
			fixedHostBMC: true,
		},
		{
			name:           "the compatibility address wins when an explicit Fixed HostBmc repeats it",
			body:           `{"bmcIpAddress":"192.0.2.37","interfaces":[{"role":"HostBmc","macAddress":"00:11:22:33:44:C1","fixedIp":"192.0.2.37","ipAllocation":"Fixed"}]}`,
			wantStatus:     http.StatusOK,
			wantIP:         &nestedIP,
			wantWorkflowIP: &nestedIP,
			wantPaths:      []string{"bmc_ip_address", "bmc_ip_allocation", "host_nics"},
			fixedHostBMC:   true,
		},
		{
			name:              "address-only update does not change a role-less non-primary Host at the BMC MAC",
			body:              `{"bmcIpAddress":"192.0.2.37"}`,
			wantStatus:        http.StatusOK,
			wantIP:            &nestedIP,
			wantWorkflowIP:    &nestedIP,
			wantPaths:         []string{"bmc_ip_address", "bmc_ip_allocation"},
			sharedHostPrimary: cutil.GetPtr(false),
		},
		{
			name:              "repeating the primary Host does not apply the BMC address to it",
			body:              `{"bmcIpAddress":"192.0.2.37","interfaces":[{"macAddress":"00:11:22:33:44:C1","primary":true,"fixedIp":"192.0.2.75"}]}`,
			wantStatus:        http.StatusOK,
			wantIP:            &nestedIP,
			wantWorkflowIP:    &nestedIP,
			wantPaths:         []string{"bmc_ip_address", "bmc_ip_allocation", "host_nics"},
			sharedHostPrimary: cutil.GetPtr(true),
		},
		{
			name:       "replaying a non-primary Host does not copy its address into the BMC",
			body:       `{"interfaces":[{"macAddress":"00:11:22:33:44:C1","primary":false,"fixedIp":"192.0.2.75"}]}`,
			wantStatus: http.StatusOK, wantIP: &originalIP, wantPaths: []string{"host_nics"},
			sharedHostPrimary: cutil.GetPtr(false),
		},
		{
			name:             "Preserved clears the cached fixed address without sending an address override",
			body:             `{"interfaces":[{"identifier":{"macAddress":"00:11:22:33:44:C1"},"ipAllocation":"Preserved"}]}`,
			wantStatus:       http.StatusOK,
			wantPaths:        []string{"host_nics"},
			wantPreservedMAC: testEM.BmcMacAddress,
		},
		{
			name:             "an omitted HostBmc policy stays Preserved in REST and omitted on the wire",
			body:             `{"interfaces":[{"macAddress":"00:11:22:33:44:C1","role":"HostBmc"}]}`,
			wantStatus:       http.StatusOK,
			wantPaths:        []string{"host_nics"},
			wantPreservedMAC: testEM.BmcMacAddress,
			fromPreserved:    true,
		},
		{
			name:       "explicit fixed address cannot override a submitted Preserved policy",
			body:       `{"bmcIpAddress":"192.0.2.31","interfaces":[{"macAddress":"00:11:22:33:44:C1","role":"HostBmc","ipAllocation":"Preserved"}]}`,
			wantStatus: http.StatusBadRequest,
			wantIP:     &originalIP,
		},
		{
			name:       "explicit null preserves address",
			body:       `{"bmcIpAddress":null}`,
			wantStatus: http.StatusOK,
			wantIP:     &originalIP,
		},
		{
			name:           "repeated empty string remains cleared",
			body:           `{"bmcIpAddress":""}`,
			wantStatus:     http.StatusOK,
			wantWorkflowIP: &emptyIP,
			wantPaths:      []string{"bmc_ip_address"},
			requests:       2,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			interfaces := []cdbm.ExpectedMachineInterface{}
			if tc.fromPreserved {
				interfaces = []cdbm.ExpectedMachineInterface{
					{MacAddress: cutil.GetPtr("02:00:00:00:00:AA"), Role: cutil.GetPtr(cdbm.ExpectedInterfaceRoleHost), IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationPreserved)},
					{MacAddress: &testEM.BmcMacAddress, Role: cutil.GetPtr(cdbm.ExpectedInterfaceRoleHostBmc), IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationPreserved)},
				}
			}
			if tc.sharedHostPrimary != nil {
				interfaces = []cdbm.ExpectedMachineInterface{{
					MacAddress: &testEM.BmcMacAddress, Primary: tc.sharedHostPrimary, FixedIP: cutil.GetPtr("192.0.2.75"), IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationFixed),
				}}
			}
			_, err := emDAO.Update(ctx, nil, cdbm.ExpectedMachineUpdateInput{
				ExpectedMachineID: testEM.ID,
				BmcIpAddress:      &originalIP,
				Interfaces:        interfaces,
			})
			require.NoError(t, err)
			if tc.fromPreserved {
				_, err = emDAO.Clear(ctx, nil, cdbm.ExpectedMachineClearInput{ExpectedMachineID: testEM.ID, BmcIpAddress: true})
				require.NoError(t, err)
			}

			requestCount := tc.requests
			if requestCount == 0 {
				requestCount = 1
			}
			for range requestCount {
				workflowCount := len(capturedRequests)
				url := "/v2/org/" + org + "/nico/expected-machine/" + testEM.ID.String()
				req := httptest.NewRequest(http.MethodPatch, url, strings.NewReader(tc.body))
				req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
				rec := httptest.NewRecorder()
				c := e.NewContext(req, rec)
				c.Set("user", user)
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())

				err := handler.Handle(c)
				assert.NoError(t, err)
				assert.Equal(t, tc.wantStatus, rec.Code, "Response: %s", rec.Body.String())

				stored, err := emDAO.Get(ctx, nil, testEM.ID, nil, false)
				assert.NoError(t, err)
				assert.Equal(t, tc.wantIP, stored.BmcIpAddress)
				if tc.wantStatus != http.StatusOK {
					assert.Len(t, capturedRequests, workflowCount)
					continue
				}

				var response model.APIExpectedMachine
				assert.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tc.wantIP, response.BmcIpAddress)
				if tc.fixedHostBMC {
					var wantPolicy *cdbm.ExpectedInterfaceIPAllocation
					if tc.wantWorkflowIP == nil {
						wantPolicy = cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationFixed)
					}
					require.Len(t, stored.Interfaces, 1)
					require.Equal(t, tc.wantIP, stored.Interfaces[0].FixedIP)
					require.Equal(t, wantPolicy, stored.Interfaces[0].IPAllocation)
					require.Equal(t, model.NewAPIExpectedMachine(stored).Interfaces, response.Interfaces)
				}
				if tc.sharedHostPrimary != nil {
					require.Equal(t, interfaces, stored.Interfaces)
					require.Equal(t, model.NewAPIExpectedMachine(stored).Interfaces, response.Interfaces)
				}
				if assert.Len(t, capturedRequests, workflowCount+1) {
					patch := capturedRequests[workflowCount]
					assert.Equal(t, tc.wantWorkflowIP, patch.ExpectedMachine.BmcIpAddress)
					require.NotNil(t, patch.UpdateMask)
					assert.Equal(t, tc.wantPaths, patch.UpdateMask.Paths)
					if tc.wantPreservedMAC != "" {
						require.Len(t, patch.ExpectedMachine.HostNics, 1)
						assert.Equal(t, tc.wantPreservedMAC, patch.ExpectedMachine.HostNics[0].GetMacAddress())
						if tc.fromPreserved {
							assert.Nil(t, patch.ExpectedMachine.HostNics[0].IpAllocation)
						} else {
							assert.Equal(t, corev1.ExpectedInterfaceIpAllocation_EXPECTED_INTERFACE_IP_ALLOCATION_PRESERVED, patch.ExpectedMachine.HostNics[0].GetIpAllocation())
						}
						require.Len(t, stored.Interfaces, 1)
						assert.Equal(t, &tc.wantPreservedMAC, stored.Interfaces[0].MacAddress)
						assert.Equal(t, cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationPreserved), stored.Interfaces[0].IPAllocation)
						require.Len(t, response.Interfaces, 1)
						assert.Equal(t, &tc.wantPreservedMAC, response.Interfaces[0].MacAddress)
						assert.Equal(t, cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationPreserved), response.Interfaces[0].IPAllocation)
					}
					if tc.wantWorkflowIP != nil && *tc.wantWorkflowIP != "" {
						assert.Equal(t, corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_AUTO, patch.ExpectedMachine.GetBmcIpAllocation())
					}
				}
			}
		})
	}
}

func TestDeleteExpectedMachineHandler_Handle(t *testing.T) {
	t.Run("pending batch identity conflict", func(t *testing.T) { testExpectedMachinePendingOverlap(t, "single delete") })
	t.Run("complete mutation conflict", func(t *testing.T) {
		testExpectedMachineMutationRejectsInventoryLock(t, expectedMachineMutationLockCase{mutation: "single delete"})
	})

	// Setup
	e := echo.New()
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	ctx := context.Background()
	cfg := common.GetTestConfig()

	// Prepare client pool for workflow calls
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	infraProv, site := testExpectedMachineSetupTestData(t, dbSession, org)

	// Create an unmanaged site
	unmanagedIP := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "unmanaged-provider",
		Org:  "other-org",
	}
	_, err := dbSession.DB.NewInsert().Model(unmanagedIP).Exec(ctx)
	assert.Nil(t, err)

	unmanagedSite := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "unmanaged-site",
		Org:                      "other-org",
		InfrastructureProviderID: unmanagedIP.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(unmanagedSite).Exec(ctx)
	assert.Nil(t, err)

	// Create a test ExpectedMachine on managed site (to be deleted)
	emDAO := cdbm.NewExpectedMachineDAO(dbSession)
	testEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   site.ID,
		BmcMacAddress:            "00:11:22:33:44:FF",
		ChassisSerialNumber:      "DELETE-CHASSIS-123",
		FallbackDpuSerialNumbers: []string{"DPU001"},
	})
	assert.Nil(t, err)
	assert.NotNil(t, testEM)

	// Create a test ExpectedMachine on unmanaged site (should not be deletable)
	unmanagedEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   unmanagedSite.ID,
		BmcMacAddress:            "00:11:22:33:55:00",
		ChassisSerialNumber:      "UNMANAGED-DELETE-456",
		FallbackDpuSerialNumbers: []string{"DPU002"},
	})
	assert.Nil(t, err)
	assert.NotNil(t, unmanagedEM)

	// Add mock temporal client for the site
	mockTemporalClient := &tmocks.Client{}
	mockWorkflowRun := &tmocks.WorkflowRun{}
	mockWorkflowRun.On("GetID").Return("test-workflow-id")
	mockWorkflowRun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)
	mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, "DeleteExpectedMachine", mock.Anything).Return(mockWorkflowRun, nil)
	scp.IDClientMap[site.ID.String()] = mockTemporalClient

	handler := NewDeleteExpectedMachineHandler(dbSession, scp, cfg)

	// Helper function to create mock user
	createMockUser := func(org string) *cdbm.User {
		return &cdbm.User{
			StarfleetID: cutil.GetPtr("test-user"),
			OrgData: cdbm.OrgData{
				org: cdbm.Org{
					ID:          123,
					Name:        org,
					DisplayName: org,
					OrgType:     "ENTERPRISE",
					Roles:       []string{authz.ProviderAdminRole},
				},
			},
		}
	}

	tests := []struct {
		name           string
		id             string
		setupContext   func(c echo.Context)
		expectedStatus int
	}{
		{
			name: "successful delete",
			id:   testEM.ID.String(),
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, testEM.ID.String())
			},
			expectedStatus: http.StatusNoContent,
		},
		{
			name: "cannot delete on unmanaged site",
			id:   unmanagedEM.ID.String(),
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName", "id")
				c.SetParamValues(org, unmanagedEM.ID.String())
			},
			expectedStatus: http.StatusForbidden,
		},
	}

	_ = infraProv // Ensure infraProv is used to avoid compiler warning

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			url := "/v2/org/" + org + "/nico/expected-machine/" + tt.id
			req := httptest.NewRequest(http.MethodDelete, url, nil)
			req = req.WithContext(context.Background())

			rec := httptest.NewRecorder()
			c := e.NewContext(req, rec)

			// Setup context
			tt.setupContext(c)

			// Execute
			err := handler.Handle(c)

			// Assert
			assert.Nil(t, err)
			assert.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedStatus != rec.Code {
				t.Errorf("Response: %v", rec.Body.String())
			}
		})
	}
}

// TestExpectedMachineTenantSiteOverrideDenied verifies that TenantSite association
// does not grant access when global capability is enabled but the Site override is false.
func TestExpectedMachineTenantSiteOverrideDenied(t *testing.T) {
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()
	ctx := context.Background()

	ipOrg := "test-ip-org-override"
	ip := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "test-provider-override",
		Org:  ipOrg,
	}
	_, err := dbSession.DB.NewInsert().Model(ip).Exec(ctx)
	assert.Nil(t, err)

	site := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "test-site-override",
		Org:                      ipOrg,
		InfrastructureProviderID: ip.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(site).Exec(ctx)
	assert.Nil(t, err)

	tenantOrg := "test-tenant-org-override"
	tenant := &cdbm.Tenant{
		ID:             uuid.New(),
		Name:           "test-tenant-override",
		Org:            tenantOrg,
		OrgDisplayName: cutil.GetPtr("Test Tenant Override"),
	}
	_, err = dbSession.DB.NewInsert().Model(tenant).Exec(ctx)
	assert.Nil(t, err)

	tenantUser := &cdbm.User{
		ID:    uuid.New(),
		Email: cutil.GetPtr("tenant-override@example.com"),
		OrgData: cdbm.OrgData{
			tenantOrg: cdbm.Org{
				ID:          125,
				Name:        tenantOrg,
				DisplayName: "Test Tenant Org Override",
				OrgType:     "ENTERPRISE",
				Roles:       []string{authz.TenantAdminRole},
			},
		},
	}
	_, err = dbSession.DB.NewInsert().Model(tenantUser).Exec(ctx)
	assert.Nil(t, err)

	tenantAccount := &cdbm.TenantAccount{
		ID:                       uuid.New(),
		AccountNumber:            "TA-override",
		TenantID:                 &tenant.ID,
		TenantOrg:                tenantOrg,
		InfrastructureProviderID: ip.ID,
		Status:                   cdbm.TenantAccountStatusReady,
		Config:                   cdbm.TenantAccountConfig{TargetedInstanceCreation: true},
		CreatedBy:                tenantUser.ID,
	}
	_, err = dbSession.DB.NewInsert().Model(tenantAccount).Exec(ctx)
	assert.Nil(t, err)

	siteOverrideFalse := false
	tenantSite := &cdbm.TenantSite{
		ID:        uuid.New(),
		TenantID:  tenant.ID,
		TenantOrg: tenantOrg,
		SiteID:    site.ID,
		Config:    cdbm.TenantSiteConfig{TargetedInstanceCreation: &siteOverrideFalse},
		CreatedBy: tenantUser.ID,
	}
	_, err = dbSession.DB.NewInsert().Model(tenantSite).Exec(ctx)
	assert.Nil(t, err)

	cfg := common.GetTestConfig()
	e := echo.New()
	handler := NewCreateExpectedMachineHandler(dbSession, sc.NewClientPool(nil), cfg)

	reqBody, err := json.Marshal(model.APIExpectedMachineCreateRequest{
		SiteID:              site.ID.String(),
		BmcMacAddress:       "AA:BB:CC:DD:EE:99",
		DefaultBmcUsername:  cutil.GetPtr("admin"),
		DefaultBmcPassword:  cutil.GetPtr("password"),
		ChassisSerialNumber: "OVERRIDE-DENIED-CHASSIS",
	})
	assert.Nil(t, err)

	req := httptest.NewRequest(http.MethodPost, "/v2/org/"+tenantOrg+"/nico/expected-machine", bytes.NewReader(reqBody))
	req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
	req = req.WithContext(ctx)

	rec := httptest.NewRecorder()
	c := e.NewContext(req, rec)
	c.Set("user", tenantUser)
	c.SetParamNames("orgName")
	c.SetParamValues(tenantOrg)

	err = handler.Handle(c)
	assert.Nil(t, err)
	assert.Equal(t, http.StatusForbidden, rec.Code, "Response: %v", rec.Body.String())
}

// TestTenantWithTargetedInstanceCreationCapability tests that tenants with TargetedInstanceCreation
// capability can create, get, update, and delete Expected Machines
func TestTenantWithTargetedInstanceCreationCapability(t *testing.T) {
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	ctx := context.Background()
	var err error

	// Setup infrastructure provider and site
	ipOrg := "test-ip-org"
	ip := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "test-provider",
		Org:  ipOrg,
	}
	_, err = dbSession.DB.NewInsert().Model(ip).Exec(ctx)
	assert.Nil(t, err)

	site := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "test-site",
		Org:                      ipOrg,
		InfrastructureProviderID: ip.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(site).Exec(ctx)
	assert.Nil(t, err)

	// Setup tenant with TargetedInstanceCreation capability
	tenantOrg := "test-tenant-org"
	tenant := &cdbm.Tenant{
		ID:             uuid.New(),
		Name:           "test-tenant",
		Org:            tenantOrg,
		OrgDisplayName: cutil.GetPtr("Test Tenant"),
	}
	_, err = dbSession.DB.NewInsert().Model(tenant).Exec(ctx)
	assert.Nil(t, err)

	// Create tenant user with TenantAdmin role
	tenantUser := &cdbm.User{
		ID:    uuid.New(),
		Email: cutil.GetPtr("tenant@example.com"),
		OrgData: cdbm.OrgData{
			tenantOrg: cdbm.Org{
				ID:          123,
				Name:        tenantOrg,
				DisplayName: "Test Tenant Org",
				OrgType:     "ENTERPRISE",
				Roles:       []string{authz.TenantAdminRole},
			},
		},
	}
	_, err = dbSession.DB.NewInsert().Model(tenantUser).Exec(ctx)
	assert.Nil(t, err)

	// Create a Ready TenantAccount with TargetedInstanceCreation enabled. The
	// TenantSite below has no explicit override and therefore inherits this
	// account default.
	tenantAccount := &cdbm.TenantAccount{
		ID:                       uuid.New(),
		AccountNumber:            "TA-12345",
		TenantID:                 &tenant.ID,
		TenantOrg:                tenantOrg,
		InfrastructureProviderID: ip.ID,
		Status:                   cdbm.TenantAccountStatusReady,
		Config:                   cdbm.TenantAccountConfig{TargetedInstanceCreation: true},
		CreatedBy:                tenantUser.ID,
	}
	_, err = dbSession.DB.NewInsert().Model(tenantAccount).Exec(ctx)
	assert.Nil(t, err)

	tenantSite := &cdbm.TenantSite{
		ID:        uuid.New(),
		TenantID:  tenant.ID,
		TenantOrg: tenantOrg,
		SiteID:    site.ID,
		CreatedBy: tenantUser.ID,
	}
	_, err = dbSession.DB.NewInsert().Model(tenantSite).Exec(ctx)
	assert.Nil(t, err)

	// Setup tenant without capability
	tenantOrg2 := "test-tenant-org-no-cap"
	tenant2 := &cdbm.Tenant{
		ID:             uuid.New(),
		Name:           "test-tenant-no-cap",
		Org:            tenantOrg2,
		OrgDisplayName: cutil.GetPtr("Test Tenant No Cap"),
	}
	_, err = dbSession.DB.NewInsert().Model(tenant2).Exec(ctx)
	assert.Nil(t, err)

	tenantUser2 := &cdbm.User{
		ID:    uuid.New(),
		Email: cutil.GetPtr("tenant-no-cap@example.com"),
		OrgData: cdbm.OrgData{
			tenantOrg2: cdbm.Org{
				ID:          124,
				Name:        tenantOrg2,
				DisplayName: "Test Tenant Org No Cap",
				OrgType:     "ENTERPRISE",
				Roles:       []string{authz.TenantAdminRole},
			},
		},
	}
	_, err = dbSession.DB.NewInsert().Model(tenantUser2).Exec(ctx)
	assert.Nil(t, err)

	// Create TenantAccount for tenant without capability
	tenantAccount2 := &cdbm.TenantAccount{
		ID:                       uuid.New(),
		AccountNumber:            "TA-67890",
		TenantID:                 &tenant2.ID,
		TenantOrg:                tenantOrg2,
		InfrastructureProviderID: ip.ID,
		Status:                   cdbm.TenantAccountStatusReady,
		CreatedBy:                tenantUser2.ID,
	}
	_, err = dbSession.DB.NewInsert().Model(tenantAccount2).Exec(ctx)
	assert.Nil(t, err)

	// Setup another infrastructure provider without tenant account
	ip2 := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "test-provider-2",
		Org:  "another-ip-org",
	}
	_, err = dbSession.DB.NewInsert().Model(ip2).Exec(ctx)
	assert.Nil(t, err)

	site2 := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "test-site-2",
		Org:                      "another-ip-org",
		InfrastructureProviderID: ip2.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(site2).Exec(ctx)
	assert.Nil(t, err)

	// Setup temporal client mock
	tc := &tmocks.Client{}
	workflowRun := &tmocks.WorkflowRun{}
	workflowRun.On("Get", mock.Anything, mock.Anything).Return(nil)
	workflowRun.On("GetID").Return("test-workflow-id")
	tc.On("ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything).Return(workflowRun, nil)

	// Setup site client pool mock
	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)
	scp.IDClientMap[site.ID.String()] = tc

	// Setup echo
	e := echo.New()

	// Define test cases
	tests := []struct {
		name           string
		method         string
		path           string
		requestBody    interface{}
		setupHandler   func() interface{}
		setupContext   func(c echo.Context)
		expectedStatus int
		validateResp   func(t *testing.T, rec *httptest.ResponseRecorder)
	}{
		{
			name:   "Create Expected Machine as Tenant with TargetedInstanceCreation",
			method: http.MethodPost,
			path:   "/v2/org/" + tenantOrg + "/nico/expected-machine",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:                   site.ID.String(),
				BmcMacAddress:            "AA:BB:CC:DD:EE:01",
				DefaultBmcUsername:       cutil.GetPtr("admin"),
				DefaultBmcPassword:       cutil.GetPtr("password"),
				ChassisSerialNumber:      "TENANT-CHASSIS-001",
				FallbackDPUSerialNumbers: []string{"DPU-TENANT-001"},
				Labels:                   map[string]string{"tenant": "test"},
			},
			setupHandler: func() interface{} {
				return NewCreateExpectedMachineHandler(dbSession, scp, cfg)
			},
			setupContext: func(c echo.Context) {
				c.Set("user", tenantUser)
				c.SetParamNames("orgName")
				c.SetParamValues(tenantOrg)
			},
			expectedStatus: http.StatusCreated,
			validateResp: func(t *testing.T, rec *httptest.ResponseRecorder) {
				var response model.APIExpectedMachine
				err := json.Unmarshal(rec.Body.Bytes(), &response)
				assert.Nil(t, err)
				assert.Equal(t, "AA:BB:CC:DD:EE:01", response.BmcMacAddress)
				assert.Equal(t, "TENANT-CHASSIS-001", response.ChassisSerialNumber)
			},
		},
		{
			name:        "GetAll Expected Machines as Tenant with siteId",
			method:      http.MethodGet,
			path:        "/v2/org/" + tenantOrg + "/nico/expected-machine?siteId=" + site.ID.String(),
			requestBody: nil,
			setupHandler: func() interface{} {
				return NewGetAllExpectedMachineHandler(dbSession, cfg)
			},
			setupContext: func(c echo.Context) {
				c.Set("user", tenantUser)
				c.SetParamNames("orgName")
				c.SetParamValues(tenantOrg)
			},
			expectedStatus: http.StatusOK,
			validateResp: func(t *testing.T, rec *httptest.ResponseRecorder) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(rec.Body.Bytes(), &response)
				assert.Nil(t, err)
				assert.Greater(t, len(response), 0, "Should return at least one Expected Machine")
			},
		},
		{
			name:        "GetAll Expected Machines as Tenant without siteId succeeds",
			method:      http.MethodGet,
			path:        "/v2/org/" + tenantOrg + "/nico/expected-machine",
			requestBody: nil,
			setupHandler: func() interface{} {
				return NewGetAllExpectedMachineHandler(dbSession, cfg)
			},
			setupContext: func(c echo.Context) {
				c.Set("user", tenantUser)
				c.SetParamNames("orgName")
				c.SetParamValues(tenantOrg)
			},
			expectedStatus: http.StatusOK,
			validateResp: func(t *testing.T, rec *httptest.ResponseRecorder) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(rec.Body.Bytes(), &response)
				assert.Nil(t, err)
				assert.Greater(t, len(response), 0, "Should return expected machines from TenantSite-associated sites")
			},
		},
		{
			name:   "Tenant without TargetedInstanceCreation capability should fail",
			method: http.MethodPost,
			path:   "/v2/org/" + tenantOrg2 + "/nico/expected-machine",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              site.ID.String(),
				BmcMacAddress:       "AA:BB:CC:DD:EE:05",
				DefaultBmcUsername:  cutil.GetPtr("admin"),
				DefaultBmcPassword:  cutil.GetPtr("password"),
				ChassisSerialNumber: "NO-CAP-CHASSIS",
			},
			setupHandler: func() interface{} {
				return NewCreateExpectedMachineHandler(dbSession, scp, cfg)
			},
			setupContext: func(c echo.Context) {
				c.Set("user", tenantUser2)
				c.SetParamNames("orgName")
				c.SetParamValues(tenantOrg2)
			},
			expectedStatus: http.StatusForbidden,
			validateResp:   nil,
		},
		{
			name:   "Tenant without TenantAccount should fail",
			method: http.MethodPost,
			path:   "/v2/org/" + tenantOrg + "/nico/expected-machine",
			requestBody: model.APIExpectedMachineCreateRequest{
				SiteID:              site2.ID.String(), // Site with different provider
				BmcMacAddress:       "AA:BB:CC:DD:EE:06",
				DefaultBmcUsername:  cutil.GetPtr("admin"),
				DefaultBmcPassword:  cutil.GetPtr("password"),
				ChassisSerialNumber: "NO-ACCOUNT-CHASSIS",
			},
			setupHandler: func() interface{} {
				return NewCreateExpectedMachineHandler(dbSession, scp, cfg)
			},
			setupContext: func(c echo.Context) {
				c.Set("user", tenantUser)
				c.SetParamNames("orgName")
				c.SetParamValues(tenantOrg)
			},
			expectedStatus: http.StatusForbidden,
			validateResp:   nil,
		},
	}

	// Run test cases
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			// Create request
			var reqBody []byte
			if tt.requestBody != nil {
				reqBody, _ = json.Marshal(tt.requestBody)
			}

			req := httptest.NewRequest(tt.method, tt.path, bytes.NewReader(reqBody))
			if tt.requestBody != nil {
				req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			}
			req = req.WithContext(ctx)

			rec := httptest.NewRecorder()
			c := e.NewContext(req, rec)

			// Setup context
			tt.setupContext(c)

			// Setup handler and execute
			handler := tt.setupHandler()
			var err error
			switch h := handler.(type) {
			case CreateExpectedMachineHandler:
				err = h.Handle(c)
			case GetAllExpectedMachineHandler:
				err = h.Handle(c)
			case GetExpectedMachineHandler:
				err = h.Handle(c)
			case UpdateExpectedMachineHandler:
				err = h.Handle(c)
			case DeleteExpectedMachineHandler:
				err = h.Handle(c)
			}

			// Assert basic response
			assert.Nil(t, err)
			assert.Equal(t, tt.expectedStatus, rec.Code, "Response: %v", rec.Body.String())

			// Run custom validation if provided
			if tt.validateResp != nil && rec.Code == tt.expectedStatus {
				tt.validateResp(t, rec)
			}
		})
	}
}

// TestCreateExpectedMachinesHandler_Handle tests the batch create handler
func TestCreateExpectedMachinesHandler_Handle(t *testing.T) {
	t.Run("default-off legacy batch creation", testExpectedMachineLegacyBatch)
	t.Run("enabled durable batch recovery", testExpectedMachineBatchRecovery)
	t.Run("admission failure does not dispatch", testExpectedMachineBatchAdmissionFailure)

	t.Run("pending batch identity conflict", func(t *testing.T) { testExpectedMachinePendingOverlap(t, "batch create") })
	mutationTests := []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "complete mutation conflict", run: func(t *testing.T) {
			testExpectedMachineMutationRejectsInventoryLock(t, expectedMachineMutationLockCase{mutation: "batch create"})
		}},
		{name: "SKU recreated on another Site before attachment", run: func(t *testing.T) {
			testExpectedMachineRejectsRecreatedSKU(t, "batch create")
		}},
		{name: "shared inventory lock rejects batch serial admission", run: func(t *testing.T) {
			testExpectedMachineMutationRejectsInventoryLock(t, expectedMachineMutationLockCase{mutation: "batch create", shared: true})
		}},
		{name: "workflow context bounds start and result wait", run: testExpectedMachineBatchCreateWorkflowDeadline},
		{name: "stored serial differing only in case remains accepted", run: func(t *testing.T) {
			testExpectedMachineBatchCreateStoredIdentity(t, expectedMachineStoredIdentityCase{
				bmcMacAddress: "00:11:22:33:44:11", chassisSerialNumber: "ORIGINAL", status: http.StatusCreated,
			})
		}},
		{name: "stored MAC duplicate is rejected", run: func(t *testing.T) {
			testExpectedMachineBatchCreateStoredIdentity(t, expectedMachineStoredIdentityCase{
				bmcMacAddress: "00:11:22:33:44:10", chassisSerialNumber: "new-serial", status: http.StatusBadRequest,
			})
		}},
		{name: "serial admission sees batch committed before transaction", run: func(t *testing.T) {
			testExpectedMachineBatchSerialAdmission(t, expectedMachineSerialAdmissionCase{mutation: "batch create"})
		}},
		{name: "serial admission refreshes snapshot after lock retry", run: func(t *testing.T) {
			testExpectedMachineBatchSerialAdmission(t, expectedMachineSerialAdmissionCase{mutation: "batch create", commitAfterLockFailure: true})
		}},
	}
	for _, test := range mutationTests {
		t.Run(test.name, test.run)
	}

	// Setup
	e := echo.New()

	// Initialize test database
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	cfg := expectedMachineBatchRecoveryConfig(t)

	// Prepare client pool for workflow calls
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	// Create test data first to get the site ID
	org := "test-org"
	infraProv, site := testExpectedMachineSetupTestData(t, dbSession, org)
	ctx := context.Background()
	site2 := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "test-site-2",
		Org:                      org,
		InfrastructureProviderID: infraProv.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err := dbSession.DB.NewInsert().Model(site2).Exec(ctx)
	require.NoError(t, err)
	otherSiteSKU := &cdbm.SKU{ID: "test-sku-other-site", SiteID: site2.ID}
	_, err = dbSession.DB.NewInsert().Model(otherSiteSKU).Exec(ctx)
	require.NoError(t, err)

	// Add mock temporal client for the site
	mockTemporalClient := &tmocks.Client{}
	mockWorkflowRun := &tmocks.WorkflowRun{}
	mockWorkflowRun.On("GetRunID").Return("batch-create-run")

	// Track workflow request to generate corresponding results
	var capturedRequest interface{}
	var workflowFailures map[int]string

	// Capture the workflow request when ExecuteWorkflow is called
	mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateExpectedMachines", mock.Anything).
		Run(func(args mock.Arguments) {
			// Capture the request argument (index 3)
			capturedRequest = args.Get(3)
		}).
		Return(mockWorkflowRun, nil)

	// Mock the exact run result based on the captured request
	mockWorkflowRun.Mock.On("GetWithOptions", mock.Anything, mock.Anything, tclient.WorkflowRunGetOptions{DisableFollowingRuns: true}).
		Run(func(args mock.Arguments) {
			// Cast result to BatchExpectedMachineOperationResponse and populate
			if resultPtr, ok := args.Get(1).(*corev1.BatchExpectedMachineOperationResponse); ok {
				// Extract machines from the captured request
				if req, ok := capturedRequest.(*corev1.BatchExpectedMachineOperationRequest); ok {
					if req.ExpectedMachines != nil && req.ExpectedMachines.ExpectedMachines != nil {
						// Create results for each machine (all successful for tests)
						results := make([]*corev1.ExpectedMachineOperationResult, 0, len(req.ExpectedMachines.ExpectedMachines))
						for idx, machine := range req.ExpectedMachines.ExpectedMachines {
							if machine != nil && machine.Id != nil {
								success := true
								var errMsg *string
								if workflowFailures != nil {
									if msg, ok := workflowFailures[idx]; ok {
										success = false
										errMsg = &msg
									}
								}
								result := &corev1.ExpectedMachineOperationResult{
									Id:      machine.Id,
									Success: success,
								}
								if errMsg != nil {
									result.ErrorMessage = errMsg
								}
								results = append(results, result)
							}
						}
						resultPtr.Results = results
					}
				}
			}
		}).
		Return(nil)

	scp.IDClientMap[site.ID.String()] = mockTemporalClient

	handler := NewCreateExpectedMachinesHandler(dbSession, scp, cfg)

	// Helper function to create mock user
	createMockUser := func(org string) *cdbm.User {
		return &cdbm.User{
			StarfleetID: cutil.GetPtr("test-user"),
			OrgData: cdbm.OrgData{
				org: cdbm.Org{
					ID:          123,
					Name:        org,
					DisplayName: org,
					OrgType:     "ENTERPRISE",
					Roles:       []string{authz.ProviderAdminRole},
				},
			},
		}
	}

	// Test cases
	tests := []struct {
		name           string
		requestBody    []model.APIExpectedMachineCreateRequest
		setupContext   func(c echo.Context)
		expectedStatus int
		rejectsSKU     bool
		validateResp   func(t *testing.T, body []byte)
		workflowErrors map[int]string
	}{
		{
			name: "multiple primary interfaces rejected before Core call",
			requestBody: []model.APIExpectedMachineCreateRequest{{
				SiteID: site.ID.String(), BmcMacAddress: "00:11:22:33:44:09", ChassisSerialNumber: "INVALID-PRIMARY",
				Interfaces: model.APIExpectedMachineInterfaces{
					{MacAddress: cutil.GetPtr("02:00:00:00:00:01"), Primary: cutil.GetPtr(true)},
					{MacAddress: cutil.GetPtr("02:00:00:00:00:02"), Primary: cutil.GetPtr(true)},
				},
			}},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
			validateResp: func(t *testing.T, body []byte) {
				assert.Contains(t, string(body), "at most one interface may set primary")
				assert.Nil(t, capturedRequest, "invalid requests must not reach Core")
			},
		},
		{
			name: "zero MAC declarations persist within and across machines",
			requestBody: []model.APIExpectedMachineCreateRequest{{
				SiteID: site.ID.String(), BmcMacAddress: "00:11:22:33:44:09", ChassisSerialNumber: "ZERO-MAC-A",
				Interfaces: model.APIExpectedMachineInterfaces{
					{MacAddress: cutil.GetPtr("00:00:00:00:00:00"), NicType: cutil.GetPtr("CX9"), FixedIP: cutil.GetPtr("192.0.2.9")},
					{MacAddress: cutil.GetPtr("00:00:00:00:00:00"), NicType: cutil.GetPtr("CX9"), FixedIP: cutil.GetPtr("192.0.2.10")},
				},
			}, {
				SiteID: site.ID.String(), BmcMacAddress: "00:11:22:33:44:0A", ChassisSerialNumber: "ZERO-MAC-B",
				Interfaces: model.APIExpectedMachineInterfaces{
					{MacAddress: cutil.GetPtr("00:00:00:00:00:00"), NicType: cutil.GetPtr("CX9"), FixedIP: cutil.GetPtr("192.0.2.11")},
				},
			}},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusCreated,
			validateResp: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				require.Len(t, response, 2)
				batchRequest, ok := capturedRequest.(*corev1.BatchExpectedMachineOperationRequest)
				require.True(t, ok)
				require.Len(t, batchRequest.ExpectedMachines.ExpectedMachines, 2)
				for machineIndex, ips := range [][]string{{"192.0.2.9", "192.0.2.10"}, {"192.0.2.11"}} {
					stored, err := cdbm.NewExpectedMachineDAO(dbSession).Get(context.Background(), nil, response[machineIndex].ID, nil, false)
					require.NoError(t, err)
					nics := batchRequest.ExpectedMachines.ExpectedMachines[machineIndex].HostNics
					require.Len(t, nics, len(ips))
					require.Len(t, response[machineIndex].Interfaces, len(ips))
					require.Len(t, stored.Interfaces, len(ips))
					for index, ip := range ips {
						assert.Equal(t, "00:00:00:00:00:00", nics[index].GetMacAddress())
						assert.Equal(t, "CX9", nics[index].GetNicType())
						assert.Equal(t, ip, nics[index].GetFixedIp())
						assert.Equal(t, cutil.GetPtr("00:00:00:00:00:00"), stored.Interfaces[index].MacAddress)
						assert.Equal(t, cutil.GetPtr(ip), stored.Interfaces[index].FixedIP)
						assert.Equal(t, model.NewAPIExpectedMachineInterface(stored.Interfaces[index]), response[machineIndex].Interfaces[index])
					}
				}
			},
		},
		{
			name: "successful batch creation",
			requestBody: []model.APIExpectedMachineCreateRequest{
				{
					SiteID:                   site.ID.String(),
					BmcMacAddress:            "00:11:22:33:44:01",
					DefaultBmcUsername:       cutil.GetPtr("admin"),
					DefaultBmcPassword:       cutil.GetPtr("password"),
					ChassisSerialNumber:      "BATCH-CHASSIS-001",
					FallbackDPUSerialNumbers: []string{"DPU001"},
					Interfaces: []model.APIExpectedMachineInterface{{
						MacAddress: cutil.GetPtr("02-aa-bb-cc-dd-ee"),
						NicType:    cutil.GetPtr("CX9"),
						FixedIP:    cutil.GetPtr("192.0.2.9"),
					}},
					Labels:               map[string]string{"env": "test"},
					RetainBmcCredentials: cutil.GetPtr(true),
					DpuPolicy:            cutil.GetPtr(cdbm.ExpectedMachineDpuPolicyIgnore),
				},
				{
					SiteID:              site.ID.String(),
					BmcMacAddress:       "00:11:22:33:44:02",
					DefaultBmcUsername:  cutil.GetPtr("admin"),
					DefaultBmcPassword:  cutil.GetPtr("password"),
					ChassisSerialNumber: "BATCH-CHASSIS-002",
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusCreated,
			validateResp: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				require.Len(t, response, 2)
				assert.Equal(t, "BATCH-CHASSIS-001", response[0].ChassisSerialNumber)
				assert.Equal(t, "BATCH-CHASSIS-002", response[1].ChassisSerialNumber)
				var fields []map[string]json.RawMessage
				require.NoError(t, json.Unmarshal(body, &fields))
				assert.JSONEq(t, `{"env":"test"}`, string(fields[0]["labels"]))
				assert.JSONEq(t, `{}`, string(fields[1]["labels"]))
				assert.JSONEq(t, `[]`, string(fields[1]["fallbackDPUSerialNumbers"]))
				assert.JSONEq(t, `[]`, string(fields[1]["interfaces"]))
				batchRequest := capturedRequest.(*corev1.BatchExpectedMachineOperationRequest)
				require.Len(t, batchRequest.ExpectedMachines.ExpectedMachines[0].HostNics, 1)
				assert.Equal(t, "02:AA:BB:CC:DD:EE", batchRequest.ExpectedMachines.ExpectedMachines[0].HostNics[0].GetMacAddress())
				require.Len(t, response[0].Interfaces, 1)
				assert.Equal(t, cutil.GetPtr("02:AA:BB:CC:DD:EE"), response[0].Interfaces[0].MacAddress)
				assert.Equal(t, "CX9", batchRequest.ExpectedMachines.ExpectedMachines[0].HostNics[0].GetNicType())
				assert.Equal(t, "true", string(fields[0]["retainBmcCredentials"]))
				assert.Equal(t, "false", string(fields[1]["retainBmcCredentials"]))
				assert.Equal(t, cutil.GetPtr(true), batchRequest.ExpectedMachines.ExpectedMachines[0].BmcRetainCredentials)
				assert.Equal(t, cutil.GetPtr(false), batchRequest.ExpectedMachines.ExpectedMachines[1].BmcRetainCredentials)
				for i, want := range []cdbm.ExpectedMachineDpuPolicy{cdbm.ExpectedMachineDpuPolicyIgnore, cdbm.ExpectedMachineDpuPolicyInherit} {
					assert.Equal(t, string(want), response[i].DpuPolicy)
					assert.Equal(t, cutil.GetPtr(want.ToProto()), batchRequest.ExpectedMachines.ExpectedMachines[i].DpuMode)
					stored, err := cdbm.NewExpectedMachineDAO(dbSession).Get(context.Background(), nil, response[i].ID, nil, false)
					require.NoError(t, err)
					assert.Equal(t, cutil.GetPtr(want), stored.DpuPolicy)
				}
				assert.Contains(t, fields[0], "id")
				assert.NotContains(t, fields[0], "Labels")
			},
		},
		{
			name: "batch creation with SKU",
			requestBody: []model.APIExpectedMachineCreateRequest{
				{
					SiteID:                   site.ID.String(),
					BmcMacAddress:            "00:11:22:33:44:03",
					DefaultBmcUsername:       cutil.GetPtr("admin"),
					DefaultBmcPassword:       cutil.GetPtr("password"),
					ChassisSerialNumber:      "BATCH-CHASSIS-003",
					FallbackDPUSerialNumbers: []string{"DPU003"},
					SkuID:                    cutil.GetPtr("test-sku-uuid-1"),
					Labels:                   map[string]string{"env": "test"},
				},
				{
					SiteID:                   site.ID.String(),
					BmcMacAddress:            "00:11:22:33:44:04",
					DefaultBmcUsername:       cutil.GetPtr("admin"),
					DefaultBmcPassword:       cutil.GetPtr("password"),
					ChassisSerialNumber:      "BATCH-CHASSIS-004",
					FallbackDPUSerialNumbers: []string{"DPU004"},
					SkuID:                    cutil.GetPtr("test-sku-uuid-2"),
					Labels:                   map[string]string{"env": "test"},
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusCreated,
			validateResp: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				assert.Equal(t, 2, len(response))
			},
		},
		{
			name: "batch creation with only the later SKU",
			requestBody: []model.APIExpectedMachineCreateRequest{
				{
					SiteID:              site.ID.String(),
					BmcMacAddress:       "00:11:22:33:44:07",
					ChassisSerialNumber: "BATCH-CHASSIS-LATER-SKU",
					SkuID:               cutil.GetPtr("test-sku-uuid-2"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusCreated,
			validateResp: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				require.Len(t, response, 1)
				assert.Equal(t, cutil.GetPtr("test-sku-uuid-2"), response[0].SkuID)
				stored, err := cdbm.NewExpectedMachineDAO(dbSession).Get(context.Background(), nil, response[0].ID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, cutil.GetPtr("test-sku-uuid-2"), stored.SkuID)
				batchRequest, ok := capturedRequest.(*corev1.BatchExpectedMachineOperationRequest)
				require.True(t, ok)
				require.Len(t, batchRequest.ExpectedMachines.ExpectedMachines, 1)
				assert.Equal(t, "test-sku-uuid-2", batchRequest.ExpectedMachines.ExpectedMachines[0].GetSkuId())
			},
		},
		{
			name:        "empty batch should fail",
			requestBody: []model.APIExpectedMachineCreateRequest{},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name: "duplicate MAC in batch should fail",
			requestBody: []model.APIExpectedMachineCreateRequest{
				{
					SiteID:              site.ID.String(),
					BmcMacAddress:       "00:11:22:33:44:05",
					ChassisSerialNumber: "BATCH-CHASSIS-005",
				},
				{
					SiteID:              site.ID.String(),
					BmcMacAddress:       "00:11:22:33:44:05", // Duplicate
					ChassisSerialNumber: "BATCH-CHASSIS-006",
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name: "invalid SKU ID should fail",
			requestBody: []model.APIExpectedMachineCreateRequest{
				{
					SiteID:              site.ID.String(),
					BmcMacAddress:       "00:11:22:33:44:06",
					ChassisSerialNumber: "BATCH-CHASSIS-007",
					SkuID:               cutil.GetPtr("invalid-sku-id"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
			rejectsSKU:     true,
		},
		{
			name: "SKU from another site should fail",
			requestBody: []model.APIExpectedMachineCreateRequest{
				{
					SiteID:              site.ID.String(),
					BmcMacAddress:       "00:11:22:33:44:08",
					ChassisSerialNumber: "BATCH-CHASSIS-OTHER-SITE-SKU",
					SkuID:               cutil.GetPtr(otherSiteSKU.ID),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
			rejectsSKU:     true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			workflowFailures = tt.workflowErrors
			workflowCallsBefore := len(mockTemporalClient.Calls)
			// Create request
			reqBody, _ := json.Marshal(tt.requestBody)
			req := httptest.NewRequest(http.MethodPost, "/v2/org/test-org/nico/expected-machine/batch", bytes.NewReader(reqBody))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			req = req.WithContext(context.Background())

			rec := httptest.NewRecorder()
			c := e.NewContext(req, rec)

			// Setup context
			tt.setupContext(c)

			// Execute
			err := handler.Handle(c)

			// Assert
			assert.Nil(t, err)
			assert.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedStatus != rec.Code {
				t.Errorf("Response: %v", rec.Body.String())
			}

			if tt.rejectsSKU {
				var response struct {
					Data map[string]map[string]string `json:"data"`
				}
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, "the SkuID specified for Expected Machine does not exist in DB: "+*tt.requestBody[0].SkuID, response.Data["0"]["skuID"])
				assert.Len(t, mockTemporalClient.Calls, workflowCallsBefore)
				machines, _, readErr := cdbm.NewExpectedMachineDAO(dbSession).GetAll(ctx, nil, cdbm.ExpectedMachineFilterInput{
					SiteIDs:         []uuid.UUID{site.ID},
					BmcMacAddresses: []string{tt.requestBody[0].BmcMacAddress},
				}, paginator.PageInput{}, nil)
				require.NoError(t, readErr)
				assert.Empty(t, machines, "rejected SKU must not create a cloud row")
			}

			// Validate response if provided
			if tt.validateResp != nil && rec.Code == tt.expectedStatus {
				tt.validateResp(t, rec.Body.Bytes())
			}
		})
	}
}

// testCreateExpectedMachineBmcCredentialsForwardedToWorkflow is a regression test for a
// bug where the OpenAPI spec documented "bmcUsername" / "bmcPassword" as the request field names
// while the Go struct (APIExpectedMachineCreateRequest) used JSON tags "defaultBmcUsername" /
// "defaultBmcPassword". Clients following the spec sent keys that the JSON decoder could not bind,
// leaving DefaultBmcUsername / DefaultBmcPassword nil and silently dropping credentials before
// they reached the workflow. The spec has been corrected to use "defaultBmcUsername" /
// "defaultBmcPassword" to match the Go struct tags.
func testCreateExpectedMachineBmcCredentialsForwardedToWorkflow(t *testing.T) {
	e := echo.New()
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site := testExpectedMachineSetupTestData(t, dbSession, org)

	// Capture the proto struct forwarded to the Temporal workflow.
	var capturedRequest *corev1.ExpectedMachine
	mockTemporalClient := &tmocks.Client{}
	mockWorkflowRun := &tmocks.WorkflowRun{}
	mockWorkflowRun.On("GetID").Return("test-workflow-id")
	mockWorkflowRun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)
	mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateExpectedMachine", mock.Anything).
		Run(func(args mock.Arguments) {
			if req, ok := args.Get(3).(*corev1.ExpectedMachine); ok {
				capturedRequest = req
			}
		}).
		Return(mockWorkflowRun, nil)
	scp.IDClientMap[site.ID.String()] = mockTemporalClient

	handler := NewCreateExpectedMachineHandler(dbSession, scp, cfg)

	// Build the request body as a raw JSON map using the field names defined in the
	// OpenAPI spec ("defaultBmcUsername" / "defaultBmcPassword"), exactly as a curl
	// client sends them.
	rawBody := map[string]interface{}{
		"siteId":              site.ID.String(),
		"bmcMacAddress":       "00:AA:BB:CC:DD:EE",
		"defaultBmcUsername":  "root",
		"defaultBmcPassword":  "secret123",
		"chassisSerialNumber": "CRED-TEST-CHASSIS-001",
	}
	reqBody, err := json.Marshal(rawBody)
	assert.Nil(t, err)

	req := httptest.NewRequest(http.MethodPost, "/v2/org/"+org+"/nico/expected-machine", bytes.NewReader(reqBody))
	req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
	req = req.WithContext(context.Background())

	rec := httptest.NewRecorder()
	c := e.NewContext(req, rec)
	c.Set("user", &cdbm.User{
		StarfleetID: cutil.GetPtr("test-user"),
		OrgData: cdbm.OrgData{
			org: cdbm.Org{
				ID:          123,
				Name:        org,
				DisplayName: org,
				OrgType:     "ENTERPRISE",
				Roles:       []string{"FORGE_PROVIDER_ADMIN"},
			},
		},
	})
	c.SetParamNames("orgName")
	c.SetParamValues(org)

	err = handler.Handle(c)
	assert.Nil(t, err)
	assert.Equal(t, http.StatusCreated, rec.Code, "Response: %s", rec.Body.String())

	// The core regression assertion: verify that the BMC credentials supplied in the
	// request were actually forwarded to the workflow. Before the fix, both fields
	// would be empty strings because the JSON decoder could not match "bmcUsername" /
	// "bmcPassword" to the struct fields whose tags read "defaultBmcUsername" /
	// "defaultBmcPassword".
	if assert.NotNil(t, capturedRequest, "workflow should have received a request") {
		assert.Equal(t, "root", capturedRequest.BmcUsername,
			"BmcUsername must be forwarded to the workflow (JSON tag mismatch bug?)")
		assert.Equal(t, "secret123", capturedRequest.BmcPassword,
			"BmcPassword must be forwarded to the workflow (JSON tag mismatch bug?)")
	}
}

func testCreateExpectedMachineDpfEnabledForwardedToWorkflow(t *testing.T) {
	e := echo.New()
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site := testExpectedMachineSetupTestData(t, dbSession, org)

	var capturedRequest *corev1.ExpectedMachine
	mockTemporalClient := &tmocks.Client{}
	mockWorkflowRun := &tmocks.WorkflowRun{}
	mockWorkflowRun.On("GetID").Return("test-workflow-id")
	mockWorkflowRun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)
	mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateExpectedMachine", mock.Anything).
		Run(func(args mock.Arguments) {
			if req, ok := args.Get(3).(*corev1.ExpectedMachine); ok {
				capturedRequest = req
			}
		}).
		Return(mockWorkflowRun, nil)
	scp.IDClientMap[site.ID.String()] = mockTemporalClient

	handler := NewCreateExpectedMachineHandler(dbSession, scp, cfg)

	rawBody := map[string]interface{}{
		"siteId":              site.ID.String(),
		"bmcMacAddress":       "00:AA:BB:CC:DD:EF",
		"chassisSerialNumber": "DPF-TEST-CHASSIS-001",
		"isDpfEnabled":        false,
		"interfaces": []map[string]interface{}{{
			"macAddress": "02-aa-bb-cc-dd-ee",
			"nicType":    "CX9",
			"fixedIp":    "192.0.2.9",
		}},
	}
	reqBody, err := json.Marshal(rawBody)
	assert.Nil(t, err)

	req := httptest.NewRequest(http.MethodPost, "/v2/org/"+org+"/nico/expected-machine", bytes.NewReader(reqBody))
	req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
	req = req.WithContext(context.Background())

	rec := httptest.NewRecorder()
	c := e.NewContext(req, rec)
	c.Set("user", &cdbm.User{
		StarfleetID: cutil.GetPtr("test-user"),
		OrgData: cdbm.OrgData{
			org: cdbm.Org{
				ID:          123,
				Name:        org,
				DisplayName: org,
				OrgType:     "ENTERPRISE",
				Roles:       []string{"FORGE_PROVIDER_ADMIN"},
			},
		},
	})
	c.SetParamNames("orgName")
	c.SetParamValues(org)

	err = handler.Handle(c)
	assert.Nil(t, err)
	assert.Equal(t, http.StatusCreated, rec.Code, "Response: %s", rec.Body.String())

	if assert.NotNil(t, capturedRequest, "workflow should have received a request") {
		if assert.NotNil(t, capturedRequest.IsDpfEnabled) {
			assert.False(t, *capturedRequest.IsDpfEnabled)
		}
		assert.False(t, capturedRequest.DpfEnabled)
		require.Len(t, capturedRequest.HostNics, 1)
		assert.Equal(t, "02:AA:BB:CC:DD:EE", capturedRequest.HostNics[0].GetMacAddress())
		assert.Equal(t, "CX9", capturedRequest.HostNics[0].GetNicType())
		assert.Equal(t, "192.0.2.9", capturedRequest.HostNics[0].GetFixedIp())
	}

	var apiResponse model.APIExpectedMachine
	err = json.Unmarshal(rec.Body.Bytes(), &apiResponse)
	assert.Nil(t, err)
	assert.False(t, apiResponse.IsDpfEnabled)
	require.Len(t, apiResponse.Interfaces, 1)
	assert.Equal(t, cutil.GetPtr("02:AA:BB:CC:DD:EE"), apiResponse.Interfaces[0].MacAddress)
	stored, err := cdbm.NewExpectedMachineDAO(dbSession).Get(context.Background(), nil, apiResponse.ID, nil, false)
	require.NoError(t, err)
	require.Len(t, stored.Interfaces, 1)
	assert.Equal(t, cutil.GetPtr("02:AA:BB:CC:DD:EE"), stored.Interfaces[0].MacAddress)
}

// Each REST credential field must reach the encrypted Core PATCH request;
// a null partner must leave its update-mask path unselected.
func testUpdateExpectedMachineBmcCredentials(t *testing.T) {
	e := echo.New()
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	org := "test-org"
	_, site := testExpectedMachineSetupTestData(t, dbSession, org)

	// Create an existing expected machine to update.
	ctx := context.Background()
	emDAO := cdbm.NewExpectedMachineDAO(dbSession)
	testEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:   uuid.New(),
		SiteID:              site.ID,
		BmcMacAddress:       "00:11:22:33:AA:BB",
		ChassisSerialNumber: "CRED-UPDATE-CHASSIS-001",
	})
	assert.Nil(t, err)
	assert.NotNil(t, testEM)

	// Capture the proto struct forwarded to the Temporal workflow.
	var capturedPatch *corev1.PatchExpectedMachineRequest
	var capturedProxy grpcproxy.Request
	mockTemporalClient := &tmocks.Client{}
	mockWorkflowRun := &tmocks.WorkflowRun{}
	mockWorkflowRun.On("GetID").Return("test-workflow-id")
	mockWorkflowRun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)
	mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
		Run(func(args mock.Arguments) {
			capturedPatch = &corev1.PatchExpectedMachineRequest{}
			testDecodeExpectedComponentPatch(t, args.Get(3), site.ID.String(), capturedPatch)
			capturedProxy = args.Get(3).(grpcproxy.Request)
			assert.Equal(t, corev1.Forge_PatchExpectedMachine_FullMethodName, capturedProxy.FullMethod)
		}).
		Return(mockWorkflowRun, nil)
	scp.IDClientMap[site.ID.String()] = mockTemporalClient

	handler := NewUpdateExpectedMachineHandler(dbSession, scp, cfg)

	tests := []struct {
		name             string
		requestBody      map[string]any
		expectedUsername string
		expectedPassword string
		expectedPath     string
	}{
		{
			name:             "password without username",
			requestBody:      map[string]any{"defaultBmcUsername": nil, "defaultBmcPassword": "newpassword456"},
			expectedPassword: "newpassword456",
			expectedPath:     "bmc_password",
		},
		{
			name:             "username without password",
			requestBody:      map[string]any{"defaultBmcUsername": "newadmin456", "defaultBmcPassword": nil},
			expectedUsername: "newadmin456",
			expectedPath:     "bmc_username",
		},
		{
			name: "interfaces replace",
			requestBody: map[string]any{"interfaces": []map[string]any{{
				"macAddress": "02-aa-bb-cc-dd-ee",
				"nicType":    "CX9",
				"fixedIp":    "192.0.2.9",
			}}},
			expectedPath: "host_nics",
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			capturedPatch = nil
			reqBody, err := json.Marshal(tt.requestBody)
			require.NoError(t, err)
			url := "/v2/org/" + org + "/nico/expected-machine/" + testEM.ID.String()
			req := httptest.NewRequest(http.MethodPatch, url, bytes.NewReader(reqBody))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			req = req.WithContext(context.Background())

			rec := httptest.NewRecorder()
			c := e.NewContext(req, rec)
			c.Set("user", &cdbm.User{
				StarfleetID: cutil.GetPtr("test-user"),
				OrgData: cdbm.OrgData{
					org: cdbm.Org{
						ID:          123,
						Name:        org,
						DisplayName: org,
						OrgType:     "ENTERPRISE",
						Roles:       []string{"FORGE_PROVIDER_ADMIN"},
					},
				},
			})
			c.SetParamNames("orgName", "id")
			c.SetParamValues(org, testEM.ID.String())

			require.NoError(t, handler.Handle(c))
			assert.Equal(t, http.StatusOK, rec.Code, "Response: %s", rec.Body.String())
			require.NotNil(t, capturedPatch, "workflow should have received a request")
			assert.Equal(t, []string{tt.expectedPath}, capturedPatch.UpdateMask.Paths)
			assert.False(t, capturedPatch.ExpectedMachine.ReplaceDpuLoopbacks)
			assert.Equal(t, tt.expectedUsername, capturedPatch.ExpectedMachine.BmcUsername)
			assert.Equal(t, tt.expectedPassword, capturedPatch.ExpectedMachine.BmcPassword)
			if tt.expectedPath == "host_nics" {
				require.Len(t, capturedPatch.ExpectedMachine.HostNics, 1)
				assert.Equal(t, "02:AA:BB:CC:DD:EE", capturedPatch.ExpectedMachine.HostNics[0].GetMacAddress())
				assert.Equal(t, "CX9", capturedPatch.ExpectedMachine.HostNics[0].GetNicType())
				assert.Equal(t, "192.0.2.9", capturedPatch.ExpectedMachine.HostNics[0].GetFixedIp())
			}
			for _, credential := range []string{tt.expectedUsername, tt.expectedPassword} {
				if credential != "" {
					testExpectedComponentPatchSecrets(t, capturedProxy, credential)
					assert.NotContains(t, rec.Body.String(), credential)
				}
			}
		})
	}
}

func testUpdateExpectedMachineLoopbacks(t *testing.T) {
	dbSession := testExpectedMachineInitDB(t)
	t.Cleanup(func() { dbSession.Close() })
	ctx := context.Background()
	const org = "test-org"
	_, site := testExpectedMachineSetupTestData(t, dbSession, org)
	user := &cdbm.User{OrgData: cdbm.OrgData{org: cdbm.Org{Name: org, Roles: []string{authz.ProviderAdminRole}}}}
	dao := cdbm.NewExpectedMachineDAO(dbSession)
	physical := cdbm.ExpectedMachineInterface{
		MacAddress: cutil.GetPtr("02:00:00:00:00:20"), Role: cutil.GetPtr(cdbm.ExpectedInterfaceRoleDpuOs),
		IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationPreserved),
	}
	loopback := cdbm.ExpectedMachineInterface{
		MacAddress: physical.MacAddress, Role: cutil.GetPtr(cdbm.ExpectedInterfaceRoleDpuLoopback),
		FixedIP: cutil.GetPtr("198.51.100.20"), IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationFixed),
	}
	existing, err := dao.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID: uuid.New(), SiteID: site.ID, BmcMacAddress: "00:11:22:33:44:20", ChassisSerialNumber: "LOOPBACK-PATCH",
	})
	require.NoError(t, err)
	client := &tmocks.Client{}
	run := &tmocks.WorkflowRun{}
	var captured corev1.PatchExpectedMachineRequest
	client.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
		Run(func(args mock.Arguments) {
			captured = corev1.PatchExpectedMachineRequest{}
			testDecodeExpectedComponentPatch(t, args.Get(3), site.ID.String(), &captured)
		}).Return(run, nil)
	run.On("Get", mock.Anything, mock.Anything).Return(nil)
	pool := sc.NewClientPool(nil)
	pool.IDClientMap[site.ID.String()] = client
	handler := NewUpdateExpectedMachineHandler(dbSession, pool, common.GetTestConfig())
	physicalJSON := `{"macAddress":"02:00:00:00:00:20","role":"DpuOs"}`
	tests := []struct {
		name               string
		body               string
		wantPhysical       bool
		wantLoopback       string
		wantWireCount      int
		wantReplace        bool
		editAfterPreflight bool
	}{
		{
			name:         "physical update preserves reservation edited after preflight",
			body:         `{"interfaces":[` + physicalJSON + `]}`,
			wantPhysical: true, wantLoopback: "198.51.100.30", wantWireCount: 1, editAfterPreflight: true,
		},
		{
			name: "empty physical list preserves reservation",
			body: `{"interfaces":[]}`, wantLoopback: "198.51.100.20",
		},
		{
			name:         "explicit clear retains submitted physical declaration",
			body:         `{"interfaces":[` + physicalJSON + `],"replaceDpuLoopbacks":true}`,
			wantPhysical: true, wantWireCount: 1, wantReplace: true,
		},
		{
			name:         "supplied loopback replaces prior declaration without flag",
			body:         `{"interfaces":[{"macAddress":"02:00:00:00:00:20","role":"DpuLoopback","fixedIp":"2001:db8::20","ipAllocation":"Fixed"}]}`,
			wantLoopback: "2001:db8::20", wantWireCount: 1,
		},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			_, err := dao.Update(ctx, nil, cdbm.ExpectedMachineUpdateInput{
				ExpectedMachineID: existing.ID, Interfaces: []cdbm.ExpectedMachineInterface{loopback, physical},
			})
			require.NoError(t, err)
			if test.editAfterPreflight {
				hook := &expectedMachineQueryHook{
					queryPrefix: `SELECT "em".`, armed: true,
					afterQuery: func(_ *bun.QueryEvent) {
						changed := loopback
						changed.FixedIP = cutil.GetPtr("198.51.100.30")
						_, err := dao.Update(ctx, nil, cdbm.ExpectedMachineUpdateInput{
							ExpectedMachineID: existing.ID, Interfaces: []cdbm.ExpectedMachineInterface{physical, changed},
						})
						require.NoError(t, err)
					},
				}
				dbSession.DB.AddQueryHook(hook)
				t.Cleanup(func() { require.True(t, hook.fired, "reservation edit must happen after preflight") })
			}
			recorder := invokeExpectedInventoryMutationHandler(t, user, org, http.MethodPatch,
				"/v2/org/test-org/nico/expected-machine/"+existing.ID.String(), test.body, existing.ID.String(), handler.Handle)
			require.Equal(t, http.StatusOK, recorder.Code, recorder.Body.String())
			require.NotNil(t, captured.ExpectedMachine)
			require.Equal(t, []string{"host_nics"}, captured.UpdateMask.Paths)
			require.Equal(t, test.wantReplace, captured.ExpectedMachine.ReplaceDpuLoopbacks)
			require.Len(t, captured.ExpectedMachine.HostNics, test.wantWireCount, "only submitted declarations should reach Core")
			stored, err := dao.Get(ctx, nil, existing.ID, nil, false)
			require.NoError(t, err)
			want := []cdbm.ExpectedMachineInterface{}
			if test.wantPhysical {
				require.Nil(t, captured.ExpectedMachine.HostNics[0].IpAllocation, "inherited physical policy is not fresh intent")
				want = append(want, physical)
			}
			if test.wantLoopback != "" {
				reservation := loopback
				reservation.FixedIP = cutil.GetPtr(test.wantLoopback)
				want = append(want, reservation)
			}
			require.Equal(t, want, stored.Interfaces)
			var response model.APIExpectedMachine
			require.NoError(t, json.Unmarshal(recorder.Body.Bytes(), &response))
			require.Equal(t, model.NewAPIExpectedMachine(stored).Interfaces, response.Interfaces)
		})
	}
}

func TestExpectedMachineUpdateFields(t *testing.T) {
	t.Run("tracks every request field except ID and per-machine exceptions", func(t *testing.T) {
		requestFieldCount := reflect.TypeOf(model.APIExpectedMachineUpdateRequest{}).NumField()
		updateFieldCount := reflect.TypeOf(expectedMachineUpdateFieldSet{}).NumField()
		assert.Equal(t, requestFieldCount-3, updateFieldCount)
	})

	fieldPresenceTests := []struct {
		name      string
		setField  func(*model.APIExpectedMachineUpdateRequest)
		wantEqual bool
	}{
		{
			name:      "ID identifies the target instead of an update field",
			setField:  func(req *model.APIExpectedMachineUpdateRequest) { req.ID = cutil.GetPtr(uuid.NewString()) },
			wantEqual: true,
		},
		{
			name:      "BMC IP address may vary per machine",
			setField:  func(req *model.APIExpectedMachineUpdateRequest) { req.BmcIpAddress = cutil.GetPtr("192.0.2.10") },
			wantEqual: true,
		},
		{
			name:      "loopback replacement intent may vary per machine",
			setField:  func(req *model.APIExpectedMachineUpdateRequest) { req.ReplaceDpuLoopbacks = cutil.GetPtr(true) },
			wantEqual: true,
		},
		{
			name: "empty host lifecycle profile is an omitted update",
			setField: func(req *model.APIExpectedMachineUpdateRequest) {
				req.HostLifecycleProfile = &model.APIHostLifecycleProfile{}
			},
			wantEqual: true,
		},
		{
			name: "BMC MAC address",
			setField: func(req *model.APIExpectedMachineUpdateRequest) {
				req.BmcMacAddress = cutil.GetPtr("00:11:22:33:44:55")
			},
		},
		{
			name:     "default BMC username",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.DefaultBmcUsername = cutil.GetPtr("admin") },
		},
		{
			name:     "default BMC password",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.DefaultBmcPassword = cutil.GetPtr("password") },
		},
		{
			name:     "chassis serial number",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.ChassisSerialNumber = cutil.GetPtr("SERIAL") },
		},
		{
			name:     "empty fallback DPU serial numbers",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.FallbackDPUSerialNumbers = []string{} },
		},
		{
			name: "empty interfaces",
			setField: func(req *model.APIExpectedMachineUpdateRequest) {
				req.Interfaces = []model.APIExpectedMachineInterface{}
			},
		},
		{
			name:     "SKU ID",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.SkuID = cutil.GetPtr(uuid.NewString()) },
		},
		{
			name:     "rack ID",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.RackID = cutil.GetPtr("rack-1") },
		},
		{
			name:     "name",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.Name = cutil.GetPtr("machine") },
		},
		{
			name:     "manufacturer",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.Manufacturer = cutil.GetPtr("NVIDIA") },
		},
		{
			name:     "model",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.Model = cutil.GetPtr("test") },
		},
		{
			name:     "description",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.Description = cutil.GetPtr("test") },
		},
		{
			name:     "server name",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.ServerName = cutil.GetPtr("server-1") },
		},
		{
			name:     "slot ID",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.SlotID = cutil.GetPtr(int32(1)) },
		},
		{
			name:     "tray index",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.TrayIdx = cutil.GetPtr(int32(1)) },
		},
		{
			name:     "host ID",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.HostID = cutil.GetPtr(int32(1)) },
		},
		{
			name:     "DPF enablement",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.IsDpfEnabled = cutil.GetPtr(true) },
		},
		{
			name:     "BMC credential retention",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.RetainBmcCredentials = cutil.GetPtr(false) },
		},
		{
			name: "DPU policy",
			setField: func(req *model.APIExpectedMachineUpdateRequest) {
				req.DpuPolicy = cutil.GetPtr(cdbm.ExpectedMachineDpuPolicyNic)
			},
		},
		{
			name:     "empty labels",
			setField: func(req *model.APIExpectedMachineUpdateRequest) { req.Labels = map[string]string{} },
		},
		{
			name: "host lifecycle profile setting",
			setField: func(req *model.APIExpectedMachineUpdateRequest) {
				req.HostLifecycleProfile = &model.APIHostLifecycleProfile{DisableLockdown: cutil.GetPtr(true)}
			},
		},
	}

	emptyFields := expectedMachineUpdateFields(model.APIExpectedMachineUpdateRequest{})
	for _, tt := range fieldPresenceTests {
		t.Run(tt.name, func(t *testing.T) {
			request := model.APIExpectedMachineUpdateRequest{}
			tt.setField(&request)
			assert.Equal(t, tt.wantEqual, expectedMachineUpdateFields(request) == emptyFields)
		})
	}

	t.Run("values may differ when field presence matches", func(t *testing.T) {
		first := model.APIExpectedMachineUpdateRequest{
			Name:                     cutil.GetPtr("first"),
			FallbackDPUSerialNumbers: []string{"DPU-1"},
			Labels:                   map[string]string{"machine": "first"},
			HostLifecycleProfile:     &model.APIHostLifecycleProfile{DisableLockdown: cutil.GetPtr(true)},
		}
		second := model.APIExpectedMachineUpdateRequest{
			Name:                     cutil.GetPtr("second"),
			FallbackDPUSerialNumbers: []string{},
			Labels:                   map[string]string{},
			HostLifecycleProfile:     &model.APIHostLifecycleProfile{DisableLockdown: cutil.GetPtr(false)},
		}
		assert.Equal(t, expectedMachineUpdateFields(first), expectedMachineUpdateFields(second))
	})
}

func TestUpdateExpectedMachinesHandler_Handle(t *testing.T) {
	t.Run("pending batch identity conflict", func(t *testing.T) { testExpectedMachinePendingOverlap(t, "batch update") })
	tests := []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "complete mutation conflict", run: func(t *testing.T) {
			testExpectedMachineMutationRejectsInventoryLock(t, expectedMachineMutationLockCase{mutation: "batch update"})
		}},
		{name: "SKU recreated on another Site before attachment", run: func(t *testing.T) {
			testExpectedMachineRejectsRecreatedSKU(t, "batch update")
		}},
		{name: "shared inventory lock rejects batch serial admission", run: func(t *testing.T) {
			testExpectedMachineMutationRejectsInventoryLock(t, expectedMachineMutationLockCase{mutation: "batch update", shared: true})
		}},
		{name: "serial admission sees batch committed before transaction", run: func(t *testing.T) {
			testExpectedMachineBatchSerialAdmission(t, expectedMachineSerialAdmissionCase{mutation: "batch update"})
		}},
		{name: "serial admission refreshes snapshot after lock retry", run: func(t *testing.T) {
			testExpectedMachineBatchSerialAdmission(t, expectedMachineSerialAdmissionCase{mutation: "batch update", commitAfterLockFailure: true})
		}},
		{name: "legacy duplicate serial metadata and reassertion", run: testExpectedMachineBatchLegacySerial},
		{name: "request validation and metadata", run: testUpdateExpectedMachinesRequest},
		{name: "mixed BMC address presence", run: testUpdateExpectedMachinesBmcIpAddress},
	}
	for _, test := range tests {
		t.Run(test.name, test.run)
	}
}

func testUpdateExpectedMachinesRequest(t *testing.T) {
	// Setup
	e := echo.New()
	cfg := common.GetTestConfig()

	fieldSetTests := []struct {
		name        string
		requestBody string
	}{
		{
			name: "rejects differing ordinary field sets before database access",
			requestBody: `[
				{"id":"00000000-0000-0000-0000-000000000001","fallbackDPUSerialNumbers":[]},
				{"id":"00000000-0000-0000-0000-000000000002","labels":{}}
			]`,
		},
		{
			name: "rejects differing host lifecycle profile field sets before database access",
			requestBody: `[
				{"id":"00000000-0000-0000-0000-000000000001","name":"first"},
				{"id":"00000000-0000-0000-0000-000000000002","name":"second","hostLifecycleProfile":{"disableLockdown":true}}
			]`,
		},
	}
	for _, tt := range fieldSetTests {
		t.Run(tt.name, func(t *testing.T) {
			req := httptest.NewRequest(http.MethodPatch, "/v2/org/test-org/nico/expected-machine/batch", strings.NewReader(tt.requestBody))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()
			c := e.NewContext(req, rec)
			c.Set("user", &cdbm.User{})
			c.SetParamNames("orgName")
			c.SetParamValues("test-org")

			handler := NewUpdateExpectedMachinesHandler(nil, nil, cfg)
			err := handler.Handle(c)
			require.NoError(t, err)
			assert.Equal(t, http.StatusBadRequest, rec.Code)
			assert.Contains(t, rec.Body.String(), "same set of fields")
		})
	}

	// Initialize test database
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	// Prepare client pool for workflow calls
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)

	// Create test data
	org := "test-org"
	infraProv, site := testExpectedMachineSetupTestData(t, dbSession, org)

	ctx := context.Background()

	// Create a second site for testing cross-site validation
	site2 := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "test-site-2",
		Org:                      org,
		InfrastructureProviderID: infraProv.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err := dbSession.DB.NewInsert().Model(site2).Exec(ctx)
	assert.Nil(t, err)
	otherSiteSKU := &cdbm.SKU{ID: "test-sku-other-site", SiteID: site2.ID}
	_, err = dbSession.DB.NewInsert().Model(otherSiteSKU).Exec(ctx)
	require.NoError(t, err)

	// Create a Site outside the caller's provider relationship so identity
	// validation cannot reveal data before the access check.
	unmanagedIP := &cdbm.InfrastructureProvider{
		ID:   uuid.New(),
		Name: "unmanaged-batch-provider",
		Org:  "other-org",
	}
	_, err = dbSession.DB.NewInsert().Model(unmanagedIP).Exec(ctx)
	assert.Nil(t, err)
	unmanagedSite := &cdbm.Site{
		ID:                       uuid.New(),
		Name:                     "unmanaged-batch-site",
		Org:                      "other-org",
		InfrastructureProviderID: unmanagedIP.ID,
		Status:                   cdbm.SiteStatusRegistered,
	}
	_, err = dbSession.DB.NewInsert().Model(unmanagedSite).Exec(ctx)
	assert.Nil(t, err)

	// Create test ExpectedMachines on site 1
	emDAO := cdbm.NewExpectedMachineDAO(dbSession)
	testEM1, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   site.ID,
		BmcMacAddress:            "00:11:22:33:44:10",
		ChassisSerialNumber:      "BATCH-UPDATE-001",
		FallbackDpuSerialNumbers: []string{"DPU010"},
		Interfaces: []cdbm.ExpectedMachineInterface{{
			MacAddress: cutil.GetPtr("02:00:00:00:00:20"), FixedIP: cutil.GetPtr("198.51.100.20"),
			Role: cutil.GetPtr(cdbm.ExpectedInterfaceRoleDpuLoopback), IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationFixed),
		}},
		Labels: map[string]string{"env": "test"},
	})
	assert.Nil(t, err)

	unmanagedEM, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:   uuid.New(),
		SiteID:              unmanagedSite.ID,
		BmcMacAddress:       "00:11:22:33:44:13",
		ChassisSerialNumber: "BATCH-UPDATE-UNMANAGED",
	})
	assert.Nil(t, err)

	testEM2, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   site.ID,
		BmcMacAddress:            "00:11:22:33:44:11",
		ChassisSerialNumber:      "BATCH-UPDATE-002",
		FallbackDpuSerialNumbers: []string{"DPU011"},
		Interfaces: []cdbm.ExpectedMachineInterface{{
			MacAddress: cutil.GetPtr("02:00:00:00:00:21"), FixedIP: cutil.GetPtr("198.51.100.21"),
			Role: cutil.GetPtr(cdbm.ExpectedInterfaceRoleDpuLoopback), IPAllocation: cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationFixed),
		}},
		Labels: map[string]string{"env": "test"},
	})
	assert.Nil(t, err)

	// Create test ExpectedMachine on site 2 for cross-site validation
	testEM3, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
		ExpectedMachineID:        uuid.New(),
		SiteID:                   site2.ID,
		BmcMacAddress:            "00:11:22:33:44:12",
		ChassisSerialNumber:      "BATCH-UPDATE-003",
		FallbackDpuSerialNumbers: []string{"DPU012"},
		Labels:                   map[string]string{"env": "test"},
	})
	assert.Nil(t, err)

	// Add mock temporal client for the site
	mockTemporalClient := &tmocks.Client{}
	mockWorkflowRun := &tmocks.WorkflowRun{}
	mockWorkflowRun.On("GetID").Return("test-workflow-id")

	var capturedRequest *corev1.PatchExpectedMachinesRequest
	var capturedProxy grpcproxy.Request
	mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
		Run(func(args mock.Arguments) {
			capturedRequest = &corev1.PatchExpectedMachinesRequest{}
			testDecodeExpectedComponentPatch(t, args.Get(3), site.ID.String(), capturedRequest)
			capturedProxy = args.Get(3).(grpcproxy.Request)
			assert.Equal(t, corev1.Forge_PatchExpectedMachines_FullMethodName, capturedProxy.FullMethod)
			for _, patch := range capturedRequest.Patches {
				if patch.ExpectedMachine.BmcUsername == "" {
					assert.NotContains(t, patch.UpdateMask.Paths, "bmc_username")
				}
				if patch.ExpectedMachine.BmcPassword == "" {
					assert.NotContains(t, patch.UpdateMask.Paths, "bmc_password")
				}
			}
		}).
		Return(mockWorkflowRun, nil)
	mockWorkflowRun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)

	scp.IDClientMap[site.ID.String()] = mockTemporalClient

	handler := NewUpdateExpectedMachinesHandler(dbSession, scp, cfg)

	// Helper function to create mock user
	createMockUser := func(org string) *cdbm.User {
		return &cdbm.User{
			StarfleetID: cutil.GetPtr("test-user"),
			OrgData: cdbm.OrgData{
				org: cdbm.Org{
					ID:          123,
					Name:        org,
					DisplayName: org,
					OrgType:     "ENTERPRISE",
					Roles:       []string{authz.ProviderAdminRole},
				},
			},
		}
	}

	// Test cases
	tests := []struct {
		name               string
		requestBody        []model.APIExpectedMachineUpdateRequest
		setupContext       func(c echo.Context)
		expectedStatus     int
		rejectsCredentials bool
		rejectsSKU         bool
		validateResp       func(t *testing.T, body []byte)
	}{
		{
			name: "batch preserves loopbacks unless each machine requests replacement",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{ID: cutil.GetPtr(testEM1.ID.String()), Interfaces: model.APIExpectedMachineInterfaces{}},
				{ID: cutil.GetPtr(testEM2.ID.String()), ReplaceDpuLoopbacks: cutil.GetPtr(true), Interfaces: model.APIExpectedMachineInterfaces{{
					MacAddress: cutil.GetPtr("02:00:00:00:00:21"), Role: cutil.GetPtr(cdbm.ExpectedInterfaceRoleDpuOs),
				}}},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			validateResp: func(t *testing.T, body []byte) {
				require.NotNil(t, capturedRequest)
				require.Len(t, capturedRequest.Patches, 2)
				for _, patch := range capturedRequest.Patches {
					assert.Equal(t, []string{"host_nics"}, patch.UpdateMask.Paths)
					clearing := patch.ExpectedMachine.GetId().GetValue() == testEM2.ID.String()
					assert.Equal(t, clearing, patch.ExpectedMachine.ReplaceDpuLoopbacks)
					if clearing {
						require.Len(t, patch.ExpectedMachine.HostNics, 1)
						assert.Equal(t, corev1.ExpectedInterfaceRole_EXPECTED_INTERFACE_ROLE_DPU_OS, patch.ExpectedMachine.HostNics[0].GetRole())
					} else {
						assert.Empty(t, patch.ExpectedMachine.HostNics, "cached loopbacks must not be sent as fresh intent")
					}
				}
				var response []model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				require.Len(t, response, 2)
				for _, machine := range response {
					stored, err := emDAO.Get(ctx, nil, machine.ID, nil, false)
					require.NoError(t, err)
					require.Len(t, stored.Interfaces, 1)
					require.Len(t, machine.Interfaces, 1)
					wantRole := cdbm.ExpectedInterfaceRoleDpuLoopback
					if machine.ID == testEM2.ID {
						wantRole = cdbm.ExpectedInterfaceRoleDpuOs
					}
					assert.Equal(t, cutil.GetPtr(wantRole), stored.Interfaces[0].Role)
					assert.Equal(t, stored.Interfaces[0].Role, machine.Interfaces[0].Role)
					assert.Equal(t, stored.Interfaces[0].FixedIP, machine.Interfaces[0].FixedIP)
				}
			},
		},
		{
			name: "batch password-only updates remain correlated and encrypted",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{ID: cutil.GetPtr(testEM1.ID.String()), DefaultBmcPassword: cutil.GetPtr("first-secret")},
				{ID: cutil.GetPtr(testEM2.ID.String()), DefaultBmcPassword: cutil.GetPtr("second-secret")},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			validateResp: func(t *testing.T, body []byte) {
				require.NotNil(t, capturedRequest)
				require.Len(t, capturedRequest.Patches, 2)
				testExpectedComponentPatchSecrets(t, capturedProxy, "first-secret", "second-secret")
				wantPasswords := map[string]string{testEM1.ID.String(): "first-secret", testEM2.ID.String(): "second-secret"}
				for _, patch := range capturedRequest.Patches {
					password := wantPasswords[patch.ExpectedMachine.GetId().GetValue()]
					require.NotEmpty(t, password)
					assert.Equal(t, password, patch.ExpectedMachine.BmcPassword)
					assert.Empty(t, patch.ExpectedMachine.BmcUsername)
					assert.Equal(t, []string{"bmc_password"}, patch.UpdateMask.Paths)
					assert.NotContains(t, string(body), password)
				}
			},
		},
		{
			name: "batch username-only updates remain correlated and encrypted",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{ID: cutil.GetPtr(testEM1.ID.String()), DefaultBmcUsername: cutil.GetPtr("first-admin")},
				{ID: cutil.GetPtr(testEM2.ID.String()), DefaultBmcUsername: cutil.GetPtr("second-admin")},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			validateResp: func(t *testing.T, body []byte) {
				require.NotNil(t, capturedRequest)
				require.Len(t, capturedRequest.Patches, 2)
				testExpectedComponentPatchSecrets(t, capturedProxy, "first-admin", "second-admin")
				wantUsernames := map[string]string{testEM1.ID.String(): "first-admin", testEM2.ID.String(): "second-admin"}
				for _, patch := range capturedRequest.Patches {
					username := wantUsernames[patch.ExpectedMachine.GetId().GetValue()]
					require.NotEmpty(t, username)
					assert.Equal(t, username, patch.ExpectedMachine.BmcUsername)
					assert.Empty(t, patch.ExpectedMachine.BmcPassword)
					assert.Equal(t, []string{"bmc_username"}, patch.UpdateMask.Paths)
					assert.NotContains(t, string(body), username)
				}
			},
		},
		{
			name: "successful batch update",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:                  cutil.GetPtr(testEM1.ID.String()),
					ChassisSerialNumber: cutil.GetPtr("UPDATED-BATCH-001"),
					Labels:              map[string]string{"env": "updated"},
				},
				{
					ID:                  cutil.GetPtr(testEM2.ID.String()),
					ChassisSerialNumber: cutil.GetPtr("UPDATED-BATCH-002"),
					Labels:              map[string]string{},
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			validateResp: func(t *testing.T, body []byte) {
				require.NotNil(t, capturedRequest)
				require.Len(t, capturedRequest.Patches, 2)
				for _, patch := range capturedRequest.Patches {
					assert.Equal(t, []string{"metadata.labels", "chassis_serial_number"}, patch.UpdateMask.Paths)
				}
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				assert.Nil(t, err)
				require.Len(t, response, 2)
				var fields []map[string]json.RawMessage
				require.NoError(t, json.Unmarshal(body, &fields))
				assert.JSONEq(t, `{"env":"updated"}`, string(fields[0]["labels"]))
				assert.JSONEq(t, `{}`, string(fields[1]["labels"]))
				assert.Contains(t, fields[0], "id")
				assert.NotContains(t, fields[0], "Labels")
			},
		},
		{
			name: "batch update with only the later SKU",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:    cutil.GetPtr(testEM1.ID.String()),
					SkuID: cutil.GetPtr("test-sku-uuid-2"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			validateResp: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				require.Len(t, response, 1)
				assert.Equal(t, testEM1.ID, response[0].ID)
				assert.Equal(t, cutil.GetPtr("test-sku-uuid-2"), response[0].SkuID)
				stored, err := emDAO.Get(ctx, nil, testEM1.ID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, cutil.GetPtr("test-sku-uuid-2"), stored.SkuID)
				require.NotNil(t, capturedRequest)
				require.Len(t, capturedRequest.Patches, 1)
				assert.Equal(t, "test-sku-uuid-2", capturedRequest.Patches[0].ExpectedMachine.GetSkuId())
				assert.Equal(t, []string{"sku_id"}, capturedRequest.Patches[0].UpdateMask.Paths)
			},
		},
		{
			name: "batch BMC credential retention updates reach Core",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{ID: cutil.GetPtr(testEM1.ID.String()), RetainBmcCredentials: cutil.GetPtr(true)},
				{ID: cutil.GetPtr(testEM2.ID.String()), RetainBmcCredentials: cutil.GetPtr(false)},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			validateResp: func(t *testing.T, body []byte) {
				want := map[string]bool{testEM1.ID.String(): true, testEM2.ID.String(): false}
				require.NotNil(t, capturedRequest)
				require.Len(t, capturedRequest.Patches, 2)
				for _, patch := range capturedRequest.Patches {
					assert.Equal(t, []string{"bmc_retain_credentials"}, patch.UpdateMask.Paths)
					assert.Equal(t, cutil.GetPtr(want[patch.ExpectedMachine.GetId().GetValue()]), patch.ExpectedMachine.BmcRetainCredentials)
				}
				var response []model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				require.Len(t, response, 2)
				for _, machine := range response {
					assert.Equal(t, want[machine.ID.String()], machine.RetainBmcCredentials)
					stored, err := emDAO.Get(ctx, nil, machine.ID, nil, false)
					require.NoError(t, err)
					assert.Equal(t, cutil.GetPtr(want[machine.ID.String()]), stored.RetainBmcCredentials)
				}
			},
		},
		{
			name: "batch DPU policy updates reach Core",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{ID: cutil.GetPtr(testEM1.ID.String()), DpuPolicy: cutil.GetPtr(cdbm.ExpectedMachineDpuPolicyNic)},
				{ID: cutil.GetPtr(testEM2.ID.String()), DpuPolicy: cutil.GetPtr(cdbm.ExpectedMachineDpuPolicyInherit)},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			validateResp: func(t *testing.T, body []byte) {
				want := map[string]cdbm.ExpectedMachineDpuPolicy{
					testEM1.ID.String(): cdbm.ExpectedMachineDpuPolicyNic,
					testEM2.ID.String(): cdbm.ExpectedMachineDpuPolicyInherit,
				}
				wantMode := map[string]corev1.DpuMode{
					testEM1.ID.String(): corev1.DpuMode_NIC_MODE,
					testEM2.ID.String(): corev1.DpuMode_DPU_MODE,
				}
				require.NotNil(t, capturedRequest)
				require.Len(t, capturedRequest.Patches, 2)
				for _, patch := range capturedRequest.Patches {
					id := patch.ExpectedMachine.GetId().GetValue()
					assert.Equal(t, []string{"dpu_mode"}, patch.UpdateMask.Paths)
					assert.Equal(t, cutil.GetPtr(wantMode[id]), patch.ExpectedMachine.DpuMode)
				}
				var response []model.APIExpectedMachine
				require.NoError(t, json.Unmarshal(body, &response))
				require.Len(t, response, 2)
				for _, machine := range response {
					assert.Equal(t, string(want[machine.ID.String()]), machine.DpuPolicy)
					stored, err := emDAO.Get(ctx, nil, machine.ID, nil, false)
					require.NoError(t, err)
					assert.Equal(t, cutil.GetPtr(want[machine.ID.String()]), stored.DpuPolicy)
				}
			},
		},
		{
			name: "different credential field sets reject the batch before dispatch",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{ID: cutil.GetPtr(testEM1.ID.String()), DefaultBmcUsername: cutil.GetPtr("first-admin"), DefaultBmcPassword: cutil.GetPtr("first-secret"), Labels: map[string]string{"env": "must-not-change-first"}},
				{ID: cutil.GetPtr(testEM2.ID.String()), DefaultBmcUsername: cutil.GetPtr("second-admin"), Labels: map[string]string{"env": "must-not-change-second"}},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus:     http.StatusBadRequest,
			rejectsCredentials: true,
			validateResp: func(t *testing.T, body []byte) {
				assert.Contains(t, string(body), "must provide the same set of fields")
			},
		},
		{
			name: "unchanged MAC address spellings are accepted",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:            cutil.GetPtr(testEM1.ID.String()),
					BmcMacAddress: cutil.GetPtr("00-11-22-33-44-10"),
				},
				{
					ID:            cutil.GetPtr(testEM2.ID.String()),
					BmcMacAddress: cutil.GetPtr("00:11:22:33:44:11"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusOK,
			validateResp: func(t *testing.T, body []byte) {
				var response []model.APIExpectedMachine
				err := json.Unmarshal(body, &response)
				require.NoError(t, err)
				require.Len(t, response, 2)

				responseByID := make(map[uuid.UUID]model.APIExpectedMachine, len(response))
				for _, machine := range response {
					responseByID[machine.ID] = machine
				}
				assert.Equal(t, testEM1.BmcMacAddress, responseByID[testEM1.ID].BmcMacAddress)
				assert.Equal(t, testEM2.BmcMacAddress, responseByID[testEM2.ID].BmcMacAddress)

				require.NotNil(t, capturedRequest)
				workflowMachines := capturedRequest.Patches
				require.Len(t, workflowMachines, 2)

				workflowByID := make(map[string]*corev1.ExpectedMachine, len(workflowMachines))
				for _, patch := range workflowMachines {
					machine := patch.ExpectedMachine
					workflowByID[machine.GetId().GetValue()] = machine
				}
				require.Contains(t, workflowByID, testEM1.ID.String())
				require.Contains(t, workflowByID, testEM2.ID.String())
				assert.Equal(t, testEM1.BmcMacAddress,
					workflowByID[testEM1.ID.String()].GetBmcMacAddress())
				assert.Equal(t, testEM2.BmcMacAddress,
					workflowByID[testEM2.ID.String()].GetBmcMacAddress())
			},
		},
		{
			name: "BMC MAC address change rejects the whole batch",
			// Keep both requests on the same field set so this case reaches the
			// BMC MAC immutability check.
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:                  cutil.GetPtr(testEM1.ID.String()),
					BmcMacAddress:       cutil.GetPtr("AA:BB:CC:DD:EE:FF"),
					ChassisSerialNumber: cutil.GetPtr("REJECTED-BATCH-COMPANION"),
				},
				{
					ID:                  cutil.GetPtr(testEM2.ID.String()),
					BmcMacAddress:       cutil.GetPtr(testEM2.BmcMacAddress),
					ChassisSerialNumber: cutil.GetPtr("REJECTED-BATCH-CHANGE"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
			validateResp: func(t *testing.T, body []byte) {
				assert.Contains(t, string(body), "BMC MAC address cannot be changed after creation")
				stored, err := emDAO.Get(ctx, nil, testEM2.ID, nil, false)
				require.NoError(t, err)
				assert.NotEqual(t, "REJECTED-BATCH-CHANGE", stored.ChassisSerialNumber,
					"a rejected batch must not update another machine")
			},
		},
		{
			name: "BMC MAC address swap is rejected",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:            cutil.GetPtr(testEM1.ID.String()),
					BmcMacAddress: cutil.GetPtr(testEM2.BmcMacAddress),
				},
				{
					ID:            cutil.GetPtr(testEM2.ID.String()),
					BmcMacAddress: cutil.GetPtr(testEM1.BmcMacAddress),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
			validateResp: func(t *testing.T, body []byte) {
				assert.Contains(t, string(body), "BMC MAC address cannot be changed after creation")
			},
		},
		{
			name: "site access is checked before BMC MAC identity",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:            cutil.GetPtr(unmanagedEM.ID.String()),
					BmcMacAddress: cutil.GetPtr("AA:BB:CC:DD:EE:FF"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusForbidden,
			validateResp: func(t *testing.T, body []byte) {
				assert.NotContains(t, string(body), "BMC MAC address cannot be changed")
			},
		},
		{
			name:        "empty batch should fail",
			requestBody: []model.APIExpectedMachineUpdateRequest{},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name: "missing ID in batch item should fail",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ChassisSerialNumber: cutil.GetPtr("MISSING-ID"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name: "non-existent machine should fail",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:                  cutil.GetPtr("12345678-1234-1234-1234-123456789099"),
					ChassisSerialNumber: cutil.GetPtr("SHOULD-FAIL"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusNotFound,
		},
		{
			name: "invalid SKU ID should fail",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:    cutil.GetPtr(testEM1.ID.String()),
					SkuID: cutil.GetPtr("invalid-sku-id"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
			rejectsSKU:     true,
		},
		{
			name: "SKU from another site should fail",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:    cutil.GetPtr(testEM2.ID.String()),
					SkuID: cutil.GetPtr(otherSiteSKU.ID),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
			rejectsSKU:     true,
		},
		{
			name: "duplicate IDs in request should fail",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:                  cutil.GetPtr(testEM1.ID.String()),
					ChassisSerialNumber: cutil.GetPtr("UPDATED-DUP-1"),
				},
				{
					ID:                  cutil.GetPtr(testEM1.ID.String()), // duplicate
					ChassisSerialNumber: cutil.GetPtr("UPDATED-DUP-2"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name: "too many machines should fail",
			requestBody: func() []model.APIExpectedMachineUpdateRequest {
				items := make([]model.APIExpectedMachineUpdateRequest, 101)
				for i := 0; i < 101; i++ {
					items[i] = model.APIExpectedMachineUpdateRequest{
						ID:                  cutil.GetPtr(uuid.New().String()),
						ChassisSerialNumber: cutil.GetPtr(fmt.Sprintf("SERIAL-%03d", i)),
					}
				}
				return items
			}(),
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
		},
		{
			name: "machines from different sites should fail",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:                  cutil.GetPtr(testEM1.ID.String()),
					ChassisSerialNumber: cutil.GetPtr("UPDATED-SITE1"),
				},
				{
					ID:                  cutil.GetPtr(testEM3.ID.String()), // This is on site2
					ChassisSerialNumber: cutil.GetPtr("UPDATED-SITE2"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
			validateResp: func(t *testing.T, body []byte) {
				// Verify error message mentions site mismatch
				bodyStr := string(body)
				assert.Contains(t, bodyStr, "does not belong to the same Site")
			},
		},
		{
			name: "duplicate serial should fail before database lookup",
			requestBody: []model.APIExpectedMachineUpdateRequest{
				{
					ID:                  cutil.GetPtr(testEM1.ID.String()),
					ChassisSerialNumber: cutil.GetPtr("Duplicate-Everything"), // mixed case
				},
				{
					ID:                  cutil.GetPtr(testEM2.ID.String()),
					ChassisSerialNumber: cutil.GetPtr("DUPLICATE-EVERYTHING"), // uppercase (duplicate serial, different case)
				},
				{
					ID:                  cutil.GetPtr("00000000-0000-0000-0000-000000000099"), // non-existent ID (bad siteID)
					ChassisSerialNumber: cutil.GetPtr("NONEXISTENT-SERIAL"),
				},
			},
			setupContext: func(c echo.Context) {
				c.Set("user", createMockUser(org))
				c.SetParamNames("orgName")
				c.SetParamValues(org)
			},
			expectedStatus: http.StatusBadRequest,
			validateResp: func(t *testing.T, body []byte) {
				// Verify the request-level duplicate is reported before the
				// handler reaches its database lookup for the missing ID.
				bodyStr := string(body)
				t.Logf("Response body: %s", bodyStr)

				// Parse the JSON response to verify structure
				var errResp map[string]interface{}
				err := json.Unmarshal(body, &errResp)
				assert.Nil(t, err)

				// Should have validation errors in data field
				assert.Contains(t, bodyStr, "chassisSerialNumber")
				assert.Contains(t, bodyStr, "duplicate chassis serial number")

				// The error should be about validation, not about machines being found
				// since the duplicate check happens before the DB query for non-existent machines
				// This test verifies case-insensitive serial comparison.
				assert.Contains(t, bodyStr, "Failed to validate Expected Machine update data")
			},
		},
	}

	_ = infraProv // Ensure infraProv is used to avoid compiler warning

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			// Create request
			workflowCallsBefore := len(mockTemporalClient.Calls)
			var before []*cdbm.ExpectedMachine
			if tt.rejectsCredentials || tt.rejectsSKU {
				for _, machine := range []*cdbm.ExpectedMachine{testEM1, testEM2} {
					stored, readErr := emDAO.Get(ctx, nil, machine.ID, nil, false)
					require.NoError(t, readErr)
					before = append(before, stored)
				}
			}
			reqBody, _ := json.Marshal(tt.requestBody)
			req := httptest.NewRequest(http.MethodPatch, "/v2/org/test-org/nico/expected-machine/batch", bytes.NewReader(reqBody))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			req = req.WithContext(context.Background())

			rec := httptest.NewRecorder()
			c := e.NewContext(req, rec)

			// Setup context
			tt.setupContext(c)

			// Execute
			err := handler.Handle(c)

			// Assert
			assert.Nil(t, err)
			assert.Equal(t, tt.expectedStatus, rec.Code)
			if tt.expectedStatus != rec.Code {
				t.Errorf("Response: %v", rec.Body.String())
			}

			// Validate response if provided
			if tt.rejectsCredentials || tt.rejectsSKU {
				assert.Len(t, mockTemporalClient.Calls, workflowCallsBefore)
				for _, machine := range before {
					after, readErr := emDAO.Get(ctx, nil, machine.ID, nil, false)
					require.NoError(t, readErr)
					assert.Equal(t, machine, after, "rejected request must not mutate any cloud row")
				}
			}
			if tt.rejectsSKU {
				var response struct {
					Data map[string]map[string]string `json:"data"`
				}
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, "the SkuID specified for Expected Machine does not exist in DB: "+*tt.requestBody[0].SkuID, response.Data["0"]["skuID"])
			}
			if tt.validateResp != nil && rec.Code == tt.expectedStatus {
				tt.validateResp(t, rec.Body.Bytes())
			}
		})
	}

	mockTemporalClient.AssertNumberOfCalls(t, "ExecuteWorkflow", 8)
	storedEM1, err := emDAO.Get(ctx, nil, testEM1.ID, nil, false)
	require.NoError(t, err)
	storedEM2, err := emDAO.Get(ctx, nil, testEM2.ID, nil, false)
	require.NoError(t, err)
	assert.Equal(t, testEM1.BmcMacAddress, storedEM1.BmcMacAddress)
	assert.Equal(t, testEM2.BmcMacAddress, storedEM2.BmcMacAddress)
}

func testUpdateExpectedMachinesBmcIpAddress(t *testing.T) {
	e := echo.New()
	dbSession := testExpectedMachineInitDB(t)
	defer dbSession.Close()

	cfg := common.GetTestConfig()
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)
	org := "test-org"
	_, site := testExpectedMachineSetupTestData(t, dbSession, org)
	ctx := context.Background()
	emDAO := cdbm.NewExpectedMachineDAO(dbSession)

	createExpectedMachine := func(mac, serial string, bmcIP, name *string) *cdbm.ExpectedMachine {
		em, err := emDAO.Create(ctx, nil, cdbm.ExpectedMachineCreateInput{
			ExpectedMachineID:   uuid.New(),
			SiteID:              site.ID,
			BmcMacAddress:       mac,
			ChassisSerialNumber: serial,
			BmcIpAddress:        bmcIP,
			Name:                name,
		})
		require.NoError(t, err)
		require.NotNil(t, em)
		return em
	}

	clearedIP := "192.0.2.41"
	updatedIP := "192.0.2.42"
	preservedIP := "192.0.2.43"
	nullPreservedIP := "192.0.2.44"
	clearedName := "cleared-machine"
	updatedName := "updated-machine"
	preservedName := "preserved-machine"
	nullPreservedName := "null-preserved-machine"
	emCleared := createExpectedMachine("00:11:22:33:44:D2", "BMC-IP-BATCH-002", &clearedIP, &clearedName)
	emUpdated := createExpectedMachine("00:11:22:33:44:D3", "BMC-IP-BATCH-003", nil, &updatedName)
	emPreserved := createExpectedMachine("00:11:22:33:44:D4", "BMC-IP-BATCH-004", &preservedIP, &preservedName)
	emNullPreserved := createExpectedMachine("00:11:22:33:44:D5", "BMC-IP-BATCH-005", &nullPreservedIP, &nullPreservedName)
	emptyIP := ""
	tests := []struct {
		name           string
		machine        *cdbm.ExpectedMachine
		request        map[string]interface{}
		wantIP         *string
		wantWorkflowIP *string
		wantPaths      []string
		wantName       *string
	}{
		{
			name:           "empty string clears address",
			machine:        emCleared,
			request:        map[string]interface{}{"bmcIpAddress": ""},
			wantWorkflowIP: &emptyIP,
			wantPaths:      []string{"bmc_ip_address"},
			wantName:       &clearedName,
		},
		{
			name:           "address sets value",
			machine:        emUpdated,
			request:        map[string]interface{}{"bmcIpAddress": updatedIP},
			wantIP:         &updatedIP,
			wantWorkflowIP: &updatedIP,
			wantPaths:      []string{"bmc_ip_address", "bmc_ip_allocation"},
			wantName:       &updatedName,
		},
		{
			name:     "omission preserves REST address and omits workflow address",
			machine:  emPreserved,
			request:  map[string]interface{}{},
			wantIP:   &preservedIP,
			wantName: &preservedName,
		},
		{
			name:     "null preserves REST address and omits workflow address",
			machine:  emNullPreserved,
			request:  map[string]interface{}{"bmcIpAddress": nil},
			wantIP:   &nullPreservedIP,
			wantName: &nullPreservedName,
		},
	}

	var capturedRequest *corev1.PatchExpectedMachinesRequest
	mockTemporalClient := &tmocks.Client{}
	mockWorkflowRun := &tmocks.WorkflowRun{}
	mockWorkflowRun.On("GetID").Return("test-workflow-id")
	mockTemporalClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
		Run(func(args mock.Arguments) {
			capturedRequest = &corev1.PatchExpectedMachinesRequest{}
			testDecodeExpectedComponentPatch(t, args.Get(3), site.ID.String(), capturedRequest)
			assert.Equal(t, corev1.Forge_PatchExpectedMachines_FullMethodName, args.Get(3).(grpcproxy.Request).FullMethod)
		}).
		Return(mockWorkflowRun, nil)
	mockWorkflowRun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)

	scp.IDClientMap[site.ID.String()] = mockTemporalClient

	requestBody := make([]map[string]interface{}, 0, len(tests))
	wantByID := make(map[uuid.UUID]*string, len(tests))
	wantWorkflowIPByID := make(map[uuid.UUID]*string, len(tests))
	wantPathsByID := make(map[uuid.UUID][]string, len(tests))
	wantNameByID := make(map[uuid.UUID]*string, len(tests))
	scenarioByID := make(map[uuid.UUID]string, len(tests))
	for _, test := range tests {
		test.request["id"] = test.machine.ID.String()
		requestBody = append(requestBody, test.request)
		wantByID[test.machine.ID] = test.wantIP
		wantWorkflowIPByID[test.machine.ID] = test.wantWorkflowIP
		wantPathsByID[test.machine.ID] = test.wantPaths
		wantNameByID[test.machine.ID] = test.wantName
		scenarioByID[test.machine.ID] = test.name
	}

	user := &cdbm.User{
		StarfleetID: cutil.GetPtr("test-user"),
		OrgData: cdbm.OrgData{
			org: cdbm.Org{
				ID:          123,
				Name:        org,
				DisplayName: org,
				OrgType:     "ENTERPRISE",
				Roles:       []string{authz.ProviderAdminRole},
			},
		},
	}
	handler := NewUpdateExpectedMachinesHandler(dbSession, scp, cfg)
	send := func(t *testing.T, items []map[string]interface{}, status int) *httptest.ResponseRecorder {
		t.Helper()
		body, err := json.Marshal(items)
		require.NoError(t, err)
		req := httptest.NewRequest(http.MethodPatch, "/v2/org/"+org+"/nico/expected-machine/batch", bytes.NewReader(body))
		req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
		rec := httptest.NewRecorder()
		c := e.NewContext(req, rec)
		c.Set("user", user)
		c.SetParamNames("orgName")
		c.SetParamValues(org)
		err = handler.Handle(c)
		require.NoError(t, err)
		require.Equal(t, status, rec.Code, "Response: %s", rec.Body.String())
		return rec
	}
	rec := send(t, requestBody, http.StatusOK)

	var response []model.APIExpectedMachine
	assert.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
	assert.Len(t, response, len(wantByID))
	for _, machine := range response {
		assert.Equal(t, wantByID[machine.ID], machine.BmcIpAddress, scenarioByID[machine.ID])
		assert.Equal(t, wantNameByID[machine.ID], machine.Name, scenarioByID[machine.ID])
	}
	for id, wantIP := range wantByID {
		stored, err := emDAO.Get(ctx, nil, id, nil, false)
		assert.NoError(t, err, scenarioByID[id])
		assert.Equal(t, wantIP, stored.BmcIpAddress, scenarioByID[id])
		assert.Equal(t, wantNameByID[id], stored.Name, scenarioByID[id])
	}

	if assert.NotNil(t, capturedRequest) {
		assert.Len(t, capturedRequest.Patches, len(wantByID))
		for _, patch := range capturedRequest.Patches {
			machine := patch.ExpectedMachine
			id, err := uuid.Parse(machine.Id.Value)
			assert.NoError(t, err)
			assert.Equal(t, wantWorkflowIPByID[id], machine.BmcIpAddress, scenarioByID[id])
			require.NotNil(t, patch.UpdateMask)
			assert.Equal(t, wantPathsByID[id], patch.UpdateMask.Paths, scenarioByID[id])
			if id == emUpdated.ID {
				assert.Equal(t, corev1.BmcIpAllocationType_BMC_IP_ALLOCATION_TYPE_AUTO, machine.GetBmcIpAllocation())
			}
			assert.Equal(t, wantNameByID[id], machine.Name, scenarioByID[id])
		}
	}

	t.Run("Preserved clears only the selected HostBmc", func(t *testing.T) {
		peerMAC := "02:00:00:00:00:AA"
		items := []map[string]interface{}{
			{"id": emPreserved.ID, "interfaces": []map[string]string{{"macAddress": peerMAC, "ipAllocation": "Preserved"}}},
			{"id": emNullPreserved.ID, "interfaces": []map[string]string{{"macAddress": emNullPreserved.BmcMacAddress, "ipAllocation": "Preserved"}}, "bmcIpAddress": nullPreservedIP},
		}
		calls := len(mockTemporalClient.Calls)
		rejected := send(t, items, http.StatusBadRequest)
		var failure struct {
			Data map[string]map[string]string `json:"data"`
		}
		require.NoError(t, json.Unmarshal(rejected.Body.Bytes(), &failure))
		assert.Equal(t, map[string]map[string]string{"1": {"bmcIpAddress": "cannot be combined with Preserved allocation on the HostBmc interface"}}, failure.Data)
		require.Len(t, mockTemporalClient.Calls, calls)
		for _, machine := range []*cdbm.ExpectedMachine{emPreserved, emNullPreserved} {
			stored, err := emDAO.Get(ctx, nil, machine.ID, nil, false)
			require.NoError(t, err)
			assert.Equal(t, machine.BmcIpAddress, stored.BmcIpAddress)
			assert.Empty(t, stored.Interfaces)
		}

		delete(items[1], "bmcIpAddress")
		accepted := send(t, items, http.StatusOK)
		require.Len(t, mockTemporalClient.Calls, calls+1)
		var returned []model.APIExpectedMachine
		require.NoError(t, json.Unmarshal(accepted.Body.Bytes(), &returned))
		require.Len(t, returned, len(items))
		responseIPs := make(map[uuid.UUID]*string)
		for _, machine := range returned {
			responseIPs[machine.ID] = machine.BmcIpAddress
		}
		wantIPs := map[uuid.UUID]*string{emPreserved.ID: &preservedIP, emNullPreserved.ID: nil}
		assert.Equal(t, wantIPs, responseIPs)
		for id, wantIP := range wantIPs {
			stored, err := emDAO.Get(ctx, nil, id, nil, false)
			require.NoError(t, err)
			assert.Equal(t, wantIP, stored.BmcIpAddress, id)
		}
		wireMACs := make(map[uuid.UUID]string)
		require.Len(t, capturedRequest.Patches, len(items))
		for _, patch := range capturedRequest.Patches {
			machine := patch.GetExpectedMachine()
			id, err := uuid.Parse(machine.GetId().GetValue())
			require.NoError(t, err)
			assert.Equal(t, []string{"host_nics"}, patch.GetUpdateMask().GetPaths(), id)
			assert.Nil(t, machine.BmcIpAddress, id)
			require.Len(t, machine.HostNics, 1)
			assert.Equal(t, corev1.ExpectedInterfaceIpAllocation_EXPECTED_INTERFACE_IP_ALLOCATION_PRESERVED, machine.HostNics[0].GetIpAllocation(), id)
			wireMACs[id] = machine.HostNics[0].GetMacAddress()
		}
		assert.Equal(t, map[uuid.UUID]string{emPreserved.ID: peerMAC, emNullPreserved.ID: emNullPreserved.BmcMacAddress}, wireMACs)

		// Omission must retain this machine's policy in REST without making
		// the Core request explicit.
		items[1]["interfaces"] = []map[string]string{{"macAddress": emNullPreserved.BmcMacAddress}}
		require.NoError(t, json.Unmarshal(send(t, items[1:], http.StatusOK).Body.Bytes(), &returned))
		require.Len(t, returned, 1)
		require.Equal(t, emNullPreserved.ID, returned[0].ID)
		require.Len(t, returned[0].Interfaces, 1)
		assert.Equal(t, cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationPreserved), returned[0].Interfaces[0].IPAllocation)
		require.Len(t, capturedRequest.Patches, 1)
		wireBMC := capturedRequest.Patches[0].GetExpectedMachine()
		require.Equal(t, emNullPreserved.ID.String(), wireBMC.GetId().GetValue())
		require.Len(t, wireBMC.HostNics, 1)
		assert.Nil(t, wireBMC.HostNics[0].IpAllocation)

		// Switch only the BMC back to an address. The peer's Preserved host NIC
		// must survive the bulk update even though it provided no interfaces.
		addressOnly := []map[string]interface{}{
			{"id": emPreserved.ID},
			{"id": emNullPreserved.ID, "bmcIpAddress": nullPreservedIP},
		}
		result := send(t, addressOnly, http.StatusOK)
		require.NoError(t, json.Unmarshal(result.Body.Bytes(), &returned))
		require.Len(t, returned, len(addressOnly))
		assert.ElementsMatch(t, []uuid.UUID{emPreserved.ID, emNullPreserved.ID}, []uuid.UUID{returned[0].ID, returned[1].ID})
		for _, machine := range returned {
			stored, err := emDAO.Get(ctx, nil, machine.ID, nil, false)
			require.NoError(t, err)
			require.Len(t, stored.Interfaces, 1)
			require.Len(t, machine.Interfaces, 1)
			if machine.ID == emNullPreserved.ID {
				assert.Equal(t, &nullPreservedIP, stored.Interfaces[0].FixedIP)
				assert.Nil(t, stored.Interfaces[0].IPAllocation)
				assert.Equal(t, &nullPreservedIP, machine.BmcIpAddress)
				assert.Equal(t, &nullPreservedIP, machine.Interfaces[0].FixedIP)
				assert.Nil(t, machine.Interfaces[0].IPAllocation)
			} else {
				assert.Equal(t, emPreserved.ID, machine.ID)
				assert.Equal(t, &peerMAC, stored.Interfaces[0].MacAddress)
				assert.Equal(t, cutil.GetPtr(cdbm.ExpectedInterfaceIPAllocationPreserved), stored.Interfaces[0].IPAllocation)
			}
		}
	})
}

func testDecodeExpectedComponentPatch(t *testing.T, request any, siteID string, target proto.Message) {
	t.Helper()
	proxied, ok := request.(grpcproxy.Request)
	require.True(t, ok)
	payload := proxied.RequestJSON
	if len(proxied.EncryptedSecrets) > 0 {
		var err error
		payload, err = grpcproxy.MergeSecrets(payload, cutil.DecryptData(proxied.EncryptedSecrets, siteID))
		require.NoError(t, err)
	}
	require.NoError(t, protojson.Unmarshal(payload, target))
}

// Check the captured handler request using the converter used for Temporal payloads.
// The workflow and Core call are covered by their owning packages.
func testExpectedComponentPatchSecrets(t *testing.T, request grpcproxy.Request, credentials ...string) {
	t.Helper()
	require.NotEmpty(t, request.EncryptedSecrets)
	payloads, err := swutil.NewTemporalDataConverter().ToPayloads(request)
	require.NoError(t, err)
	for _, credential := range credentials {
		assert.NotContains(t, string(request.RequestJSON), credential)
		for _, payload := range payloads.Payloads {
			assert.False(t, bytes.Contains(payload.Data, []byte(credential)), "Temporal request contains a plaintext credential")
		}
	}
}
