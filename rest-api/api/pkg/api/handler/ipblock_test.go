// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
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
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/middleware"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cdbu "github.com/NVIDIA/infra-controller/rest-api/db/pkg/util"
	cipam "github.com/NVIDIA/infra-controller/rest-api/ipam"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	sdk "github.com/NVIDIA/infra-controller/rest-api/sdk/standard"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	inventory "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/siteprefix"
	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
	"github.com/uptrace/bun/extra/bundebug"
	oteltrace "go.opentelemetry.io/otel/trace"
	tclient "go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
	tp "go.temporal.io/sdk/temporal"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"
)

func testIPBlockInitDB(t *testing.T) *cdb.Session {
	dbSession := cdbu.GetTestDBSession(t, false)
	dbSession.DB.AddQueryHook(bundebug.NewQueryHook(
		bundebug.WithEnabled(false),
		bundebug.FromEnv("BUNDEBUG"),
	))
	return dbSession
}

// reset the tables needed for ipBlock tests
func testIPBlockSetupSchema(t *testing.T, dbSession *cdb.Session) {
	// create Infrastructure Provider table
	err := dbSession.DB.ResetModel(context.Background(), (*cdbm.InfrastructureProvider)(nil))
	assert.Nil(t, err)
	// create Tenant table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Tenant)(nil))
	assert.Nil(t, err)
	// create Site table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Site)(nil))
	assert.Nil(t, err)
	// create Allocation table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Allocation)(nil))
	assert.Nil(t, err)
	// create AllocationConstraints table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.AllocationConstraint)(nil))
	assert.Nil(t, err)
	// create User table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.User)(nil))
	assert.Nil(t, err)
	// create Status Details table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.StatusDetail)(nil))
	assert.Nil(t, err)
	// create IPBlock table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.IPBlock)(nil))
	assert.Nil(t, err)
	// setup ipam table
	ipamStorage := cipam.NewBunStorage(dbSession.DB, nil)
	assert.Nil(t, ipamStorage.ApplyDbSchema())
	assert.Nil(t, ipamStorage.DeleteAllPrefixes(context.Background(), ""))
}

func testIPBlockBuildInfrastructureProvider(t *testing.T, dbSession *cdb.Session, name string, org string, user *cdbm.User) *cdbm.InfrastructureProvider {
	ipDAO := cdbm.NewInfrastructureProviderDAO(dbSession)
	ip, err := ipDAO.Create(context.Background(), nil, cdbm.InfrastructureProviderCreateInput{
		Name:        name,
		DisplayName: cutil.GetPtr("Test Infrastructure Provider"),
		Org:         org,
		CreatedBy:   user.ID,
	})
	assert.Nil(t, err)
	return ip
}

func testIPBlockBuildTenant(t *testing.T, dbSession *cdb.Session, name string, org string, user *cdbm.User) *cdbm.Tenant {
	tnDAO := cdbm.NewTenantDAO(dbSession)

	tn, err := tnDAO.Create(context.Background(), nil, cdbm.TenantCreateInput{
		Name:        name,
		DisplayName: cutil.GetPtr("Test Tenant"),
		Org:         org,
		CreatedBy:   user.ID,
	})
	assert.Nil(t, err)

	return tn
}

func testIPBlockBuildUser(t *testing.T, dbSession *cdb.Session, starfleetID string, orgs []string, roles []string) *cdbm.User {
	uDAO := cdbm.NewUserDAO(dbSession)

	OrgData := cdbm.OrgData{}
	for _, org := range orgs {
		OrgData[org] = cdbm.Org{
			ID:          123,
			Name:        org,
			DisplayName: org,
			OrgType:     "ENTERPRISE",
			Roles:       roles,
		}
	}

	u, err := uDAO.Create(
		context.Background(),
		nil,
		cdbm.UserCreateInput{
			AuxiliaryID: nil,
			StarfleetID: &starfleetID,
			Email:       cutil.GetPtr("jdoe@test.com"),
			FirstName:   cutil.GetPtr("John"),
			LastName:    cutil.GetPtr("Doe"),
			OrgData:     OrgData,
		},
	)
	assert.Nil(t, err)

	return u
}

func testIPBlockBuildIPBlock(t *testing.T, dbSession *cdb.Session, name string, site *cdbm.Site, ip *cdbm.InfrastructureProvider, tenantID *uuid.UUID, routingType, prefix string, blockSize int, protocolVersion string, fullGrant bool, status string, user *cdbm.User) *cdbm.IPBlock {
	ipbDAO := cdbm.NewIPBlockDAO(dbSession)
	ipb, err := ipbDAO.Create(
		context.Background(),
		nil,
		cdbm.IPBlockCreateInput{
			Name:                     name,
			SiteID:                   site.ID,
			InfrastructureProviderID: ip.ID,
			TenantID:                 tenantID,
			RoutingType:              routingType,
			Prefix:                   prefix,
			PrefixLength:             blockSize,
			ProtocolVersion:          protocolVersion,
			FullGrant:                fullGrant,
			Status:                   status,
			CreatedBy:                &user.ID,
		},
	)
	assert.Nil(t, err)
	return ipb
}

// testIPBlockBuildTenantSitePrefix creates a private Tenant SitePrefix. The
// unmanaged classification keeps it out of provider IP Block handlers.
func testIPBlockBuildTenantSitePrefix(t *testing.T, dbSession *cdb.Session, name string, site *cdbm.Site, ip *cdbm.InfrastructureProvider, tenant *cdbm.Tenant, prefix string, prefixLength int, status string, user *cdbm.User) *cdbm.IPBlock {
	t.Helper()
	sitePrefixID := uuid.New()
	ipBlock, err := cdbm.NewIPBlockDAO(dbSession).Create(context.Background(), nil, cdbm.IPBlockCreateInput{
		Name:                     name,
		SiteID:                   site.ID,
		InfrastructureProviderID: ip.ID,
		TenantID:                 &tenant.ID,
		SitePrefixID:             &sitePrefixID,
		Managed:                  cutil.GetPtr(false),
		RoutingType:              cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:                   prefix,
		PrefixLength:             prefixLength,
		ProtocolVersion:          cdbm.IPBlockProtocolVersionV4,
		Status:                   status,
		CreatedBy:                &user.ID,
	})
	require.NoError(t, err)
	return ipBlock
}

func testIPBlockBuildStatusDetail(t *testing.T, dbSession *cdb.Session, entityID string, status string) {
	sdDAO := cdbm.NewStatusDetailDAO(dbSession)
	ssd, err := sdDAO.Create(context.Background(), nil, cdbm.StatusDetailCreateInput{EntityID: entityID, Status: status, Message: nil})
	assert.Nil(t, err)
	assert.NotNil(t, ssd)
	assert.Equal(t, entityID, ssd.EntityID)
	assert.Equal(t, status, ssd.Status)
}

func testIPBlockBuildSite(t *testing.T, dbSession *cdb.Session, ip *cdbm.InfrastructureProvider, name string, status string, imEnabled bool, user *cdbm.User) *cdbm.Site {
	stDAO := cdbm.NewSiteDAO(dbSession)

	st, err := stDAO.Create(context.Background(), nil, cdbm.SiteCreateInput{
		Name:                          name,
		DisplayName:                   cutil.GetPtr("Test Site"),
		Description:                   cutil.GetPtr("Test Site Description"),
		Org:                           ip.Org,
		InfrastructureProviderID:      ip.ID,
		SiteControllerVersion:         cutil.GetPtr("1.0.0"),
		SiteAgentVersion:              cutil.GetPtr("1.0.0"),
		RegistrationToken:             cutil.GetPtr("1234-5678-9012-3456"),
		RegistrationTokenExpiration:   cutil.GetPtr(cdb.GetCurTime()),
		IsInfinityEnabled:             imEnabled,
		SerialConsoleHostname:         cutil.GetPtr("TestSshHostname"),
		IsSerialConsoleEnabled:        true,
		SerialConsoleIdleTimeout:      cutil.GetPtr(30),
		SerialConsoleMaxSessionLength: cutil.GetPtr(60),
		Status:                        status,
		CreatedBy:                     user.ID,
	})
	assert.Nil(t, err)

	return st
}

func testIPBlockBuildAllocation(t *testing.T, dbSession *cdb.Session, st *cdbm.Site, tn *cdbm.Tenant, name string, user *cdbm.User) *cdbm.Allocation {
	alDAO := cdbm.NewAllocationDAO(dbSession)

	createInput := cdbm.AllocationCreateInput{
		Name:                     name,
		Description:              cutil.GetPtr("Test Allocation Description"),
		InfrastructureProviderID: st.InfrastructureProviderID,
		TenantID:                 tn.ID,
		SiteID:                   st.ID,
		Status:                   cdbm.AllocationStatusPending,
		CreatedBy:                user.ID,
	}
	al, err := alDAO.Create(context.Background(), nil, createInput)
	assert.Nil(t, err)

	return al
}

func testIPBlockBuildAllocationConstraint(t *testing.T, dbSession *cdb.Session, allocationID uuid.UUID, resourceType string, resourceTypeID uuid.UUID, constraintType string, constraintValue int, derivedResourceID *uuid.UUID, createdBy uuid.UUID) *cdbm.AllocationConstraint {
	alcDAO := cdbm.NewAllocationConstraintDAO(dbSession)

	alc, err := alcDAO.Create(context.Background(), nil, cdbm.AllocationConstraintCreateInput{
		AllocationID: allocationID, ResourceType: resourceType, ResourceTypeID: resourceTypeID,
		ConstraintType: constraintType, ConstraintValue: constraintValue,
		DerivedResourceID: derivedResourceID, CreatedBy: createdBy,
	})
	assert.Nil(t, err)

	return alc
}

func TestCreateIPBlockHandler_Handle(t *testing.T) {
	t.Run("tenant operation logs", func(t *testing.T) { checkTenantIPBlockLogs(t, http.MethodPost, "Create") })
	t.Run("tenant lifecycle", func(t *testing.T) { checkTenantIPBlockLifecycle(t, http.MethodPost) })
	t.Run("tenant dispatch", func(t *testing.T) {
		checkTenantIPBlockDispatch(t, http.MethodPost)
	})
	ctx := context.Background()
	dbSession := testIPBlockInitDB(t)
	defer dbSession.Close()

	testIPBlockSetupSchema(t, dbSession)

	// Add user entry
	ipOrg1 := "test-ip-org-1"
	ipOrg2 := "test-ip-org-2"
	ipOrg3 := "test-ip-org-3"

	tnOrg1 := "test-tn-org-1"
	tnOrg2 := "test-tn-org-2"

	orgRoles := []string{authz.ProviderAdminRole}

	user := testIPBlockBuildUser(t, dbSession, "TestIPBlockHandler_Create", []string{ipOrg1, ipOrg2, ipOrg3, tnOrg1, tnOrg2}, orgRoles)
	ip := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp", ipOrg1, user)
	assert.NotNil(t, ip)
	ip2 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp2", ipOrg2, user)
	assert.NotNil(t, ip2)
	site := testIPBlockBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusRegistered, true, user)
	assert.NotNil(t, site)
	site2 := testIPBlockBuildSite(t, dbSession, ip2, "testSite2", cdbm.SiteStatusRegistered, true, user)
	assert.NotNil(t, site2)
	testIPBlockBuildIPBlock(t, dbSession, "existing-ipv6", site, ip, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "2001:db8:1::", 64, cdbm.IPBlockProtocolVersionV6, false, cdbm.IPBlockStatusReady, user)

	prefLen24 := 24
	prefLen19 := 19
	prefLen15 := 15

	okBody1, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "test1",
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:          "192.168.0.0",
		PrefixLength:    prefLen24,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)
	okBodyUsePrefixLength, err := json.Marshal(map[string]any{
		"name":            "test-with-prefix-len",
		"siteId":          site.ID.String(),
		"routingType":     cdbm.IPBlockRoutingTypeDatacenterOnly,
		"prefix":          "192.169.0.0",
		"prefixLength":    prefLen24,
		"protocolVersion": cdbm.IPBlockProtocolVersionV4,
		"managed":         false,
	})
	assert.Nil(t, err)
	okBody2, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "test2",
		SiteID:          site2.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:          "192.168.0.0",
		PrefixLength:    prefLen24,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)
	errBodyNameClash, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "test1",
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:          "192.168.1.0",
		PrefixLength:    prefLen24,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)
	okBody3, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "test-3",
		Labels:          map[string]string{"owner": "networking"},
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:          "192.168.1.0",
		PrefixLength:    prefLen24,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)
	errDoesntValidate, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "test4",
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:          "badprefix",
		PrefixLength:    prefLen24,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)

	errBadSiteID, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "test5",
		SiteID:          uuid.New().String(),
		RoutingType:     cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:          "192.168.0.0",
		PrefixLength:    prefLen24,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)

	errIPPrefixClash, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "test6",
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:          "192.168.0.0",
		PrefixLength:    prefLen24,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)
	publicSamePrefix, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "public-same-prefix",
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypePublic,
		Prefix:          "192.168.0.0",
		PrefixLength:    prefLen24,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)
	publicOverlappingPrefix, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "public-overlapping-prefix",
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypePublic,
		Prefix:          "192.168.0.0",
		PrefixLength:    25,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)
	lockBusyBody, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "site-fabric-lock-busy",
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypePublic,
		Prefix:          "192.172.0.0",
		PrefixLength:    prefLen24,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)
	errBody1, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "errortest",
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:          "10.254.0.0",
		PrefixLength:    prefLen15,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)
	errBody2, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "errortest",
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:          "100.100.11.11",
		PrefixLength:    prefLen19,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4})
	assert.Nil(t, err)

	okBodyIPv6, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "expanded-ipv6",
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:          "2001:0DB8:0:0:0:0:0:0",
		PrefixLength:    64,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV6,
	})
	require.NoError(t, err)
	errBodyIPv6PrefixClash, err := json.Marshal(&model.APIIPBlockCreateRequest{
		Name:            "duplicate-ipv6",
		SiteID:          site.ID.String(),
		RoutingType:     cdbm.IPBlockRoutingTypeDatacenterOnly,
		Prefix:          "2001:0DB8:0001:0:0:0:0:0",
		PrefixLength:    64,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV6,
	})
	require.NoError(t, err)

	cfg := common.GetTestConfig()
	tempClient := &tmocks.Client{}
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
	// An IPAM entry without an IP Block, so only IPAM can reject an overlapping range.
	_, err = ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, "10.254.0.0", 16, cdbm.IPBlockRoutingTypeDatacenterOnly, ip.ID.String(), site.ID.String())
	require.NoError(t, err)

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name               string
		reqOrgName         string
		reqBody            []byte
		user               *cdbm.User
		paramNamespace     string
		paramCIDR          string
		expectedErr        bool
		expectedStatus     int
		expectedIpam       bool
		expectedIpamErrMsg string
		expectedErrorText  string
		expectedPrefix     string
		expectedLabels     map[string]string
		expectMessage      *string
		verifyChildSpanner bool
		holdSiteFabricLock bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     ipOrg1,
			reqBody:        okBody1,
			user:           nil,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			reqBody:        okBody1,
			user:           user,
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when request body doesnt bind",
			reqOrgName:     ipOrg1,
			reqBody:        []byte("SomeNonJsonBody"),
			user:           user,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when request doesnt validate",
			reqOrgName:     ipOrg1,
			reqBody:        errDoesntValidate,
			user:           user,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when site in request doesnt exist",
			reqOrgName:     ipOrg1,
			reqBody:        errBadSiteID,
			user:           user,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when infrastructureProvider doesnt exist for org",
			reqOrgName:     ipOrg3,
			reqBody:        okBody1,
			user:           user,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when org has no infrastructure provider",
			reqOrgName:     ipOrg3,
			reqBody:        okBody1,
			user:           user,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when infrastructure in requestSite does not match that in org",
			reqOrgName:     ipOrg1,
			reqBody:        okBody2,
			user:           user,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:               "success case in one infrastructure provider",
			reqOrgName:         ipOrg1,
			reqBody:            okBody1,
			user:               user,
			expectedErr:        false,
			expectedStatus:     http.StatusCreated,
			paramNamespace:     ipam.GetIpamNamespaceForIPBlock(ctx, cdbm.IPBlockRoutingTypeDatacenterOnly, ip.ID.String(), site.ID.String()),
			paramCIDR:          ipam.GetCidrForIPBlock(ctx, "192.168.0.1", 24),
			expectedIpam:       true,
			expectedLabels:     map[string]string{},
			expectMessage:      cutil.GetPtr("IP Block is ready for use"),
			verifyChildSpanner: true,
		},
		{
			name:           "provider create accepts prefix length and ignores managed",
			reqOrgName:     ipOrg1,
			reqBody:        okBodyUsePrefixLength,
			user:           user,
			expectedErr:    false,
			expectedStatus: http.StatusCreated,
			paramNamespace: ipam.GetIpamNamespaceForIPBlock(ctx, cdbm.IPBlockRoutingTypeDatacenterOnly, ip.ID.String(), site.ID.String()),
			paramCIDR:      ipam.GetCidrForIPBlock(ctx, "192.169.0.1", 24),
			expectedIpam:   true,
			expectMessage:  cutil.GetPtr("IP Block is ready for use"),
		},
		{
			name:           "success with expanded uppercase IPv6 prefix",
			reqOrgName:     ipOrg1,
			reqBody:        okBodyIPv6,
			user:           user,
			expectedStatus: http.StatusCreated,
			paramNamespace: ipam.GetIpamNamespaceForIPBlock(ctx, cdbm.IPBlockRoutingTypeDatacenterOnly, ip.ID.String(), site.ID.String()),
			paramCIDR:      "2001:db8::/64",
			expectedPrefix: "2001:db8::",
		},
		{
			name:              "error when equivalent IPv6 prefix already exists",
			reqOrgName:        ipOrg1,
			reqBody:           errBodyIPv6PrefixClash,
			user:              user,
			expectedErr:       true,
			expectedStatus:    http.StatusConflict,
			expectedErrorText: "IPBlock with prefix: 2001:db8:1:: and prefix_length: 64",
		},
		{
			name:              "error when ip prefix clashes in same infrastructure provider",
			reqOrgName:        ipOrg1,
			reqBody:           errIPPrefixClash,
			user:              user,
			expectedErr:       true,
			expectedStatus:    http.StatusConflict,
			expectedErrorText: "IPBlock with prefix: 192.168.0.0 and prefix_length: 24",
		},
		{
			name:              "error when the same prefix uses another routing type",
			reqOrgName:        ipOrg1,
			reqBody:           publicSamePrefix,
			user:              user,
			expectedErr:       true,
			expectedStatus:    http.StatusConflict,
			expectedErrorText: "IPBlock with prefix: 192.168.0.0 and prefix_length: 24",
		},
		{
			name:              "error when the prefix overlaps an IP Block of another routing type",
			reqOrgName:        ipOrg1,
			reqBody:           publicOverlappingPrefix,
			user:              user,
			expectedErr:       true,
			expectedStatus:    http.StatusConflict,
			expectedErrorText: "overlaps DatacenterOnly IPBlock with prefix: 192.168.0.0 and prefix_length: 24",
		},
		{
			name:               "conflict while Site fabric IP Blocks are being updated",
			reqOrgName:         ipOrg1,
			reqBody:            lockBusyBody,
			user:               user,
			expectedErr:        true,
			expectedStatus:     http.StatusConflict,
			expectedErrorText:  "Site fabric IP Blocks are being updated; retry the request",
			holdSiteFabricLock: true,
		},
		{
			name:           "error when ip prefix does not match block size",
			reqOrgName:     ipOrg1,
			reqBody:        errBody2,
			user:           user,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectMessage:  cutil.GetPtr("prefix should have 13 right most bits zeroed to match block size, e.g. 100.100.0.0"),
		},
		{
			name:           "success when ip prefix clashes for another infrastructure provider",
			reqOrgName:     ipOrg2,
			reqBody:        okBody2,
			user:           user,
			expectedErr:    false,
			expectedStatus: http.StatusCreated,
			paramNamespace: ipam.GetIpamNamespaceForIPBlock(ctx, cdbm.IPBlockRoutingTypeDatacenterOnly, ip2.ID.String(), site2.ID.String()),
			paramCIDR:      ipam.GetCidrForIPBlock(ctx, "192.168.0.0", 24),
			expectedIpam:   true,
		},
		{
			name:               "error due to name clash in same infrastructure provider",
			reqOrgName:         ipOrg1,
			reqBody:            errBodyNameClash,
			user:               user,
			expectedErr:        true,
			expectedStatus:     http.StatusConflict,
			paramNamespace:     ipam.GetIpamNamespaceForIPBlock(ctx, cdbm.IPBlockRoutingTypeDatacenterOnly, ip.ID.String(), site.ID.String()),
			paramCIDR:          ipam.GetCidrForIPBlock(ctx, "192.168.1.0", 24),
			expectedIpamErrMsg: "Failed",
		},
		{
			name:           "success with another prefix in same infrastructure provider",
			reqOrgName:     ipOrg1,
			reqBody:        okBody3,
			user:           user,
			expectedErr:    false,
			expectedStatus: http.StatusCreated,
			paramNamespace: ipam.GetIpamNamespaceForIPBlock(ctx, cdbm.IPBlockRoutingTypeDatacenterOnly, ip.ID.String(), site.ID.String()),
			paramCIDR:      ipam.GetCidrForIPBlock(ctx, "192.168.1.0", 24),
			expectedIpam:   true,
			expectedLabels: map[string]string{"owner": "networking"},
		},
		{
			name:               "error creating ipam entry",
			reqOrgName:         ipOrg1,
			reqBody:            errBody1,
			user:               user,
			expectedErr:        true,
			expectedStatus:     http.StatusConflict,
			paramNamespace:     ipam.GetIpamNamespaceForIPBlock(ctx, cdbm.IPBlockRoutingTypeDatacenterOnly, ip.ID.String(), site.ID.String()),
			paramCIDR:          ipam.GetCidrForIPBlock(ctx, "10.254.0.0", 16),
			expectedIpam:       true,
			expectedIpamErrMsg: "Could not create IPAM entry for IPBlock. Details: 10.254.0.0/15 overlaps 10.254.0.0/16",
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.NotEqual(t, tc.name, "")
			if tc.holdSiteFabricLock {
				lockingTx, err := cdb.BeginTx(ctx, dbSession, nil)
				require.NoError(t, err)
				t.Cleanup(func() {
					assert.NoError(t, lockingTx.Rollback())
				})
				require.NoError(t, lockingTx.AcquireAdvisoryLock(
					ctx,
					cdbm.SiteFabricIPBlockLockID(site.InfrastructureProviderID, site.ID),
					false,
				))
			}
			// Setup echo server/context
			e := echo.New()
			req := httptest.NewRequest(http.MethodPost, "/", bytes.NewReader(tc.reqBody))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			ec.SetParamNames("orgName")
			ec.SetParamValues(tc.reqOrgName)
			if tc.user != nil {
				ec.Set("user", tc.user)
			}

			ec.SetRequest(ec.Request().WithContext(ctx))

			cipbh := CreateIPBlockHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
			}
			err := cipbh.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusCreated)
			assert.Equal(t, tc.expectedStatus, rec.Code)
			if !tc.expectedErr {
				rsp := &model.APIIPBlock{}
				err := json.Unmarshal(rec.Body.Bytes(), rsp)
				assert.Nil(t, err)
				// validate the status
				assert.Equal(t, rsp.Status, cdbm.IPBlockStatusReady)
				assert.True(t, rsp.Managed)
				// validate response fields
				assert.Equal(t, len(rsp.StatusHistory), 1)
				// validate message fields
				if tc.expectMessage != nil {
					assert.Equal(t, rsp.StatusHistory[0].Message, tc.expectMessage)
				}
				if tc.expectedPrefix != "" {
					assert.Equal(t, tc.expectedPrefix, rsp.Prefix)
					ipBlockID, err := uuid.Parse(rsp.ID)
					require.NoError(t, err)
					storedIPBlock, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, ipBlockID, nil)
					require.NoError(t, err)
					assert.Equal(t, tc.expectedPrefix, storedIPBlock.Prefix)
					_, err = ipamStorage.ReadPrefix(ctx, tc.paramCIDR, tc.paramNamespace)
					require.NoError(t, err)
				}
				if tc.expectedLabels != nil {
					assert.Equal(t, model.APILabels(tc.expectedLabels), rsp.Labels)
					storedIPBlock, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(rsp.ID), nil)
					require.NoError(t, err)
					assert.Equal(t, cdbm.Labels(tc.expectedLabels), storedIPBlock.Labels)
				}
				// validate ipam exists
				if tc.expectedIpam {
					ipamer := cipam.NewWithStorage(ipamStorage)
					ipamer.SetNamespace(tc.paramNamespace)
					pref := ipamer.PrefixFrom(ctx, tc.paramCIDR)
					assert.NotNil(t, pref)
					assert.Equal(t, pref.Namespace, tc.paramNamespace)
				}
			} else {
				fmt.Printf("error message body : %s", rec.Body.Bytes())
				if tc.expectedErrorText != "" {
					assert.Contains(t, rec.Body.String(), tc.expectedErrorText)
				}
				if tc.expectedIpam && tc.expectedIpamErrMsg != "" {
					assert.Contains(t, rec.Body.String(), tc.expectedIpamErrMsg)
				}
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}
}

func TestUpdateIPBlockHandler_Handle(t *testing.T) {
	t.Run("tenant lifecycle", func(t *testing.T) { checkTenantIPBlockLifecycle(t, http.MethodPatch) })
	t.Run("tenant operation logs", func(t *testing.T) { checkTenantIPBlockLogs(t, http.MethodPatch, "Update") })
	t.Run("tenant dispatch", func(t *testing.T) {
		checkTenantIPBlockDispatch(t, http.MethodPatch)
	})
	ctx := context.Background()
	dbSession := testIPBlockInitDB(t)
	defer dbSession.Close()

	testIPBlockSetupSchema(t, dbSession)

	// Add user entry
	ipOrg1 := "test-ip-org-1"
	ipOrg2 := "test-ip-org-2"
	ipOrg3 := "test-ip-org-3"
	orgRoles := []string{authz.ProviderAdminRole}
	user := testIPBlockBuildUser(t, dbSession, "TestIPBlockHandler_Update", []string{ipOrg1, ipOrg2, ipOrg3}, orgRoles)

	ip := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp", ipOrg1, user)
	assert.NotNil(t, ip)
	ip2 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp2", ipOrg2, user)
	assert.NotNil(t, ip2)

	site := testIPBlockBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusRegistered, true, user)
	assert.NotNil(t, site)
	site2 := testIPBlockBuildSite(t, dbSession, ip2, "testSite2", cdbm.SiteStatusRegistered, true, user)
	assert.NotNil(t, site2)

	ipb1 := testIPBlockBuildIPBlock(t, dbSession, "testDel1", site, ip, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, user)
	assert.NotNil(t, ipb1)
	testIPBlockBuildStatusDetail(t, dbSession, ipb1.ID.String(), cdbm.IPBlockStatusPending)
	ipb3 := testIPBlockBuildIPBlock(t, dbSession, "testDel2", site, ip, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.2.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, user)
	assert.NotNil(t, ipb3)

	ipb2 := testIPBlockBuildIPBlock(t, dbSession, "testDel2", site2, ip2, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, user)
	assert.NotNil(t, ipb2)
	testIPBlockBuildStatusDetail(t, dbSession, ipb2.ID.String(), cdbm.IPBlockStatusPending)
	tenant := testIPBlockBuildTenant(t, dbSession, "private-tenant", "private-tenant", user)
	tenantSitePrefix := testIPBlockBuildTenantSitePrefix(t, dbSession, "private-site-prefix", site, ip, tenant, "10.202.0.0", 24, cdbm.IPBlockStatusReady, user)
	// REST owns labels on SitePrefix-linked roots, so they are editable like any other root.
	linkedRoot, err := cdbm.NewIPBlockDAO(dbSession).Create(ctx, nil, cdbm.IPBlockCreateInput{
		Name: "linked-root", SiteID: site.ID, InfrastructureProviderID: ip.ID, SitePrefixID: cutil.GetPtr(uuid.New()),
		Labels:      map[string]string{"owner": "networking", "environment": "production"},
		RoutingType: cdbm.IPBlockRoutingTypeDatacenterOnly, Prefix: "10.203.0.0", PrefixLength: 16,
		ProtocolVersion: cdbm.IPBlockProtocolVersionV4, Status: cdbm.IPBlockStatusReady, CreatedBy: &user.ID,
	})
	require.NoError(t, err)
	testIPBlockBuildStatusDetail(t, dbSession, linkedRoot.ID.String(), cdbm.IPBlockStatusReady)

	errBody1, err := json.Marshal(model.APIIPBlockUpdateRequest{Name: cutil.GetPtr("a")})
	assert.Nil(t, err)
	errBodyLabels, err := json.Marshal(model.APIIPBlockUpdateRequest{Labels: map[string]string{"": "networking"}})
	assert.Nil(t, err)
	replaceLabelsBody, err := json.Marshal(model.APIIPBlockUpdateRequest{Labels: map[string]string{"environment": "staging"}})
	assert.Nil(t, err)
	omitLabelsBody, err := json.Marshal(model.APIIPBlockUpdateRequest{Name: cutil.GetPtr("linked-root-renamed")})
	assert.Nil(t, err)
	clearLabelsBody, err := json.Marshal(model.APIIPBlockUpdateRequest{Labels: map[string]string{}})
	assert.Nil(t, err)

	errBodyNameClash, err := json.Marshal(model.APIIPBlockUpdateRequest{Name: cutil.GetPtr("testDel2")})
	assert.Nil(t, err)
	okBody1, err := json.Marshal(model.APIIPBlockUpdateRequest{Name: cutil.GetPtr("UpdatedName1")})
	assert.Nil(t, err)
	okBody2, err := json.Marshal(model.APIIPBlockUpdateRequest{Name: cutil.GetPtr("UpdatedName2"), Description: cutil.GetPtr("UpdatedDesc2")})
	assert.Nil(t, err)

	cfg := common.GetTestConfig()
	tempClient := &tmocks.Client{}

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name               string
		reqOrgName         string
		reqBody            []byte
		user               *cdbm.User
		ipbID              string
		expectedErr        bool
		expectedStatus     int
		expectedName       string
		expectedDesc       *string
		expectedLabels     map[string]string
		verifyChildSpanner bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     ipOrg1,
			reqBody:        okBody1,
			user:           nil,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			reqBody:        okBody1,
			user:           user,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when reqBody doesnt bind",
			reqOrgName:     ipOrg1,
			reqBody:        []byte("BadBody"),
			user:           user,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when reqBody json doesnt validate",
			reqOrgName:     ipOrg1,
			reqBody:        errBody1,
			user:           user,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified org does not have infrastructure provider",
			reqOrgName:     ipOrg3,
			reqBody:        okBody1,
			user:           user,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified org does not have infrastructure provider matching the one in ipblock",
			reqOrgName:     ipOrg2,
			reqBody:        okBody1,
			user:           user,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when specified ipblock id is invalid uuid",
			reqOrgName:     ipOrg1,
			reqBody:        okBody1,
			user:           user,
			ipbID:          "bad$uuid",
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified ipblock doesnt exist",
			reqOrgName:     ipOrg1,
			reqBody:        okBody1,
			user:           user,
			ipbID:          uuid.New().String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error due to name clash",
			reqOrgName:     ipOrg1,
			reqBody:        errBodyNameClash,
			user:           user,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusConflict,
		},
		{
			name:           "provider cannot update a Tenant SitePrefix",
			reqOrgName:     ipOrg1,
			reqBody:        okBody1,
			user:           user,
			ipbID:          tenantSitePrefix.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:               "provider rename accepts an unknown field",
			reqOrgName:         ipOrg1,
			reqBody:            []byte(`{"name":"UpdatedName1","prefix":"10.30.0.0"}`),
			user:               user,
			ipbID:              ipb1.ID.String(),
			expectedErr:        false,
			expectedStatus:     http.StatusOK,
			expectedName:       "UpdatedName1",
			expectedDesc:       nil,
			verifyChildSpanner: true,
		},
		{
			name:           "success case 2",
			reqOrgName:     ipOrg2,
			reqBody:        okBody2,
			user:           user,
			ipbID:          ipb2.ID.String(),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedName:   "UpdatedName2",
			expectedDesc:   cutil.GetPtr("UpdatedDesc2"),
		},
		{
			name:           "error when a label key is empty",
			reqOrgName:     ipOrg1,
			reqBody:        errBodyLabels,
			user:           user,
			ipbID:          linkedRoot.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "replaces labels on a SitePrefix-linked root",
			reqOrgName:     ipOrg1,
			reqBody:        replaceLabelsBody,
			user:           user,
			ipbID:          linkedRoot.ID.String(),
			expectedStatus: http.StatusOK,
			expectedName:   "linked-root",
			expectedLabels: map[string]string{"environment": "staging"},
		},
		{
			name:           "keeps labels when the request omits them",
			reqOrgName:     ipOrg1,
			reqBody:        omitLabelsBody,
			user:           user,
			ipbID:          linkedRoot.ID.String(),
			expectedStatus: http.StatusOK,
			expectedName:   "linked-root-renamed",
			expectedLabels: map[string]string{"environment": "staging"},
		},
		{
			name:           "clears labels with an empty object",
			reqOrgName:     ipOrg1,
			reqBody:        clearLabelsBody,
			user:           user,
			ipbID:          linkedRoot.ID.String(),
			expectedStatus: http.StatusOK,
			expectedName:   "linked-root-renamed",
			expectedLabels: map[string]string{},
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.NotEqual(t, tc.name, "")
			// Setup echo server/context
			e := echo.New()
			req := httptest.NewRequest(http.MethodPost, "/", bytes.NewReader(tc.reqBody))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			names := []string{"orgName", "id"}
			ec.SetParamNames(names...)
			values := []string{tc.reqOrgName, tc.ipbID}
			ec.SetParamValues(values...)
			if tc.user != nil {
				ec.Set("user", tc.user)
			}

			ec.SetRequest(ec.Request().WithContext(ctx))

			tah := UpdateIPBlockHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
			}
			var previousUpdated time.Time
			if !tc.expectedErr {
				predecessor, getErr := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(tc.ipbID), nil)
				require.NoError(t, getErr)
				previousUpdated = predecessor.Updated
			}
			err := tah.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusOK)
			assert.Equal(t, tc.expectedStatus, rec.Code)
			if !tc.expectedErr {
				rsp := &model.APIIPBlock{}
				err := json.Unmarshal(rec.Body.Bytes(), rsp)
				assert.Nil(t, err)
				// validate response fields
				assert.Equal(t, 1, len(rsp.StatusHistory))
				assert.Equal(t, tc.expectedName, rsp.Name)
				if tc.expectedDesc != nil {
					assert.Equal(t, *tc.expectedDesc, *rsp.Description)
				}
				if tc.expectedLabels != nil {
					assert.Equal(t, model.APILabels(tc.expectedLabels), rsp.Labels)
					stored, getErr := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(tc.ipbID), nil)
					require.NoError(t, getErr)
					assert.Equal(t, cdbm.Labels(tc.expectedLabels), stored.Labels)
				}
				assert.False(t, rsp.Updated.Equal(previousUpdated), "updated timestamp did not change: previous=%v actual=%v", previousUpdated, rsp.Updated)
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}
	// A scoped 404 must leave the private record untouched. Read it without the
	// handler filter to distinguish hiding it from accidentally updating it.
	tenantSitePrefixAfter, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, tenantSitePrefix.ID, nil)
	require.NoError(t, err)
	assert.Equal(t, "private-site-prefix", tenantSitePrefixAfter.Name)
}

func TestIPBlockHandler_Get(t *testing.T) {
	ctx := context.Background()
	dbSession := testIPBlockInitDB(t)
	defer dbSession.Close()

	testIPBlockSetupSchema(t, dbSession)

	// ipam storage
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)

	// Add user entry
	ipOrg1 := "test-ip-org-1"
	ipOrg2 := "test-ip-org-2"
	ipOrg3 := "test-ip-org-3"
	ipOrg5 := "test-ip-org-5"
	ipRoles := []string{authz.ProviderAdminRole}
	ipvRoles := []string{authz.ProviderViewerRole}

	ipu := testIPBlockBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg1, ipOrg2, ipOrg3, ipOrg5}, ipRoles)
	ipuv := testIPBlockBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg1, ipOrg2, ipOrg3, ipOrg5}, ipvRoles)

	tnOrg1 := "test-tn-org-1"
	tnOrg2 := "test-tn-org-2"
	tnRoles := []string{authz.TenantAdminRole}

	tnu := testIPBlockBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg1, tnOrg2}, tnRoles)

	ip := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp", ipOrg1, ipu)
	assert.NotNil(t, ip)
	ip2 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp2", ipOrg2, ipu)
	assert.NotNil(t, ip2)
	ip3 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp3", ipOrg3, ipu)
	assert.NotNil(t, ip3)
	site := testIPBlockBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site)
	site2 := testIPBlockBuildSite(t, dbSession, ip2, "testSite2", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site2)
	site3 := testIPBlockBuildSite(t, dbSession, ip3, "testSite3", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site3)

	tn := testIPBlockBuildTenant(t, dbSession, "testTenant", tnOrg1, tnu)
	assert.NotNil(t, tn)
	tn2 := testIPBlockBuildTenant(t, dbSession, "testTenant2", tnOrg2, tnu)
	assert.NotNil(t, tn2)
	tn3 := testIPBlockBuildTenant(t, dbSession, "testTenant3", ipOrg1, tnu)
	assert.NotNil(t, tn2)

	ipb1 := testIPBlockBuildIPBlock(t, dbSession, "test1", site, ip, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, ipu)
	assert.NotNil(t, ipb1)

	parentPref1, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb1.Prefix, ipb1.PrefixLength, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref1)

	testIPBlockBuildStatusDetail(t, dbSession, ipb1.ID.String(), cdbm.IPBlockStatusPending)
	ipb2 := testIPBlockBuildIPBlock(t, dbSession, "test2", site2, ip2, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, true, cdbm.IPBlockStatusPending, ipu)
	assert.NotNil(t, ipb2)

	parentPref2, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb2.Prefix, ipb2.PrefixLength, ipb2.RoutingType, ipb2.InfrastructureProviderID.String(), ipb2.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref2)

	ipb3 := testIPBlockBuildIPBlock(t, dbSession, "test3", site3, ip3, cutil.GetPtr(tn.ID), cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.3.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, ipu)
	assert.NotNil(t, ipb3)
	testIPBlockBuildStatusDetail(t, dbSession, ipb3.ID.String(), cdbm.IPBlockStatusPending)

	childPref1, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb3.Prefix, ipb3.PrefixLength, ipb3.RoutingType, ipb3.InfrastructureProviderID.String(), ipb3.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, childPref1)

	ipb4 := testIPBlockBuildIPBlock(t, dbSession, "test3", site3, ip3, cutil.GetPtr(tn2.ID), cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.3.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, ipu)
	assert.NotNil(t, ipb4)

	ipb5 := testIPBlockBuildIPBlock(t, dbSession, "test5", site, ip, cutil.GetPtr(tn3.ID), cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, ipu)
	assert.NotNil(t, ipb5)
	testIPBlockBuildStatusDetail(t, dbSession, ipb5.ID.String(), cdbm.IPBlockStatusPending)
	tenantSitePrefix := testIPBlockBuildTenantSitePrefix(t, dbSession, "private-site-prefix", site, ip, tn, "10.201.0.0", 24, cdbm.IPBlockStatusPending, tnu)

	alloc := testIPBlockBuildAllocation(t, dbSession, site3, tn, "testAlloc", ipu)
	allocConstraint := testIPBlockBuildAllocationConstraint(t, dbSession, alloc.ID, cdbm.AllocationResourceTypeIPBlock, ipb3.ID, cdbm.AllocationConstraintTypeOnDemand, 10, nil, ipu.ID)
	assert.NotNil(t, allocConstraint)

	// Generate data for service account org
	sOrg := "test-service-org"
	sRoles := []string{authz.ProviderAdminRole, authz.TenantAdminRole}
	su := testSiteBuildUser(t, dbSession, uuid.NewString(), sOrg, sRoles)
	sip := testSiteBuildInfrastructureProvider(t, dbSession, "Test Service Provider", sOrg, su)
	stn := testSiteBuildTenant(t, dbSession, "Test Service Tenant", sOrg, su)

	ss := testSiteBuildSite(t, dbSession, sip, "test-service-site", cdbm.SiteStatusRegistered, su, nil, nil, nil)
	common.TestBuildTenantSite(t, dbSession, stn, ss, su)

	sipb := testIPBlockBuildIPBlock(t, dbSession, "site-prefix-1", ss, sip, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "172.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, true, cdbm.IPBlockStatusPending, su)
	assert.NotNil(t, sipb)
	common.TestBuildStatusDetail(t, dbSession, sipb.ID.String(), cdbm.IPBlockStatusReady, cutil.GetPtr("IP Block is ready for use"))

	sipbprefix, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, sipb.Prefix, sipb.PrefixLength, sipb.RoutingType, sipb.InfrastructureProviderID.String(), sipb.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, sipbprefix)

	sa := testIPBlockBuildAllocation(t, dbSession, site, tn, fmt.Sprintf("tenant-ip-allocation-%s", sipb.Name), ipu)
	sac := testIPBlockBuildAllocationConstraint(t, dbSession, sa.ID, cdbm.AllocationResourceTypeIPBlock, sipb.ID, cdbm.AllocationConstraintTypeReserved, 24, nil, ipu.ID)
	assert.NotNil(t, sac)

	dsipb := testIPBlockBuildIPBlock(t, dbSession, "tenant-prefix-1", ss, sip, &stn.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "172.168.2.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, su)
	assert.NotNil(t, dsipb)
	common.TestBuildStatusDetail(t, dbSession, dsipb.ID.String(), cdbm.IPBlockStatusReady, cutil.GetPtr("IP Block is ready for use"))

	dsipbprefix, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, dsipb.Prefix, dsipb.PrefixLength, dsipb.RoutingType, dsipb.InfrastructureProviderID.String(), dsipb.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, dsipbprefix)

	cfg := common.GetTestConfig()
	tempClient := &tmocks.Client{}

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name                              string
		reqOrgName                        string
		user                              *cdbm.User
		ipbID                             string
		queryIncludeProviderRelation      *string
		queryIncludeTenantRelation        *string
		queryIncludeSiteRelation          *string
		queryIncludeUsageStats            *string
		expectedErr                       bool
		expectedIpam                      bool
		expectPerfUsage                   *cipam.Usage
		expectedStatus                    int
		expectedID                        string
		expectedStatusDetailsCnt          int
		expectedInfrastructureProviderOrg *string
		expectedSiteName                  *string
		expectedTenantOrg                 *string
		verifyChildSpanner                bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     ipOrg1,
			user:           nil,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			user:           ipu,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when IP Block id is not a valid uuid",
			reqOrgName:     tnOrg1,
			user:           tnu,
			ipbID:          "bad#uuid$str",
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when IP Block does not exist for ID",
			reqOrgName:     tnOrg1,
			user:           tnu,
			ipbID:          uuid.New().String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when Infrastructure Provider was not initialized for org",
			reqOrgName:     ipOrg5,
			user:           ipu,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when IP Block is not associated with Provider",
			reqOrgName:     ipOrg1,
			user:           ipu,
			ipbID:          ipb2.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when IP Block is not associated with Tenant",
			reqOrgName:     tnOrg1,
			user:           tnu,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "provider cannot retrieve a Tenant SitePrefix",
			reqOrgName:     ipOrg1,
			user:           ipu,
			ipbID:          tenantSitePrefix.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "tenant can retrieve its own SitePrefix through the IP Block API",
			reqOrgName:     tnOrg1,
			user:           tnu,
			ipbID:          tenantSitePrefix.ID.String(),
			expectedID:     tenantSitePrefix.ID.String(),
			expectedStatus: http.StatusOK,
		},
		{
			name:                     "success when retrieving IP Block as Provider with admin role",
			reqOrgName:               ipOrg1,
			user:                     ipu,
			ipbID:                    ipb1.ID.String(),
			expectedErr:              false,
			expectedStatus:           http.StatusOK,
			expectedID:               ipb1.ID.String(),
			expectedStatusDetailsCnt: 1,
			verifyChildSpanner:       true,
		},
		{
			name:                     "success when retrieving IP Block as Provider with viewer role",
			reqOrgName:               ipOrg1,
			user:                     ipuv,
			ipbID:                    ipb1.ID.String(),
			expectedErr:              false,
			expectedStatus:           http.StatusOK,
			expectedID:               ipb1.ID.String(),
			expectedStatusDetailsCnt: 1,
			verifyChildSpanner:       true,
		},
		{
			name:                     "success when retrieving IP Block as Tenant",
			reqOrgName:               tnOrg1,
			user:                     tnu,
			ipbID:                    ipb3.ID.String(),
			expectedErr:              false,
			expectedStatus:           http.StatusOK,
			expectedID:               ipb3.ID.String(),
			expectedStatusDetailsCnt: 1,
		},
		{
			name:                     "success when retrieving Provider IP Block as service account",
			reqOrgName:               sOrg,
			user:                     su,
			ipbID:                    sipb.ID.String(),
			expectedErr:              false,
			expectedStatus:           http.StatusOK,
			expectedID:               sipb.ID.String(),
			expectedStatusDetailsCnt: 1,
		},
		{
			name:                     "success when retrieving Tenant IP Block as service account",
			reqOrgName:               sOrg,
			user:                     su,
			ipbID:                    dsipb.ID.String(),
			expectedErr:              false,
			expectedStatus:           http.StatusOK,
			expectedID:               dsipb.ID.String(),
			expectedStatusDetailsCnt: 1,
		},
		{
			name:                              "success when retrieving IP Block with include relation",
			reqOrgName:                        ipOrg1,
			user:                              ipu,
			ipbID:                             ipb5.ID.String(),
			queryIncludeProviderRelation:      cutil.GetPtr(cdbm.InfrastructureProviderRelationName),
			queryIncludeTenantRelation:        cutil.GetPtr(cdbm.TenantRelationName),
			queryIncludeSiteRelation:          cutil.GetPtr(cdbm.SiteRelationName),
			expectedErr:                       false,
			expectedStatus:                    http.StatusOK,
			expectedID:                        ipb5.ID.String(),
			expectedStatusDetailsCnt:          1,
			expectedInfrastructureProviderOrg: cutil.GetPtr(ip.Org),
			expectedSiteName:                  cutil.GetPtr(site.Name),
			expectedTenantOrg:                 cutil.GetPtr(tn3.Org),
		},
		{
			name:                     "success when retrieving IP Block with ipam usage stats as Provider",
			reqOrgName:               ipOrg1,
			user:                     ipu,
			ipbID:                    ipb1.ID.String(),
			expectedErr:              false,
			expectedStatus:           http.StatusOK,
			expectedID:               ipb1.ID.String(),
			expectedStatusDetailsCnt: 1,
			queryIncludeUsageStats:   cutil.GetPtr("true"),
			expectedIpam:             true,
			expectPerfUsage: &cipam.Usage{
				AvailableIPs:              parentPref1.Usage().AvailableIPs,
				AcquiredIPs:               parentPref1.Usage().AcquiredIPs,
				AcquiredPrefixes:          parentPref1.Usage().AcquiredPrefixes,
				AvailableSmallestPrefixes: parentPref1.Usage().AvailableSmallestPrefixes,
				AvailablePrefixes:         parentPref1.Usage().AvailablePrefixes,
			},
		},
		{
			name:                     "success when retrieving full grant IP Block with ipam usage stats as Provider",
			reqOrgName:               ipOrg2,
			user:                     ipu,
			ipbID:                    ipb2.ID.String(),
			expectedErr:              false,
			expectedStatus:           http.StatusOK,
			expectedID:               ipb2.ID.String(),
			expectedStatusDetailsCnt: 0,
			queryIncludeUsageStats:   cutil.GetPtr("true"),
			expectedIpam:             true,
			expectPerfUsage: &cipam.Usage{
				AvailableIPs:              0,
				AcquiredIPs:               0,
				AcquiredPrefixes:          1,
				AvailableSmallestPrefixes: 0,
				AvailablePrefixes:         nil,
			},
		},
		{
			name:                     "success when retrieving IP Block with ipam usage stats as Tenant",
			reqOrgName:               tnOrg1,
			user:                     tnu,
			ipbID:                    ipb3.ID.String(),
			expectedErr:              false,
			expectedStatus:           http.StatusOK,
			expectedID:               ipb3.ID.String(),
			expectedStatusDetailsCnt: 1,
			queryIncludeUsageStats:   cutil.GetPtr("true"),
			expectedIpam:             true,
			expectPerfUsage: &cipam.Usage{
				AvailableIPs:              childPref1.Usage().AvailableIPs,
				AcquiredIPs:               childPref1.Usage().AcquiredIPs,
				AcquiredPrefixes:          childPref1.Usage().AcquiredPrefixes,
				AvailableSmallestPrefixes: childPref1.Usage().AvailableSmallestPrefixes,
				AvailablePrefixes:         childPref1.Usage().AvailablePrefixes,
			},
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.NotEqual(t, tc.name, "")
			// Setup echo server/context
			e := echo.New()
			req := httptest.NewRequest(http.MethodPost, "/", nil)
			q := req.URL.Query()
			if tc.queryIncludeProviderRelation != nil {
				q.Add("includeRelation", *tc.queryIncludeProviderRelation)
			}
			if tc.queryIncludeTenantRelation != nil {
				q.Add("includeRelation", *tc.queryIncludeTenantRelation)
			}
			if tc.queryIncludeSiteRelation != nil {
				q.Add("includeRelation", *tc.queryIncludeSiteRelation)
			}
			if tc.queryIncludeUsageStats != nil {
				q.Add("includeUsageStats", *tc.queryIncludeUsageStats)
			}
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			req.URL.RawQuery = q.Encode()
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			names := []string{"orgName", "id"}
			ec.SetParamNames(names...)
			values := []string{tc.reqOrgName, tc.ipbID}
			ec.SetParamValues(values...)
			if tc.user != nil {
				ec.Set("user", tc.user)
			}

			ec.SetRequest(ec.Request().WithContext(ctx))

			tah := GetIPBlockHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
			}
			err := tah.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusOK)
			assert.Equal(t, tc.expectedStatus, rec.Code)
			if !tc.expectedErr {
				rsp := &model.APIIPBlock{}
				err := json.Unmarshal(rec.Body.Bytes(), rsp)
				assert.Nil(t, err)
				assert.Equal(t, tc.expectedID, rsp.ID)
				assert.Equal(t, rsp.ID != tenantSitePrefix.ID.String(), rsp.Managed)
				assert.Equal(t, tc.expectedStatusDetailsCnt, len(rsp.StatusHistory))
				if tc.queryIncludeProviderRelation != nil || tc.queryIncludeTenantRelation != nil || tc.queryIncludeSiteRelation != nil {
					if tc.expectedInfrastructureProviderOrg != nil {
						assert.Equal(t, *tc.expectedInfrastructureProviderOrg, rsp.InfrastructureProvider.Org)
					}
					if tc.expectedSiteName != nil {
						assert.Equal(t, *tc.expectedSiteName, rsp.Site.Name)
					}
					if tc.expectedTenantOrg != nil {
						assert.Equal(t, *tc.expectedTenantOrg, rsp.Tenant.Org)
					}
				} else {
					assert.Nil(t, rsp.InfrastructureProvider)
					assert.Nil(t, rsp.Site)
					assert.Nil(t, rsp.Tenant)
				}
				if tc.expectedIpam {
					assert.NotNil(t, rsp.UsageStats)
					assert.Equal(t, int(rsp.UsageStats.AcquiredIPs), int(tc.expectPerfUsage.AcquiredIPs))
					assert.Equal(t, int(rsp.UsageStats.AcquiredPrefixes), int(tc.expectPerfUsage.AcquiredPrefixes))
					assert.Equal(t, int(rsp.UsageStats.AvailableIPs), int(tc.expectPerfUsage.AvailableIPs))
					assert.Equal(t, len(rsp.UsageStats.AvailablePrefixes), len(tc.expectPerfUsage.AvailablePrefixes))
					assert.Equal(t, int(rsp.UsageStats.AvailableSmallestPrefixes), int(tc.expectPerfUsage.AvailableSmallestPrefixes))
				}
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}
}

func TestIPBlockHandler_GetAll(t *testing.T) {
	ctx := context.Background()
	dbSession := testIPBlockInitDB(t)
	defer dbSession.Close()

	testIPBlockSetupSchema(t, dbSession)

	// ipam storage
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)

	// Add user entry
	ipOrg1 := "test-provider-org-1"
	ipOrg2 := "test-provider-org-2"
	ipOrg3 := "test-provider-org-3"
	ipOrg4 := "test-provider-org-4"
	ipOrg5 := "test-provider-org-5"

	ipRoles := []string{authz.ProviderAdminRole}
	ipvRoles := []string{authz.ProviderViewerRole}

	tnOrg1 := "test-tenant-org-1"
	tnOrg2 := "test-tenant-org-2"

	tnRoles := []string{authz.TenantAdminRole}

	ipu := testIPBlockBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg1, ipOrg2, ipOrg3, ipOrg4, ipOrg5}, ipRoles)
	ipuv := testIPBlockBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg1, ipOrg2, ipOrg3, ipOrg4, ipOrg5}, ipvRoles)
	tnu := testIPBlockBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg1, tnOrg2}, tnRoles)

	ip := testIPBlockBuildInfrastructureProvider(t, dbSession, "test-ip-block", ipOrg1, ipu)
	assert.NotNil(t, ip)
	ip2 := testIPBlockBuildInfrastructureProvider(t, dbSession, "test-ip-block-2", ipOrg2, ipu)
	assert.NotNil(t, ip2)
	ip3 := testIPBlockBuildInfrastructureProvider(t, dbSession, "test-ip-block-3", ipOrg3, ipu)
	assert.NotNil(t, ip3)
	ip4 := testIPBlockBuildInfrastructureProvider(t, dbSession, "test-ip-block-4", ipOrg4, ipu)
	assert.NotNil(t, ip4)

	site := testIPBlockBuildSite(t, dbSession, ip, "test-site", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site)
	site2 := testIPBlockBuildSite(t, dbSession, ip2, "test-site-2", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site2)
	site3 := testIPBlockBuildSite(t, dbSession, ip3, "test-site-3", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site3)
	site4 := testIPBlockBuildSite(t, dbSession, ip4, "test-site-4", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site4)

	tn := testIPBlockBuildTenant(t, dbSession, "test-tenant", tnOrg1, tnu)
	assert.NotNil(t, tn)
	tn2 := testIPBlockBuildTenant(t, dbSession, "test-tenant-2", tnOrg2, tnu)
	assert.NotNil(t, tn2)
	tenantSitePrefix := testIPBlockBuildTenantSitePrefix(t, dbSession, "private-tenant-site-prefix", site, ip, tn, "10.200.0.0", 24, cdbm.IPBlockStatusPending, tnu)

	totalCount := 30

	// Create IPAM entry IPBlock
	ipbfg := testIPBlockBuildIPBlock(t, dbSession, "test-ipam-1", site4, ip4, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "172.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, true, cdbm.IPBlockStatusPending, ipu)
	assert.NotNil(t, ipbfg)
	testIPBlockBuildStatusDetail(t, dbSession, ipbfg.ID.String(), cdbm.IPBlockStatusPending)
	common.TestBuildStatusDetail(t, dbSession, ipbfg.ID.String(), cdbm.IPBlockStatusReady, cutil.GetPtr("IP Block is ready for use"))

	ipbfgprefix, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbfg.Prefix, ipbfg.PrefixLength, ipbfg.RoutingType, ipbfg.InfrastructureProviderID.String(), ipbfg.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, ipbfgprefix)

	ipbwfg := testIPBlockBuildIPBlock(t, dbSession, "test-ipam-2", site4, ip4, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "172.169.1.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, ipu)
	assert.NotNil(t, ipbwfg)
	testIPBlockBuildStatusDetail(t, dbSession, ipbwfg.ID.String(), cdbm.IPBlockStatusPending)
	common.TestBuildStatusDetail(t, dbSession, ipbwfg.ID.String(), cdbm.IPBlockStatusReady, cutil.GetPtr("IP Block is ready for use"))

	ipbwfgprefix, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbwfg.Prefix, ipbwfg.PrefixLength, ipbwfg.RoutingType, ipbwfg.InfrastructureProviderID.String(), ipbwfg.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, ipbwfgprefix)

	ipbs := []cdbm.IPBlock{}

	for i := 0; i < totalCount; i++ {
		var ipb *cdbm.IPBlock

		if i%2 == 0 {
			ipb = testIPBlockBuildIPBlock(t, dbSession, fmt.Sprintf("test-%02d", i), site, ip, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, fmt.Sprintf("192.168.%v.0", i), 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, ipu)
			assert.NotNil(t, ipb)
			testIPBlockBuildStatusDetail(t, dbSession, ipb.ID.String(), cdbm.IPBlockStatusPending)
		} else {
			ipb = testIPBlockBuildIPBlock(t, dbSession, fmt.Sprintf("test-%02d", i), site, ip, cutil.GetPtr(tn.ID), cdbm.IPBlockRoutingTypeDatacenterOnly, fmt.Sprintf("192.168.%v.0", i), 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, ipu)
			assert.NotNil(t, ipb)
			testIPBlockBuildStatusDetail(t, dbSession, ipb.ID.String(), cdbm.IPBlockStatusPending)

			a := testIPBlockBuildAllocation(t, dbSession, site, tn, fmt.Sprintf("test-ipblock-alloc-%02d", i), ipu)
			ac := testIPBlockBuildAllocationConstraint(t, dbSession, a.ID, cdbm.AllocationResourceTypeIPBlock, ipb.ID, cdbm.AllocationConstraintTypeReserved, 28, nil, ipu.ID)
			assert.NotNil(t, ac)
		}

		common.TestBuildStatusDetail(t, dbSession, ipb.ID.String(), cdbm.IPBlockStatusReady, cutil.GetPtr("IP Block is ready for use"))

		ipbs = append(ipbs, *ipb)
	}

	// Generate data for service account org
	sOrg := "test-service-org"
	sRoles := []string{authz.ProviderAdminRole, authz.TenantAdminRole}
	su := testSiteBuildUser(t, dbSession, uuid.NewString(), sOrg, sRoles)
	sip := testSiteBuildInfrastructureProvider(t, dbSession, "Test Service Provider", sOrg, su)
	stn := testSiteBuildTenant(t, dbSession, "Test Service Tenant", sOrg, su)

	ss := testSiteBuildSite(t, dbSession, sip, "test-service-site", cdbm.SiteStatusRegistered, su, nil, nil, nil)
	common.TestBuildTenantSite(t, dbSession, stn, ss, su)

	sipb := testIPBlockBuildIPBlock(t, dbSession, "site-prefix-1", ss, sip, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "172.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, true, cdbm.IPBlockStatusPending, su)
	assert.NotNil(t, sipb)
	testIPBlockBuildStatusDetail(t, dbSession, sipb.ID.String(), cdbm.IPBlockStatusPending)
	common.TestBuildStatusDetail(t, dbSession, sipb.ID.String(), cdbm.IPBlockStatusReady, cutil.GetPtr("IP Block is ready for use"))

	sipbprefix, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, sipb.Prefix, sipb.PrefixLength, sipb.RoutingType, sipb.InfrastructureProviderID.String(), sipb.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, sipbprefix)

	sa := testIPBlockBuildAllocation(t, dbSession, site, tn, fmt.Sprintf("tenant-ip-allocation-%s", sipb.Name), ipu)
	sac := testIPBlockBuildAllocationConstraint(t, dbSession, sa.ID, cdbm.AllocationResourceTypeIPBlock, sipb.ID, cdbm.AllocationConstraintTypeReserved, 24, nil, ipu.ID)
	assert.NotNil(t, sac)

	dsipb := testIPBlockBuildIPBlock(t, dbSession, "tenant-prefix-1", ss, sip, &stn.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "172.168.2.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, su)
	assert.NotNil(t, dsipb)
	testIPBlockBuildStatusDetail(t, dbSession, dsipb.ID.String(), cdbm.IPBlockStatusPending)
	common.TestBuildStatusDetail(t, dbSession, dsipb.ID.String(), cdbm.IPBlockStatusReady, cutil.GetPtr("IP Block is ready for use"))

	dsipbprefix, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, dsipb.Prefix, dsipb.PrefixLength, dsipb.RoutingType, dsipb.InfrastructureProviderID.String(), dsipb.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, dsipbprefix)

	cfg := common.GetTestConfig()
	tempClient := &tmocks.Client{}

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name                              string
		reqOrgName                        string
		user                              *cdbm.User
		querySiteID                       *string
		querySearch                       *string
		queryStatus                       *string
		queryIncludeProviderRelation      *string
		queryIncludeTenantRelation        *string
		queryIncludeSiteRelation          *string
		queryIncludeUsageStats            *string
		expectedIpam                      bool
		expectPerfUsage                   *cipam.Usage
		expectFGPerfUsage                 *cipam.Usage
		pageNumber                        *int
		pageSize                          *int
		orderBy                           *string
		expectedErr                       bool
		expectedStatus                    int
		expectedCnt                       int
		expectedTotal                     *int
		expectedFirstEntry                *cdbm.IPBlock
		expectedInfrastructureProviderOrg *string
		expectedSiteName                  *string
		expectedTenantOrg                 *string
		verifyChildSpanner                bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     ipOrg1,
			user:           nil,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			user:           ipu,
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when site id not valid uuid",
			reqOrgName:     ipOrg1,
			user:           ipu,
			querySiteID:    cutil.GetPtr("non-uuid"),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when Site ID is non-existent",
			reqOrgName:     ipOrg1,
			user:           ipu,
			querySiteID:    cutil.GetPtr(uuid.NewString()),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "dual-role caller filters by missing Site",
			reqOrgName:     sOrg,
			user:           su,
			querySiteID:    cutil.GetPtr(uuid.NewString()),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "success when retreiving as Provider with admin role",
			reqOrgName:     ipOrg1,
			user:           ipu,
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    totalCount / 2,
		},
		{
			name:           "success when retreiving as Provider with viewer role",
			reqOrgName:     ipOrg1,
			user:           ipuv,
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    totalCount / 2,
		},
		{
			name:           "success when retreiving as Tenant",
			reqOrgName:     tnOrg1,
			user:           tnu,
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    totalCount/2 + 1,
		},
		{
			name:           "success when retrieving as service account",
			reqOrgName:     sOrg,
			user:           su,
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    2,
		},
		{
			name:           "success when filtering by Site ID as Tenant",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySiteID:    cutil.GetPtr(site.ID.String()),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    totalCount/2 + 1,
		},
		{
			name:           "success when filtering by Site with no IP Blocks",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySiteID:    cutil.GetPtr(site2.ID.String()),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    0,
		},
		{
			name:           "success when no IP Blocks exist for Provider",
			reqOrgName:     ipOrg2,
			user:           ipu,
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    0,
		},
		{
			name:               "success when pagination params are specified",
			reqOrgName:         ipOrg1,
			user:               ipu,
			pageNumber:         cutil.GetPtr(1),
			pageSize:           cutil.GetPtr(10),
			orderBy:            cutil.GetPtr("NAME_DESC"),
			expectedErr:        false,
			expectedStatus:     http.StatusOK,
			expectedCnt:        10,
			expectedTotal:      cutil.GetPtr(totalCount / 2),
			expectedFirstEntry: &ipbs[28],
		},
		{
			name:           "failure when invalid pagination params are specified",
			reqOrgName:     ipOrg1,
			user:           ipu,
			pageNumber:     cutil.GetPtr(1),
			pageSize:       cutil.GetPtr(10),
			orderBy:        cutil.GetPtr("TEST_ASC"),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedCnt:    0,
		},
		{
			name:                              "success when include relation is specified",
			reqOrgName:                        ipOrg1,
			user:                              ipu,
			queryIncludeProviderRelation:      cutil.GetPtr(cdbm.InfrastructureProviderRelationName),
			queryIncludeTenantRelation:        cutil.GetPtr(cdbm.TenantRelationName),
			queryIncludeSiteRelation:          cutil.GetPtr(cdbm.SiteRelationName),
			expectedErr:                       false,
			expectedStatus:                    http.StatusOK,
			expectedCnt:                       totalCount / 2,
			expectedInfrastructureProviderOrg: cutil.GetPtr(ip.Org),
			expectedSiteName:                  cutil.GetPtr(site.Name),
			expectedTenantOrg:                 cutil.GetPtr(tn.Org),
		},
		{
			name:           "success when name query search specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySearch:    cutil.GetPtr("test"),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    totalCount / 2,
		},
		{
			name:           "Tenant SitePrefix is included in search and pagination total",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySearch:    cutil.GetPtr(tenantSitePrefix.Name),
			expectedStatus: http.StatusOK,
			expectedCnt:    1,
			expectedTotal:  cutil.GetPtr(1),
		},
		{
			name:           "success when status query search specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySearch:    cutil.GetPtr("pending"),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    totalCount/2 + 1,
		},
		{
			name:           "success when search query containing name and status is specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySearch:    cutil.GetPtr("test ready"),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    totalCount / 2,
		},
		{
			name:           "success when search query containing status is specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryStatus:    cutil.GetPtr(cdbm.IPBlockStatusPending),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    totalCount/2 + 1,
		},
		{
			name:           "success when search query containing invalid status is specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryStatus:    cutil.GetPtr("BadStatus"),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedCnt:    0,
		},
		{
			name:                   "success when retrieving as Provider with full grant IP Blocks",
			reqOrgName:             ipOrg4,
			user:                   ipu,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			expectedCnt:            2,
			expectedIpam:           true,
			queryIncludeUsageStats: cutil.GetPtr("true"),
			expectFGPerfUsage: &cipam.Usage{
				AvailableIPs:              0,
				AcquiredIPs:               0,
				AcquiredPrefixes:          1,
				AvailableSmallestPrefixes: 0,
				AvailablePrefixes:         nil,
			},
			expectPerfUsage: &cipam.Usage{
				AvailableIPs:              ipbwfgprefix.Usage().AvailableIPs,
				AcquiredIPs:               ipbwfgprefix.Usage().AcquiredIPs,
				AcquiredPrefixes:          ipbwfgprefix.Usage().AcquiredPrefixes,
				AvailableSmallestPrefixes: ipbwfgprefix.Usage().AvailableSmallestPrefixes,
				AvailablePrefixes:         ipbwfgprefix.Usage().AvailablePrefixes,
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.NotEqual(t, tc.name, "")
			// Setup echo server/context
			e := echo.New()

			q := url.Values{}
			if tc.querySiteID != nil {
				q.Add("siteId", *tc.querySiteID)
			}
			if tc.querySearch != nil {
				q.Add("query", *tc.querySearch)
			}
			if tc.queryStatus != nil {
				q.Add("status", *tc.queryStatus)
			}
			if tc.queryIncludeProviderRelation != nil {
				q.Add("includeRelation", *tc.queryIncludeProviderRelation)
			}
			if tc.queryIncludeTenantRelation != nil {
				q.Add("includeRelation", *tc.queryIncludeTenantRelation)
			}
			if tc.queryIncludeSiteRelation != nil {
				q.Add("includeRelation", *tc.queryIncludeSiteRelation)
			}
			if tc.queryIncludeUsageStats != nil {
				q.Add("includeUsageStats", *tc.queryIncludeUsageStats)
			}

			if tc.pageNumber != nil {
				q.Set("pageNumber", strconv.Itoa(*tc.pageNumber))
			}
			if tc.pageSize != nil {
				q.Set("pageSize", strconv.Itoa(*tc.pageSize))
			}
			if tc.orderBy != nil {
				q.Set("orderBy", *tc.orderBy)
			}

			path := fmt.Sprintf("/v2/org/%s/nico/ipblock?%s", tc.reqOrgName, q.Encode())

			req := httptest.NewRequest(http.MethodGet, path, nil)
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)

			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			ec.SetParamNames("orgName")
			ec.SetParamValues(tc.reqOrgName)
			if tc.user != nil {
				ec.Set("user", tc.user)
			}

			ec.SetRequest(ec.Request().WithContext(ctx))

			gaipbh := GetAllIPBlockHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
			}

			err := gaipbh.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusOK)
			if rec.Code != tc.expectedStatus {
				t.Errorf("response %v", rec.Body.String())
			}
			require.Equal(t, tc.expectedStatus, rec.Code)
			if tc.expectedErr {
				return
			}

			resp := []model.APIIPBlock{}
			err = json.Unmarshal(rec.Body.Bytes(), &resp)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedCnt, len(resp))
			for _, block := range resp {
				assert.Equal(t, block.ID != tenantSitePrefix.ID.String(), block.Managed)
			}

			ph := rec.Header().Get(pagination.ResponseHeaderName)
			assert.NotEmpty(t, ph)

			pr := &pagination.PageResponse{}
			err = json.Unmarshal([]byte(ph), pr)
			assert.NoError(t, err)

			if tc.expectedTotal != nil {
				assert.Equal(t, *tc.expectedTotal, pr.Total)
			}

			if tc.expectedFirstEntry != nil {
				assert.Equal(t, tc.expectedFirstEntry.Name, resp[0].Name)
			}

			if tc.queryIncludeProviderRelation != nil || tc.queryIncludeTenantRelation != nil || tc.queryIncludeSiteRelation != nil {
				if tc.expectedInfrastructureProviderOrg != nil {
					assert.Equal(t, *tc.expectedInfrastructureProviderOrg, resp[0].InfrastructureProvider.Org)
				}
				if tc.expectedSiteName != nil {
					assert.Equal(t, *tc.expectedSiteName, resp[0].Site.Name)
				}
				if tc.expectedTenantOrg != nil && resp[0].TenantID != nil {
					assert.Equal(t, *tc.expectedTenantOrg, resp[0].Tenant.Org)
				}
			} else {
				if len(resp) > 0 {
					assert.Nil(t, resp[0].InfrastructureProvider)
					assert.Nil(t, resp[0].Site)
					assert.Nil(t, resp[0].Tenant)
				}

				for _, apiIpb := range resp {
					if apiIpb.ID == tenantSitePrefix.ID.String() {
						assert.Empty(t, apiIpb.StatusHistory)
					} else {
						assert.Len(t, apiIpb.StatusHistory, 2)
					}
				}
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}

			if tc.expectedIpam {
				if tc.expectFGPerfUsage != nil {
					assert.NotNil(t, resp[0].UsageStats)

					assert.Equal(t, int(resp[0].UsageStats.AcquiredIPs), int(tc.expectFGPerfUsage.AcquiredIPs))
					assert.Equal(t, int(resp[0].UsageStats.AcquiredPrefixes), int(tc.expectFGPerfUsage.AcquiredPrefixes))
					assert.Equal(t, int(resp[0].UsageStats.AvailableIPs), int(tc.expectFGPerfUsage.AvailableIPs))
					assert.Equal(t, len(resp[0].UsageStats.AvailablePrefixes), len(tc.expectFGPerfUsage.AvailablePrefixes))
					assert.Equal(t, int(resp[0].UsageStats.AvailableSmallestPrefixes), int(tc.expectFGPerfUsage.AvailableSmallestPrefixes))
				}

				if tc.expectPerfUsage != nil {
					assert.NotNil(t, resp[1].UsageStats)

					assert.Equal(t, int(resp[1].UsageStats.AcquiredIPs), int(tc.expectPerfUsage.AcquiredIPs))
					assert.Equal(t, int(resp[1].UsageStats.AcquiredPrefixes), int(tc.expectPerfUsage.AcquiredPrefixes))
					assert.Equal(t, int(resp[1].UsageStats.AvailableIPs), int(tc.expectPerfUsage.AvailableIPs))
					assert.Equal(t, len(resp[1].UsageStats.AvailablePrefixes), len(tc.expectPerfUsage.AvailablePrefixes))
					assert.Equal(t, int(resp[1].UsageStats.AvailableSmallestPrefixes), int(tc.expectPerfUsage.AvailableSmallestPrefixes))
				}
			}
		})
	}
}

func TestDerivedIPBlockHandler_GetAll(t *testing.T) {
	ctx := context.Background()
	dbSession := testIPBlockInitDB(t)
	defer dbSession.Close()

	testIPBlockSetupSchema(t, dbSession)

	// Add user entry
	ipOrg1 := "test-ip-org-1"
	ipOrg2 := "test-ip-org-2"
	ipOrg3 := "test-ip-org-3"
	ipOrg5 := "test-ip-org-5"
	ipRoles := []string{authz.ProviderAdminRole}
	ipvRoles := []string{authz.ProviderViewerRole}

	ipu := testIPBlockBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg1, ipOrg2, ipOrg3, ipOrg5}, ipRoles)
	ipuv := testIPBlockBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg1, ipOrg2, ipOrg3, ipOrg5}, ipvRoles)

	tnOrg1 := "test-tn-org-1"
	tnOrg2 := "test-tn-org-2"
	tnRoles := []string{authz.TenantAdminRole}

	tnu := testIPBlockBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg1, tnOrg2}, tnRoles)

	ip := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp", ipOrg1, ipu)
	assert.NotNil(t, ip)
	ip2 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp2", ipOrg2, ipu)
	assert.NotNil(t, ip2)
	ip3 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp3", ipOrg3, ipu)
	assert.NotNil(t, ip3)

	site := testIPBlockBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site)
	site2 := testIPBlockBuildSite(t, dbSession, ip2, "testSite2", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site2)
	site3 := testIPBlockBuildSite(t, dbSession, ip3, "testSite3", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site3)

	tn := testIPBlockBuildTenant(t, dbSession, "testTenant", tnOrg1, tnu)
	assert.NotNil(t, tn)
	tn2 := testIPBlockBuildTenant(t, dbSession, "testTenant2", tnOrg2, tnu)
	assert.NotNil(t, tn2)

	// Parent IPBlocks
	parentIpb1 := testIPBlockBuildIPBlock(t, dbSession, "test1", site, ip, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	assert.NotNil(t, parentIpb1)
	testIPBlockBuildStatusDetail(t, dbSession, parentIpb1.ID.String(), cdbm.IPBlockStatusReady)

	parentIpb2 := testIPBlockBuildIPBlock(t, dbSession, "test2", site2, ip2, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	assert.NotNil(t, parentIpb2)
	testIPBlockBuildStatusDetail(t, dbSession, parentIpb2.ID.String(), cdbm.IPBlockStatusReady)

	parentIpb3 := testIPBlockBuildIPBlock(t, dbSession, "test3", site3, ip3, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	assert.NotNil(t, parentIpb3)
	testIPBlockBuildStatusDetail(t, dbSession, parentIpb3.ID.String(), cdbm.IPBlockStatusReady)
	tenantSitePrefix := testIPBlockBuildTenantSitePrefix(t, dbSession, "private-site-prefix", site3, ip3, tn, "192.168.5.0", 24, cdbm.IPBlockStatusReady, ipu)

	// Child IPBlocks
	childIpb1 := testIPBlockBuildIPBlock(t, dbSession, "test3", site, ip, cutil.GetPtr(tn.ID), cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.3.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusError, ipu)
	assert.NotNil(t, childIpb1)
	testIPBlockBuildStatusDetail(t, dbSession, childIpb1.ID.String(), cdbm.IPBlockStatusPending)

	childIpb2 := testIPBlockBuildIPBlock(t, dbSession, "test3", site2, ip2, cutil.GetPtr(tn2.ID), cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.3.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, ipu)
	assert.NotNil(t, childIpb2)
	testIPBlockBuildStatusDetail(t, dbSession, childIpb2.ID.String(), cdbm.IPBlockStatusPending)

	childIpb4 := testIPBlockBuildIPBlock(t, dbSession, "test5", site, ip, cutil.GetPtr(tn.ID), cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.3.0", 18, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, ipu)
	assert.NotNil(t, childIpb4)
	testIPBlockBuildStatusDetail(t, dbSession, childIpb4.ID.String(), cdbm.IPBlockStatusPending)

	alloc1 := testIPBlockBuildAllocation(t, dbSession, site, tn, "testAlloc1", ipu)
	allocConstraint1 := testIPBlockBuildAllocationConstraint(t, dbSession, alloc1.ID, cdbm.AllocationResourceTypeIPBlock, parentIpb1.ID, cdbm.AllocationConstraintTypeOnDemand, 10, cutil.GetPtr(childIpb1.ID), ipu.ID)
	assert.NotNil(t, allocConstraint1)

	allocConstraint2 := testIPBlockBuildAllocationConstraint(t, dbSession, alloc1.ID, cdbm.AllocationResourceTypeIPBlock, parentIpb1.ID, cdbm.AllocationConstraintTypeOnDemand, 10, cutil.GetPtr(childIpb4.ID), ipu.ID)
	assert.NotNil(t, allocConstraint2)

	alloc2 := testIPBlockBuildAllocation(t, dbSession, site2, tn, "testAlloc2", ipu)
	allocConstraint3 := testIPBlockBuildAllocationConstraint(t, dbSession, alloc2.ID, cdbm.AllocationResourceTypeIPBlock, parentIpb2.ID, cdbm.AllocationConstraintTypeOnDemand, 10, cutil.GetPtr(childIpb2.ID), ipu.ID)
	assert.NotNil(t, allocConstraint3)

	cfg := common.GetTestConfig()
	tempClient := &tmocks.Client{}

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name                              string
		reqOrgName                        string
		user                              *cdbm.User
		ipbID                             string
		queryIncludeRelations1            *string
		queryIncludeRelations2            *string
		queryIncludeRelations3            *string
		querySearch                       *string
		queryStatus                       *string
		pageNumber                        *int
		pageSize                          *int
		orderBy                           *string
		expectedErr                       bool
		expectedStatus                    int
		expectedCnt                       int
		expectedTotal                     *int
		expectedFirstEntry                *cdbm.IPBlock
		expectedInfrastructureProviderOrg *string
		expectedSiteName                  *string
		expectedTenantOrg                 *string
		verifyChildSpanner                bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     ipOrg1,
			user:           nil,
			ipbID:          parentIpb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			user:           ipu,
			ipbID:          parentIpb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when infrastructure provider not found for org",
			reqOrgName:     ipOrg5,
			user:           ipu,
			ipbID:          parentIpb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when ipblock id is invalid uuid",
			reqOrgName:     ipOrg1,
			user:           ipu,
			ipbID:          "bad#uuid$str",
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when ipblock id not found",
			reqOrgName:     ipOrg1,
			user:           ipu,
			ipbID:          uuid.New().String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when infrastructure provider in org doesnt match infrastructure provider in ipblock",
			reqOrgName:     ipOrg1,
			user:           ipu,
			ipbID:          parentIpb2.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when dervied ipblock provided as parent ipblock",
			reqOrgName:     ipOrg1,
			user:           ipu,
			ipbID:          childIpb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "Tenant SitePrefix returns not found as a parent",
			reqOrgName:     ipOrg3,
			user:           ipu,
			ipbID:          tenantSitePrefix.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:                              "success when valid parent id with two derived blocks are specified specified",
			reqOrgName:                        ipOrg1,
			user:                              ipu,
			ipbID:                             parentIpb1.ID.String(),
			expectedErr:                       false,
			expectedStatus:                    http.StatusOK,
			expectedCnt:                       2,
			expectedTotal:                     cutil.GetPtr(2),
			queryIncludeRelations1:            cutil.GetPtr(cdbm.InfrastructureProviderRelationName),
			queryIncludeRelations2:            cutil.GetPtr(cdbm.SiteRelationName),
			queryIncludeRelations3:            cutil.GetPtr(cdbm.TenantRelationName),
			pageNumber:                        cutil.GetPtr(1),
			pageSize:                          cutil.GetPtr(2),
			orderBy:                           cutil.GetPtr("NAME_DESC"),
			expectedFirstEntry:                childIpb4,
			expectedInfrastructureProviderOrg: cutil.GetPtr(ip.Org),
			expectedSiteName:                  cutil.GetPtr(site.Name),
			expectedTenantOrg:                 cutil.GetPtr(tn.Org),
			verifyChildSpanner:                true,
		},
		{
			name:               "success when user has Provider viewer role",
			reqOrgName:         ipOrg1,
			user:               ipuv,
			ipbID:              parentIpb1.ID.String(),
			expectedErr:        false,
			expectedStatus:     http.StatusOK,
			expectedCnt:        2,
			expectedTotal:      cutil.GetPtr(2),
			pageNumber:         cutil.GetPtr(1),
			pageSize:           cutil.GetPtr(2),
			orderBy:            cutil.GetPtr("NAME_DESC"),
			verifyChildSpanner: true,
		},
		{
			name:               "success when valid parent id with one derived blocks are specified specified",
			reqOrgName:         ipOrg2,
			user:               ipu,
			ipbID:              parentIpb2.ID.String(),
			expectedErr:        false,
			expectedStatus:     http.StatusOK,
			expectedCnt:        1,
			expectedTotal:      cutil.GetPtr(1),
			verifyChildSpanner: true,
		},
		{
			name:               "success when valid parent id with zero derived blocks are specified specified",
			reqOrgName:         ipOrg3,
			user:               ipu,
			ipbID:              parentIpb3.ID.String(),
			expectedErr:        false,
			expectedStatus:     http.StatusOK,
			expectedCnt:        0,
			verifyChildSpanner: true,
		},
		{
			name:               "success when valid parent id with zero derived blocks are specified specified with query search filter",
			reqOrgName:         ipOrg1,
			user:               ipu,
			ipbID:              parentIpb1.ID.String(),
			expectedErr:        false,
			expectedStatus:     http.StatusOK,
			expectedCnt:        1,
			querySearch:        cutil.GetPtr("test3"),
			expectedFirstEntry: childIpb2,
			verifyChildSpanner: true,
		},
		{
			name:               "success when valid parent id with zero derived blocks are specified specified with status filter",
			reqOrgName:         ipOrg1,
			user:               ipu,
			ipbID:              parentIpb1.ID.String(),
			expectedErr:        false,
			expectedStatus:     http.StatusOK,
			expectedCnt:        1,
			queryStatus:        cutil.GetPtr(cdbm.IPBlockStatusError),
			expectedFirstEntry: childIpb1,
			verifyChildSpanner: true,
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {

			assert.NotEqual(t, tc.name, "")
			// Setup echo server/context
			e := echo.New()

			q := url.Values{}
			if tc.querySearch != nil {
				q.Add("query", *tc.querySearch)
			}
			if tc.queryStatus != nil {
				q.Add("status", *tc.queryStatus)
			}
			if tc.queryIncludeRelations1 != nil {
				q.Add("includeRelation", *tc.queryIncludeRelations1)
			}
			if tc.queryIncludeRelations2 != nil {
				q.Add("includeRelation", *tc.queryIncludeRelations2)
			}
			if tc.queryIncludeRelations3 != nil {
				q.Add("includeRelation", *tc.queryIncludeRelations3)
			}
			if tc.pageNumber != nil {
				q.Set("pageNumber", strconv.Itoa(*tc.pageNumber))
			}
			if tc.pageSize != nil {
				q.Set("pageSize", strconv.Itoa(*tc.pageSize))
			}
			if tc.orderBy != nil {
				q.Set("orderBy", *tc.orderBy)
			}

			path := fmt.Sprintf("/v2/org/%s/nico/ipblock/%s/derived?%s", tc.reqOrgName, tc.ipbID, q.Encode())

			req := httptest.NewRequest(http.MethodGet, path, nil)
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)

			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			names := []string{"orgName", "id"}
			ec.SetParamNames(names...)
			values := []string{tc.reqOrgName, tc.ipbID}
			ec.SetParamValues(values...)
			if tc.user != nil {
				ec.Set("user", tc.user)
			}

			ec.SetRequest(ec.Request().WithContext(ctx))

			gaipbh := GetAllDerivedIPBlockHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
			}

			err := gaipbh.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusOK)
			if rec.Code != tc.expectedStatus {
				t.Errorf("response %v", rec.Body.String())
			}
			require.Equal(t, tc.expectedStatus, rec.Code)
			if tc.expectedErr {
				return
			}

			resp := []model.APIIPBlock{}
			err = json.Unmarshal(rec.Body.Bytes(), &resp)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedCnt, len(resp))

			ph := rec.Header().Get(pagination.ResponseHeaderName)
			assert.NotEmpty(t, ph)

			pr := &pagination.PageResponse{}
			err = json.Unmarshal([]byte(ph), pr)
			assert.NoError(t, err)

			if tc.expectedTotal != nil {
				assert.Equal(t, *tc.expectedTotal, pr.Total)
			}

			if tc.expectedFirstEntry != nil {
				require.NotEmpty(t, resp)
				assert.Equal(t, tc.expectedFirstEntry.Name, resp[0].Name)
			}

			if tc.queryIncludeRelations1 != nil || tc.queryIncludeRelations2 != nil || tc.queryIncludeRelations3 != nil {
				require.NotEmpty(t, resp)
				if tc.expectedInfrastructureProviderOrg != nil {
					require.NotNil(t, resp[0].InfrastructureProvider)
					assert.Equal(t, *tc.expectedInfrastructureProviderOrg, resp[0].InfrastructureProvider.Org)
				}
				if tc.expectedSiteName != nil {
					require.NotNil(t, resp[0].Site)
					assert.Equal(t, *tc.expectedSiteName, resp[0].Site.Name)
				}
				if tc.expectedTenantOrg != nil {
					require.NotNil(t, resp[0].Tenant)
					assert.Equal(t, *tc.expectedTenantOrg, resp[0].Tenant.Org)
				}
			} else {
				if len(resp) > 0 {
					assert.Nil(t, resp[0].InfrastructureProvider)
					assert.Nil(t, resp[0].Site)
					assert.Nil(t, resp[0].Tenant)
				}

				for _, apiIpb := range resp {
					assert.Equal(t, 1, len(apiIpb.StatusHistory))
				}
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}
}

func TestDeleteIPBlockHandler_Handle(t *testing.T) {
	t.Run("tenant lifecycle", func(t *testing.T) { checkTenantIPBlockLifecycle(t, http.MethodDelete) })
	t.Run("tenant operation logs", func(t *testing.T) { checkTenantIPBlockLogs(t, http.MethodDelete, "Delete") })
	t.Run("tenant dispatch", func(t *testing.T) {
		checkTenantIPBlockDispatch(t, http.MethodDelete)
	})
	ctx := context.Background()
	dbSession := testIPBlockInitDB(t)
	defer dbSession.Close()

	testIPBlockSetupSchema(t, dbSession)

	// Add user entry
	ipOrg1 := "test-ip-org-1"
	ipOrg2 := "test-ip-org-2"
	ipOrg3 := "test-ip-org-3"
	tnOrg1 := "test-tn-org-1"
	tnOrg2 := "test-tn-org-2"
	orgRoles := []string{authz.ProviderAdminRole}
	user := testIPBlockBuildUser(t, dbSession, "TestIPBlockHandler_Delete", []string{ipOrg1, ipOrg2, ipOrg3, tnOrg1, tnOrg2}, orgRoles)

	ip := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp", ipOrg1, user)
	assert.NotNil(t, ip)
	ip2 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp2", ipOrg2, user)
	assert.NotNil(t, ip2)
	ip3 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp3", ipOrg3, user)
	assert.NotNil(t, ip3)
	site := testIPBlockBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusRegistered, true, user)
	assert.NotNil(t, site)
	site2 := testIPBlockBuildSite(t, dbSession, ip2, "testSite2", cdbm.SiteStatusRegistered, true, user)
	assert.NotNil(t, site2)
	site3 := testIPBlockBuildSite(t, dbSession, ip3, "testSite3", cdbm.SiteStatusRegistered, true, user)
	assert.NotNil(t, site3)

	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
	ipb1 := testIPBlockBuildIPBlock(t, dbSession, "testDel1", site, ip, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, user)
	assert.NotNil(t, ipb1)
	parentPref1, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb1.Prefix, ipb1.PrefixLength, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref1)

	ipb2 := testIPBlockBuildIPBlock(t, dbSession, "testDel2", site2, ip2, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.1.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, user)
	assert.NotNil(t, ipb2)
	parentPref2, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb2.Prefix, ipb2.PrefixLength, ipb2.RoutingType, ipb2.InfrastructureProviderID.String(), ipb2.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref2)

	ipb3 := testIPBlockBuildIPBlock(t, dbSession, "testDel3", site3, ip3, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.3.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, user)
	assert.NotNil(t, ipb3)

	tn := testIPBlockBuildTenant(t, dbSession, "testTenant", tnOrg1, user)
	assert.NotNil(t, tn)
	alloc := testIPBlockBuildAllocation(t, dbSession, site3, tn, "testAlloc", user)
	allocConstraint := testIPBlockBuildAllocationConstraint(t, dbSession, alloc.ID, cdbm.AllocationResourceTypeIPBlock, ipb3.ID, cdbm.AllocationConstraintTypeOnDemand, 10, nil, user.ID)
	assert.NotNil(t, allocConstraint)

	ipb4 := testIPBlockBuildIPBlock(t, dbSession, "testDel4", site3, ip3, &tn.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.3.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, user)
	assert.NotNil(t, ipb4)
	tenantSitePrefix := testIPBlockBuildTenantSitePrefix(t, dbSession, "private-site-prefix", site3, ip3, tn, "192.168.4.0", 24, cdbm.IPBlockStatusPending, user)
	coreLinkedRoot := testIPBlockBuildIPBlock(t, dbSession, "core-linked-root", site, ip, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.2.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, user)
	_, err = cdbm.NewIPBlockDAO(dbSession).LinkSitePrefix(ctx, nil, coreLinkedRoot.ID, uuid.New())
	require.NoError(t, err)
	coreLinkedAllocation := testIPBlockBuildAllocation(t, dbSession, site, tn, "coreLinkedAllocation", user)
	coreLinkedConstraint := testIPBlockBuildAllocationConstraint(t, dbSession, coreLinkedAllocation.ID, cdbm.AllocationResourceTypeIPBlock, coreLinkedRoot.ID, cdbm.AllocationConstraintTypeOnDemand, 10, nil, user.ID)
	require.NotNil(t, coreLinkedConstraint)
	coreLinkedPrefix, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, coreLinkedRoot.Prefix, coreLinkedRoot.PrefixLength, coreLinkedRoot.RoutingType, coreLinkedRoot.InfrastructureProviderID.String(), coreLinkedRoot.SiteID.String())
	require.NoError(t, err)
	require.NotNil(t, coreLinkedPrefix)

	cfg := common.GetTestConfig()
	tempClient := &tmocks.Client{}

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name               string
		reqOrgName         string
		user               *cdbm.User
		ipbID              string
		ipb                *cdbm.IPBlock
		expectedErr        bool
		expectedStatus     int
		expectedMessage    string
		verifyChildSpanner bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     ipOrg1,
			user:           nil,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			user:           user,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when ipblock id is invalid uuid",
			reqOrgName:     ipOrg1,
			user:           user,
			ipbID:          "bad#uuid$str",
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified org does not have infrastructure provider",
			reqOrgName:     ipOrg3,
			user:           user,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when specified ipblock doesnt exist",
			reqOrgName:     ipOrg1,
			user:           user,
			ipbID:          uuid.New().String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when org's infrastructure provider does not match ipblock's infrastructure provider",
			reqOrgName:     ipOrg2,
			user:           user,
			ipbID:          ipb1.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when this is a derived ipBlock with non-nil tenantID",
			reqOrgName:     ipOrg3,
			user:           user,
			ipbID:          ipb4.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "Tenant SitePrefix returns not found",
			reqOrgName:     ipOrg3,
			user:           user,
			ipbID:          tenantSitePrefix.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when allocations exist for ipblock",
			reqOrgName:     ipOrg3,
			user:           user,
			ipbID:          ipb3.ID.String(),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:            "Core-linked Site fabric IP Block returns conflict before allocation checks",
			reqOrgName:      ipOrg1,
			user:            user,
			ipbID:           coreLinkedRoot.ID.String(),
			expectedErr:     true,
			expectedStatus:  http.StatusConflict,
			expectedMessage: "This IP Block is managed by the Site configuration. Remove its configured address range instead",
		},
		{
			name:               "success case 1",
			reqOrgName:         ipOrg1,
			user:               user,
			ipbID:              ipb1.ID.String(),
			ipb:                ipb1,
			expectedErr:        false,
			expectedStatus:     http.StatusAccepted,
			verifyChildSpanner: true,
		},
		{
			name:           "success case 2",
			reqOrgName:     ipOrg2,
			user:           user,
			ipbID:          ipb2.ID.String(),
			ipb:            ipb2,
			expectedErr:    false,
			expectedStatus: http.StatusAccepted,
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.NotEqual(t, tc.name, "")
			// Setup echo server/context
			e := echo.New()
			req := httptest.NewRequest(http.MethodPost, "/", nil)
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			names := []string{"orgName", "id"}
			ec.SetParamNames(names...)
			values := []string{tc.reqOrgName, tc.ipbID}
			ec.SetParamValues(values...)
			if tc.user != nil {
				ec.Set("user", tc.user)
			}

			ec.SetRequest(ec.Request().WithContext(ctx))

			dipbh := DeleteIPBlockHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
			}
			err := dipbh.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusAccepted)
			assert.Equal(t, tc.expectedStatus, rec.Code)
			if tc.expectedMessage != "" {
				response := struct {
					Message string `json:"message"`
				}{}
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tc.expectedMessage, response.Message)
			}
			if !tc.expectedErr && rec.Code != http.StatusAccepted {
				rsp := &model.APIIPBlock{}
				err := json.Unmarshal(rec.Body.Bytes(), rsp)
				assert.Nil(t, err)
			}
			// validate ipam for ipblock got deleted
			if rec.Code == http.StatusAccepted {
				ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
				ipamer := cipam.NewWithStorage(ipamStorage)
				ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(ctx, tc.ipb.RoutingType, tc.ipb.InfrastructureProviderID.String(), tc.ipb.SiteID.String()))
				pref := ipamer.PrefixFrom(ctx, ipam.GetCidrForIPBlock(ctx, tc.ipb.Prefix, tc.ipb.PrefixLength))
				assert.Nil(t, pref)
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}

	type raceFixture struct {
		ipBlock *cdbm.IPBlock
		prefix  *cipam.Prefix
	}

	createFixture := func(t *testing.T, name, prefix string) raceFixture {
		t.Helper()
		ipBlock := testIPBlockBuildIPBlock(
			t,
			dbSession,
			name,
			site,
			ip,
			nil,
			cdbm.IPBlockRoutingTypeDatacenterOnly,
			prefix,
			24,
			cdbm.IPBlockProtocolVersionV4,
			false,
			cdbm.IPBlockStatusReady,
			user,
		)
		ipamPrefix, err := ipam.CreateIpamEntryForIPBlock(
			ctx,
			ipamStorage,
			ipBlock.Prefix,
			ipBlock.PrefixLength,
			ipBlock.RoutingType,
			ipBlock.InfrastructureProviderID.String(),
			ipBlock.SiteID.String(),
		)
		require.NoError(t, err)
		require.NotNil(t, ipamPrefix)
		return raceFixture{ipBlock: ipBlock, prefix: ipamPrefix}
	}

	startDelete := func(t *testing.T, raceCtx context.Context, cancel context.CancelFunc, id uuid.UUID) (*httptest.ResponseRecorder, <-chan error, *bool) {
		t.Helper()
		e := echo.New()
		req := httptest.NewRequest(http.MethodPost, "/", nil)
		req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
		rec := httptest.NewRecorder()
		ec := e.NewContext(req, rec)
		ec.SetParamNames("orgName", "id")
		ec.SetParamValues(ipOrg1, id.String())
		ec.Set("user", user)
		ec.SetRequest(ec.Request().WithContext(raceCtx))

		done := make(chan error, 1)
		go func() {
			done <- (DeleteIPBlockHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
			}).Handle(ec)
		}()

		drained := false
		t.Cleanup(func() {
			cancel()
			if drained {
				return
			}
			select {
			case <-done:
			case <-time.After(5 * time.Second):
				t.Error("provider deletion handler did not stop during cleanup")
			}
		})
		return rec, done, &drained
	}

	t.Run("rejects an allocation that commits while deletion waits", func(t *testing.T) {
		fixture := createFixture(t, "allocation-delete-race", "192.168.5.0")
		raceRoot := fixture.ipBlock
		raceAllocation := testIPBlockBuildAllocation(t, dbSession, site, tn, "allocationDeleteRace", user)

		raceCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
		defer cancel()
		allocationTx, err := cdb.BeginTx(raceCtx, dbSession, nil)
		require.NoError(t, err)
		allocationCommitted := false
		defer func() {
			if !allocationCommitted {
				_ = allocationTx.Rollback()
			}
		}()

		var allocationBackendPID int
		err = allocationTx.GetBunTx().NewSelect().
			ColumnExpr("pg_backend_pid()").
			Scan(raceCtx, &allocationBackendPID)
		require.NoError(t, err)
		allocationStorage := ipam.NewIpamStorage(dbSession.DB, allocationTx.GetBunTx())
		allocatedChild, err := ipam.CreateChildIpamEntryForIPBlock(
			raceCtx,
			allocationTx,
			dbSession,
			allocationStorage,
			raceRoot,
			28,
		)
		require.NoError(t, err)
		_, err = cdbm.NewAllocationConstraintDAO(dbSession).Create(
			raceCtx,
			allocationTx,
			cdbm.AllocationConstraintCreateInput{
				AllocationID:    raceAllocation.ID,
				ResourceType:    cdbm.AllocationResourceTypeIPBlock,
				ResourceTypeID:  raceRoot.ID,
				ConstraintType:  cdbm.AllocationConstraintTypeOnDemand,
				ConstraintValue: 28,
				CreatedBy:       user.ID,
			},
		)
		require.NoError(t, err)

		rec, handlerDone, handlerDrained := startDelete(t, raceCtx, cancel, raceRoot.ID)

		require.Eventually(t, func() bool {
			var waiters int
			queryErr := dbSession.DB.NewSelect().
				ColumnExpr("count(*)").
				TableExpr("pg_catalog.pg_stat_activity").
				Where("? = ANY(pg_blocking_pids(pid))", allocationBackendPID).
				Scan(raceCtx, &waiters)
			return queryErr == nil && waiters > 0
		}, 5*time.Second, 10*time.Millisecond, "IP Block deletion did not wait for the lock on the allocation parent row")

		require.NoError(t, allocationTx.Commit())
		allocationCommitted = true
		select {
		case err = <-handlerDone:
			*handlerDrained = true
			require.NoError(t, err)
		case <-raceCtx.Done():
			t.Fatalf("IP Block deletion did not resume after allocation commit: %v", raceCtx.Err())
		}
		assert.Equal(t, http.StatusBadRequest, rec.Code)
		assert.Contains(t, rec.Body.String(), "1 Allocations exist for IP Block, unable to delete")

		_, err = cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, raceRoot.ID, nil)
		require.NoError(t, err)
		ipamer := cipam.NewWithStorage(ipamStorage)
		ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
			ctx,
			raceRoot.RoutingType,
			raceRoot.InfrastructureProviderID.String(),
			raceRoot.SiteID.String(),
		))
		require.NotNil(t, ipamer.PrefixFrom(ctx, fixture.prefix.Cidr))
		require.NotNil(t, ipamer.PrefixFrom(ctx, allocatedChild.Cidr))
	})

	t.Run("orders Core links with provider deletion", func(t *testing.T) {
		assertIPAMRecord := func(t *testing.T, fixture raceFixture, expected bool) {
			t.Helper()
			ipamer := cipam.NewWithStorage(ipamStorage)
			ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
				ctx,
				fixture.ipBlock.RoutingType,
				fixture.ipBlock.InfrastructureProviderID.String(),
				fixture.ipBlock.SiteID.String(),
			))
			if expected {
				require.NotNil(t, ipamer.PrefixFrom(ctx, fixture.prefix.Cidr))
				return
			}
			require.Nil(t, ipamer.PrefixFrom(ctx, fixture.prefix.Cidr))
		}

		raceCases := []struct {
			name   string
			prefix string
			run    func(t *testing.T, fixture raceFixture)
		}{
			{
				name:   "link commits first",
				prefix: "192.168.6.0",
				run: func(t *testing.T, fixture raceFixture) {
					raceCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
					defer cancel()

					linkTx, err := cdb.BeginTx(raceCtx, dbSession, nil)
					require.NoError(t, err)
					linkCommitted := false
					defer func() {
						if !linkCommitted {
							assert.NoError(t, linkTx.Rollback())
						}
					}()

					var linkBackendPID int
					err = linkTx.GetBunTx().NewSelect().
						ColumnExpr("pg_backend_pid()").
						Scan(raceCtx, &linkBackendPID)
					require.NoError(t, err)
					// Keep the link uncommitted so the provider delete reaches the
					// same row only after the link already owns it.
					sitePrefixID := uuid.New()
					_, err = cdbm.NewIPBlockDAO(dbSession).LinkSitePrefix(
						raceCtx,
						linkTx,
						fixture.ipBlock.ID,
						sitePrefixID,
					)
					require.NoError(t, err)

					rec, deleteDone, deleteDrained := startDelete(t, raceCtx, cancel, fixture.ipBlock.ID)
					require.Eventually(t, func() bool {
						var waiters int
						queryErr := dbSession.DB.NewSelect().
							ColumnExpr("count(*)").
							TableExpr("pg_catalog.pg_stat_activity").
							Where("datname = current_database()").
							Where("state = 'active'").
							Where("wait_event_type = 'Lock'").
							Where("query ILIKE '%ip_block%'").
							Where("query ILIKE '%FOR UPDATE%'").
							Where("? = ANY(pg_blocking_pids(pid))", linkBackendPID).
							Scan(raceCtx, &waiters)
						return queryErr == nil && waiters > 0
					}, 5*time.Second, 10*time.Millisecond, "provider deletion did not wait for the Core link")

					require.NoError(t, linkTx.Commit())
					linkCommitted = true
					select {
					case err = <-deleteDone:
						*deleteDrained = true
						require.NoError(t, err)
					case <-raceCtx.Done():
						t.Fatalf("provider deletion did not resume after the Core link committed: %v", raceCtx.Err())
					}
					assert.Equal(t, http.StatusConflict, rec.Code)
					assert.Contains(t, rec.Body.String(), "managed by the Site configuration")

					linked, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, fixture.ipBlock.ID, nil)
					require.NoError(t, err)
					require.NotNil(t, linked.SitePrefixID)
					assert.Equal(t, sitePrefixID, *linked.SitePrefixID)
					assertIPAMRecord(t, fixture, true)
				},
			},
			{
				name:   "deletion commits first",
				prefix: "192.168.7.0",
				run: func(t *testing.T, fixture raceFixture) {
					raceCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
					defer cancel()

					gateTx, err := cdb.BeginTx(raceCtx, dbSession, nil)
					require.NoError(t, err)
					gateCommitted := false
					defer func() {
						if !gateCommitted {
							assert.NoError(t, gateTx.Rollback())
						}
					}()
					// Provider deletion locks the IP Block row before querying
					// Allocation Constraints. Pause it at that query so the Core link
					// starts only after deletion owns the row.
					_, err = gateTx.GetBunTx().ExecContext(
						raceCtx,
						"LOCK TABLE allocation_constraint IN ACCESS EXCLUSIVE MODE",
					)
					require.NoError(t, err)
					var gateBackendPID int
					err = gateTx.GetBunTx().NewSelect().
						ColumnExpr("pg_backend_pid()").
						Scan(raceCtx, &gateBackendPID)
					require.NoError(t, err)

					rec, deleteDone, deleteDrained := startDelete(t, raceCtx, cancel, fixture.ipBlock.ID)
					var deleteBackendPID int
					require.Eventually(t, func() bool {
						queryErr := dbSession.DB.NewSelect().
							ColumnExpr("pid").
							TableExpr("pg_catalog.pg_stat_activity").
							Where("datname = current_database()").
							Where("state = 'active'").
							Where("wait_event_type = 'Lock'").
							Where("query ILIKE '%allocation_constraint%'").
							Where("? = ANY(pg_blocking_pids(pid))", gateBackendPID).
							OrderExpr("query_start DESC").
							Limit(1).
							Scan(raceCtx, &deleteBackendPID)
						return queryErr == nil && deleteBackendPID > 0
					}, 5*time.Second, 10*time.Millisecond, "provider deletion did not reach the Allocation Constraint check")

					linkTx, err := cdb.BeginTx(raceCtx, dbSession, nil)
					require.NoError(t, err)
					linkCtx, cancelLink := context.WithCancel(raceCtx)
					linkRolledBack := false
					linkJoined := false
					linkStarted := false
					linkDone := make(chan error, 1)
					t.Cleanup(func() {
						cancelLink()
						if linkStarted && !linkJoined {
							<-linkDone
							linkJoined = true
						}
						if !linkRolledBack {
							if rollbackErr := linkTx.Rollback(); rollbackErr != nil {
								t.Errorf("roll back Core link transaction: %v", rollbackErr)
							}
							linkRolledBack = true
						}
					})
					var linkBackendPID int
					err = linkTx.GetBunTx().NewSelect().
						ColumnExpr("pg_backend_pid()").
						Scan(raceCtx, &linkBackendPID)
					require.NoError(t, err)
					go func() {
						_, linkErr := cdbm.NewIPBlockDAO(dbSession).LinkSitePrefix(
							linkCtx,
							linkTx,
							fixture.ipBlock.ID,
							uuid.New(),
						)
						linkDone <- linkErr
					}()
					linkStarted = true
					require.Eventually(t, func() bool {
						var waiters int
						queryErr := dbSession.DB.NewSelect().
							ColumnExpr("count(*)").
							TableExpr("pg_catalog.pg_stat_activity").
							Where("pid = ?", linkBackendPID).
							Where("? = ANY(pg_blocking_pids(pid))", deleteBackendPID).
							Scan(raceCtx, &waiters)
						return queryErr == nil && waiters == 1
					}, 5*time.Second, 10*time.Millisecond, "Core link did not wait for provider deletion")

					require.NoError(t, gateTx.Commit())
					gateCommitted = true
					select {
					case err = <-deleteDone:
						*deleteDrained = true
						require.NoError(t, err)
					case <-raceCtx.Done():
						t.Fatalf("provider deletion did not resume after the test gate opened: %v", raceCtx.Err())
					}
					assert.Equal(t, http.StatusAccepted, rec.Code)

					select {
					case err = <-linkDone:
						linkJoined = true
						require.ErrorIs(t, err, cdb.ErrInvalidValue)
					case <-raceCtx.Done():
						t.Fatalf("Core link did not resume after provider deletion committed: %v", raceCtx.Err())
					}
					require.NoError(t, linkTx.Rollback())
					linkRolledBack = true

					_, err = cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, fixture.ipBlock.ID, nil)
					require.ErrorIs(t, err, cdb.ErrDoesNotExist)
					deleted := &cdbm.IPBlock{}
					err = dbSession.DB.NewSelect().Model(deleted).
						WhereAllWithDeleted().
						Where("ipb.id = ?", fixture.ipBlock.ID).
						Scan(ctx)
					require.NoError(t, err)
					require.NotNil(t, deleted.Deleted)
					assert.Nil(t, deleted.SitePrefixID)
					assertIPAMRecord(t, fixture, false)
				},
			},
		}

		for _, tc := range raceCases {
			t.Run(tc.name, func(t *testing.T) {
				fixture := createFixture(t, tc.name, tc.prefix)
				tc.run(t, fixture)
			})
		}
	})

	// The filtered NotFound path must leave the Tenant SitePrefix in the database.
	_, err = cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, tenantSitePrefix.ID, nil)
	require.NoError(t, err)
	_, err = cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, coreLinkedRoot.ID, nil)
	require.NoError(t, err)
	ipamer := cipam.NewWithStorage(ipamStorage)
	ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(ctx, coreLinkedRoot.RoutingType, coreLinkedRoot.InfrastructureProviderID.String(), coreLinkedRoot.SiteID.String()))
	require.NotNil(t, ipamer.PrefixFrom(ctx, ipam.GetCidrForIPBlock(ctx, coreLinkedRoot.Prefix, coreLinkedRoot.PrefixLength)))
}

type tenantIPBlockClient struct {
	tclient.Client
	createTenant func(*corev1.CreateTenantRequest) tclient.WorkflowRun
	call         func(context.Context, grpcproxy.Request) (tclient.WorkflowRun, error)
}

func (c tenantIPBlockClient) ExecuteWorkflow(ctx context.Context, _ tclient.StartWorkflowOptions, workflow any, args ...any) (tclient.WorkflowRun, error) {
	if workflow == "CreateTenant" {
		return c.createTenant(args[0].(*corev1.CreateTenantRequest)), nil
	}
	return c.call(ctx, args[0].(grpcproxy.Request))
}

type tenantIPBlockRun struct {
	tclient.WorkflowRun
	data []byte
	err  error
	wait bool
}

func (r tenantIPBlockRun) Get(ctx context.Context, value any) error {
	if r.wait {
		<-ctx.Done()
		return ctx.Err()
	}
	if value != nil {
		value.(*grpcproxy.Response).ResponseJSON = r.data
	}
	return r.err
}

type tenantIPBlockQueryHook func(context.Context, *bun.QueryEvent) context.Context

func (hook tenantIPBlockQueryHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	return hook(ctx, event)
}

func (tenantIPBlockQueryHook) AfterQuery(context.Context, *bun.QueryEvent) {}

type tenantIPBlockFixture struct {
	session            *cdb.Session
	site               *cdbm.Site
	account            *cdbm.TenantAccount
	tenant             *cdbm.Tenant
	user, providerUser *cdbm.User
	router             *echo.Echo
	core               *corev1.SitePrefix
	calls              []string
	nextError          error
	commitOnError      bool
	lastCreatedID      uuid.UUID
	beforeUpdate       func()
	nextWait           bool
	requestTimeout     time.Duration
	failMethod         string
	deadlines          []time.Time
	org                string
	duringCore         func()
	siteRequestContext context.Context
}

func newTenantIPBlockFixture(t *testing.T) *tenantIPBlockFixture {
	t.Helper()
	f := &tenantIPBlockFixture{session: common.TestInitDB(t), org: "tenant"}
	t.Cleanup(f.session.Close)
	common.TestSetupSchema(t, f.session)
	f.user = common.TestBuildUser(t, f.session, uuid.NewString(), "tenant", []string{authz.TenantAdminRole})
	f.providerUser = common.TestBuildUser(t, f.session, uuid.NewString(), "provider", []string{authz.ProviderAdminRole})
	provider := common.TestBuildInfrastructureProvider(t, f.session, "provider", "provider", f.providerUser)
	f.site = common.TestBuildSite(t, f.session, provider, "site", f.providerUser)
	var err error
	f.site, err = cdbm.NewSiteDAO(f.session).Update(context.Background(), nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, Status: cutil.GetPtr(cdbm.SiteStatusRegistered), Config: &cdbm.SiteConfigUpdateInput{TenantSitePrefix: cutil.GetPtr(true)}})
	require.NoError(t, err)
	f.tenant = common.TestBuildTenant(t, f.session, "tenant", "tenant", f.user)
	common.TestBuildTenantSite(t, f.session, f.tenant, f.site, f.user)
	f.account = common.TestBuildTenantAccountWithTargetedInstanceCreation(t, f.session, provider, &f.tenant.ID, f.tenant.Org, cdbm.TenantAccountStatusReady, f.user)
	pool := sc.NewClientPool(nil)
	pool.IDClientMap[f.site.ID.String()] = tenantIPBlockClient{createTenant: func(req *corev1.CreateTenantRequest) tclient.WorkflowRun {
		require.Equal(t, f.org, req.OrganizationId)
		f.calls = append(f.calls, "CreateTenant")
		run := tenantIPBlockRun{wait: f.nextWait}
		f.nextWait = false
		return run
	}, call: func(ctx context.Context, request grpcproxy.Request) (tclient.WorkflowRun, error) {
		deadline, ok := ctx.Deadline()
		require.True(t, ok)
		f.deadlines = append(f.deadlines, deadline)
		f.calls = append(f.calls, request.FullMethod)
		result := tenantIPBlockRun{wait: f.nextWait}
		commitOnError := false
		f.nextWait = false
		if f.failMethod == "" || request.FullMethod == f.failMethod {
			result.err = f.nextError
			f.nextError = nil
			commitOnError = f.commitOnError
			f.commitOnError = false
		}
		// Definitive failures reject before mutation; uncertain outcomes may commit.
		apply := result.err == nil || commitOnError
		var data []byte
		var err error
		switch request.FullMethod {
		case corev1.Forge_CreateSitePrefix_FullMethodName:
			req := &corev1.SitePrefixCreationRequest{}
			require.NoError(t, protojson.Unmarshal(request.RequestJSON, req))
			require.Equal(t, f.tenant.Org, req.TenantOrganizationId)
			// The row is in the caller's transaction and must not be committed yet.
			blocks, _, findErr := cdbm.NewIPBlockDAO(f.session).GetAll(context.Background(), nil, cdbm.IPBlockFilterInput{SitePrefixIDs: []uuid.UUID{uuid.MustParse(req.Id.Value)}}, cdbp.PageInput{}, nil)
			require.NoError(t, findErr)
			require.Empty(t, blocks)
			f.lastCreatedID = uuid.MustParse(req.GetId().GetValue())
			if !apply {
				return result, nil
			}
			f.core = &corev1.SitePrefix{Id: req.Id, Version: "v1", Metadata: req.Metadata, Config: &corev1.SitePrefixConfig{Prefix: req.Prefix, TenantOrganizationId: &req.TenantOrganizationId, RoutingScope: corev1.SitePrefixRoutingScope_SITE_PREFIX_ROUTING_SCOPE_DATACENTER_ONLY}, Status: &corev1.SitePrefixStatus{Authority: corev1.SitePrefixAuthority_SITE_PREFIX_AUTHORITY_TENANT_MANAGED, LifecycleState: corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_READY}}
			data, err = protojson.Marshal(f.core)
		case corev1.Forge_FindSitePrefixesByIds_FullMethodName:
			req := &corev1.SitePrefixesByIdsRequest{}
			require.NoError(t, protojson.Unmarshal(request.RequestJSON, req))
			require.Len(t, req.SitePrefixIds, 1)
			require.Equal(t, f.core.Id.Value, req.SitePrefixIds[0].GetValue())
			data, err = protojson.Marshal(&corev1.SitePrefixList{SitePrefixes: []*corev1.SitePrefix{f.core}})
		case corev1.Forge_UpdateSitePrefix_FullMethodName:
			req := &corev1.SitePrefixUpdateRequest{}
			require.NoError(t, protojson.Unmarshal(request.RequestJSON, req))
			require.Equal(t, f.core.Id.Value, req.GetId().GetValue())
			require.Equal(t, f.tenant.Org, req.TenantOrganizationId)
			require.NotNil(t, req.IfVersionMatch)
			if f.beforeUpdate != nil {
				f.beforeUpdate()
				f.beforeUpdate = nil
			}
			if req.GetIfVersionMatch() != f.core.Version {
				return tenantIPBlockRun{err: tp.NewNonRetryableApplicationError("stale SitePrefix version", swe.ErrTypeNICoFailedPrecondition, nil)}, nil
			}
			require.NotNil(t, req.Metadata)
			if !apply {
				return result, nil
			}
			f.core.Metadata = req.Metadata
			f.core.Version = uuid.NewString()
			data, err = protojson.Marshal(f.core)
		case corev1.Forge_DeleteSitePrefix_FullMethodName:
			req := &corev1.SitePrefixDeletionRequest{}
			require.NoError(t, protojson.Unmarshal(request.RequestJSON, req))
			require.Equal(t, f.core.Id.Value, req.GetId().GetValue())
			require.Equal(t, f.tenant.Org, req.TenantOrganizationId)
			if !apply {
				return result, nil
			}
			f.core.Status.LifecycleState = corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_DELETING
			data, err = protojson.Marshal(&corev1.SitePrefixDeletionResult{SitePrefix: f.core})
		default:
			t.Fatalf("unexpected Core method %s", request.FullMethod)
		}
		require.NoError(t, err)
		result.data = data
		if f.duringCore != nil {
			f.duringCore()
		}
		return result, nil
	}}
	f.router = echo.New()
	f.router.Use(middleware.AuditBody(f.session), middleware.AuditLog(f.session))
	f.router.Use(func(next echo.HandlerFunc) echo.HandlerFunc {
		return func(c echo.Context) error {
			c.Set("user", f.user)
			c.Set(cutil.APINameContextKey, "nico")
			if f.siteRequestContext != nil && strings.Contains(c.Request().URL.Path, "/site/") {
				c.SetRequest(c.Request().WithContext(f.siteRequestContext))
			}
			return next(c)
		}
	})
	base := "/v2/org/:orgName/nico/ipblock"
	cfg := common.GetTestConfig()
	f.router.POST(base, NewCreateIPBlockHandler(f.session, nil, pool, cfg).Handle)
	f.router.GET(base, NewGetAllIPBlockHandler(f.session, nil, cfg).Handle)
	f.router.GET(base+"/:id", NewGetIPBlockHandler(f.session, nil, cfg).Handle)
	f.router.PATCH(base+"/:id", NewUpdateIPBlockHandler(f.session, nil, pool, cfg).Handle)
	f.router.DELETE(base+"/:id", NewDeleteIPBlockHandler(f.session, nil, pool, cfg).Handle)
	f.router.PATCH("/v2/org/:orgName/nico/site/:id", NewUpdateSiteHandler(f.session, nil, cfg).Handle)
	f.router.DELETE("/v2/org/:orgName/nico/site/:id", NewDeleteSiteHandler(f.session, nil, cfg).Handle)
	f.router.DELETE("/v2/org/:orgName/nico/allocation/:id", NewDeleteAllocationHandler(f.session, nil, cfg).Handle)
	f.router.POST("/custom/org/:orgName/carbide/ipblock", NewCreateIPBlockHandler(f.session, nil, pool, cfg).Handle)

	return f
}
func (f *tenantIPBlockFixture) request(t *testing.T, method, path string, body any) *httptest.ResponseRecorder {
	t.Helper()
	data, err := json.Marshal(body)
	require.NoError(t, err)
	req := httptest.NewRequest(method, "/v2/org/"+f.org+"/nico/ipblock"+path, strings.NewReader(string(data)))
	if f.requestTimeout > 0 {
		ctx, cancel := context.WithTimeout(req.Context(), f.requestTimeout)
		defer cancel()
		req = req.WithContext(ctx)
	}
	req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
	rec := httptest.NewRecorder()
	f.router.ServeHTTP(rec, req)
	return rec
}
func (f *tenantIPBlockFixture) body() model.APIIPBlockCreateRequest {
	return model.APIIPBlockCreateRequest{Name: "private-root", SiteID: f.site.ID.String(), Prefix: "10.21.0.0", PrefixLength: 24, ProtocolVersion: cdbm.IPBlockProtocolVersionV4, RoutingType: cdbm.IPBlockRoutingTypeDatacenterOnly}
}
func readTenantIPBlock(t *testing.T, r *httptest.ResponseRecorder, code int) model.APIIPBlock {
	t.Helper()
	require.Equal(t, code, r.Code, r.Body.String())
	var fields map[string]json.RawMessage
	require.NoError(t, json.Unmarshal(r.Body.Bytes(), &fields))
	require.Contains(t, fields, "managed")
	var result model.APIIPBlock
	require.NoError(t, json.Unmarshal(r.Body.Bytes(), &result))
	return result
}

func checkTenantIPBlockSiteRecheck(t *testing.T, f *tenantIPBlockFixture, status int, mutateSite func(context.Context) error) {
	t.Helper()
	changed := false
	f.session.DB.AddQueryHook(tenantIPBlockQueryHook(func(ctx context.Context, event *bun.QueryEvent) context.Context {
		if changed || !strings.Contains(event.Query, "pg_try_advisory_xact_lock_shared(") {
			return ctx
		}
		changed = true
		require.NoError(t, mutateSite(ctx))
		return ctx
	}))
	response := f.request(t, http.MethodPost, "", f.body())
	require.True(t, changed)
	require.Equal(t, status, response.Code, response.Body.String())
	require.Empty(t, f.calls)
	blocks, _, err := cdbm.NewIPBlockDAO(f.session).GetAll(context.Background(), nil, cdbm.IPBlockFilterInput{SiteIDs: []uuid.UUID{f.site.ID}}, cdbp.PageInput{}, nil)
	require.NoError(t, err)
	require.Empty(t, blocks)
}

func checkTenantIPBlockLifecycle(t *testing.T, method string) {
	t.Helper()
	for _, row := range []struct {
		// An empty method shares failure cases between PATCH and DELETE.
		method string
		name   string
		check  func(*testing.T, *tenantIPBlockFixture)
	}{
		{http.MethodPost, "Core latency does not block routine Site updates", func(t *testing.T, f *tenantIPBlockFixture) {
			f.duringCore = func() {
				ctx, cancel := context.WithTimeout(context.Background(), time.Second)
				defer cancel()
				updated, err := cdbm.NewSiteDAO(f.session).Update(ctx, nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, InventoryReceived: cutil.GetPtr(time.Now())})
				require.NoError(t, err)
				require.NotNil(t, updated.InventoryReceived)
				f.duringCore = nil
				original := f.core
				body := f.body()
				body.Name, body.Prefix = "independent", "10.25.0.0"
				other := readTenantIPBlock(t, f.request(t, http.MethodPost, "", body), http.StatusCreated)
				require.NotEqual(t, original.Id.Value, other.ID)
				f.core = original
			}
			readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
		}},
		{http.MethodPost, "capability writer blocks admission and subsequent requests see the committed change", func(t *testing.T, f *tenantIPBlockFixture) {
			ctx := context.Background()
			tx, err := cdb.BeginTx(ctx, f.session, nil)
			require.NoError(t, err)
			defer func() { _ = tx.Rollback() }()
			require.NoError(t, tx.TryAcquireAdvisoryLock(ctx, siteTenantIPBlockLockID(f.site.ID), nil))
			_, err = cdbm.NewSiteDAO(f.session).Update(ctx, tx, cdbm.SiteUpdateInput{SiteID: f.site.ID, Config: &cdbm.SiteConfigUpdateInput{TenantSitePrefix: cutil.GetPtr(false)}})
			require.NoError(t, err)
			require.Equal(t, http.StatusConflict, f.request(t, http.MethodPost, "", f.body()).Code)
			require.Empty(t, f.calls)
			require.NoError(t, tx.Commit())
			require.Equal(t, http.StatusPreconditionFailed, f.request(t, http.MethodPost, "", f.body()).Code)
			require.Empty(t, f.calls)
		}},
		{http.MethodPost, "capability is rechecked after the same request preflight", func(t *testing.T, f *tenantIPBlockFixture) {
			checkTenantIPBlockSiteRecheck(t, f, http.StatusPreconditionFailed, func(ctx context.Context) error {
				_, err := cdbm.NewSiteDAO(f.session).Update(ctx, nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, Config: &cdbm.SiteConfigUpdateInput{TenantSitePrefix: cutil.GetPtr(false)}})
				return err
			})
		}},
		{http.MethodPost, "Site deleted after preflight prevents tenant creation", func(t *testing.T, f *tenantIPBlockFixture) {
			checkTenantIPBlockSiteRecheck(t, f, http.StatusBadRequest, func(ctx context.Context) error {
				return cdbm.NewSiteDAO(f.session).Delete(ctx, nil, f.site.ID)
			})
		}},
		{http.MethodPost, "inventory recovers Core creation after local persistence failure", func(t *testing.T, f *tenantIPBlockFixture) {
			failed := false
			f.session.DB.AddQueryHook(tenantIPBlockQueryHook(func(ctx context.Context, event *bun.QueryEvent) context.Context {
				if failed || !strings.HasPrefix(event.Query, `INSERT INTO "status_detail"`) {
					return ctx
				}
				failed = true
				require.Equal(t, []string{corev1.Forge_CreateSitePrefix_FullMethodName}, f.calls)
				require.NotNil(t, f.core)
				cancelled, cancel := context.WithCancel(ctx)
				cancel()
				return cancelled
			}))
			response := f.request(t, http.MethodPost, "", f.body())
			require.True(t, failed)
			require.Equal(t, http.StatusInternalServerError, response.Code, response.Body.String())
			dao := cdbm.NewIPBlockDAO(f.session)
			_, err := dao.GetByID(context.Background(), nil, f.lastCreatedID, nil)
			require.ErrorIs(t, err, cdb.ErrDoesNotExist)
			report := &corev1.SitePrefixInventory{InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, Timestamp: timestamppb.Now(), SitePrefixes: []*corev1.SitePrefix{f.core}}
			require.NoError(t, inventory.NewManageSitePrefix(f.session).UpdateSitePrefixesInDB(context.Background(), f.site.ID, report))
			recovered, err := dao.GetByID(context.Background(), nil, f.lastCreatedID, nil)
			require.NoError(t, err)
			require.Equal(t, f.core.Id.Value, recovered.ID.String())
			require.False(t, recovered.Managed)
			require.Equal(t, cdbm.IPBlockStatusReady, recovered.Status)
		}},
		{http.MethodPost, "inventory skips an in-flight prefix and reconciles the rest of the page", func(t *testing.T, f *tenantIPBlockFixture) {
			for _, method := range []string{http.MethodPost, http.MethodPatch, http.MethodDelete} {
				t.Run(method, func(t *testing.T) {
					path := ""
					var body any = f.body()
					want := http.StatusCreated
					if method != http.MethodPost {
						path = "/" + f.core.Id.Value
						body = map[string]any{"name": "updated"}
						want = http.StatusOK
						if method == http.MethodDelete {
							body = nil
							want = http.StatusAccepted
						}
					}
					receiver := inventory.NewManageSitePrefix(f.session)
					f.duringCore = func() {
						// The POST row is still invisible; PATCH/DELETE hold an existing row.
						other := proto.Clone(f.core).(*corev1.SitePrefix)
						other.Id = &corev1.SitePrefixId{Value: uuid.NewString()}
						other.Config.Prefix = map[string]string{http.MethodPost: "10.22.0.0/24", http.MethodPatch: "10.23.0.0/24", http.MethodDelete: "10.24.0.0/24"}[method]
						other.Status.LifecycleState = corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_READY
						report := &corev1.SitePrefixInventory{InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, Timestamp: timestamppb.Now(), SitePrefixes: []*corev1.SitePrefix{f.core, other}}
						ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
						defer cancel()
						require.NoError(t, receiver.UpdateSitePrefixesInDB(ctx, f.site.ID, report))
						got, err := cdbm.NewIPBlockDAO(f.session).GetByID(ctx, nil, uuid.MustParse(other.Id.Value), nil)
						require.NoError(t, err)
						require.Equal(t, cdbm.IPBlockStatusReady, got.Status)
						_, err = cdbm.NewSiteDAO(f.session).Update(ctx, nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, InventoryReceived: cutil.GetPtr(time.Now())})
						require.NoError(t, err)
						f.duringCore = nil
					}
					require.Equal(t, want, f.request(t, method, path, body).Code)
					report := &corev1.SitePrefixInventory{InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, Timestamp: timestamppb.Now(), SitePrefixes: []*corev1.SitePrefix{f.core}}
					require.NoError(t, receiver.UpdateSitePrefixesInDB(context.Background(), f.site.ID, report))
					got, err := cdbm.NewIPBlockDAO(f.session).GetByID(context.Background(), nil, uuid.MustParse(f.core.Id.Value), nil)
					require.NoError(t, err)
					if method == http.MethodDelete {
						require.Equal(t, cdbm.IPBlockStatusDeleting, got.Status)
					} else {
						require.Equal(t, cdbm.IPBlockStatusReady, got.Status)
					}
				})
			}
		}},
		{http.MethodDelete, "absence cleanup skips in-flight retirement and later removes the block", func(t *testing.T, f *tenantIPBlockFixture) {
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			id := uuid.MustParse(created.ID)
			_, err := f.session.DB.NewUpdate().Model((*cdbm.IPBlock)(nil)).
				Set("created = ?", time.Now().Add(-time.Hour)).Where("id = ?", id).Exec(context.Background())
			require.NoError(t, err)
			receiver := inventory.NewManageSitePrefix(f.session)
			report := &corev1.SitePrefixInventory{
				InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				Timestamp:       timestamppb.Now(),
				InventoryPage:   &corev1.InventoryPage{CurrentPage: 1, TotalPages: 1, PageSize: 1},
			}
			f.duringCore = func() {
				ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
				defer cancel()
				require.NoError(t, receiver.UpdateSitePrefixesInDB(ctx, f.site.ID, report))
				_, err := cdbm.NewSiteDAO(f.session).Update(ctx, nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, InventoryReceived: cutil.GetPtr(time.Now())})
				require.NoError(t, err)
				f.duringCore = nil
			}
			require.Equal(t, http.StatusAccepted, f.request(t, http.MethodDelete, "/"+created.ID, nil).Code)
			retiring := readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+created.ID, nil), http.StatusOK)
			require.Equal(t, cdbm.IPBlockStatusDeleting, retiring.Status)
			require.NoError(t, receiver.UpdateSitePrefixesInDB(context.Background(), f.site.ID, report))
			require.Equal(t, http.StatusNotFound, f.request(t, http.MethodGet, "/"+created.ID, nil).Code)
		}},
		{http.MethodPost, "empty create description remains null after a name update", func(t *testing.T, f *tenantIPBlockFixture) {
			body := f.body()
			body.Description = cutil.GetPtr("")
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", body), http.StatusCreated)
			require.Nil(t, created.Description)
			require.Empty(t, f.core.Metadata.Description)
			stored, err := cdbm.NewIPBlockDAO(f.session).GetByID(context.Background(), nil, uuid.MustParse(created.ID), nil)
			require.NoError(t, err)
			require.Nil(t, stored.Description)
			got := readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+created.ID, nil), http.StatusOK)
			require.Nil(t, got.Description)
			updated := readTenantIPBlock(t, f.request(t, http.MethodPatch, "/"+created.ID, map[string]any{"name": "renamed"}), http.StatusOK)
			require.Equal(t, "renamed", updated.Name)
			require.Nil(t, updated.Description)
		}},
		{http.MethodPost, "create metadata deletion and inventory", func(t *testing.T, f *tenantIPBlockFixture) {
			result := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			require.Equal(t, cdbm.IPBlockStatusProvisioning, result.Status)
			require.False(t, result.Managed)
			block, err := cdbm.NewIPBlockDAO(f.session).GetByID(context.Background(), nil, uuid.MustParse(result.ID), nil)
			require.NoError(t, err)
			require.False(t, block.Managed)
			require.Equal(t, block.ID, *block.SitePrefixID)
			report := &corev1.SitePrefixInventory{InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, Timestamp: timestamppb.Now(), SitePrefixes: []*corev1.SitePrefix{f.core}}
			receiver := inventory.NewManageSitePrefix(f.session)
			require.NoError(t, receiver.UpdateSitePrefixesInDB(context.Background(), f.site.ID, report))
			response := f.request(t, http.MethodGet, "/"+result.ID+"?includeUsageStats=true", nil)
			got := readTenantIPBlock(t, response, http.StatusOK)
			var fields map[string]any
			require.NoError(t, json.Unmarshal(response.Body.Bytes(), &fields))
			require.NotContains(t, fields, "usageStats")
			require.Equal(t, cdbm.IPBlockStatusReady, got.Status)
			f.core.Metadata.Labels = []*corev1.Label{{Key: "existing", Value: cutil.GetPtr("preserved")}}
			updated := readTenantIPBlock(t, f.request(t, http.MethodPatch, "/"+result.ID, map[string]any{"name": "renamed"}), http.StatusOK)
			require.Equal(t, "renamed", updated.Name)
			require.Nil(t, updated.Description)
			require.Equal(t, f.deadlines[1], f.deadlines[2], "both Core calls must share one overall deadline")
			require.Equal(t, "preserved", f.core.Metadata.Labels[0].GetValue())
			// Inventory only changes lifecycle; it cannot undo an API metadata update.
			f.core.Metadata.Name = "old-name"
			require.NoError(t, receiver.UpdateSitePrefixesInDB(context.Background(), f.site.ID, report))
			updated = readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+result.ID, nil), http.StatusOK)
			require.Equal(t, "renamed", updated.Name)
			_, err = cdbm.NewSiteDAO(f.session).Update(context.Background(), nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, Config: &cdbm.SiteConfigUpdateInput{TenantSitePrefix: cutil.GetPtr(false)}})
			require.NoError(t, err)
			updated = readTenantIPBlock(t, f.request(t, http.MethodPatch, "/"+result.ID, map[string]any{"name": "renamed-while-disabled"}), http.StatusOK)
			require.Equal(t, "renamed-while-disabled", updated.Name)
			require.Equal(t, updated.Name, f.core.Metadata.Name)
			stored, err := cdbm.NewIPBlockDAO(f.session).GetByID(context.Background(), nil, uuid.MustParse(result.ID), nil)
			require.NoError(t, err)
			require.Equal(t, updated.Name, stored.Name)
			require.Equal(t, http.StatusAccepted, f.request(t, http.MethodDelete, "/"+result.ID, nil).Code)
			f.core.Status.LifecycleState = corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_READY
			require.NoError(t, receiver.UpdateSitePrefixesInDB(context.Background(), f.site.ID, report))
			got = readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+result.ID, nil), http.StatusOK)
			require.Equal(t, cdbm.IPBlockStatusDeleting, got.Status)
			calls := len(f.calls)
			require.Equal(t, http.StatusConflict, f.request(t, http.MethodPatch, "/"+result.ID, map[string]any{"name": "too-late"}).Code)
			require.Len(t, f.calls, calls)

			require.Equal(t, http.StatusAccepted, f.request(t, http.MethodDelete, "/"+result.ID, nil).Code)
		}},
		{http.MethodPost, "Core create timeout rolls back and inventory recovers the same ID", func(t *testing.T, f *tenantIPBlockFixture) {
			f.nextWait = true
			f.requestTimeout = time.Second
			require.Equal(t, http.StatusGatewayTimeout, f.request(t, http.MethodPost, "", f.body()).Code)
			f.requestTimeout = 0
			blocks, _, err := cdbm.NewIPBlockDAO(f.session).GetAll(context.Background(), nil, cdbm.IPBlockFilterInput{TenantIDs: []uuid.UUID{f.tenant.ID}}, cdbp.PageInput{}, nil)
			require.NoError(t, err)
			require.Empty(t, blocks)
			receiver := inventory.NewManageSitePrefix(f.session)
			require.NoError(t, receiver.UpdateSitePrefixesInDB(context.Background(), f.site.ID, &corev1.SitePrefixInventory{InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, SitePrefixes: []*corev1.SitePrefix{f.core}}))
			result := readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+f.core.Id.Value, nil), http.StatusOK)
			require.Equal(t, f.core.Id.Value, result.ID)
		}},
		{http.MethodPost, "definitive create rejection rolls back and releases admission", func(t *testing.T, f *tenantIPBlockFixture) {
			for _, failure := range []struct {
				name, kind, message, publicMessage string
				code                               int
			}{
				{"provider deny prefix", swe.ErrTypeNICoInvalidArgument, "tenant SitePrefix 10.20.0.0/24 overlaps configured deny prefix 10.20.0.0/16", "Check that the prefix is permitted at this Site", http.StatusBadRequest},
				{"conflict", swe.ErrTypeNICoAlreadyExists, "Core rejected create", "Conflict", http.StatusConflict},
				{"site isolation quota", swe.ErrTypeNICoResourceExhausted, "SitePrefix isolation rule limit reached: rules in use 231, after creation 232, limit 256", "Release unused IP Blocks", http.StatusTooManyRequests},
			} {
				t.Run(failure.name, func(t *testing.T) {
					f.nextError = tp.NewNonRetryableApplicationError(failure.message, failure.kind, nil)
					response := f.request(t, http.MethodPost, "", f.body())
					require.Equal(t, failure.code, response.Code, response.Body.String())
					require.NotContains(t, response.Body.String(), failure.message)
					require.Contains(t, response.Body.String(), failure.publicMessage)
					_, err := cdbm.NewIPBlockDAO(f.session).GetByID(context.Background(), nil, f.lastCreatedID, nil)
					require.ErrorIs(t, err, cdb.ErrDoesNotExist)
					require.Nil(t, f.core, "definitive create rejection must not create a Core root")
				})
			}
			readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
		}},
		{http.MethodPost, "local Site client lookup failure returns an internal error", func(t *testing.T, f *tenantIPBlockFixture) {
			f.router.POST("/v2/org/:orgName/nico/ipblock", NewCreateIPBlockHandler(f.session, nil, nil, common.GetTestConfig()).Handle)
			response := f.request(t, http.MethodPost, "", f.body())
			require.Equal(t, http.StatusInternalServerError, response.Code)
			require.Contains(t, response.Body.String(), "Failed to retrieve client for Site")
			require.Empty(t, f.calls)
		}},
		{http.MethodPost, "timeout rechecking Site access returns 504 before prefix creation", func(t *testing.T, f *tenantIPBlockFixture) {
			var locked, timedOut bool
			f.session.DB.AddQueryHook(tenantIPBlockQueryHook(func(ctx context.Context, event *bun.QueryEvent) context.Context {
				if strings.Contains(event.Query, "pg_try_advisory_xact_lock_shared(") {
					locked = true
				}
				if locked && !timedOut && strings.Contains(event.Query, `FROM "allocation"`) {
					timedOut = true
					expired, cancel := context.WithDeadline(ctx, time.Now())
					t.Cleanup(cancel)
					return expired
				}
				return ctx
			}))
			response := f.request(t, http.MethodPost, "", f.body())
			require.True(t, timedOut)
			require.Equal(t, http.StatusGatewayTimeout, response.Code)
			require.Empty(t, f.calls)
		}},
		{http.MethodPost, "access revoked after preflight rejects creation before Core", func(t *testing.T, f *tenantIPBlockFixture) {
			revoked := false
			f.session.DB.AddQueryHook(tenantIPBlockQueryHook(func(ctx context.Context, event *bun.QueryEvent) context.Context {
				if !revoked && strings.Contains(event.Query, "pg_try_advisory_xact_lock_shared(") {
					revoked = true
					_, err := cdbm.NewTenantAccountDAO(f.session).Update(ctx, nil, cdbm.TenantAccountUpdateInput{TenantAccountID: f.account.ID, Status: cutil.GetPtr(cdbm.TenantAccountStatusPending)})
					require.NoError(t, err)
				}
				return ctx
			}))
			response := f.request(t, http.MethodPost, "", f.body())
			require.True(t, revoked)
			require.Equal(t, http.StatusForbidden, response.Code)
			require.Empty(t, f.calls)
		}},
		{http.MethodPost, "privileged first use provisions the Tenant before creating the prefix", func(t *testing.T, f *tenantIPBlockFixture) {
			ctx := context.Background()
			dao := cdbm.NewTenantSiteDAO(f.session)
			association, err := dao.GetByTenantIDAndSiteID(ctx, nil, f.tenant.ID, f.site.ID, nil)
			require.NoError(t, err)
			require.NoError(t, dao.Delete(ctx, nil, association.ID))
			readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			require.Equal(t, []string{"CreateTenant", corev1.Forge_CreateSitePrefix_FullMethodName}, f.calls)
			_, err = dao.GetByTenantIDAndSiteID(ctx, nil, f.tenant.ID, f.site.ID, nil)
			require.NoError(t, err)
		}},
		{http.MethodPost, "first use timeout leaves the prefix uncreated and permits retry", func(t *testing.T, f *tenantIPBlockFixture) {
			ctx := context.Background()
			dao := cdbm.NewTenantSiteDAO(f.session)
			association, err := dao.GetByTenantIDAndSiteID(ctx, nil, f.tenant.ID, f.site.ID, nil)
			require.NoError(t, err)
			require.NoError(t, dao.Delete(ctx, nil, association.ID))
			f.nextWait, f.requestTimeout = true, time.Second
			response := f.request(t, http.MethodPost, "", f.body())
			require.Equal(t, http.StatusGatewayTimeout, response.Code)
			require.Equal(t, []string{"CreateTenant"}, f.calls)
			f.requestTimeout = 0
			f.nextError = tp.NewNonRetryableApplicationError("tenant not found", swe.ErrTypeNICoObjectNotFound, nil)
			response = f.request(t, http.MethodPost, "", f.body())
			require.Equal(t, http.StatusServiceUnavailable, response.Code, response.Body.String())
			require.Contains(t, response.Body.String(), "Retry creation")
			_, err = cdbm.NewIPBlockDAO(f.session).GetByID(ctx, nil, f.lastCreatedID, nil)
			require.ErrorIs(t, err, cdb.ErrDoesNotExist)
			readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			require.Equal(t, []string{"CreateTenant", corev1.Forge_CreateSitePrefix_FullMethodName, corev1.Forge_CreateSitePrefix_FullMethodName}, f.calls)
		}},
		{http.MethodPost, "an admitted create remains removable after access is revoked", func(t *testing.T, f *tenantIPBlockFixture) {
			f.duringCore = func() {
				dao := cdbm.NewTenantSiteDAO(f.session)
				association, err := dao.GetByTenantIDAndSiteID(context.Background(), nil, f.tenant.ID, f.site.ID, nil)
				require.NoError(t, err)
				_, err = dao.Update(context.Background(), nil, cdbm.TenantSiteUpdateInput{TenantSiteID: association.ID, Config: &cdbm.TenantSiteConfig{TargetedInstanceCreation: cutil.GetPtr(false)}})
				require.NoError(t, err)
				f.duringCore = nil
			}
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			require.Equal(t, http.StatusForbidden, f.request(t, http.MethodPatch, "/"+created.ID, map[string]any{"name": "after-removal"}).Code)
			require.Equal(t, http.StatusForbidden, f.request(t, http.MethodPost, "", f.body()).Code)
			listed := f.request(t, http.MethodGet, "?siteId="+f.site.ID.String(), nil)
			require.Equal(t, http.StatusOK, listed.Code)
			var blocks []model.APIIPBlock
			require.NoError(t, json.Unmarshal(listed.Body.Bytes(), &blocks))
			require.Len(t, blocks, 1)
			require.Equal(t, created.ID, blocks[0].ID)
			require.Len(t, f.calls, 1)
			require.Equal(t, http.StatusAccepted, f.request(t, http.MethodDelete, "/"+created.ID, nil).Code)
		}},
		{http.MethodPatch, "immutable fields reject the entire metadata update", func(t *testing.T, f *tenantIPBlockFixture) {
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			calls := len(f.calls)
			response := f.request(t, http.MethodPatch, "/"+created.ID, map[string]any{"name": "must-not-change", "prefix": "10.30.0.0"})
			require.Equal(t, http.StatusBadRequest, response.Code, response.Body.String())
			var apiErr sdk.NICoAPIError
			require.NoError(t, json.Unmarshal(response.Body.Bytes(), &apiErr))
			require.Equal(t, "Failed to parse request data, potentially invalid structure", apiErr.GetMessage())
			require.Nil(t, apiErr.Data)
			require.Len(t, f.calls, calls)
			stored, err := cdbm.NewIPBlockDAO(f.session).GetByID(context.Background(), nil, uuid.MustParse(created.ID), nil)
			require.NoError(t, err)
			require.Equal(t, created.Name, stored.Name)
			require.Equal(t, created.Prefix, stored.Prefix)
		}},
		{http.MethodPatch, "inconsistent Core ownership prevents metadata mutation", func(t *testing.T, f *tenantIPBlockFixture) {
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			f.core.Config.TenantOrganizationId = cutil.GetPtr("other-tenant")
			calls := len(f.calls)
			response := f.request(t, http.MethodPatch, "/"+created.ID, map[string]any{"name": "must-not-change"})
			require.Equal(t, http.StatusBadGateway, response.Code, response.Body.String())
			var apiError map[string]any
			require.NoError(t, json.Unmarshal(response.Body.Bytes(), &apiError))
			require.Equal(t, "Core returned an inconsistent SitePrefix", apiError["message"])
			require.Nil(t, apiError["data"])
			require.Equal(t, []string{corev1.Forge_FindSitePrefixesByIds_FullMethodName}, f.calls[calls:])
			require.Equal(t, created.Name, f.core.Metadata.Name)
			persisted := readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+created.ID, nil), http.StatusOK)
			require.Equal(t, created.Name, persisted.Name)
			require.Equal(t, created.Status, persisted.Status)
		}},

		{http.MethodPatch, "concurrent Core update rejects the stale version and permits retry", func(t *testing.T, f *tenantIPBlockFixture) {
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			f.beforeUpdate = func() { f.core.Version = "external-v2" }
			response := f.request(t, http.MethodPatch, "/"+created.ID, map[string]any{"name": "retried-name"})
			require.Equal(t, http.StatusPreconditionFailed, response.Code, response.Body.String())
			require.Equal(t, "external-v2", f.core.Version)
			require.Equal(t, created.Name, f.core.Metadata.Name)
			persisted := readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+created.ID, nil), http.StatusOK)
			require.Equal(t, created.Name, persisted.Name)
			require.Equal(t, created.Status, persisted.Status)
			updated := readTenantIPBlock(t, f.request(t, http.MethodPatch, "/"+created.ID, map[string]any{"name": "retried-name"}), http.StatusOK)
			require.Equal(t, "retried-name", updated.Name)
			require.NotEqual(t, "external-v2", f.core.Version)
		}},
		{"", "mutation failures roll back REST changes", func(t *testing.T, f *tenantIPBlockFixture) {
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			for _, mutation := range []struct {
				method, coreMethod string
				body               any
				errorType          string
				code               int
			}{
				{http.MethodPatch, corev1.Forge_UpdateSitePrefix_FullMethodName, map[string]any{"description": "committed-in-core"}, swe.ErrTypeNICoUnavailable, http.StatusServiceUnavailable},
				{http.MethodPatch, corev1.Forge_FindSitePrefixesByIds_FullMethodName, map[string]any{"name": "lookup-failed"}, swe.ErrTypeNICoDenied, http.StatusForbidden},
				{http.MethodDelete, corev1.Forge_DeleteSitePrefix_FullMethodName, nil, swe.ErrTypeNICoUnavailable, http.StatusServiceUnavailable},
			} {
				if mutation.method != method {
					continue
				}
				before := proto.Clone(f.core)
				f.commitOnError = mutation.errorType == swe.ErrTypeNICoUnavailable
				f.failMethod = mutation.coreMethod
				f.nextError = tp.NewNonRetryableApplicationError("private Core failure detail", mutation.errorType, nil)
				response := f.request(t, mutation.method, "/"+created.ID, mutation.body)
				require.Equal(t, mutation.code, response.Code, response.Body.String())
				require.NotContains(t, response.Body.String(), "private Core failure detail")
				if mutation.errorType != swe.ErrTypeNICoUnavailable {
					require.True(t, proto.Equal(before, f.core), "definitive rejection must not mutate Core")
				}
				persisted := readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+created.ID, nil), http.StatusOK)
				require.Equal(t, created.Name, persisted.Name)
				require.Equal(t, created.Status, persisted.Status)
				require.Equal(t, created.Description, persisted.Description)
				if mutation.method == http.MethodPatch && mutation.errorType == swe.ErrTypeNICoUnavailable {
					require.NotEqual(t, before.(*corev1.SitePrefix).Version, f.core.Version, "uncertain committed update advances the version")
					f.failMethod = ""
					created = readTenantIPBlock(t, f.request(t, http.MethodPatch, "/"+created.ID, map[string]any{"name": "confirmed"}), http.StatusOK)
					require.Equal(t, "committed-in-core", *created.Description)
				}
			}
		}},
		{http.MethodPost, "privacy and allocation ownership", func(t *testing.T, f *tenantIPBlockFixture) {
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			allocated, err := cdbm.NewIPBlockDAO(f.session).Create(context.Background(), nil, cdbm.IPBlockCreateInput{
				Name: "allocated", SiteID: f.site.ID, InfrastructureProviderID: f.site.InfrastructureProviderID, TenantID: &f.tenant.ID,
				Managed: cutil.GetPtr(true), Prefix: "10.22.0.0", PrefixLength: 24, ProtocolVersion: cdbm.IPBlockProtocolVersionV4,
				RoutingType: cdbm.IPBlockRoutingTypeDatacenterOnly, Status: cdbm.IPBlockStatusReady, CreatedBy: &f.user.ID})
			require.NoError(t, err)
			storage := ipam.NewIpamStorage(f.session.DB, nil)
			private, err := cdbm.NewIPBlockDAO(f.session).GetByID(context.Background(), nil, uuid.MustParse(created.ID), nil)
			require.NoError(t, err)
			for _, block := range []*cdbm.IPBlock{private, allocated} {
				_, err = ipam.CreateIpamEntryForIPBlock(context.Background(), storage, block.Prefix, block.PrefixLength, block.RoutingType, block.InfrastructureProviderID.String(), block.SiteID.String())
				require.NoError(t, err)
			}
			// A lookup would expose usage for the private CIDR if the list guard regressed.
			usage, err := ipam.GetIpamUsageForIPBlock(context.Background(), storage, private)
			require.NoError(t, err)
			require.NotNil(t, usage)
			for _, id := range []string{allocated.ID.String(), uuid.NewString()} {
				for _, method := range []string{http.MethodPatch, http.MethodDelete} {
					require.Equal(t, http.StatusNotFound, f.request(t, method, "/"+id, map[string]any{"name": "forbidden"}).Code)
				}
			}
			listed := f.request(t, http.MethodGet, "?orderBy=NAME_ASC&pageSize=1&includeUsageStats=true", nil)
			require.Equal(t, http.StatusOK, listed.Code, listed.Body.String())
			var blocks []model.APIIPBlock
			require.NoError(t, json.Unmarshal(listed.Body.Bytes(), &blocks))
			require.Len(t, blocks, 1)
			require.True(t, blocks[0].Managed)
			require.NotNil(t, blocks[0].UsageStats)
			require.Contains(t, listed.Header().Get("X-Pagination"), `"total":2`)
			listed = f.request(t, http.MethodGet, "?orderBy=NAME_ASC&pageSize=1&pageNumber=2&includeUsageStats=true", nil)
			require.Equal(t, http.StatusOK, listed.Code, listed.Body.String())
			require.NoError(t, json.Unmarshal(listed.Body.Bytes(), &blocks))
			require.Len(t, blocks, 1)
			require.Equal(t, created.ID, blocks[0].ID)
			require.False(t, blocks[0].Managed)
			var wireBlocks []map[string]json.RawMessage
			require.NoError(t, json.Unmarshal(listed.Body.Bytes(), &wireBlocks))
			require.NotContains(t, wireBlocks[0], "usageStats")
			calls := len(f.calls)
			f.org = "other-tenant"
			f.user = common.TestBuildUser(t, f.session, uuid.NewString(), f.org, []string{authz.TenantAdminRole})
			common.TestBuildTenant(t, f.session, "other-tenant", f.org, f.user)
			page := f.request(t, http.MethodGet, "?siteId="+f.site.ID.String(), nil)
			require.Equal(t, http.StatusOK, page.Code, page.Body.String())
			require.JSONEq(t, "[]", page.Body.String())
			require.Contains(t, page.Header().Get("X-Pagination"), `"total":0`)
			unknownSite := f.request(t, http.MethodGet, "?siteId="+uuid.NewString(), nil)
			require.Equal(t, http.StatusBadRequest, unknownSite.Code)
			for _, method := range []string{http.MethodGet, http.MethodPatch, http.MethodDelete} {
				require.Equal(t, http.StatusNotFound, f.request(t, method, "/"+created.ID, map[string]any{"name": "forbidden"}).Code)
			}
			f.user = common.TestBuildUser(t, f.session, uuid.NewString(), f.org, []string{authz.ProviderAdminRole, authz.TenantAdminRole})
			common.TestBuildInfrastructureProvider(t, f.session, "other-provider", f.org, f.user)
			for _, method := range []string{http.MethodPatch, http.MethodDelete} {
				foreign := f.request(t, method, "/"+created.ID, map[string]any{"name": "forbidden"})
				unknown := f.request(t, method, "/"+uuid.NewString(), map[string]any{"name": "forbidden"})
				require.Equal(t, http.StatusNotFound, foreign.Code)
				require.Equal(t, unknown.Body.String(), foreign.Body.String())
			}
			f.org, f.user = "provider", f.providerUser
			require.Equal(t, http.StatusNotFound, f.request(t, http.MethodGet, "/"+created.ID, nil).Code)
			require.Len(t, f.calls, calls)
		}},
		{http.MethodPost, "capability association and strict request validation", func(t *testing.T, f *tenantIPBlockFixture) {
			_, err := cdbm.NewSiteDAO(f.session).Update(context.Background(), nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, Status: cutil.GetPtr(cdbm.SiteStatusError)})
			require.NoError(t, err)
			require.Equal(t, http.StatusBadRequest, f.request(t, http.MethodPost, "", f.body()).Code)
			require.Empty(t, f.calls)
			_, err = cdbm.NewSiteDAO(f.session).Update(context.Background(), nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, Status: cutil.GetPtr(cdbm.SiteStatusRegistered)})
			require.NoError(t, err)
			_, err = f.session.DB.ExecContext(context.Background(), "UPDATE site SET config = NULL WHERE id = ?", f.site.ID)
			require.NoError(t, err)
			require.Equal(t, http.StatusPreconditionFailed, f.request(t, http.MethodPost, "", f.body()).Code)
			_, err = cdbm.NewSiteDAO(f.session).Update(context.Background(), nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, Config: &cdbm.SiteConfigUpdateInput{TenantSitePrefix: cutil.GetPtr(false)}})
			require.NoError(t, err)
			require.Equal(t, http.StatusPreconditionFailed, f.request(t, http.MethodPost, "", f.body()).Code)
			_, err = cdbm.NewSiteDAO(f.session).Update(context.Background(), nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, Config: &cdbm.SiteConfigUpdateInput{TenantSitePrefix: cutil.GetPtr(true)}})
			require.NoError(t, err)
			data, err := json.Marshal(f.body())
			require.NoError(t, err)
			var body map[string]any
			require.NoError(t, json.Unmarshal(data, &body))
			body["managed"] = true
			rejected := f.request(t, http.MethodPost, "", body)
			require.Equal(t, http.StatusBadRequest, rejected.Code)
			var apiErr sdk.NICoAPIError
			require.NoError(t, json.Unmarshal(rejected.Body.Bytes(), &apiErr))
			require.Equal(t, "Failed to parse request data, potentially invalid structure", apiErr.GetMessage())
			require.Nil(t, apiErr.Data)
			require.Empty(t, f.calls)
			f.org = "unattached"
			f.user = common.TestBuildUser(t, f.session, uuid.NewString(), f.org, []string{authz.TenantAdminRole})
			common.TestBuildTenant(t, f.session, "unattached", f.org, f.user)
			existing := f.request(t, http.MethodPost, "", f.body())
			require.Equal(t, http.StatusForbidden, existing.Code)
			unknownBody := f.body()
			unknownBody.SiteID = uuid.NewString()
			unknown := f.request(t, http.MethodPost, "", unknownBody)
			require.Equal(t, http.StatusBadRequest, unknown.Code)
			require.Empty(t, f.calls)
		}},
		{method, "generated SDK decodes mutation errors", func(t *testing.T, f *tenantIPBlockFixture) {
			id := ""
			if method != http.MethodPost {
				id = readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated).ID
			}
			server := httptest.NewServer(f.router)
			defer server.Close()
			cfg := sdk.NewConfiguration()
			cfg.Servers = sdk.ServerConfigurations{{URL: server.URL}}
			client := sdk.NewAPIClient(cfg)
			for _, row := range []struct {
				name, method, errorType string
				code                    int
				message                 string
			}{
				{"internal workflow failure", "", "InternalFailure", http.StatusInternalServerError, "Core IP Block request failed: Internal Server Error"},
				{"operation unavailable on deployed Core", "", swe.ErrTypeNICoUnimplemented, http.StatusNotImplemented, "Core IP Block request failed: Not Implemented"},
				{"tenant setup pending", http.MethodPost, swe.ErrTypeNICoObjectNotFound, http.StatusServiceUnavailable, "Tenant setup at this Site is incomplete. Retry creation after setup completes."},
				{"Core authority prevents retirement", http.MethodDelete, swe.ErrTypeNICoFailedPrecondition, http.StatusPreconditionFailed, "IP Block precondition failed. Refresh the resource and verify its state before retrying"},
			} {
				if row.method != "" && row.method != method {
					continue
				}
				t.Run(row.name, func(t *testing.T) {
					f.nextError = tp.NewNonRetryableApplicationError("private Core failure detail", row.errorType, nil)
					var response *http.Response
					var err error
					switch method {
					case http.MethodPost:
						request := sdk.NewIpBlockCreateRequest("sdk-private", f.site.ID.String(), cdbm.IPBlockRoutingTypeDatacenterOnly, "10.21.0.0", 24, cdbm.IPBlockProtocolVersionV4)
						_, response, err = client.IPBlockAPI.CreateIpblock(context.Background(), f.org).IpBlockCreateRequest(*request).Execute()
					case http.MethodPatch:
						f.failMethod = corev1.Forge_UpdateSitePrefix_FullMethodName
						request := sdk.NewIpBlockUpdateRequest()
						request.SetName("sdk-renamed")
						_, response, err = client.IPBlockAPI.UpdateIpblock(context.Background(), f.org, id).IpBlockUpdateRequest(*request).Execute()
					case http.MethodDelete:
						_, response, err = client.IPBlockAPI.DeleteIpblock(context.Background(), f.org, id).Execute()
					}
					require.NotNil(t, response)
					require.Equal(t, row.code, response.StatusCode)
					var apiError *sdk.GenericOpenAPIError
					require.ErrorAs(t, err, &apiError)
					decoded, ok := apiError.Model().(sdk.NICoAPIError)
					require.True(t, ok, "response must decode as NICoAPIError")
					require.Equal(t, "nico", decoded.GetSource())
					require.Equal(t, row.message, decoded.GetMessage())
					require.Nil(t, decoded.Data)
				})
			}
		}},
		{http.MethodPost, "generated SDK tenant IP Block round trip", func(t *testing.T, f *tenantIPBlockFixture) {
			server := httptest.NewServer(f.router)
			defer server.Close()
			cfg := sdk.NewConfiguration()
			cfg.Servers = sdk.ServerConfigurations{{URL: server.URL}}
			client := sdk.NewAPIClient(cfg)
			capabilities := sdk.NewSiteCapabilitiesUpdateRequest()
			capabilities.SetTenantSitePrefix(false)
			siteUpdate := sdk.NewSiteUpdateRequest()
			siteUpdate.SetCapabilities(*capabilities)
			_, response, err := client.SiteAPI.UpdateSite(context.Background(), f.org, f.site.ID.String()).SiteUpdateRequest(*siteUpdate).Execute()
			require.Error(t, err)
			require.Equal(t, http.StatusForbidden, response.StatusCode)
			tenantUser := f.user
			f.user = f.providerUser
			for _, enabled := range []bool{false, true} {
				capabilities.SetTenantSitePrefix(enabled)
				siteUpdate.SetCapabilities(*capabilities)
				site, _, err := client.SiteAPI.UpdateSite(context.Background(), "provider", f.site.ID.String()).SiteUpdateRequest(*siteUpdate).Execute()
				require.NoError(t, err)
				storedCapabilities := site.GetCapabilities()
				require.Equal(t, enabled, storedCapabilities.GetTenantSitePrefix())
				persisted, err := cdbm.NewSiteDAO(f.session).GetByID(context.Background(), nil, f.site.ID, nil, false, false)
				require.NoError(t, err)
				require.Equal(t, enabled, persisted.Config.TenantSitePrefix)
			}
			f.user = tenantUser
			request := sdk.NewIpBlockCreateRequest("sdk-private", f.site.ID.String(), cdbm.IPBlockRoutingTypeDatacenterOnly, "10.21.0.0", 24, cdbm.IPBlockProtocolVersionV4)
			created, response, err := client.IPBlockAPI.CreateIpblock(context.Background(), f.org).IpBlockCreateRequest(*request).Execute()
			require.NoError(t, err)
			require.Equal(t, http.StatusCreated, response.StatusCode)
			require.False(t, created.GetManaged())
			require.Equal(t, "/v2/org/tenant/nico/ipblock/"+created.GetId(), response.Header.Get("Location"))
			got, _, err := client.IPBlockAPI.GetIpblock(context.Background(), f.org, created.GetId()).Execute()
			require.NoError(t, err)
			require.Equal(t, created.GetId(), got.GetId())
			update := sdk.NewIpBlockUpdateRequest()
			update.SetName("sdk-renamed")
			got, _, err = client.IPBlockAPI.UpdateIpblock(context.Background(), f.org, created.GetId()).IpBlockUpdateRequest(*update).Execute()
			require.NoError(t, err)
			require.Equal(t, "sdk-renamed", got.GetName())
			_, response, err = client.IPBlockAPI.DeleteIpblock(context.Background(), f.org, created.GetId()).Execute()
			require.NoError(t, err)
			require.Equal(t, http.StatusAccepted, response.StatusCode)
		}},
		{"", "absence cleanup after preflight returns not found", func(t *testing.T, f *tenantIPBlockFixture) {
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			require.Equal(t, http.StatusAccepted, f.request(t, http.MethodDelete, "/"+created.ID, nil).Code)
			calls := len(f.calls)
			removed := false
			f.session.DB.AddQueryHook(tenantIPBlockQueryHook(func(ctx context.Context, event *bun.QueryEvent) context.Context {
				if removed || !strings.Contains(event.Query, "pg_try_advisory_xact_lock_shared(") {
					return ctx
				}
				removed = true
				require.NoError(t, cdbm.NewIPBlockDAO(f.session).Delete(ctx, nil, uuid.MustParse(created.ID)))
				return ctx
			}))
			response := f.request(t, method, "/"+created.ID, map[string]any{"name": "renamed"})
			require.True(t, removed)
			require.Equal(t, http.StatusNotFound, response.Code, response.Body.String())
			require.JSONEq(t, f.request(t, method, "/"+uuid.NewString(), map[string]any{"name": "renamed"}).Body.String(), response.Body.String())
			require.Len(t, f.calls, calls)
		}},
		{http.MethodDelete, "retirement survives removal of the last Allocation", func(t *testing.T, f *tenantIPBlockFixture) {
			allocation := common.TestBuildAllocation(t, f.session, f.site, f.tenant, "last-allocation", f.providerUser)
			_, err := cdbm.NewTenantAccountDAO(f.session).Update(context.Background(), nil, cdbm.TenantAccountUpdateInput{TenantAccountID: f.account.ID, Status: cutil.GetPtr(cdbm.TenantAccountStatusPending)})
			require.NoError(t, err)
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			tenantUser := f.user
			f.user = f.providerUser
			req := httptest.NewRequest(http.MethodDelete, "/v2/org/provider/nico/allocation/"+allocation.ID.String(), nil)
			rec := httptest.NewRecorder()
			f.router.ServeHTTP(rec, req)
			require.Equal(t, http.StatusAccepted, rec.Code, rec.Body.String())
			_, err = cdbm.NewTenantSiteDAO(f.session).GetByTenantIDAndSiteID(context.Background(), nil, f.tenant.ID, f.site.ID, nil)
			require.ErrorIs(t, err, cdb.ErrDoesNotExist)
			f.user = tenantUser
			require.Equal(t, http.StatusAccepted, f.request(t, http.MethodDelete, "/"+created.ID, nil).Code)
			require.Equal(t, corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_DELETING, f.core.Status.LifecycleState)
		}},
		{http.MethodPost, "validation includes actionable field errors", func(t *testing.T, f *tenantIPBlockFixture) {
			body := f.body()
			body.Prefix = "8.8.8.0"
			response := f.request(t, http.MethodPost, "", body)
			require.Equal(t, http.StatusBadRequest, response.Code)
			var apiErr sdk.NICoAPIError
			require.NoError(t, json.Unmarshal(response.Body.Bytes(), &apiErr))
			require.Equal(t, "Error validating IP Block creation request data", apiErr.GetMessage())
			require.Contains(t, apiErr.Data["prefix"], "RFC1918")
		}},
		{http.MethodPatch, "cleared Core description converges after an uncertain update", func(t *testing.T, f *tenantIPBlockFixture) {
			body := f.body()
			body.Description = cutil.GetPtr("original description")
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", body), http.StatusCreated)
			f.commitOnError = true
			f.failMethod = corev1.Forge_UpdateSitePrefix_FullMethodName
			f.nextError = tp.NewNonRetryableApplicationError("lost reply", swe.ErrTypeNICoUnavailable, nil)
			require.Equal(t, http.StatusServiceUnavailable, f.request(t, http.MethodPatch, "/"+created.ID, map[string]any{"description": ""}).Code)
			require.Empty(t, f.core.Metadata.Description)
			stored, err := cdbm.NewIPBlockDAO(f.session).GetByID(context.Background(), nil, uuid.MustParse(created.ID), nil)
			require.NoError(t, err)
			require.Equal(t, body.Description, stored.Description)
			updated := readTenantIPBlock(t, f.request(t, http.MethodPatch, "/"+created.ID, map[string]any{"name": "recovered-name"}), http.StatusOK)
			require.Equal(t, "recovered-name", updated.Name)
			require.Nil(t, updated.Description)
			stored, err = cdbm.NewIPBlockDAO(f.session).GetByID(context.Background(), nil, uuid.MustParse(created.ID), nil)
			require.NoError(t, err)
			require.Nil(t, stored.Description)
		}},
		{http.MethodPatch, "explicit empty description clears REST and Core metadata", func(t *testing.T, f *tenantIPBlockFixture) {
			body := f.body()
			body.Description = cutil.GetPtr("original description")
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", body), http.StatusCreated)
			updated := readTenantIPBlock(t, f.request(t, http.MethodPatch, "/"+created.ID, map[string]any{"description": ""}), http.StatusOK)
			require.Nil(t, updated.Description)
			require.Empty(t, f.core.Metadata.Description)
			stored, err := cdbm.NewIPBlockDAO(f.session).GetByID(context.Background(), nil, uuid.MustParse(created.ID), nil)
			require.NoError(t, err)
			require.Nil(t, stored.Description)
		}},
		{http.MethodPatch, "labels reach REST and Core on create and update", func(t *testing.T, f *tenantIPBlockFixture) {
			coreLabels := func() map[string]string {
				var labels cdbm.Labels
				labels.FromProto(f.core.Metadata.GetLabels())
				return labels
			}
			body := f.body()
			body.Labels = map[string]string{"owner": "team"}
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", body), http.StatusCreated)
			require.Equal(t, model.APILabels{"owner": "team"}, created.Labels)
			require.Equal(t, map[string]string{"owner": "team"}, coreLabels())

			for _, step := range []struct {
				name  string
				patch map[string]any
				want  map[string]string
			}{
				{"omitted labels preserve them", map[string]any{"name": "renamed"}, map[string]string{"owner": "team"}},
				{"null labels preserve them", map[string]any{"name": "renamed-with-null-labels", "labels": nil}, map[string]string{"owner": "team"}},
				{"supplied labels replace them", map[string]any{"labels": map[string]string{"env": "prod"}}, map[string]string{"env": "prod"}},
				{"empty labels clear them", map[string]any{"labels": map[string]string{}}, map[string]string{}},
			} {
				updated := readTenantIPBlock(t, f.request(t, http.MethodPatch, "/"+created.ID, step.patch), http.StatusOK)
				require.Equal(t, model.APILabels(step.want), updated.Labels, step.name)
				stored, err := cdbm.NewIPBlockDAO(f.session).GetByID(context.Background(), nil, uuid.MustParse(created.ID), nil)
				require.NoError(t, err)
				require.Equal(t, cdbm.Labels(step.want), stored.Labels, step.name)
				if name, ok := step.patch["name"].(string); ok {
					require.Equal(t, name, updated.Name, step.name)
					require.Equal(t, name, stored.Name, step.name)
					require.Equal(t, name, f.core.Metadata.GetName(), step.name)
				}
				require.Len(t, coreLabels(), len(step.want), step.name)
				for key, value := range step.want {
					require.Equal(t, value, coreLabels()[key], step.name)
				}
			}
		}},
		{http.MethodPatch, "validation includes actionable field errors", func(t *testing.T, f *tenantIPBlockFixture) {
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			response := f.request(t, http.MethodPatch, "/"+created.ID, map[string]any{"description": strings.Repeat("x", 1025)})
			require.Equal(t, http.StatusBadRequest, response.Code)
			var apiErr sdk.NICoAPIError
			require.NoError(t, json.Unmarshal(response.Body.Bytes(), &apiErr))
			require.Equal(t, "Error validating IP Block update request data", apiErr.GetMessage())
			require.Contains(t, apiErr.Data, "description")
		}},
		{http.MethodPost, "Location follows the mounted route", func(t *testing.T, f *tenantIPBlockFixture) {
			data, err := json.Marshal(f.body())
			require.NoError(t, err)
			req := httptest.NewRequest(http.MethodPost, "/custom/org/tenant/carbide/ipblock", strings.NewReader(string(data)))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()
			f.router.ServeHTTP(rec, req)
			created := readTenantIPBlock(t, rec, http.StatusCreated)
			require.Equal(t, req.URL.Path+"/"+created.ID, rec.Header().Get("Location"))
		}},
		{http.MethodDelete, "untyped NotFound does not retire a Core prefix", func(t *testing.T, f *tenantIPBlockFixture) {
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			f.nextError = status.Error(codes.NotFound, "history unavailable")
			require.Equal(t, http.StatusServiceUnavailable, f.request(t, http.MethodDelete, "/"+created.ID, nil).Code)
			got := readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+created.ID, nil), http.StatusOK)
			require.Equal(t, created.Status, got.Status)
			require.Equal(t, created.StatusHistory, got.StatusHistory)
			require.NotEqual(t, corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_DELETING, f.core.Status.LifecycleState)
			require.Equal(t, http.StatusAccepted, f.request(t, http.MethodDelete, "/"+created.ID, nil).Code)
			require.Equal(t, corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_DELETING, f.core.Status.LifecycleState)
		}},
		{http.MethodDelete, "lost first retirement response remains retryable after Core removal", func(t *testing.T, f *tenantIPBlockFixture) {
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			f.nextWait = true
			f.requestTimeout = time.Second
			require.Equal(t, http.StatusGatewayTimeout, f.request(t, http.MethodDelete, "/"+created.ID, nil).Code)
			f.requestTimeout = 0
			got := readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+created.ID, nil), http.StatusOK)
			require.Equal(t, created.Status, got.Status)
			f.nextError = tp.NewNonRetryableApplicationError("already absent", swe.ErrTypeNICoObjectNotFound, nil)
			require.Equal(t, http.StatusAccepted, f.request(t, http.MethodDelete, "/"+created.ID, nil).Code)
			got = readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+created.ID, nil), http.StatusOK)
			require.Equal(t, cdbm.IPBlockStatusDeleting, got.Status)
			require.NotEmpty(t, got.StatusHistory)
			require.Equal(t, cutil.GetPtr("Core reported SitePrefix absent; waiting for inventory"), got.StatusHistory[0].Message)
		}},
		{http.MethodDelete, "restored deletion remains removable through the public API", func(t *testing.T, f *tenantIPBlockFixture) {
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			require.Equal(t, http.StatusAccepted, f.request(t, http.MethodDelete, "/"+created.ID, nil).Code)
			id := uuid.MustParse(created.ID)
			require.NoError(t, cdbm.NewIPBlockDAO(f.session).Delete(context.Background(), nil, id))
			_, err := f.session.DB.ExecContext(context.Background(), "UPDATE ip_block SET deleted = ? WHERE id = ?", time.Now().Add(-time.Hour), id)
			require.NoError(t, err)
			f.core.Status.LifecycleState = corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_READY
			receiver := inventory.NewManageSitePrefix(f.session)
			require.NoError(t, receiver.UpdateSitePrefixesInDB(context.Background(), f.site.ID, &corev1.SitePrefixInventory{InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, SitePrefixes: []*corev1.SitePrefix{f.core}}))
			restored := readTenantIPBlock(t, f.request(t, http.MethodGet, "/"+created.ID, nil), http.StatusOK)
			require.Equal(t, cdbm.IPBlockStatusDeleting, restored.Status)
			calls := len(f.calls)
			require.Equal(t, http.StatusAccepted, f.request(t, http.MethodDelete, "/"+created.ID, nil).Code)
			require.Len(t, f.calls, calls+1)
			require.Equal(t, corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_DELETING, f.core.Status.LifecycleState)
			f.nextError = tp.NewNonRetryableApplicationError("already absent", swe.ErrTypeNICoObjectNotFound, nil)
			require.Equal(t, http.StatusAccepted, f.request(t, http.MethodDelete, "/"+created.ID, nil).Code)
		}},
	} {
		if row.method != method && (row.method != "" || method == http.MethodPost) {
			continue
		}
		t.Run(row.name, func(t *testing.T) { row.check(t, newTenantIPBlockFixture(t)) })
	}
}

func checkTenantIPBlockDispatch(t *testing.T, method string) {
	t.Helper()
	for _, row := range []struct {
		name           string
		roles          []string
		providerRoot   bool
		providerTenant bool
	}{
		{name: "tenant admin", roles: []string{authz.TenantAdminRole}},
		{name: "provider and tenant admin", roles: []string{authz.ProviderAdminRole, authz.TenantAdminRole}},
		{name: "dual-role provider root with tenant organization", roles: []string{authz.ProviderAdminRole, authz.TenantAdminRole}, providerRoot: true, providerTenant: true},
		{name: "dual-role provider root without tenant organization", roles: []string{authz.ProviderAdminRole, authz.TenantAdminRole}, providerRoot: true},
	} {
		if row.providerRoot && method == http.MethodPost {
			continue
		}
		t.Run(row.name, func(t *testing.T) {
			f := newTenantIPBlockFixture(t)
			if row.providerRoot {
				f.org = "provider"
				f.user = common.TestBuildUser(t, f.session, uuid.NewString(), f.org, row.roles)
				if row.providerTenant {
					common.TestBuildTenant(t, f.session, "provider-tenant", f.org, f.user)
				}
				dao := cdbm.NewIPBlockDAO(f.session)
				root, err := dao.Create(context.Background(), nil, cdbm.IPBlockCreateInput{
					Name: "provider-root", SiteID: f.site.ID, InfrastructureProviderID: f.site.InfrastructureProviderID,
					Managed: cutil.GetPtr(true), Prefix: "10.22.0.0", PrefixLength: 24, ProtocolVersion: cdbm.IPBlockProtocolVersionV4,
					RoutingType: cdbm.IPBlockRoutingTypeDatacenterOnly, Status: cdbm.IPBlockStatusReady, CreatedBy: &f.user.ID,
				})
				require.NoError(t, err)
				_, err = ipam.CreateIpamEntryForIPBlock(context.Background(), ipam.NewIpamStorage(f.session.DB, nil), root.Prefix, root.PrefixLength, root.RoutingType, root.InfrastructureProviderID.String(), root.SiteID.String())
				require.NoError(t, err)
				response := f.request(t, method, "/"+root.ID.String(), map[string]any{"name": "dispatched"})
				stored, err := dao.GetByID(context.Background(), nil, root.ID, nil)
				if method == http.MethodPatch {
					require.Equal(t, http.StatusOK, response.Code, response.Body.String())
					require.NoError(t, err)
					require.Equal(t, "dispatched", stored.Name)
				} else {
					require.Equal(t, http.StatusAccepted, response.Code, response.Body.String())
					require.ErrorIs(t, err, cdb.ErrDoesNotExist)
				}
				require.Empty(t, f.calls)
				return
			}
			created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
			f.user = common.TestBuildUser(t, f.session, uuid.NewString(), f.org, row.roles)
			if len(row.roles) == 2 && method != http.MethodPost {
				response := f.request(t, method, "/"+uuid.NewString(), map[string]any{"prefix": "10.30.0.0"})
				require.Equal(t, http.StatusNotFound, response.Code)
				require.Contains(t, response.Body.String(), "IP Block not found")
			}
			switch method {
			case http.MethodPost:
				response := f.request(t, method, "", f.body())
				readTenantIPBlock(t, response, http.StatusCreated)
				require.Len(t, f.calls, 2)
			case http.MethodPatch:
				updated := readTenantIPBlock(t, f.request(t, method, "/"+created.ID, map[string]any{"name": "dispatched"}), http.StatusOK)
				require.Equal(t, "dispatched", updated.Name)
				require.Equal(t, corev1.Forge_UpdateSitePrefix_FullMethodName, f.calls[len(f.calls)-1])
			case http.MethodDelete:
				require.Equal(t, http.StatusAccepted, f.request(t, method, "/"+created.ID, nil).Code)
				require.Equal(t, corev1.Forge_DeleteSitePrefix_FullMethodName, f.calls[len(f.calls)-1])
			}
		})
	}
}

func checkTenantIPBlockLogs(t *testing.T, method, operation string) {
	t.Helper()
	f := newTenantIPBlockFixture(t)
	path := ""
	var body any = f.body()
	want := http.StatusCreated
	if method != http.MethodPost {
		created := readTenantIPBlock(t, f.request(t, http.MethodPost, "", f.body()), http.StatusCreated)
		path = "/" + created.ID
		body, want = map[string]any{"name": "renamed"}, http.StatusOK
		if method == http.MethodDelete {
			body, want = nil, http.StatusAccepted
		}
	}
	var logs bytes.Buffer
	previous := log.Logger
	log.Logger = zerolog.New(zerolog.SyncWriter(&logs))
	t.Cleanup(func() { log.Logger = previous })
	response := f.request(t, method, path, body)
	require.Equal(t, want, response.Code, response.Body.String())
	starts, finishes := 0, 0
	decoder := json.NewDecoder(&logs)
	for decoder.More() {
		var event map[string]any
		require.NoError(t, decoder.Decode(&event))
		if event["Model"] != "IPBlock" {
			continue
		}
		if event["message"] == "started API handler" {
			starts++
			require.Equal(t, operation, event["Handler"])
		}
		if event["message"] == "finishing API handler" {
			finishes++
			require.Equal(t, operation, event["Handler"])
		}
	}
	require.Equal(t, 1, starts)
	require.Equal(t, 1, finishes)
}
