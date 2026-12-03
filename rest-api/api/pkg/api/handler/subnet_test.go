// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cconfig "github.com/NVIDIA/infra-controller/rest-api/common/pkg/config"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cipam "github.com/NVIDIA/infra-controller/rest-api/ipam"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	subnetactivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/subnet"
	wfsc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/queue"
	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
	oteltrace "go.opentelemetry.io/otel/trace"
	"go.temporal.io/api/enums/v1"
	"go.temporal.io/api/serviceerror"
	temporalClient "go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
	tp "go.temporal.io/sdk/temporal"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/emptypb"
)

func testSubnetBuildDomain(t *testing.T, dbSession *cdb.Session, hostname, org string, userID *uuid.UUID) *cdbm.Domain {
	domain := &cdbm.Domain{
		ID:        uuid.New(),
		Hostname:  hostname,
		Org:       org,
		Status:    cdbm.DomainStatusPending,
		CreatedBy: *userID,
	}
	_, err := dbSession.DB.NewInsert().Model(domain).Exec(context.Background())
	assert.Nil(t, err)
	return domain
}

func testSubnetBuildInterface(t *testing.T, dbSession *cdb.Session, instanceID, subnetID, userID *uuid.UUID) *cdbm.Interface {
	is := &cdbm.Interface{
		ID:         uuid.New(),
		InstanceID: *instanceID,
		SubnetID:   subnetID,
		Status:     cdbm.InterfaceStatusPending,
		CreatedBy:  *userID,
	}
	_, err := dbSession.DB.NewInsert().Model(is).Exec(context.Background())
	assert.Nil(t, err)
	return is
}

func testSubnetCIDREntity(t *testing.T, sn *cdbm.Subnet) string {
	t.Helper()
	require.NotNil(t, sn)
	require.NotNil(t, sn.IPv4Prefix)
	p := strings.TrimSpace(*sn.IPv4Prefix)
	require.NotEmpty(t, p)
	if strings.Contains(p, "/") {
		return p
	}
	return fmt.Sprintf("%s/%d", p, sn.PrefixLength)
}

func testSubnetBuildVpc(t *testing.T, dbSession *cdb.Session, ip *cdbm.InfrastructureProvider, tenant *cdbm.Tenant, site *cdbm.Site, org, name string, networkVtType *string, status string, controllerVpcID *uuid.UUID) *cdbm.Vpc {
	vpc := &cdbm.Vpc{
		ID:                        uuid.New(),
		Name:                      name,
		Org:                       org,
		InfrastructureProviderID:  ip.ID,
		TenantID:                  tenant.ID,
		SiteID:                    site.ID,
		NetworkVirtualizationType: networkVtType,
		Status:                    status,
		ControllerVpcID:           controllerVpcID,
		CreatedBy:                 uuid.New(),
	}
	_, err := dbSession.DB.NewInsert().Model(vpc).Exec(context.Background())
	assert.Nil(t, err)
	return vpc
}

func TestSubnetHandler_Create(t *testing.T) {
	ctx := context.Background()
	dbSession := testMachineInitDB(t)
	defer dbSession.Close()

	common.TestSetupSchema(t, dbSession)

	// Add user entry
	ipOrg1 := "test-ip-org-1"
	ipOrg2 := "test-ip-org-2"
	ipOrg3 := "test-ip-org-3"
	ipRoles := []string{authz.ProviderAdminRole}

	ipu := testMachineBuildUser(t, dbSession, uuid.New().String(), []string{ipOrg1, ipOrg2, ipOrg3}, ipRoles)

	tnOrg1 := "test-tn-org-1"
	tnOrg2 := "test-tn-org-2"
	tnOrg3 := "test-tn-org-3"
	tnRoles := []string{authz.TenantAdminRole}

	tnu := testMachineBuildUser(t, dbSession, uuid.New().String(), []string{tnOrg1, tnOrg2, tnOrg3}, tnRoles)

	ip := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp", ipOrg1, ipu)
	assert.NotNil(t, ip)
	ip2 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp2", ipOrg2, ipu)
	assert.NotNil(t, ip2)
	site := testIPBlockBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site)
	site2 := testIPBlockBuildSite(t, dbSession, ip2, "testSite2", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site2)
	site3 := testIPBlockBuildSite(t, dbSession, ip2, "testSite3", cdbm.SiteStatusPending, true, ipu)
	assert.NotNil(t, site3)
	site4 := testIPBlockBuildSite(t, dbSession, ip2, "testSite4", cdbm.SiteStatusRegistered, false, ipu)
	assert.NotNil(t, site4)

	tenant1 := testMachineBuildTenant(t, dbSession, tnOrg1, "t1")
	tenant2 := testMachineBuildTenant(t, dbSession, tnOrg2, "t2")
	vpc1 := testSubnetBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc2 := testSubnetBuildVpc(t, dbSession, ip, tenant1, site2, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc3 := testSubnetBuildVpc(t, dbSession, ip, tenant1, site2, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc4 := testSubnetBuildVpc(t, dbSession, ip, tenant1, site2, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusPending, nil)
	vpc5 := testSubnetBuildVpc(t, dbSession, ip, tenant1, site3, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc6 := testSubnetBuildVpc(t, dbSession, ip, tenant2, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc7 := testSubnetBuildVpc(t, dbSession, ip, tenant2, site4, tnOrg2, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc8 := testSubnetBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpcLegacy := testSubnetBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "legacyVPC", nil, cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))

	cfg := common.GetTestConfig()
	tempClient := &tmocks.Client{}
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)

	// Mock per-Site client for st1
	tsc := &tmocks.Client{}

	// Prepare client pool for sync calls
	// to site(s).
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)
	scp.IDClientMap[site.ID.String()] = tsc
	scp.IDClientMap[site2.ID.String()] = tsc
	scp.IDClientMap[site3.ID.String()] = tsc

	wid := "test-workflow-id"
	wrun := &tmocks.WorkflowRun{}
	wrun.On("GetID").Return(wid)

	wrun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)

	tempClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		mock.AnythingOfType("func(internal.Context, uuid.UUID, uuid.UUID) error"), mock.AnythingOfType("uuid.UUID"),
		mock.AnythingOfType("uuid.UUID")).Return(wrun, nil)

	tsc.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		"CreateSubnetV2", mock.Anything).Return(wrun, nil)

	ipb1 := testIPBlockBuildIPBlock(t, dbSession, "testipb", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref1, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb1.Prefix, ipb1.PrefixLength, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref1)
	ipbV6 := testIPBlockBuildIPBlock(t, dbSession, "testipbv6", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "2001:db8::", 64, cdbm.IPBlockProtocolVersionV6, false, cdbm.IPBlockStatusReady, ipu)
	// Do not create an IPAM parent for this Pending block. Its test must fail
	// during source-block validation.
	ipbPending := testIPBlockBuildIPBlock(t, dbSession, "testipbpending", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.172.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, ipu)
	ipbLegacy := testIPBlockBuildIPBlock(t, dbSession, "testipblegacy", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.173.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPrefLegacy, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbLegacy.Prefix, ipbLegacy.PrefixLength, ipbLegacy.RoutingType, ipbLegacy.InfrastructureProviderID.String(), ipbLegacy.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPrefLegacy)

	ipb2 := testIPBlockBuildIPBlock(t, dbSession, "testipb", site2, ip2, &tenant2.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref2, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb2.Prefix, ipb2.PrefixLength, ipb2.RoutingType, ipb2.InfrastructureProviderID.String(), ipb2.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref2)

	ipb3 := testIPBlockBuildIPBlock(t, dbSession, "testipb3", site2, ip2, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.170.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref3, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb3.Prefix, ipb3.PrefixLength, ipb3.RoutingType, ipb3.InfrastructureProviderID.String(), ipb3.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref3)

	ipb4 := testIPBlockBuildIPBlock(t, dbSession, "testipb", site4, ip2, &tenant2.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "168.175.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref4, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb4.Prefix, ipb4.PrefixLength, ipb4.RoutingType, ipb4.InfrastructureProviderID.String(), ipb4.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref4)

	ipbFG := testIPBlockBuildIPBlock(t, dbSession, "testipbfg", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.170.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPrefFG, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbFG.Prefix, ipbFG.PrefixLength, ipbFG.RoutingType, ipbFG.InfrastructureProviderID.String(), ipbFG.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPrefFG)
	// This record belongs to the same tenant as the valid block, but is
	// tenant-managed rather than allocated from a provider root.
	tenantSitePrefix := testIPBlockBuildTenantSitePrefix(t, dbSession, "private-site-prefix", site, ip, tenant1, "192.171.0.0", 16, cdbm.IPBlockStatusReady, ipu)
	prefixLen := 24
	okBody, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	okBodyLegacyVpc, err := json.Marshal(model.APISubnetCreateRequest{Name: "legacy-vpc", Description: cutil.GetPtr(""), VpcID: vpcLegacy.ID.String(), IPv4BlockID: cutil.GetPtr(ipbLegacy.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	errBodyPendingIPv4Block, err := json.Marshal(model.APISubnetCreateRequest{Name: "pending-ip-block", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipbPending.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)

	prefixLen = 16
	okBodyFG, err := json.Marshal(model.APISubnetCreateRequest{Name: "okFG", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipbFG.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	prefixLen = 30
	okBodySlash30, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok30", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	prefixLen = 31
	errBodySlash31, err := json.Marshal(model.APISubnetCreateRequest{Name: "err31", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	prefixLen = 24
	okBodyNameClash, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc2.ID.String(), IPv4BlockID: cutil.GetPtr(ipb3.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	errBodyNameClash, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)

	errBodyDoesntValidate, err := json.Marshal(struct{ Name string }{Name: "test"})
	assert.Nil(t, err)
	errBodyBadVpcID, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: uuid.New().String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	errBodyBadVpcTenantMismatch, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc6.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	errBodyBadVpctype, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc8.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	errBodyBadIPv4BlockID, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(uuid.New().String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	errBodyIPv6AsIPv4Block, err := json.Marshal(model.APISubnetCreateRequest{Name: "ipv6-as-ipv4", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipbV6.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	errBodyTenantSitePrefixID, err := json.Marshal(model.APISubnetCreateRequest{Name: "private-prefix", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(tenantSitePrefix.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	errBodyNoIPv4, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), PrefixLength: prefixLen})
	assert.Nil(t, err)
	errBodyBadIPv6BlockID, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), IPv6BlockID: cutil.GetPtr(uuid.New().String()), PrefixLength: prefixLen})
	assert.Nil(t, err)

	errBodyBadIPv4BlockIDTenantMismatch, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb2.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)

	errBodyBadIPv4BlockIDSiteMismatch, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc3.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	prefixLen = 15
	errBodyIpamFail, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)
	prefixLen = 24
	errVpcNotReady, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok4", Description: cutil.GetPtr(""), VpcID: vpc4.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)

	errSiteNotReady, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok5", Description: cutil.GetPtr(""), VpcID: vpc5.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name               string
		reqOrgName         string
		reqBody            []byte
		user               *cdbm.User
		expectedErr        bool
		expectedStatus     int
		expectedIpam       bool
		expectedErrMsg     string
		expectedGateway    string
		expectedPrefix     string
		verifyChildSpanner bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     tnOrg1,
			reqBody:        okBody,
			user:           nil,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			reqBody:        okBody,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when request body doesnt bind",
			reqOrgName:     tnOrg1,
			reqBody:        []byte("SomeNonJsonBody"),
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when request doesnt validate",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyDoesntValidate,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when tenant doesnt exist for org",
			reqOrgName:     tnOrg3,
			reqBody:        okBody,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when tenant in request does not match that in org",
			reqOrgName:     tnOrg2,
			reqBody:        okBody,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when vpc in request doesnt exist",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyBadVpcID,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when vpc in request doesnt match tenant in org",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyBadVpcTenantMismatch,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "REST Subnet creation rejects an FNN VPC",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyBadVpctype,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "REST Subnet creation rejects ipv6BlockId",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyBadIPv6BlockID,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "REST Subnet creation requires ipv4BlockId",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyNoIPv4,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when ipv4 block in request doesnt exist",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyBadIPv4BlockID,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "Pending tenant IPv4 block is rejected before IPAM allocation",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyPendingIPv4Block,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedErrMsg: "Could not find a Ready, tenant-allocated IPv4 IP block specified by ipv4BlockId",
		},
		{
			name:           "ipv4BlockId rejects an IPv6 IP block",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyIPv6AsIPv4Block,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedErrMsg: "ipv4BlockId must reference an IPv4 IP block for Subnet creation",
		},
		{
			name:           "Tenant SitePrefix cannot be the source IP Block for a Subnet",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyTenantSitePrefixID,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedErrMsg: "Could not find a Ready, tenant-allocated IPv4 IP block specified by ipv4BlockId",
		},
		{
			name:           "error when ipv4 block in request is not derived for tenant",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyBadIPv4BlockIDTenantMismatch,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when site is mismatched between ipblock and site",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyBadIPv4BlockIDSiteMismatch,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when ipam creation for subnet fails",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyIpamFail,
			user:           tnu,
			expectedErr:    true,
			expectedErrMsg: "Could not create IPAM entry for Subnet. Details: child prefix length must be at least the source prefix length: got 15, minimum 16",
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:            "success case",
			reqOrgName:      tnOrg1,
			reqBody:         okBody,
			user:            tnu,
			expectedErr:     false,
			expectedStatus:  http.StatusCreated,
			expectedGateway: "192.168.0.1",
			expectedPrefix:  "192.168.0.0",
		},
		{
			name:            "Ready legacy VPC without networkVirtualizationType remains compatible",
			reqOrgName:      tnOrg1,
			reqBody:         okBodyLegacyVpc,
			user:            tnu,
			expectedErr:     false,
			expectedStatus:  http.StatusCreated,
			expectedGateway: "192.173.0.1",
			expectedPrefix:  "192.173.0.0",
		},
		{
			name:               "success case with Full Grant",
			reqOrgName:         tnOrg1,
			reqBody:            okBodyFG,
			user:               tnu,
			expectedErr:        false,
			expectedStatus:     http.StatusCreated,
			expectedGateway:    "192.170.0.1",
			expectedPrefix:     "192.170.0.0",
			verifyChildSpanner: true,
		},
		{
			name:            "success case with /30",
			reqOrgName:      tnOrg1,
			reqBody:         okBodySlash30,
			user:            tnu,
			expectedErr:     false,
			expectedStatus:  http.StatusCreated,
			expectedGateway: "192.168.1.1",
			expectedPrefix:  "192.168.1.0",
		},
		{
			name:           "error case with /31",
			reqOrgName:     tnOrg1,
			reqBody:        errBodySlash31,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when subnet with same name already exists",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyNameClash,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusConflict,
		},
		{
			name:            "success when Subnet with same name exists, but for another Site",
			reqOrgName:      tnOrg1,
			reqBody:         okBodyNameClash,
			user:            tnu,
			expectedErr:     false,
			expectedStatus:  http.StatusCreated,
			expectedGateway: "192.170.0.1",
			expectedPrefix:  "192.170.0.0",
		},
		{
			name:           "error when vpc from subnet is not ready state",
			reqOrgName:     tnOrg1,
			reqBody:        errVpcNotReady,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when site from vpc is not ready state",
			reqOrgName:     tnOrg1,
			reqBody:        errSiteNotReady,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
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
			ec.SetParamNames("orgName")
			ec.SetParamValues(tc.reqOrgName)
			if tc.user != nil {
				ec.Set("user", tc.user)
			}

			ec.SetRequest(ec.Request().WithContext(ctx))

			cipbh := CreateSubnetHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
				scp:       scp,
			}
			err := cipbh.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusCreated)
			assert.Equal(t, tc.expectedStatus, rec.Code)

			if tc.expectedStatus != rec.Code {
				t.Errorf("Response: %v", rec.Body.String())
			}

			if !tc.expectedErr {
				rsp := &model.APISubnet{}
				err := json.Unmarshal(rec.Body.Bytes(), rsp)
				assert.Nil(t, err)
				// validate response fields
				assert.Equal(t, len(rsp.StatusHistory), 1)
				// validate prefix
				assert.NotNil(t, rsp.IPv4Prefix)
				assert.Equal(t, tc.expectedPrefix, *rsp.IPv4Prefix)
				// validate gateway
				assert.NotNil(t, rsp.IPv4Gateway)
				assert.Equal(t, tc.expectedGateway, *rsp.IPv4Gateway)

				assert.Equal(t, cdbm.IPBlockRoutingTypeDatacenterOnly, *rsp.RoutingType)

				// validate ipam exists for subnet
				if tc.expectedIpam {
					parentIPBID := rsp.IPv4BlockID
					parentIPBUUID, err := uuid.Parse(*parentIPBID)
					assert.Nil(t, err)
					ipbDAO := cdbm.NewIPBlockDAO(dbSession)
					parentIPB, err := ipbDAO.GetByID(ctx, nil, parentIPBUUID, nil)
					assert.Nil(t, err)
					ipamer := cipam.NewWithStorage(ipamStorage)
					ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(ctx, parentIPB.RoutingType, parentIPB.InfrastructureProviderID.String(), parentIPB.SiteID.String()))
					pref := ipamer.PrefixFrom(ctx, ipam.GetCidrForIPBlock(ctx, *rsp.IPv4Prefix, rsp.PrefixLength))
					assert.NotNil(t, pref)
				}
			} else {
				if tc.expectedErrMsg != "" {
					var apiErr struct {
						Message string `json:"message"`
					}
					require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &apiErr))
					assert.Equal(t, tc.expectedErrMsg, apiErr.Message)
				}
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}
	t.Run("pending creation holds prefix", func(t *testing.T) {
		testPendingSubnetClaim(t, dbSession, vpc7, ipb4, tnu)
	})
}

// TestSubnetRequestRejected checks the Site error type after Temporal transports
// the activity failure. Only a definite refusal starts settlement from POST.
func TestSubnetRequestRejected(t *testing.T) {
	for _, tc := range []struct {
		name     string
		failure  error
		rejected bool
	}{
		// Unavailable is a typed application error and can follow a committed create.
		{"lost Site reply", swe.WrapErr(status.Error(codes.Unavailable, "reply lost")), false},
		// A disconnected client and other ordinary Go failures lose their identity in transit.
		{"untyped client error", errors.New("client not connected"), false},
		// Older Site workers use the Carbide name for the same definite precondition failure.
		{"legacy refusal", tp.NewNonRetryableApplicationError("request rejected", swe.ErrTypeCarbideFailedPrecondition, nil), true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := skuProxyActivityError("CreateSubnetOnSite", tc.failure)
			require.Equal(t, tc.rejected, subnetRequestRejected(err))
		})
	}
}

// A cancelled COMMIT may have reached PostgreSQL. Return the original ID so
// callers can look it up before they decide whether to make another request.
func TestSubnetClaimCommitCancellation(t *testing.T) {
	id := uuid.New()
	e := echo.New()
	response := httptest.NewRecorder()
	c := e.NewContext(httptest.NewRequest(http.MethodPost, "/", nil), response)
	require.NoError(t, subnetClaimCommitError(id, context.Canceled).Send(c))
	require.Equal(t, http.StatusInternalServerError, response.Code)
	require.Equal(t, id, subnetErrorID(t, response, true))
}

// repeatableReadSession ensures the handler must request a fresh snapshot to
// observe a claim committed after its first query.
func repeatableReadSession(t *testing.T) *cdb.Session {
	t.Helper()
	t.Setenv("PGOPTIONS", `-c default_transaction_isolation=repeatable\ read`)
	session := testSiteInitDB(t)
	t.Cleanup(session.Close)
	var isolation string
	require.NoError(t, session.DB.NewRaw("SHOW default_transaction_isolation").Scan(context.Background(), &isolation))
	require.Equal(t, "repeatable read", isolation)
	return session
}

// waitForSubnetWriter waits until PostgreSQL reports the expected statement
// blocked on the tested row. The holder can then commit its otherwise invisible child.
func waitForSubnetWriter(t *testing.T, db *cdb.Session, id uuid.UUID, statement string) {
	t.Helper()
	const timeout = 5 * time.Second
	ctx, cancel := context.WithTimeout(t.Context(), timeout)
	defer cancel()
	assert.EventuallyWithT(t, func(check *assert.CollectT) {
		var count int
		err := db.DB.NewSelect().TableExpr("pg_catalog.pg_stat_activity").ColumnExpr("count(*)").
			Where("datname = current_database() AND state = 'active' AND wait_event_type = 'Lock'").
			Where("query LIKE ? AND query LIKE ?", statement, "%"+id.String()+"%").
			Where("cardinality(pg_blocking_pids(pid)) > 0").Scan(ctx, &count)
		require.NoError(check, err)
		require.Equal(check, 1, count)
	}, timeout, 10*time.Millisecond, "expected blocked SQL %s for %s", statement, id)
}

// testPendingSubnetClaim follows a full-block grant from a lost create reply to safe reuse.
func testPendingSubnetClaim(t *testing.T, db *cdb.Session, vpc *cdbm.Vpc, block *cdbm.IPBlock, user *cdbm.User) {
	t.Helper()
	ctx := context.Background()
	requestCtx := ctx
	client := &tmocks.Client{}
	pool := sc.NewClientPool(nil)
	pool.IDClientMap[vpc.SiteID.String()] = client
	cfg := common.GetTestConfig()
	create := NewCreateSubnetHandler(db, client, pool, cfg)
	get := NewGetSubnetHandler(db, client, cfg)
	del := NewDeleteSubnetHandler(db, client, pool, cfg)
	send := func(t *testing.T, method, id string, body []byte, handle echo.HandlerFunc) *httptest.ResponseRecorder {
		t.Helper()
		req := httptest.NewRequest(method, "/", bytes.NewReader(body)).WithContext(requestCtx)
		req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
		rec := httptest.NewRecorder()
		c := echo.New().NewContext(req, rec)
		c.SetParamNames("orgName", "id")
		c.SetParamValues(vpc.Org, id)
		c.Set("user", user)
		require.NoError(t, handle(c))
		return rec
	}
	requireGrant := func(t *testing.T, want bool) {
		t.Helper()
		parent, err := cdbm.NewIPBlockDAO(db).GetByID(ctx, nil, block.ID, nil)
		require.NoError(t, err)
		require.Equal(t, want, parent.FullGrant)
	}
	cancelled := &corev1.CancelNetworkSegmentCreationResponse{
		Result: &corev1.CancelNetworkSegmentCreationResponse_Cancelled{Cancelled: &emptypb.Empty{}},
	}
	const description = "keep this description when the site reply is lost"
	post := func(t *testing.T, name string, prefixLength int) *httptest.ResponseRecorder {
		t.Helper()
		body, err := json.Marshal(model.APISubnetCreateRequest{
			Name: name, Description: cutil.GetPtr(description), VpcID: vpc.ID.String(),
			IPv4BlockID: cutil.GetPtr(block.ID.String()), PrefixLength: prefixLength,
		})
		require.NoError(t, err)
		return send(t, http.MethodPost, "", body, create.Handle)
	}
	for _, tc := range []struct {
		parent string
		lock   func(*cdb.Tx) error
	}{
		// A VPC writer can still be waiting for the Site.
		{"VPC", func(tx *cdb.Tx) error {
			var id uuid.UUID
			return tx.GetBunTx().NewRaw("SELECT id FROM vpc WHERE id = ? FOR NO KEY UPDATE", vpc.ID).Scan(ctx, &id)
		}},
		// IPAM shares this lock with another allocation or a release for this tenant and block.
		{"IPv4 block", func(tx *cdb.Tx) error {
			key := cdb.GetAdvisoryLockIDFromString(fmt.Sprintf("%s-%s", vpc.TenantID, block.ID))
			return tx.AcquireAdvisoryLock(ctx, key, false)
		}},
	} {
		t.Run("busy "+tc.parent+" returns a retryable conflict before claiming a prefix", func(t *testing.T) {
			writer, err := cdb.BeginTx(ctx, db, nil)
			require.NoError(t, err)
			t.Cleanup(func() { assert.NoError(t, writer.Rollback()) })
			require.NoError(t, tc.lock(writer))
			bounded, stop := context.WithTimeout(ctx, 3*time.Second)
			defer stop()
			requestCtx = bounded
			t.Cleanup(func() { requestCtx = ctx })
			response := post(t, "busy-parent", block.PrefixLength)
			require.Equal(t, http.StatusConflict, response.Code, response.Body.String())
			var apiErr cutil.APIError
			require.NoError(t, json.Unmarshal(response.Body.Bytes(), &apiErr))
			require.Contains(t, apiErr.Message, tc.parent)
			require.Equal(t, cutil.GetPtr(true), apiErr.Retryable)
			require.Nil(t, apiErr.Data)
			rows, _, err := cdbm.NewSubnetDAO(db).GetAll(ctx, nil, cdbm.SubnetFilterInput{IPv4BlockIDs: []uuid.UUID{block.ID}}, paginator.PageInput{}, nil)
			require.NoError(t, err)
			require.Empty(t, rows)
			requireGrant(t, false)
			require.Empty(t, client.Calls)
		})
	}
	t.Run("invalid site client leaves the block free", func(t *testing.T) {
		// No workflow can start with this invalid address. Roll back both the new subnet and its grant.
		badPool := sc.NewClientPool(&cconfig.TemporalConfig{Host: "%", Port: 7233})
		handler := NewCreateSubnetHandler(db, client, badPool, cfg)
		body, err := json.Marshal(model.APISubnetCreateRequest{
			Name: "invalid-site-client", VpcID: vpc.ID.String(), IPv4BlockID: cutil.GetPtr(block.ID.String()), PrefixLength: block.PrefixLength,
		})
		require.NoError(t, err)
		response := send(t, http.MethodPost, "", body, handler.Handle)
		require.Equal(t, http.StatusInternalServerError, response.Code, response.Body.String())
		require.Contains(t, response.Body.String(), "Failed to retrieve client for Site")
		_, count, err := cdbm.NewSubnetDAO(db).GetAll(ctx, nil, cdbm.SubnetFilterInput{IPv4BlockIDs: []uuid.UUID{block.ID}}, paginator.PageInput{}, nil)
		require.NoError(t, err)
		require.Zero(t, count)
		requireGrant(t, false)
	})
	t.Run("claim commit aborts before site dispatch", func(t *testing.T) {
		// Only this request is cancelled at COMMIT. Other database connections
		// remain available to check that neither the subnet nor its grant persisted.
		type commitRequest struct{}
		abortCtx, cancel := context.WithCancel(context.WithValue(ctx, commitRequest{}, true))
		requestCtx = abortCtx
		t.Cleanup(func() {
			cancel()
			requestCtx = ctx
		})
		var commitErr, lockErr error
		var uncommittedID uuid.UUID
		db.DB.AddQueryHook(&vpcCreationQueryHook{
			before: func(queryCtx context.Context, event *bun.QueryEvent) {
				if queryCtx.Value(commitRequest{}) != true {
					return
				}
				if event.Operation() == "INSERT" && event.Model != nil {
					if inserted, ok := event.Model.Value().(*cdbm.Subnet); ok {
						uncommittedID = inserted.ID
					}
				}
				if event.Operation() == "COMMIT" {
					cancel()
					// Wait for database/sql to roll back the claim before Commit continues.
					waitCtx, done := context.WithTimeout(ctx, 5*time.Second)
					defer done()
					lockID := cdb.GetAdvisoryLockIDFromString(fmt.Sprintf("%s-%s", vpc.TenantID, block.ID))
					_, lockErr = db.DB.ExecContext(waitCtx, "SELECT pg_advisory_xact_lock(?)", lockID)
				}
			},
			after: func(queryCtx context.Context, event *bun.QueryEvent) {
				if queryCtx.Value(commitRequest{}) == true && event.Operation() == "COMMIT" {
					commitErr = event.Err
				}
			},
		})
		response := post(t, "uncommitted-subnet", block.PrefixLength)
		require.NoError(t, lockErr)
		require.ErrorIs(t, commitErr, sql.ErrTxDone)
		require.Equal(t, http.StatusGatewayTimeout, response.Code, response.Body.String())
		var apiErr cutil.APIError
		require.NoError(t, json.Unmarshal(response.Body.Bytes(), &apiErr))
		require.Equal(t, cutil.GetPtr(true), apiErr.Retryable)
		require.Nil(t, apiErr.Data)
		require.NotEqual(t, uuid.Nil, uncommittedID)
		_, err := cdbm.NewSubnetDAO(db).GetByID(ctx, nil, uncommittedID, nil)
		require.ErrorIs(t, err, cdb.ErrDoesNotExist)
		requireGrant(t, false)
		require.Empty(t, client.Calls)
		history, err := cdbm.NewStatusDetailDAO(db).GetRecentByEntityIDs(ctx, nil, []string{uncommittedID.String()}, 1)
		require.NoError(t, err)
		require.Empty(t, history)
	})

	for _, tc := range []struct {
		name        string
		deleteFirst bool
	}{
		// POST releases its own claim after confirming it never reached Site.
		{"cancelled-before-site", false},
		// DELETE can see the committed claim and release it while POST is settling.
		{"deleted-before-dispatch", true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var committedID uuid.UUID
			requestCtx = cancelSubnetRequestAfterCommit(t, db, func() {
				rows, _, err := cdbm.NewSubnetDAO(db).GetAll(ctx, nil, cdbm.SubnetFilterInput{
					Names: []string{tc.name}, VpcIDs: []uuid.UUID{vpc.ID}, TenantIDs: []uuid.UUID{vpc.TenantID},
				}, paginator.PageInput{}, nil)
				require.NoError(t, err)
				require.Len(t, rows, 1)
				saved := &rows[0]
				committedID = saved.ID
				require.Equal(t, cdbm.SubnetStatusPending, saved.Status)
				requireGrant(t, true)
				prefix := testSubnetCIDREntity(t, saved)
				if tc.deleteFirst {
					// DELETE has its own live request context. POST's context is already cancelled.
					requestCtx = ctx
					mockSubnetCreationCancellation(t, client, committedID, *vpc.GetSiteID(), prefix, cancelled, "")
					deleted := send(t, http.MethodDelete, committedID.String(), nil, del.Handle)
					require.Equal(t, http.StatusAccepted, deleted.Code, deleted.Body.String())
					requireGrant(t, false)
				}
				mockSubnetCreationCancellation(t, client, committedID, *vpc.GetSiteID(), prefix, cancelled, "")
			})
			t.Cleanup(func() { requestCtx = ctx })
			response := post(t, tc.name, block.PrefixLength)
			require.Equal(t, http.StatusGatewayTimeout, response.Code, response.Body.String())
			var apiErr cutil.APIError
			require.NoError(t, json.Unmarshal(response.Body.Bytes(), &apiErr))
			require.Equal(t, cutil.GetPtr(true), apiErr.Retryable)
			require.Nil(t, apiErr.Data)
			_, err := cdbm.NewSubnetDAO(db).GetByID(ctx, nil, committedID, nil)
			require.ErrorIs(t, err, cdb.ErrDoesNotExist)
			requireGrant(t, false)
			client.AssertNotCalled(t, "ExecuteWorkflow", mock.Anything, mock.Anything, "CreateSubnetV2", mock.Anything)
		})
	}

	var id uuid.UUID
	var requestedPrefix string
	const name = "pending-subnet"
	// Temporal can attach the previous activity's failure to a timeout. The timeout
	// is the current outcome and cannot establish that the latest attempt was refused.
	rejection := skuProxyActivityError("CreateSubnetOnSite", swe.WrapErr(status.Error(codes.InvalidArgument, "prefix outside the site fabric")))
	run := &tmocks.WorkflowRun{}
	run.On("Get", mock.Anything, mock.Anything).Return(tp.NewTimeoutError(enums.TIMEOUT_TYPE_UNSPECIFIED, rejection)).Once()
	client.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateSubnetV2", mock.Anything).Run(func(args mock.Arguments) {
		// Reload on another connection while the site call is still in progress.
		request := args.Get(3).(*corev1.NetworkSegmentCreationRequest)
		id = uuid.MustParse(request.GetId().GetValue())
		saved, err := cdbm.NewSubnetDAO(db).GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		require.Equal(t, &id, saved.ControllerNetworkSegmentID)
		assert.Equal(t, vpc.TenantID, saved.TenantID)
		assert.Equal(t, vpc.SiteID, saved.SiteID)
		assert.Equal(t, vpc.ID, saved.VpcID)
		assert.Equal(t, user.ID, saved.CreatedBy)
		assert.Equal(t, name, saved.Name)
		assert.Equal(t, cutil.GetPtr(description), saved.Description)
		assert.Equal(t, cdbm.SubnetStatusPending, saved.Status)
		assert.Equal(t, vpc.GetSiteID(), saved.ClaimedVpcID)
		assert.Equal(t, &block.ID, saved.IPv4BlockID)
		assert.Equal(t, &block.Prefix, saved.IPv4Prefix)
		assert.Equal(t, block.PrefixLength, saved.PrefixLength)
		assert.Equal(t, vpc.GetSiteID().String(), request.GetVpcId().GetValue())
		require.Len(t, request.GetPrefixes(), 1)
		requestedPrefix = request.GetPrefixes()[0].GetPrefix()
		require.Equal(t, testSubnetCIDREntity(t, saved), requestedPrefix)

		history, err := cdbm.NewStatusDetailDAO(db).GetRecentByEntityIDs(ctx, nil, []string{id.String()}, 2)
		require.NoError(t, err)
		require.Len(t, history, 1)
		require.Equal(t, cdbm.SubnetStatusPending, history[0].Status)
		require.Equal(t, cutil.GetPtr("received subnet creation request, pending"), history[0].Message)

	}).Return(run, nil).Once()

	// Compete for the same full block under a repeatable-read database default.
	// A second HTTP request commits the grant after the first read the VPC
	// and before it acquires the block lock. Only a fresh snapshot sees it.
	var interrupted *httptest.ResponseRecorder
	session := repeatableReadSession(t)
	waiter := NewCreateSubnetHandler(session, client, pool, cfg)
	hook := &expectedMachineQueryHook{queryPrefix: "SELECT pg_try_advisory_xact_lock(", armed: true, beforeQuery: func() {
		interrupted = post(t, name, block.PrefixLength)
	}}
	session.DB.AddQueryHook(hook)
	competingBody, err := json.Marshal(model.APISubnetCreateRequest{
		Name: "competing-subnet", VpcID: vpc.ID.String(), IPv4BlockID: cutil.GetPtr(block.ID.String()), PrefixLength: block.PrefixLength,
	})
	require.NoError(t, err)
	competing := send(t, http.MethodPost, "", competingBody, waiter.Handle)
	t.Run("concurrent grant is visible after the block lock", func(t *testing.T) {
		require.True(t, hook.fired)
		require.Equal(t, http.StatusBadRequest, competing.Code, competing.Body.String())
		require.Contains(t, competing.Body.String(), "already has a full grant")
	})
	require.NotNil(t, interrupted)
	require.Equal(t, http.StatusGatewayTimeout, interrupted.Code, interrupted.Body.String())
	require.Equal(t, id, subnetErrorID(t, interrupted, true))
	lookup := send(t, http.MethodGet, id.String(), nil, get.Handle)
	require.Equal(t, http.StatusOK, lookup.Code, lookup.Body.String())
	var pending model.APISubnet
	require.NoError(t, json.Unmarshal(lookup.Body.Bytes(), &pending))
	require.Equal(t, id.String(), pending.ID)
	require.Equal(t, cdbm.SubnetStatusPending, pending.Status)
	require.NotEmpty(t, pending.StatusHistory)

	// Both inputs conflict. The block error takes precedence over the known duplicate name.
	invalidBlock, err := json.Marshal(model.APISubnetCreateRequest{
		Name: name, VpcID: vpc.ID.String(), IPv4BlockID: cutil.GetPtr(uuid.NewString()), PrefixLength: block.PrefixLength,
	})
	require.NoError(t, err)
	invalid := send(t, http.MethodPost, "", invalidBlock, create.Handle)
	require.Equal(t, http.StatusBadRequest, invalid.Code, invalid.Body.String())
	require.Contains(t, invalid.Body.String(), "Could not find a Ready, tenant-allocated IPv4")

	// Each reply below leaves the original grant in place. Only an explicit
	// cancellation from Core can rule out a delayed create for this segment ID.
	wrongPrefix := &corev1.NetworkSegment{
		Id: &corev1.NetworkSegmentId{Value: id.String()},
		Config: &corev1.NetworkSegmentConfig{
			VpcId:       &corev1.VpcId{Value: vpc.GetSiteID().String()},
			SegmentType: corev1.NetworkSegmentType_TENANT,
			Prefixes:    []*corev1.NetworkPrefix{{Prefix: "192.0.2.0/24"}},
		},
	}
	for _, tc := range []struct {
		name        string
		result      *corev1.CancelNetworkSegmentCreationResponse
		failureType string
		startErr    error
		want        int
	}{
		// A missing Site result says nothing about the saved REST subnet.
		{name: "Site cannot find the settlement target", failureType: swe.ErrTypeNICoObjectNotFound, want: http.StatusServiceUnavailable},
		// A missing Temporal namespace prevents the workflow from reaching Core at all.
		{name: "settlement namespace missing at dispatch", startErr: serviceerror.NewNamespaceNotFound("namespace unavailable"), want: http.StatusServiceUnavailable},
		// Older Core versions cannot tell whether creation is finished.
		{name: "Core cannot settle creation", failureType: swe.ErrTypeNICoUnimplemented, want: http.StatusNotImplemented},
		// The same segment ID and VPC are insufficient if the site reports a different prefix.
		{name: "Core returns a different prefix", result: &corev1.CancelNetworkSegmentCreationResponse{
			Result: &corev1.CancelNetworkSegmentCreationResponse_CreatedSegment{CreatedSegment: wrongPrefix},
		}, want: http.StatusConflict},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if tc.startErr != nil {
				client.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).Return(nil, tc.startErr).Once()
			} else {
				mockSubnetCreationCancellation(t, client, id, *vpc.GetSiteID(), requestedPrefix, tc.result, tc.failureType)
			}
			response := send(t, http.MethodDelete, id.String(), nil, del.Handle)
			require.Equal(t, tc.want, response.Code, response.Body.String())
			if tc.failureType == swe.ErrTypeNICoObjectNotFound || tc.startErr != nil {
				var apiErr cutil.APIError
				require.NoError(t, json.Unmarshal(response.Body.Bytes(), &apiErr))
				require.Equal(t, cutil.GetPtr(true), apiErr.Retryable)
			}
			held, err := cdbm.NewSubnetDAO(db).GetByID(ctx, nil, id, nil)
			require.NoError(t, err)
			require.Equal(t, cdbm.SubnetStatusPending, held.Status)
			requireGrant(t, true)
		})
	}
	// Inventory can witness a drain, lose its fence reply and then mark the
	// segment missing while an operator's DELETE waits for the original ID.
	subnets := cdbm.NewSubnetDAO(db)
	_, err = subnets.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Status: cutil.GetPtr(cdbm.SubnetStatusReady)})
	require.NoError(t, err)
	mockSubnetCreationCancellation(t, client, id, *vpc.GetSiteID(), requestedPrefix, cancelled, "").Run(func(mock.Arguments) {
		_, err := subnets.Update(ctx, nil, cdbm.SubnetUpdateInput{
			SubnetId: id, Status: cutil.GetPtr(cdbm.SubnetStatusError), IsMissingOnSite: cutil.GetPtr(true),
		})
		require.NoError(t, err)
	})
	changed := send(t, http.MethodDelete, id.String(), nil, del.Handle)
	require.Equal(t, http.StatusConflict, changed.Code, changed.Body.String())
	var statusConflict cutil.APIError
	require.NoError(t, json.Unmarshal(changed.Body.Bytes(), &statusConflict))
	require.Equal(t, cutil.GetPtr(true), statusConflict.Retryable)
	require.Contains(t, statusConflict.Message, "same Subnet")
	missing, err := subnets.GetByID(ctx, nil, id, nil)
	require.NoError(t, err)
	require.True(t, missing.IsMissingOnSite)
	require.Equal(t, cdbm.SubnetStatusError, missing.Status)
	requireGrant(t, true)
	mockSubnetCreationCancellation(t, client, id, *vpc.GetSiteID(), requestedPrefix, cancelled, "")
	settled := send(t, http.MethodDelete, id.String(), nil, del.Handle)
	require.Equal(t, http.StatusAccepted, settled.Code, settled.Body.String())
	_, err = cdbm.NewSubnetDAO(db).GetByID(ctx, nil, id, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	requireGrant(t, false)

	// A typed rejection can be settled immediately. If Core cannot confirm it,
	// a later DELETE must still be able to find and release the original grant.
	for _, tc := range []struct {
		name         string
		failureType  string
		created      bool
		blockRelease bool
	}{
		{name: "validation rejection with confirmed cancellation"},
		{name: "confirmed cancellation while another writer holds the block", blockRelease: true},
		{name: "validation rejection with unavailable confirmation", failureType: swe.ErrTypeNICoUnavailable},
		// An earlier create of the same ID can already have committed at Core.
		{name: "validation rejection with a matching live segment", created: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			run := &tmocks.WorkflowRun{}
			run.On("Get", mock.Anything, mock.Anything).Return(rejection).Once()
			var rejectedID uuid.UUID
			var live *corev1.CancelNetworkSegmentCreationResponse
			var blocker *cdb.Tx
			client.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateSubnetV2", mock.Anything).Run(func(args mock.Arguments) {
				request := args.Get(3).(*corev1.NetworkSegmentCreationRequest)
				rejectedID = uuid.MustParse(request.GetId().GetValue())
				result := cancelled
				if tc.created {
					segment := &corev1.NetworkSegment{Id: request.GetId(), Config: &corev1.NetworkSegmentConfig{
						VpcId: request.GetVpcId(), SegmentType: corev1.NetworkSegmentType_TENANT,
						Prefixes: []*corev1.NetworkPrefix{{Prefix: request.GetPrefixes()[0].GetPrefix()}},
					}}
					live = &corev1.CancelNetworkSegmentCreationResponse{Result: &corev1.CancelNetworkSegmentCreationResponse_CreatedSegment{CreatedSegment: segment}}
					result = live
				}
				fence := mockSubnetCreationCancellation(t, client, rejectedID, *vpc.GetSiteID(), requestedPrefix, result, tc.failureType)
				if tc.blockRelease {
					fence.Run(func(mock.Arguments) {
						var err error
						blocker, err = cdb.BeginTx(ctx, db, nil)
						require.NoError(t, err)
						t.Cleanup(func() { _ = blocker.Rollback() })
						key := cdb.GetAdvisoryLockIDFromString(fmt.Sprintf("%s-%s", vpc.TenantID, block.ID))
						require.NoError(t, blocker.AcquireAdvisoryLock(ctx, key, false))
					})
				}
			}).Return(run, nil).Once()
			response := post(t, "rejected-subnet", block.PrefixLength)
			held, err := cdbm.NewSubnetDAO(db).GetByID(ctx, nil, rejectedID, nil)
			require.Equal(t, rejectedID, subnetErrorID(t, response, tc.failureType != "" || tc.created || tc.blockRelease))
			if tc.failureType == "" && !tc.created && !tc.blockRelease {
				require.Equal(t, http.StatusBadRequest, response.Code, response.Body.String())
				require.Contains(t, response.Body.String(), "was released")
				require.ErrorIs(t, err, cdb.ErrDoesNotExist)
				requireGrant(t, false)
				return
			}
			require.NoError(t, err)
			require.Equal(t, http.StatusServiceUnavailable, response.Code, response.Body.String())
			require.Contains(t, response.Body.String(), "GET")
			require.Contains(t, response.Body.String(), "DELETE")
			require.Equal(t, cdbm.SubnetStatusPending, held.Status)
			requireGrant(t, true)

			if tc.created {
				require.Contains(t, response.Body.String(), "the matching Subnet exists on Site")
				// Fail the final status-detail insert, after the status update. A
				// refusal that REST cannot record must keep Deleting and its grant.
				_, err = db.DB.ExecContext(ctx, `ALTER TABLE status_detail ADD CONSTRAINT reject_subnet_restore
					CHECK (entity_id <> ? OR message IS DISTINCT FROM 'Site rejected Subnet deletion')`, rejectedID.String())
				require.NoError(t, err)
				t.Cleanup(func() {
					_, err := db.DB.ExecContext(ctx, "ALTER TABLE status_detail DROP CONSTRAINT reject_subnet_restore")
					assert.NoError(t, err)
				})
				mockSubnetCreationCancellation(t, client, rejectedID, *vpc.GetSiteID(), requestedPrefix, live, "")
				deleteRun := &tmocks.WorkflowRun{}
				refused := skuProxyActivityError("DeleteSubnetOnSite", swe.WrapErr(status.Error(codes.FailedPrecondition, "in use")))
				deleteRun.On("Get", mock.Anything, mock.Anything).Return(refused).Once()
				client.On("ExecuteWorkflow", mock.Anything, mock.Anything, "DeleteSubnetV2", mock.Anything).Return(deleteRun, nil).Once()
				mockSubnetCreationCancellation(t, client, rejectedID, *vpc.GetSiteID(), requestedPrefix, live, "")
				failed := send(t, http.MethodDelete, rejectedID.String(), nil, del.Handle)
				require.Equal(t, http.StatusInternalServerError, failed.Code, failed.Body.String())
				require.Contains(t, failed.Body.String(), rejectedID.String())
				saved, err := cdbm.NewSubnetDAO(db).GetByID(ctx, nil, rejectedID, nil)
				require.NoError(t, err)
				require.Equal(t, cdbm.SubnetStatusDeleting, saved.Status)
				requireGrant(t, true)
			}

			if tc.blockRelease {
				// Core has retired the ID, but the grant cannot be freed until the
				// competing writer finishes. DELETE can safely retry the same ID.
				mockSubnetCreationCancellation(t, client, rejectedID, *vpc.GetSiteID(), requestedPrefix, cancelled, "")
				contended := send(t, http.MethodDelete, rejectedID.String(), nil, del.Handle)
				require.Equal(t, http.StatusConflict, contended.Code, contended.Body.String())
				var apiErr cutil.APIError
				require.NoError(t, json.Unmarshal(contended.Body.Bytes(), &apiErr))
				require.Equal(t, cutil.GetPtr(true), apiErr.Retryable)
				requireGrant(t, true)
				require.NoError(t, blocker.Rollback())

				// A row lock can outlast the HTTP request even after Core confirms
				// absence. The same ID must still own the grant for the next DELETE.
				t.Run("claim release times out on the subnet row", func(t *testing.T) {
					lock, err := cdb.BeginTx(ctx, db, nil)
					require.NoError(t, err)
					t.Cleanup(func() { assert.NoError(t, lock.Rollback()) })
					_, err = cdbm.NewSubnetDAO(db).GetByIDForUpdate(ctx, lock, rejectedID)
					require.NoError(t, err)

					var interrupted bool
					db.DB.AddQueryHook(&vpcCreationQueryHook{after: func(queryCtx context.Context, q *bun.QueryEvent) {
						if q.Err != nil && strings.HasSuffix(q.Query, "FOR UPDATE") && strings.Contains(q.Query, rejectedID.String()) {
							interrupted = errors.Is(queryCtx.Err(), context.DeadlineExceeded)
						}
					}})
					var cancel context.CancelFunc
					requestCtx, cancel = context.WithTimeout(ctx, 3*time.Second)
					defer func() { cancel(); requestCtx = ctx }()
					mockSubnetCreationCancellation(t, client, rejectedID, *vpc.GetSiteID(), requestedPrefix, cancelled, "")
					timedOut := send(t, http.MethodDelete, rejectedID.String(), nil, del.Handle)
					require.True(t, interrupted, "the deadline must interrupt the claim row lock")
					require.Equal(t, http.StatusGatewayTimeout, timedOut.Code, timedOut.Body.String())
					var failure cutil.APIError
					require.NoError(t, json.Unmarshal(timedOut.Body.Bytes(), &failure))
					require.Equal(t, cutil.GetPtr(true), failure.Retryable)
					saved, err := cdbm.NewSubnetDAO(db).GetByID(ctx, nil, rejectedID, nil)
					require.NoError(t, err)
					require.Equal(t, cdbm.SubnetStatusPending, saved.Status)
					requireGrant(t, true)
				})
			}

			// A later DELETE can reclaim the prefix once Core confirms the ID is retired and absent.
			mockSubnetCreationCancellation(t, client, rejectedID, *vpc.GetSiteID(), requestedPrefix, cancelled, "")
			retried := send(t, http.MethodDelete, rejectedID.String(), nil, del.Handle)
			require.Equal(t, http.StatusAccepted, retried.Code, retried.Body.String())
			if tc.created {
				// The ordinary deletion was already saved. Inventory owns its final release.
				requireGrant(t, true)
				finishSubnetInventory(t, db, client, vpc.SiteID, rejectedID)
			}
			requireGrant(t, false)
			_, err = cdbm.NewSubnetDAO(db).GetByID(ctx, nil, rejectedID, nil)
			require.ErrorIs(t, err, cdb.ErrDoesNotExist)
		})
	}

	t.Run("lost workflow start acknowledgement can be found by VPC and name", func(t *testing.T) {
		// Core's AlreadyExists can refer to an earlier create with this ID.
		// Keep its half-block claim until DELETE settles that exact segment.
		const name = "lost-start-subnet"
		length := block.PrefixLength + 1
		run := &tmocks.WorkflowRun{}
		alreadyExists := skuProxyActivityError("CreateSubnetOnSite", swe.WrapErr(status.Error(codes.AlreadyExists, "segment ID is in use")))
		run.On("Get", mock.Anything, mock.Anything).Return(alreadyExists).Once()
		client.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateSubnetV2", mock.Anything).Return(run, nil).Once()
		siblingReply := post(t, name, length)
		require.Equal(t, http.StatusConflict, siblingReply.Code, siblingReply.Body.String())
		siblingID := subnetErrorID(t, siblingReply, true)
		sibling, err := cdbm.NewSubnetDAO(db).GetByID(ctx, nil, siblingID, nil)
		require.NoError(t, err)
		require.Equal(t, cdbm.SubnetStatusPending, sibling.Status)
		siblingCIDR := testSubnetCIDREntity(t, sibling)
		var claimedCIDR string
		checkChildren := func() {
			t.Helper()
			require.NotEqual(t, siblingCIDR, claimedCIDR)
			storage := ipam.NewIpamStorage(db.DB, nil)
			ns := ipam.GetIpamNamespaceForIPBlock(ctx, block.RoutingType, block.InfrastructureProviderID.String(), block.SiteID.String())
			for _, cidr := range []string{siblingCIDR, claimedCIDR} {
				held, err := storage.ReadPrefix(ctx, cidr, ns)
				require.NoError(t, err)
				require.Equal(t, cidr, held.Cidr)
			}
		}
		// A concurrent metadata update can vacate a name after the paginator counts
		// it. Both POST and PATCH must decide from the row that is actually returned.
		type nameToVacate struct{}
		renames := 0
		renameCtx, cancelRename := context.WithCancelCause(ctx)
		t.Cleanup(func() { cancelRename(nil) })
		db.DB.AddQueryHook(&vpcCreationQueryHook{after: func(queryCtx context.Context, event *bun.QueryEvent) {
			name, ok := queryCtx.Value(nameToVacate{}).(string)
			if !ok || !strings.HasPrefix(strings.ToLower(event.Query), "select count(") || !strings.Contains(event.Query, "'"+name+"'") {
				return
			}
			_, err := cdbm.NewSubnetDAO(db).Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: siblingID, Name: cutil.GetPtr(fmt.Sprintf("sibling-%d", renames+1))})
			if err != nil {
				cancelRename(err)
				return
			}
			renames++
		}})
		var attemptedID uuid.UUID
		client.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateSubnetV2", mock.Anything).
			Run(func(args mock.Arguments) {
				request := args.Get(3).(*corev1.NetworkSegmentCreationRequest)
				attemptedID = uuid.MustParse(request.GetId().GetValue())
				saved, err := cdbm.NewSubnetDAO(db).GetByID(ctx, nil, attemptedID, nil)
				require.NoError(t, err)
				require.Equal(t, cdbm.SubnetStatusPending, saved.Status)
				require.Equal(t, length, saved.PrefixLength)
				claimedCIDR = testSubnetCIDREntity(t, saved)
				require.Equal(t, claimedCIDR, request.GetPrefixes()[0].GetPrefix())
				checkChildren()
			}).Return(nil, context.DeadlineExceeded).Once()
		requestCtx = context.WithValue(renameCtx, nameToVacate{}, name)
		t.Cleanup(func() { requestCtx = ctx })
		response := post(t, name, length)
		requestCtx = ctx
		require.NoError(t, context.Cause(renameCtx))
		require.Equal(t, 1, renames)
		require.Equal(t, http.StatusGatewayTimeout, response.Code, response.Body.String())
		require.Equal(t, attemptedID, subnetErrorID(t, response, true))

		// A caller that lost the HTTP response can still find the ID using its original inputs.
		list := NewGetAllSubnetHandler(db, client, cfg)
		result := send(t, http.MethodGet, "", nil, func(c echo.Context) error {
			c.Request().URL.RawQuery = url.Values{"vpcId": {vpc.ID.String()}, "query": {name}}.Encode()
			return list.Handle(c)
		})
		require.Equal(t, http.StatusOK, result.Code, result.Body.String())
		var matches []model.APISubnet
		require.NoError(t, json.Unmarshal(result.Body.Bytes(), &matches))
		require.Len(t, matches, 1)
		require.Equal(t, attemptedID.String(), matches[0].ID)
		require.Equal(t, name, matches[0].Name)
		require.Equal(t, cutil.GetPtr(block.ID.String()), matches[0].IPv4BlockID)
		require.Equal(t, length, matches[0].PrefixLength)
		require.Equal(t, cdbm.SubnetStatusPending, matches[0].Status)
		checkChildren()

		rename := "sibling-1"
		body, err := json.Marshal(model.APISubnetUpdateRequest{Name: &rename})
		require.NoError(t, err)
		patch := NewUpdateSubnetHandler(db, client, cfg)
		requestCtx = context.WithValue(renameCtx, nameToVacate{}, rename)
		updated := send(t, http.MethodPatch, attemptedID.String(), body, patch.Handle)
		requestCtx = ctx
		require.NoError(t, context.Cause(renameCtx))
		require.Equal(t, 2, renames)
		require.Equal(t, http.StatusOK, updated.Code, updated.Body.String())
		var changed model.APISubnet
		require.NoError(t, json.Unmarshal(updated.Body.Bytes(), &changed))
		require.Equal(t, rename, changed.Name)

		// An older DELETE reads Deleting while a concurrent refusal has already
		// written Ready but has yet to commit. Core then confirms the ID is absent.
		err = cdb.WithTx(ctx, db, func(tx *cdb.Tx) error {
			_, err := del.saveDeleteStatus(ctx, tx, attemptedID, cdbm.SubnetStatusDeleting, "Subnet deletion requested")
			return err
		})
		require.NoError(t, err)
		refusal, err := cdb.BeginTx(ctx, db, nil)
		require.NoError(t, err)
		defer func() { _ = refusal.Rollback() }()
		_, err = del.saveDeleteStatus(ctx, refusal, attemptedID, cdbm.SubnetStatusReady, "Site rejected Subnet deletion")
		require.NoError(t, err)
		mockSubnetCreationCancellation(t, client, attemptedID, *vpc.GetSiteID(), claimedCIDR, cancelled, "")
		bounded, stop := context.WithTimeout(ctx, 10*time.Second)
		rec := httptest.NewRecorder()
		request := echo.New().NewContext(httptest.NewRequest(http.MethodDelete, "/", nil).WithContext(bounded), rec)
		request.SetParamNames("orgName", "id")
		request.SetParamValues(vpc.Org, attemptedID.String())
		request.Set("user", user)
		done := make(chan struct{})
		var deleteErr error
		go func() {
			defer close(done)
			deleteErr = del.Handle(request)
		}()
		t.Cleanup(func() {
			stop()
			<-done
		})
		waitForSubnetWriter(t, db, attemptedID, `SELECT%FROM "subnet"%FOR UPDATE%`)
		require.NoError(t, refusal.Commit())
		<-done
		require.NoError(t, deleteErr)
		require.Equal(t, http.StatusConflict, rec.Code, rec.Body.String())
		var conflict cutil.APIError
		require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &conflict))
		require.Equal(t, cutil.GetPtr(true), conflict.Retryable)
		reloaded, err := cdbm.NewSubnetDAO(db).GetByID(ctx, nil, attemptedID, nil)
		require.NoError(t, err)
		require.Equal(t, cdbm.SubnetStatusReady, reloaded.Status)
		checkChildren()

		for _, child := range []struct {
			id, cidr string
		}{{attemptedID.String(), claimedCIDR}, {siblingID.String(), siblingCIDR}} {
			mockSubnetCreationCancellation(t, client, uuid.MustParse(child.id), *vpc.GetSiteID(), child.cidr, cancelled, "")
			cleaned := send(t, http.MethodDelete, child.id, nil, del.Handle)
			require.Equal(t, http.StatusAccepted, cleaned.Code, cleaned.Body.String())
		}
		run.AssertExpectations(t)
	})

	// Reassign the exact block before repeating the old DELETE. A second
	// release would clear the new subnet's grant.
	success := &tmocks.WorkflowRun{}
	success.On("Get", mock.Anything, mock.Anything).Return(nil).Once()
	client.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateSubnetV2", mock.Anything).Return(success, nil).Once()
	replacement := post(t, "replacement-subnet", block.PrefixLength)
	require.Equal(t, http.StatusCreated, replacement.Code, replacement.Body.String())
	var created model.APISubnet
	require.NoError(t, json.Unmarshal(replacement.Body.Bytes(), &created))
	require.NotEqual(t, id.String(), created.ID)
	require.Equal(t, pending.IPv4Prefix, created.IPv4Prefix)
	require.Equal(t, pending.PrefixLength, created.PrefixLength)
	require.Equal(t, cdbm.SubnetStatusPending, created.Status)
	stale := send(t, http.MethodDelete, id.String(), nil, del.Handle)
	require.Equal(t, http.StatusNotFound, stale.Code, stale.Body.String())
	requireGrant(t, true)
	// Ready subnets need the same ID fence. An empty reply to DELETE must
	// leave the existing subnet available and its block reserved.
	replacementID := uuid.MustParse(created.ID)
	saved, err := cdbm.NewSubnetDAO(db).Update(ctx, nil, cdbm.SubnetUpdateInput{
		SubnetId: replacementID, Status: cutil.GetPtr(cdbm.SubnetStatusReady),
	})
	require.NoError(t, err)
	// An older deployment may already have removed the parent VPC. The Site
	// request must still use the Core ID captured when the subnet was created.
	require.NoError(t, cdbm.NewVpcDAO(db).DeleteByID(ctx, nil, vpc.ID))
	mockSubnetCreationCancellation(t, client, replacementID, *vpc.GetSiteID(), requestedPrefix, &corev1.CancelNetworkSegmentCreationResponse{}, "")
	unconfirmed := send(t, http.MethodDelete, created.ID, nil, del.Handle)
	require.Equal(t, http.StatusInternalServerError, unconfirmed.Code, unconfirmed.Body.String())
	saved, err = cdbm.NewSubnetDAO(db).GetByID(ctx, nil, saved.ID, nil)
	require.NoError(t, err)
	require.Equal(t, cdbm.SubnetStatusReady, saved.Status)
	requireGrant(t, true)
	mockSubnetCreationCancellation(t, client, replacementID, *vpc.GetSiteID(), requestedPrefix, cancelled, "")
	removed := send(t, http.MethodDelete, created.ID, nil, del.Handle)
	require.Equal(t, http.StatusAccepted, removed.Code, removed.Body.String())
	requireGrant(t, false)
	client.AssertExpectations(t)
}

// cancelSubnetRequestAfterCommit expires only this HTTP request after its first
// successful commit. The callback can inspect the saved row before the handler resumes.
func cancelSubnetRequestAfterCommit(t *testing.T, db *cdb.Session, committed func()) context.Context {
	t.Helper()
	type subnetRequestKey struct{}
	ctx, cancel := context.WithCancel(context.WithValue(context.Background(), subnetRequestKey{}, t))
	t.Cleanup(cancel)
	observed := false
	db.DB.AddQueryHook(&vpcCreationQueryHook{after: func(queryCtx context.Context, event *bun.QueryEvent) {
		if queryCtx.Value(subnetRequestKey{}) == t && event.Query == "COMMIT" && event.Err == nil && !observed {
			observed = true
			cancel()
			committed()
		}
	}})
	t.Cleanup(func() { assert.True(t, observed, "HTTP request must reach COMMIT") })
	return ctx
}

// subnetErrorID reads the recovery ID as a client would, without parsing the message.
func subnetErrorID(t *testing.T, rec *httptest.ResponseRecorder, uncertain bool) uuid.UUID {
	t.Helper()
	var response struct {
		Retryable *bool `json:"retryable"`
		Data      struct {
			ID string `json:"id"`
		} `json:"data"`
	}
	require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
	if uncertain {
		require.Equal(t, cutil.GetPtr(false), response.Retryable)
	}
	id, err := uuid.Parse(response.Data.ID)
	require.NoError(t, err)
	return id
}

// mockSubnetCreationCancellation checks that settlement sends the original
// prefix and Core IDs, even when the cloud VPC ID differs from the site's.
func mockSubnetCreationCancellation(t *testing.T, client *tmocks.Client, segmentID, vpcID uuid.UUID, prefix string, result *corev1.CancelNetworkSegmentCreationResponse, failureType string) *mock.Call {
	t.Helper()
	run := &tmocks.WorkflowRun{}
	call := client.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.MatchedBy(func(request grpcproxy.Request) bool {
		var decoded corev1.CancelNetworkSegmentCreationRequest
		err := protojson.Unmarshal(request.RequestJSON, &decoded)
		return err == nil && request.FullMethod == corev1.Forge_CancelNetworkSegmentCreation_FullMethodName &&
			decoded.GetId().GetValue() == segmentID.String() && decoded.GetVpcId().GetValue() == vpcID.String() && decoded.GetPrefix() == prefix
	})).Return(run, nil).Once()
	if failureType != "" {
		run.On("Get", mock.Anything, mock.Anything).Return(tp.NewNonRetryableApplicationError("could not settle creation", failureType, nil)).Once()
	} else {
		encoded, err := protojson.Marshal(result)
		require.NoError(t, err)
		run.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
			args.Get(1).(*grpcproxy.Response).ResponseJSON = encoded
		}).Return(nil).Once()
	}
	t.Cleanup(func() { run.AssertExpectations(t) })
	return call
}

func testCreateSubnet(t *testing.T, dbSession *cdb.Session, scp *sc.ClientPool, ipamStorage cipam.Storage, user *cdbm.User, reqOrgName string, reqBody []byte) *model.APISubnet {
	ctx := context.Background()
	e := echo.New()
	req := httptest.NewRequest(http.MethodPost, "/", bytes.NewReader(reqBody))
	req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
	rec := httptest.NewRecorder()
	ec := e.NewContext(req, rec)
	ec.SetParamNames("orgName")
	ec.SetParamValues(reqOrgName)
	if user != nil {
		ec.Set("user", user)
	}

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	ec.SetRequest(ec.Request().WithContext(ctx))

	tc := &tmocks.Client{}

	wid := "test-workflow-id"
	wrun := &tmocks.WorkflowRun{}
	wrun.On("GetID").Return(wid)

	wrun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)

	for _, tsc := range scp.IDClientMap {
		tsc.(*tmocks.Client).Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
			"CreateSubnetV2", mock.Anything).Return(wrun, nil)

		// They should all be the same client, so break after the first one.
		break
	}

	tc.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		mock.AnythingOfType("func(internal.Context, uuid.UUID, uuid.UUID) error"), mock.AnythingOfType("uuid.UUID"),
		mock.AnythingOfType("uuid.UUID")).Return(wrun, nil)

	cipbh := CreateSubnetHandler{
		dbSession: dbSession,
		tc:        tc,
		cfg:       common.GetTestConfig(),
		scp:       scp,
	}
	err := cipbh.Handle(ec)
	assert.Nil(t, err)
	assert.Equal(t, rec.Code, http.StatusCreated)
	rsp := &model.APISubnet{}
	err = json.Unmarshal(rec.Body.Bytes(), rsp)
	assert.Nil(t, err)
	return rsp
}

func TestSubnetHandler_GetAll(t *testing.T) {
	ctx := context.Background()
	dbSession := testMachineInitDB(t)
	defer dbSession.Close()

	common.TestSetupSchema(t, dbSession)

	// Add user entry
	ipOrg1 := "test-ip-org-1"
	ipOrg2 := "test-ip-org-2"
	ipOrg3 := "test-ip-org-3"
	ipRoles := []string{authz.ProviderAdminRole}

	ipu := testMachineBuildUser(t, dbSession, uuid.New().String(), []string{ipOrg1, ipOrg2, ipOrg3}, ipRoles)

	tnOrg1 := "test-tn-org-1"
	tnOrg2 := "test-tn-org-2"
	tnOrg3 := "test-tn-org-3"
	tnRoles := []string{authz.TenantAdminRole}

	tnu := testMachineBuildUser(t, dbSession, uuid.New().String(), []string{tnOrg1, tnOrg2, tnOrg3}, tnRoles)

	ip := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp", ipOrg1, ipu)
	assert.NotNil(t, ip)
	ip2 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp2", ipOrg2, ipu)
	assert.NotNil(t, ip2)
	site := testIPBlockBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site)
	site2 := testIPBlockBuildSite(t, dbSession, ip2, "testSite2", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site2)

	tenant1 := testMachineBuildTenant(t, dbSession, tnOrg1, "t1")
	tenant2 := testMachineBuildTenant(t, dbSession, tnOrg2, "t2")

	ts1 := testBuildTenantSiteAssociation(t, dbSession, tnOrg1, tenant1.ID, site.ID, tnu.ID)
	assert.NotNil(t, ts1)
	common.TestBuildAllocation(t, dbSession, site, tenant1, "test-allocation-1", ipu)

	vpc1 := testSubnetBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc2 := testSubnetBuildVpc(t, dbSession, ip, tenant2, site2, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	assert.NotNil(t, vpc2)
	vpc3 := testSubnetBuildVpc(t, dbSession, ip, tenant1, site2, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	assert.NotNil(t, vpc3)

	cfg := common.GetTestConfig()
	tempClient := &tmocks.Client{}
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)

	// Mock per-Site client for st1
	tsc := &tmocks.Client{}

	// Prepare client pool for sync calls
	// to site(s).
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)
	scp.IDClientMap[site.ID.String()] = tsc
	scp.IDClientMap[site2.ID.String()] = tsc

	ipb1 := testIPBlockBuildIPBlock(t, dbSession, "testipb", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref1, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb1.Prefix, ipb1.PrefixLength, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref1)

	ipb2 := testIPBlockBuildIPBlock(t, dbSession, "testipb", site2, ip2, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.1.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref2, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb2.Prefix, ipb2.PrefixLength, ipb2.RoutingType, ipb2.InfrastructureProviderID.String(), ipb2.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref2)

	totalCount := 30

	sDAO := cdbm.NewSubnetDAO(dbSession)
	ss := []cdbm.Subnet{}

	for i := 0; i < totalCount; i++ {
		var vpcID, ipbID uuid.UUID
		if i%2 == 0 {
			vpcID = vpc1.ID
			ipbID = ipb1.ID
		} else {
			vpcID = vpc3.ID
			ipbID = ipb2.ID
		}
		prefixLen := 24
		subnetBody, err := json.Marshal(model.APISubnetCreateRequest{Name: fmt.Sprintf("subnet-%02d", i), Description: cutil.GetPtr(""), VpcID: vpcID.String(), IPv4BlockID: cutil.GetPtr(ipbID.String()), PrefixLength: prefixLen})
		assert.Nil(t, err)
		apiSubnet := testCreateSubnet(t, dbSession, scp, ipamStorage, tnu, tnOrg1, subnetBody)
		assert.NotNil(t, apiSubnet)

		sid, _ := uuid.Parse(apiSubnet.ID)
		s, err := sDAO.GetByID(ctx, nil, sid, nil)
		assert.Nil(t, err)
		common.TestBuildStatusDetail(t, dbSession, sid.String(), cdbm.SubnetStatusReady, cutil.GetPtr("Subnet has been provisioned on Site"))
		ss = append(ss, *s)
	}

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name                   string
		reqOrgName             string
		user                   *cdbm.User
		queryVpcID             *string
		querySiteID            *string
		querySearch            *string
		queryStatus            *string
		pageNumber             *int
		pageSize               *int
		orderBy                *string
		expectedErr            bool
		expectedStatus         int
		expectedCnt            int
		expectedTotal          *int
		expectedFirstEntry     *cdbm.Subnet
		queryIncludeRelations1 *string
		queryIncludeRelations2 *string
		queryIncludeRelations3 *string
		queryIncludeRelations4 *string
		expectedSiteName       *string
		expectedVpcName        *string
		expectetIPv4Name       *string
		expectedIPv6Name       *string
		verifyChildSpanner     bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     tnOrg1,
			user:           nil,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when specified org does not have tenant",
			reqOrgName:     tnOrg3,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when siteId not valid uuid",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySiteID:    cutil.GetPtr("non-uuid"),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when siteId in query does not exist",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySiteID:    cutil.GetPtr(uuid.New().String()),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when tenant doesn't have access to siteId in query",
			reqOrgName:     tnOrg2,
			user:           tnu,
			querySiteID:    cutil.GetPtr(site2.ID.String()),
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
			expectedCnt:    0,
			expectedTotal:  cutil.GetPtr(0),
		},
		{
			name:           "error when vpcId not valid uuid",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryVpcID:     cutil.GetPtr("non-uuid"),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when vpcId in query does not exist",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryVpcID:     cutil.GetPtr(uuid.New().String()),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when vpc's tenant does not match org's tenant",
			reqOrgName:     tnOrg2,
			user:           tnu,
			queryVpcID:     cutil.GetPtr(vpc1.ID.String()),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "success when site id is specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySiteID:    cutil.GetPtr(site.ID.String()),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    totalCount / 2,
			expectedTotal:  cutil.GetPtr(totalCount / 2),
		},
		{
			name:           "success when vpc id is specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryVpcID:     cutil.GetPtr(vpc1.ID.String()),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    totalCount / 2,
			expectedTotal:  cutil.GetPtr(totalCount / 2),
		},
		{
			name:               "success when vpc id is not specified",
			reqOrgName:         tnOrg1,
			user:               tnu,
			expectedErr:        false,
			expectedStatus:     http.StatusOK,
			expectedCnt:        paginator.DefaultLimit,
			expectedTotal:      &totalCount,
			verifyChildSpanner: true,
		},
		{
			name:               "success when pagination params are specified",
			reqOrgName:         tnOrg1,
			user:               tnu,
			pageNumber:         cutil.GetPtr(1),
			pageSize:           cutil.GetPtr(10),
			orderBy:            cutil.GetPtr("NAME_DESC"),
			expectedErr:        false,
			expectedStatus:     http.StatusOK,
			expectedCnt:        10,
			expectedTotal:      &totalCount,
			expectedFirstEntry: &ss[29],
		},
		{
			name:           "failure when invalid pagination params are specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			pageNumber:     cutil.GetPtr(1),
			pageSize:       cutil.GetPtr(10),
			orderBy:        cutil.GetPtr("TEST_ASC"),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedCnt:    0,
		},
		{
			name:                   "success when include Site relation specified",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			expectedCnt:            paginator.DefaultLimit,
			expectedTotal:          &totalCount,
			queryIncludeRelations4: cutil.GetPtr(cdbm.SiteRelationName),
			expectedSiteName:       &site.Name,
		},
		{
			name:                   "success when include Vpc relation specified",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			expectedCnt:            paginator.DefaultLimit,
			expectedTotal:          &totalCount,
			queryIncludeRelations2: cutil.GetPtr(cdbm.VpcRelationName),
			expectedVpcName:        &vpc1.Name,
		},
		{
			name:                   "success when include Ipv4 relation specified",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			expectedCnt:            paginator.DefaultLimit,
			expectedTotal:          &totalCount,
			queryIncludeRelations1: cutil.GetPtr(cdbm.IPv4BlockRelationName),
			expectetIPv4Name:       &ipb1.Name,
		},
		{
			name:           "success when query search unexisted name specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySearch:    cutil.GetPtr("test"),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    0,
			expectedTotal:  cutil.GetPtr(0),
		},
		{
			name:           "success when query search name specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySearch:    cutil.GetPtr("subnet"),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    paginator.DefaultLimit,
			expectedTotal:  &totalCount,
		},
		{
			name:           "success when query search status specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySearch:    cutil.GetPtr("pending"),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    paginator.DefaultLimit,
			expectedTotal:  &totalCount,
		},
		{
			name:           "success when query search name and status specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySearch:    cutil.GetPtr("notexisted pending"),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    paginator.DefaultLimit,
			expectedTotal:  &totalCount,
		},
		{
			name:           "success when Pending status specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryStatus:    cutil.GetPtr(cdbm.SubnetStatusPending),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    paginator.DefaultLimit,
			expectedTotal:  &totalCount,
		},
		{
			name:           "success when BadStatus status specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryStatus:    cutil.GetPtr("BadStatus"),
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedCnt:    0,
			expectedTotal:  cutil.GetPtr(0),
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
			if tc.queryVpcID != nil {
				q.Add("vpcId", *tc.queryVpcID)
			}
			if tc.querySearch != nil {
				q.Add("query", *tc.querySearch)
			}
			if tc.queryStatus != nil {
				q.Add("status", *tc.queryStatus)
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
			if tc.queryIncludeRelations1 != nil {
				q.Add("includeRelation", *tc.queryIncludeRelations1)
			}
			if tc.queryIncludeRelations2 != nil {
				q.Add("includeRelation", *tc.queryIncludeRelations2)
			}
			if tc.queryIncludeRelations3 != nil {
				q.Add("includeRelation", *tc.queryIncludeRelations3)
			}
			if tc.queryIncludeRelations4 != nil {
				q.Add("includeRelation", *tc.queryIncludeRelations4)
			}

			path := fmt.Sprintf("/v2/org/%s/nico/subnet?%s", tc.reqOrgName, q.Encode())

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

			gash := GetAllSubnetHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
			}
			err := gash.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusOK)

			if rec.Code != tc.expectedStatus {
				t.Errorf("response %v", rec.Body.String())
			}
			require.Equal(t, tc.expectedStatus, rec.Code)
			if tc.expectedErr {
				return
			}

			resp := []model.APISubnet{}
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
				assert.Equal(t, tc.expectedFirstEntry.ID.String(), resp[0].ID)
				assert.Equal(t, cdbm.IPBlockRoutingTypeDatacenterOnly, *resp[0].RoutingType)
			}

			if tc.queryIncludeRelations1 != nil || tc.queryIncludeRelations2 != nil || tc.queryIncludeRelations3 != nil || tc.queryIncludeRelations4 != nil {
				if tc.expectedVpcName != nil {
					assert.Equal(t, *tc.expectedVpcName, resp[0].Vpc.Name)
				}
				if tc.expectetIPv4Name != nil {
					assert.Equal(t, *tc.expectetIPv4Name, resp[0].IPv4Block.Name)
				}
				if tc.expectedIPv6Name != nil {
					assert.Equal(t, *tc.expectedIPv6Name, resp[0].IPv6Block.Name)
				}
				if tc.expectedSiteName != nil {
					assert.Equal(t, *tc.expectedSiteName, resp[0].Site.Name)
				}
			} else {
				if len(resp) > 0 {
					assert.Nil(t, resp[0].Vpc)
					assert.Nil(t, resp[0].IPv4Block)
					assert.Nil(t, resp[0].IPv6Block)
				}
			}

			for _, apisn := range resp {
				assert.Equal(t, 2, len(apisn.StatusHistory))
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}
}

// subnetLookupFor matches the exact Site request that confirms one managed subnet.
func subnetLookupFor(id string) func(grpcproxy.Request) bool {
	expected := &corev1.NetworkSegmentsByIdsRequest{NetworkSegmentsIds: []*corev1.NetworkSegmentId{{Value: id}}}
	return func(req grpcproxy.Request) bool {
		var requested corev1.NetworkSegmentsByIdsRequest
		return req.FullMethod == corev1.Forge_FindNetworkSegmentsByIds_FullMethodName &&
			protojson.Unmarshal(req.RequestJSON, &requested) == nil && proto.Equal(expected, &requested)
	}
}

// finishSubnetInventory supplies a final page after ordinary deletion, so the
// worker can verify physical absence, release the grant, and emit its duration event.
func finishSubnetInventory(t *testing.T, db *cdb.Session, client *tmocks.Client, siteID, deletedID uuid.UUID) {
	t.Helper()
	ctx := context.Background()
	rows, _, err := cdbm.NewSubnetDAO(db).GetAll(ctx, nil, cdbm.SubnetFilterInput{SiteIDs: []uuid.UUID{siteID}}, paginator.PageInput{Limit: cutil.GetPtr(paginator.TotalLimit)}, nil)
	require.NoError(t, err)
	var present []string
	for _, row := range rows {
		if row.ID != deletedID {
			present = append(present, row.GetSiteID().String())
		}
	}
	lookup := &tmocks.WorkflowRun{}
	lookup.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		args.Get(1).(*grpcproxy.Response).ResponseJSON = []byte(`{}`)
	}).Return(nil).Once()
	client.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName,
		mock.MatchedBy(subnetLookupFor(deletedID.String()))).Return(lookup, nil).Once()
	sitePool := wfsc.NewClientPool(nil)
	sitePool.IDClientMap[siteID.String()] = client
	inventory := subnetactivity.NewManageSubnet(db, sitePool, client)
	page := &corev1.SubnetInventory{
		InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
		InventoryPage:   &corev1.InventoryPage{CurrentPage: 1, TotalPages: 1, ItemIds: present},
	}
	events, err := inventory.UpdateSubnetsInDB(ctx, siteID, page)
	require.NoError(t, err)
	require.Len(t, events, 1)
	require.Equal(t, deletedID, events[0].ObjectID)
	require.NotNil(t, events[0].Deleted)
	events, err = inventory.UpdateSubnetsInDB(ctx, siteID, page)
	require.NoError(t, err)
	require.Empty(t, events)
	lookup.AssertExpectations(t)
}

// reportReadySubnet delivers the Site's Ready observation through inventory so
// the resulting cloud status and history permit a managed interface attachment.
func reportReadySubnet(t *testing.T, ctx context.Context, db *cdb.Session, client *tmocks.Client, siteID uuid.UUID, segment *corev1.NetworkSegment) {
	t.Helper()
	ready := proto.Clone(segment).(*corev1.NetworkSegment)
	ready.Status = &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_READY}
	readySegments := []*corev1.NetworkSegment{ready}
	reply, err := protojson.Marshal(&corev1.NetworkSegmentList{NetworkSegments: readySegments})
	require.NoError(t, err)
	read := &tmocks.WorkflowRun{}
	read.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		args.Get(1).(*grpcproxy.Response).ResponseJSON = reply
	}).Return(nil).Once()
	client.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName,
		mock.MatchedBy(subnetLookupFor(ready.GetId().GetValue()))).Return(read, nil).Once()
	sitePool := wfsc.NewClientPool(nil)
	sitePool.IDClientMap[siteID.String()] = client
	inventory := subnetactivity.NewManageSubnet(db, sitePool, client)
	events, err := inventory.UpdateSubnetsInDB(ctx, siteID, &corev1.SubnetInventory{
		Segments: readySegments, InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
		InventoryPage: &corev1.InventoryPage{CurrentPage: 1, TotalPages: 2},
	})
	require.NoError(t, err)
	require.Len(t, events, 1)
	require.Equal(t, uuid.MustParse(segment.GetId().GetValue()), events[0].ObjectID)
	read.AssertExpectations(t)
}

func TestSubnetHandler_Get(t *testing.T) {
	ctx := context.Background()
	dbSession := testMachineInitDB(t)
	defer dbSession.Close()

	common.TestSetupSchema(t, dbSession)

	// Add user entry
	ipOrg1 := "test-ip-org-1"
	ipOrg2 := "test-ip-org-2"
	ipOrg3 := "test-ip-org-3"
	ipRoles := []string{authz.ProviderAdminRole}

	ipu := testMachineBuildUser(t, dbSession, uuid.New().String(), []string{ipOrg1, ipOrg2, ipOrg3}, ipRoles)

	tnOrg1 := "test-tn-org-1"
	tnOrg2 := "test-tn-org-2"
	tnOrg3 := "test-tn-org-3"
	tnRoles := []string{authz.TenantAdminRole}

	tnu := testMachineBuildUser(t, dbSession, uuid.New().String(), []string{tnOrg1, tnOrg2, tnOrg3}, tnRoles)

	ip := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp", ipOrg1, ipu)
	assert.NotNil(t, ip)
	ip2 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp2", ipOrg2, ipu)
	assert.NotNil(t, ip2)
	site := testIPBlockBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site)
	site2 := testIPBlockBuildSite(t, dbSession, ip2, "testSite2", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site2)
	tenant1 := testMachineBuildTenant(t, dbSession, tnOrg1, "t1")
	tenant2 := testMachineBuildTenant(t, dbSession, tnOrg2, "t2")
	assert.NotNil(t, tenant2)
	vpc1 := testSubnetBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))

	_ = common.TestBuildTenantSite(t, dbSession, tenant1, site, tnu)

	cfg := common.GetTestConfig()
	tempClient := &tmocks.Client{}
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)

	// Mock per-Site client for st1
	tsc := &tmocks.Client{}

	// Prepare client pool for sync calls
	// to site(s).
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)
	scp.IDClientMap[site.ID.String()] = tsc
	scp.IDClientMap[site2.ID.String()] = tsc

	ipb1 := testIPBlockBuildIPBlock(t, dbSession, "testipb", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref1, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb1.Prefix, ipb1.PrefixLength, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref1)
	prefixLen := 24
	parentIpbBody, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)

	subnet := testCreateSubnet(t, dbSession, scp, ipamStorage, tnu, tnOrg1, parentIpbBody)

	ifaceSubnetBody, err := json.Marshal(model.APISubnetCreateRequest{
		Name: "iface-subnet-usage", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(),
		IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	require.NoError(t, err)
	subnetWithIfaceWorkload := testCreateSubnet(t, dbSession, scp, ipamStorage, tnu, tnOrg1, ifaceSubnetBody)

	alWorkload := common.TestBuildAllocation(t, dbSession, site, tenant1, "get-subnet-usage-iface-alloc", ipu)
	itWorkload := common.TestBuildInstanceType(t, dbSession, "get-subnet-iface-it", cutil.GetPtr(uuid.New()), site, nil, ipu)
	common.TestBuildAllocationConstraint(t, dbSession, alWorkload, itWorkload, nil, 5, ipu)
	mWorkload := common.TestBuildMachine(t, dbSession, ip, site, &itWorkload.ID, cutil.GetPtr("get-subnet-iface-mt"), cdbm.MachineStatusReady)
	_ = common.TestBuildMachineInstanceType(t, dbSession, mWorkload, itWorkload)
	osWorkload := common.TestBuildOperatingSystem(t, dbSession, "get-subnet-iface-os", tenant1, cdbm.OperatingSystemStatusReady, tnu)

	snWorkloadUUID := uuid.MustParse(subnetWithIfaceWorkload.ID)
	snEnt, err := cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, snWorkloadUUID, nil)
	require.NoError(t, err)
	// A newly created subnet remains Pending until the Site reports Ready.
	// Confirm the subnet that will host the interface counted in usage stats.
	segment := snEnt.ToProto()
	segment.Config.VpcId.Value = vpc1.GetSiteID().String()
	reportReadySubnet(t, ctx, dbSession, tsc, site.ID, segment)
	cidrWorkload := testSubnetCIDREntity(t, snEnt)
	chosenIfaceIPv4 := testIPv4NthUsableInCIDR(t, cidrWorkload, 20)

	instWorkload := common.TestBuildInstance(t, dbSession, "get-subnet-iface-inst", tenant1.ID, ip.ID, site.ID, itWorkload.ID, vpc1.ID, cutil.GetPtr(mWorkload.ID), osWorkload.ID)
	ifWorkload := common.TestBuildInterface(t, dbSession, instWorkload.ID, &snWorkloadUUID, nil, true, nil, nil, nil, cutil.GetPtr(cdbm.InterfaceStatusReady), tnu)
	_, err = cdbm.NewInterfaceDAO(dbSession).Update(ctx, nil, cdbm.InterfaceUpdateInput{
		InterfaceID: ifWorkload.ID,
		IpAddresses: []string{chosenIfaceIPv4},
	})
	require.NoError(t, err)

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name                   string
		reqOrgName             string
		user                   *cdbm.User
		id                     string
		expectedErr            bool
		expectedStatus         int
		queryIncludeRelations1 *string
		queryIncludeRelations2 *string
		queryIncludeRelations3 *string
		queryIncludeUsageStats *string
		expectedVpcName        *string
		expectetIPv4Name       *string
		expectedIPv6Name       *string
		expectUsageStatsNonNil bool
		wantAcquiredIPs        uint64
		verifyChildSpanner     bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     tnOrg1,
			user:           nil,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when subnet id is invalid uuid",
			reqOrgName:     tnOrg1,
			user:           tnu,
			id:             "bad#uuid$str",
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified org does not have tenant",
			reqOrgName:     tnOrg3,
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when subnet tenant does not match org",
			reqOrgName:     tnOrg2,
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified subnet doesnt exist",
			reqOrgName:     tnOrg1,
			user:           tnu,
			id:             uuid.New().String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "success case",
			reqOrgName:     tnOrg1,
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    false,
			expectedStatus: http.StatusOK,
		},
		{
			name:                   "success case when include VPC/Tenant relation",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			id:                     subnet.ID,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			queryIncludeRelations1: cutil.GetPtr(cdbm.VpcRelationName),
			expectedVpcName:        &vpc1.Name,
			verifyChildSpanner:     true,
		},
		{
			name:                   "success case when include IPv4 relation",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			id:                     subnet.ID,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			queryIncludeRelations1: cutil.GetPtr(cdbm.IPv4BlockRelationName),
			expectetIPv4Name:       &ipb1.Name,
		},
		{
			name:                   "error when includeUsageStats query invalid",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			id:                     subnet.ID,
			expectedErr:            true,
			expectedStatus:         http.StatusBadRequest,
			queryIncludeUsageStats: cutil.GetPtr("not-a-bool"),
		},
		{
			name:                   "success when includeUsageStats true and no ethernet interfaces",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			id:                     subnet.ID,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			queryIncludeUsageStats: cutil.GetPtr("true"),
			expectUsageStatsNonNil: true,
			wantAcquiredIPs:        2, // Network and broadcast addresses.
		},
		{
			name:                   "success when includeUsageStats true with ethernet interface and IPv4 IPs",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			id:                     subnetWithIfaceWorkload.ID,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			queryIncludeUsageStats: cutil.GetPtr("true"),
			expectUsageStatsNonNil: true,
			wantAcquiredIPs:        3, // Includes the one attached interface.
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.NotEqual(t, tc.name, "")
			// Setup echo server/context
			e := echo.New()

			q := url.Values{}
			if tc.queryIncludeUsageStats != nil {
				q.Set("includeUsageStats", *tc.queryIncludeUsageStats)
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

			req := httptest.NewRequest(http.MethodGet, "/", nil)
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()
			req.URL.RawQuery = q.Encode()

			ec := e.NewContext(req, rec)
			ec.SetParamNames("orgName", "id")
			ec.SetParamValues(tc.reqOrgName, tc.id)
			if tc.user != nil {
				ec.Set("user", tc.user)
			}

			ec.SetRequest(ec.Request().WithContext(ctx))

			tah := GetSubnetHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
			}
			err := tah.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusOK)
			assert.Equal(t, tc.expectedStatus, rec.Code)
			if !tc.expectedErr {
				rsp := &model.APISubnet{}
				err := json.Unmarshal(rec.Body.Bytes(), rsp)
				assert.Nil(t, err)
				history := []string{cdbm.SubnetStatusPending}
				if tc.id == subnetWithIfaceWorkload.ID {
					history = append(history, cdbm.SubnetStatusReady)
				}
				require.Equal(t, history[len(history)-1], rsp.Status)
				var observed []string
				for _, detail := range rsp.StatusHistory {
					observed = append(observed, detail.Status)
				}
				require.ElementsMatch(t, history, observed)

				assert.Equal(t, cdbm.IPBlockRoutingTypeDatacenterOnly, *rsp.RoutingType)

				hasRelations := tc.queryIncludeRelations1 != nil || tc.queryIncludeRelations2 != nil || tc.queryIncludeRelations3 != nil
				hasUsageStats := tc.expectUsageStatsNonNil
				if hasRelations || hasUsageStats {
					if tc.expectedVpcName != nil {
						assert.Equal(t, *tc.expectedVpcName, rsp.Vpc.Name)
					}
					if tc.expectetIPv4Name != nil {
						assert.Equal(t, *tc.expectetIPv4Name, rsp.IPv4Block.Name)
					}
					if tc.expectedIPv6Name != nil {
						assert.Equal(t, *tc.expectedIPv6Name, rsp.IPv6Block.Name)
					}
					if hasUsageStats {
						require.NotNil(t, rsp.IPv4Block)
					}
				} else {
					assert.Nil(t, rsp.Vpc)
					assert.Nil(t, rsp.IPv4Block)
					assert.Nil(t, rsp.IPv6Block)
				}
				if tc.expectUsageStatsNonNil {
					require.NotNil(t, rsp.UsageStats)
					require.Equal(t, uint64(0), rsp.UsageStats.AcquiredPrefixes)
					require.Equal(t, tc.wantAcquiredIPs, rsp.UsageStats.AcquiredIPs)
				} else {
					assert.Nil(t, rsp.UsageStats)
				}
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}

		})
	}
}

func TestSubnetHandler_Update(t *testing.T) {
	ctx := context.Background()
	dbSession := testMachineInitDB(t)
	defer dbSession.Close()

	common.TestSetupSchema(t, dbSession)

	// Add user entry
	ipOrg1 := "test-ip-org-1"
	ipOrg2 := "test-ip-org-2"
	ipOrg3 := "test-ip-org-3"
	ipRoles := []string{authz.ProviderAdminRole}

	ipu := testMachineBuildUser(t, dbSession, uuid.New().String(), []string{ipOrg1, ipOrg2, ipOrg3}, ipRoles)

	tnOrg1 := "test-tn-org-1"
	tnOrg2 := "test-tn-org-2"
	tnOrg3 := "test-tn-org-3"
	tnRoles := []string{authz.TenantAdminRole}

	tnu := testMachineBuildUser(t, dbSession, uuid.New().String(), []string{tnOrg1, tnOrg2, tnOrg3}, tnRoles)

	ip := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp", ipOrg1, ipu)
	assert.NotNil(t, ip)
	ip2 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp2", ipOrg2, ipu)
	assert.NotNil(t, ip2)

	site := testIPBlockBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site)
	site2 := testIPBlockBuildSite(t, dbSession, ip2, "testSite2", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site2)

	tenant1 := testMachineBuildTenant(t, dbSession, tnOrg1, "t1")
	tenant2 := testMachineBuildTenant(t, dbSession, tnOrg2, "t2")
	assert.NotNil(t, tenant2)

	vpc1 := testSubnetBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))

	cfg := common.GetTestConfig()
	tempClient := &tmocks.Client{}
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)

	// Mock per-Site client for st1
	tsc := &tmocks.Client{}

	// Prepare client pool for sync calls
	// to site(s).
	tcfg, _ := cfg.GetTemporalConfig()
	scp := sc.NewClientPool(tcfg)
	scp.IDClientMap[site.ID.String()] = tsc
	scp.IDClientMap[site2.ID.String()] = tsc

	ipb1 := testIPBlockBuildIPBlock(t, dbSession, "testipb", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref1, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb1.Prefix, ipb1.PrefixLength, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref1)
	prefixLen := 24
	subnetBody, err := json.Marshal(model.APISubnetCreateRequest{Name: "test-subnet-1", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)

	subnetBody2, err := json.Marshal(model.APISubnetCreateRequest{Name: "test-subnet-2", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)

	subnet := testCreateSubnet(t, dbSession, scp, ipamStorage, tnu, tnOrg1, subnetBody)

	subnet2 := testCreateSubnet(t, dbSession, scp, ipamStorage, tnu, tnOrg1, subnetBody2)
	assert.NotNil(t, subnet2)

	errBody1, err := json.Marshal(model.APIAllocationUpdateRequest{Name: cutil.GetPtr("a")})
	assert.Nil(t, err)

	errBodyNameClash, err := json.Marshal(model.APISubnetUpdateRequest{Name: cutil.GetPtr("test-subnet-2")})
	assert.Nil(t, err)

	okBody1, err := json.Marshal(model.APISubnetUpdateRequest{Name: cutil.GetPtr("test-subnet-updated-1")})
	assert.Nil(t, err)
	okBody2, err := json.Marshal(model.APISubnetUpdateRequest{Name: cutil.GetPtr("test-subnet-updated-2"), Description: cutil.GetPtr("Updated Description 2")})
	assert.Nil(t, err)
	okBody3, err := json.Marshal(model.APISubnetUpdateRequest{Name: cutil.GetPtr("test-subnet-2")})
	assert.Nil(t, err)

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name               string
		reqOrgName         string
		reqBody            []byte
		user               *cdbm.User
		id                 string
		expectedErr        bool
		expectedStatus     int
		expectedName       string
		expectedDesc       *string
		verifyChildSpanner bool
		concurrentRename   bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     tnOrg1,
			reqBody:        okBody1,
			user:           nil,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			reqBody:        okBody1,
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when reqBody doesnt bind",
			reqOrgName:     tnOrg1,
			reqBody:        []byte("BadBody"),
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when reqBody validation fails",
			reqOrgName:     tnOrg1,
			reqBody:        errBody1,
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when subnet id is invalid uuid",
			reqOrgName:     tnOrg1,
			user:           tnu,
			id:             "bad#uuid$str",
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified org does not have tenant",
			reqOrgName:     tnOrg3,
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when subnet tenant does not match org",
			reqOrgName:     tnOrg2,
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified subnet doesnt exist",
			reqOrgName:     tnOrg1,
			user:           tnu,
			id:             uuid.New().String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when name clashes",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyNameClash,
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusConflict,
		},
		{
			name:           "success when only the name changes",
			reqOrgName:     tnOrg1,
			reqBody:        okBody1,
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedName:   "test-subnet-updated-1",
			expectedDesc:   nil,
		},
		{
			name:             "success when another request just renamed the same subnet",
			concurrentRename: true,
			reqOrgName:       tnOrg1,
			reqBody:          []byte(`{"name":"concurrent-name"}`),
			user:             tnu,
			id:               subnet.ID,
			expectedErr:      false,
			expectedStatus:   http.StatusOK,
			expectedName:     "concurrent-name",
			expectedDesc:     nil,
		},
		{
			name:               "success case when name and description are updated",
			reqOrgName:         tnOrg1,
			reqBody:            okBody2,
			user:               tnu,
			id:                 subnet.ID,
			expectedErr:        false,
			expectedStatus:     http.StatusOK,
			expectedName:       "test-subnet-updated-2",
			expectedDesc:       cutil.GetPtr("Updated Description 2"),
			verifyChildSpanner: true,
		},
		{
			name:           "success case when name is updated with the same value",
			reqOrgName:     tnOrg1,
			reqBody:        okBody3,
			user:           tnu,
			id:             subnet2.ID,
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedName:   "test-subnet-2",
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.NotEqual(t, tc.name, "")
			// Setup echo server/context
			e := echo.New()
			req := httptest.NewRequest(http.MethodPatch, "/", bytes.NewReader(tc.reqBody))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			names := []string{"orgName", "id"}
			ec.SetParamNames(names...)
			values := []string{tc.reqOrgName, tc.id}
			ec.SetParamValues(values...)
			if tc.user != nil {
				ec.Set("user", tc.user)
			}

			ec.SetRequest(ec.Request().WithContext(ctx))

			tah := UpdateSubnetHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
			}
			var previousUpdated time.Time
			if !tc.expectedErr {
				predecessor, getErr := cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(tc.id), nil)
				require.NoError(t, getErr)
				previousUpdated = predecessor.Updated
			}
			// Complete a second rename after this PATCH reads the old name. The
			// requested name now belongs to this very subnet and must still succeed.
			if tc.concurrentRename {
				type concurrentRename struct{}
				ec.SetRequest(ec.Request().WithContext(context.WithValue(ctx, concurrentRename{}, true)))
				renamed := false
				dbSession.DB.AddQueryHook(&vpcCreationQueryHook{after: func(queryCtx context.Context, event *bun.QueryEvent) {
					if renamed || queryCtx.Value(concurrentRename{}) != true || event.Err != nil || event.Operation() != "SELECT" || !strings.Contains(event.Query, `FROM "subnet"`) {
						return
					}
					renamed = true
					_, err := cdbm.NewSubnetDAO(dbSession).Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: uuid.MustParse(tc.id), Name: &tc.expectedName})
					require.NoError(t, err)
				}})
				t.Cleanup(func() { assert.True(t, renamed) })
			}
			err := tah.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusOK)
			assert.Equal(t, tc.expectedStatus, rec.Code)
			if !tc.expectedErr {
				rsp := &model.APISubnet{}
				err := json.Unmarshal(rec.Body.Bytes(), rsp)
				assert.Nil(t, err)
				// validate response fields
				assert.Equal(t, 1, len(rsp.StatusHistory))
				assert.Equal(t, tc.expectedName, rsp.Name)
				if tc.expectedDesc != nil {
					assert.Equal(t, *tc.expectedDesc, *rsp.Description)
				}
				assert.False(t, rsp.Updated.Equal(previousUpdated), "updated timestamp did not change: previous=%v actual=%v", previousUpdated, rsp.Updated)
				assert.Equal(t, cdbm.IPBlockRoutingTypeDatacenterOnly, *rsp.RoutingType)
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}
}

func TestSubnetHandler_Delete(t *testing.T) {
	ctx := context.Background()
	dbSession := testMachineInitDB(t)
	defer dbSession.Close()

	common.TestSetupSchema(t, dbSession)

	// Add user entry
	ipOrg1 := "test-ip-org-1"
	ipOrg2 := "test-ip-org-2"
	ipOrg3 := "test-ip-org-3"
	ipRoles := []string{authz.ProviderAdminRole}

	ipu := testMachineBuildUser(t, dbSession, uuid.New().String(), []string{ipOrg1, ipOrg2, ipOrg3}, ipRoles)

	tnOrg1 := "test-tn-org-1"
	tnOrg2 := "test-tn-org-2"
	tnOrg3 := "test-tn-org-3"
	tnRoles := []string{authz.TenantAdminRole}

	tnu := testMachineBuildUser(t, dbSession, uuid.New().String(), []string{tnOrg1, tnOrg2, tnOrg3}, tnRoles)

	ip := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp", ipOrg1, ipu)
	assert.NotNil(t, ip)
	ip2 := testIPBlockBuildInfrastructureProvider(t, dbSession, "TestIp2", ipOrg2, ipu)
	assert.NotNil(t, ip2)
	site := testIPBlockBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site)
	site2 := testIPBlockBuildSite(t, dbSession, ip2, "testSite2", cdbm.SiteStatusRegistered, true, ipu)
	assert.NotNil(t, site2)

	tenant1 := testMachineBuildTenant(t, dbSession, tnOrg1, "t1")
	tenant2 := testMachineBuildTenant(t, dbSession, tnOrg2, "t2")

	vpc1 := testSubnetBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))

	cfg := common.GetTestConfig()
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)

	// Mock per-Site client for st1
	tsc := &tmocks.Client{}

	var siteDeletes atomic.Int32

	// Prepare client pool for sync calls
	// to site(s).
	tcfg, _ := cfg.GetTemporalConfig()

	//
	// Timeout mocking
	//
	scpWithTimeout := sc.NewClientPool(tcfg)
	tscWithTimeout := &tmocks.Client{}

	scpWithTimeout.IDClientMap[site.ID.String()] = tscWithTimeout
	scpWithTimeout.IDClientMap[site2.ID.String()] = tscWithTimeout

	wrunTimeout := &tmocks.WorkflowRun{}
	wrunTimeout.On("GetID").Return("workflow-with-timeout")

	wrunTimeout.Mock.On("Get", mock.Anything, mock.Anything).Return(tp.NewTimeoutError(enums.TIMEOUT_TYPE_UNSPECIFIED, nil, nil))

	tscWithTimeout.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		"DeleteSubnetV2", mock.Anything).Return(wrunTimeout, nil)

	//
	// NICo not-found mocking
	//
	scpWithNICoNotFound := sc.NewClientPool(tcfg)
	tscWithNICoNotFound := &tmocks.Client{}

	scpWithNICoNotFound.IDClientMap[site.ID.String()] = tscWithNICoNotFound
	scpWithNICoNotFound.IDClientMap[site2.ID.String()] = tscWithNICoNotFound

	wrunWithNICoNotFound := &tmocks.WorkflowRun{}
	wrunWithNICoNotFound.On("GetID").Return("workflow-WithNICoNotFound")

	wrunWithNICoNotFound.Mock.On("Get", mock.Anything, mock.Anything).Return(tp.NewNonRetryableApplicationError("NICo went bananas", swe.ErrTypeNICoObjectNotFound, errors.New("NICo went bananas")))

	tscWithNICoNotFound.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		"DeleteSubnetV2", mock.Anything).Return(wrunWithNICoNotFound, nil)

	tscWithNICoNotFound.Mock.On("TerminateWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything).Return(nil)

	// Normal mocks
	tempClient := &tmocks.Client{}
	scp := sc.NewClientPool(tcfg)
	scp.IDClientMap[site.ID.String()] = tsc
	scp.IDClientMap[site2.ID.String()] = tsc

	wid := "test-workflow-id"
	wrun := &tmocks.WorkflowRun{}
	wrun.On("GetID").Return(wid)

	wrun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)

	tempClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		mock.AnythingOfType("func(internal.Context, uuid.UUID, uuid.UUID) error"), mock.AnythingOfType("uuid.UUID"),
		mock.AnythingOfType("uuid.UUID")).Return(wrun, nil)

	tsc.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		"DeleteSubnetV2", mock.Anything).Run(func(mock.Arguments) { siteDeletes.Add(1) }).Return(wrun, nil)

	ipb1 := testIPBlockBuildIPBlock(t, dbSession, "testipb", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref1, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb1.Prefix, ipb1.PrefixLength, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref1)
	ipb2 := testIPBlockBuildIPBlock(t, dbSession, "testipb", site2, ip2, &tenant2.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref2, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb2.Prefix, ipb2.PrefixLength, ipb2.RoutingType, ipb2.InfrastructureProviderID.String(), ipb2.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref2)

	ipbFG := testIPBlockBuildIPBlock(t, dbSession, "testipbfg", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.170.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPrefFG, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbFG.Prefix, ipbFG.PrefixLength, ipbFG.RoutingType, ipbFG.InfrastructureProviderID.String(), ipbFG.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPrefFG)
	prefixLen := 24
	okBody, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)

	okBody2, err := json.Marshal(model.APISubnetCreateRequest{Name: "ok2", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen})
	assert.Nil(t, err)

	okBodyFG, err := json.Marshal(model.APISubnetCreateRequest{Name: "okFG", Description: cutil.GetPtr(""), VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipbFG.ID.String()), PrefixLength: ipbFG.PrefixLength})
	assert.Nil(t, err)

	subnet := testCreateSubnet(t, dbSession, scp, ipamStorage, tnu, tnOrg1, okBody)
	subnet2 := testCreateSubnet(t, dbSession, scp, ipamStorage, tnu, tnOrg1, okBody2)
	subnetFG := testCreateSubnet(t, dbSession, scp, ipamStorage, tnu, tnOrg1, okBodyFG)

	// Each ordinary DELETE starts with its own row and child prefix. Older REST
	// rows and Site imports have no cloud claim, even while still Pending.
	createUnmarked := func(name, status string) string {
		t.Helper()
		body, err := json.Marshal(model.APISubnetCreateRequest{
			Name: name, VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen,
		})
		require.NoError(t, err)
		saved := testCreateSubnet(t, dbSession, scp, ipamStorage, tnu, tnOrg1, body)
		_, err = dbSession.DB.NewUpdate().Model((*cdbm.Subnet)(nil)).
			Set("claimed_vpc_id = NULL").Set("status = ?", status).Where("id = ?", saved.ID).Exec(ctx)
		require.NoError(t, err)
		return saved.ID
	}
	legacyTimeoutID := createUnmarked("legacy-timeout", cdbm.SubnetStatusReady)
	importedPendingID := createUnmarked("imported-pending", cdbm.SubnetStatusPending)
	// This old row still has a prefix, but its missing block prevents a safe release.
	legacyNoBlockID := createUnmarked("legacy-no-block", cdbm.SubnetStatusReady)
	_, err = dbSession.DB.NewUpdate().Model((*cdbm.Subnet)(nil)).
		Set("ipv4_block_id = NULL").Where("id = ?", legacyNoBlockID).Exec(ctx)
	require.NoError(t, err)
	// Imported subnets may keep a different Core UUID from the REST row.
	importedSiteID := uuid.New()
	_, err = dbSession.DB.NewUpdate().Model((*cdbm.Subnet)(nil)).Set("controller_network_segment_id = ?", importedSiteID).
		Where("id = ?", importedPendingID).Exec(ctx)
	require.NoError(t, err)
	require.NotEqual(t, importedPendingID, importedSiteID.String())

	_, err = dbSession.DB.NewUpdate().Model((*cdbm.Subnet)(nil)).
		Set("claimed_vpc_id = NULL").Set("status = ?", cdbm.SubnetStatusReady).
		Where("id IN (?, ?)", uuid.MustParse(subnet.ID), uuid.MustParse(subnet2.ID)).Exec(ctx)
	require.NoError(t, err)
	subnet2ID := uuid.MustParse(subnet2.ID)

	it1 := testMachineBuildInstanceType(t, dbSession, ip, site, "testIT")

	// build some machines, and map the machines to the instancetypes
	for i := 1; i <= 3; i++ {
		mc := testInstanceBuildMachine(t, dbSession, ip.ID, site.ID, cutil.GetPtr(false), nil)
		assert.NotNil(t, mc)
		mcinst1 := testInstanceBuildMachineInstanceType(t, dbSession, mc, it1)
		assert.NotNil(t, mcinst1)
	}

	acGoodIT := model.APIAllocationConstraintCreateRequest{ResourceType: cdbm.AllocationResourceTypeInstanceType, ResourceTypeID: it1.ID.String(), ConstraintType: cdbm.AllocationConstraintTypeReserved, ConstraintValue: 2}
	okBodyIT, err := json.Marshal(model.APIAllocationCreateRequest{Name: "ok1", Description: cutil.GetPtr(""), TenantID: tenant1.ID.String(), SiteID: site.ID.String(), AllocationConstraints: []model.APIAllocationConstraintCreateRequest{acGoodIT}})
	assert.Nil(t, err)
	aIT := testCreateAllocation(t, dbSession, ipamStorage, ipu, ipOrg1, okBodyIT)
	_ = uuid.MustParse(aIT.ID)
	_ = uuid.MustParse(aIT.AllocationConstraints[0].ID)
	os1 := testAllocationBuildOperatingSystem(t, dbSession, "ubuntu")
	instanceDAO := cdbm.NewInstanceDAO(dbSession)
	instance, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "testInst",
			TenantID:                 tenant1.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &it1.ID,
			VpcID:                    vpc1.ID,
			OperatingSystemID:        cutil.GetPtr(os1.ID),
			Status:                   cdbm.InstanceStatusReady,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)

	instance2, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "testInst2",
			TenantID:                 tenant1.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &it1.ID,
			VpcID:                    vpc1.ID,
			OperatingSystemID:        cutil.GetPtr(os1.ID),
			Status:                   cdbm.InstanceStatusReady,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)

	ifc := testSubnetBuildInterface(t, dbSession, &instance.ID, &subnet2ID, &tnu.ID)
	assert.NotNil(t, ifc)
	ifc2 := testSubnetBuildInterface(t, dbSession, &instance2.ID, &subnet2ID, &tnu.ID)
	assert.NotNil(t, ifc2)

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name             string
		reqOrgName       string
		user             *cdbm.User
		id               string
		allocation       *model.APIAllocation
		expectedErr      bool
		expectedStatus   int
		deleteInstanceID *uuid.UUID
		deleteSubnetID   *uuid.UUID
		persistedStatus  string
		tClient          *tmocks.Client
		clientPool       *sc.ClientPool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     tnOrg1,
			user:           nil,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when subnet id is invalid uuid",
			reqOrgName:     tnOrg1,
			user:           tnu,
			id:             "bad#uuid$str",
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified org does not have tenant",
			reqOrgName:     tnOrg3,
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified subnet doesnt exist",
			reqOrgName:     tnOrg1,
			user:           tnu,
			id:             uuid.New().String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when subnet tenant does not match org",
			reqOrgName:     tnOrg2,
			user:           tnu,
			id:             subnet.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when tenant has instances using subnet",
			reqOrgName:     tnOrg1,
			user:           tnu,
			id:             subnet2.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "legacy subnet without an IPv4 block reports missing inventory",
			reqOrgName:     tnOrg1,
			user:           tnu,
			id:             legacyNoBlockID,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:            "legacy delete timeout rolls back to Ready",
			reqOrgName:      tnOrg1,
			user:            tnu,
			id:              legacyTimeoutID,
			expectedErr:     true,
			expectedStatus:  http.StatusInternalServerError,
			persistedStatus: cdbm.SubnetStatusReady,
			clientPool:      scpWithTimeout,
			tClient:         tscWithTimeout,
		},
		{
			name:            "imported Pending subnet uses ordinary delete when Site reports NotFound",
			reqOrgName:      tnOrg1,
			user:            tnu,
			id:              importedPendingID,
			expectedErr:     false,
			expectedStatus:  http.StatusAccepted,
			persistedStatus: cdbm.SubnetStatusDeleting,
			clientPool:      scpWithNICoNotFound,
			tClient:         tscWithNICoNotFound,
		},
		{
			name:            "legacy Ready subnet enters Deleting on acknowledged delete",
			reqOrgName:      tnOrg1,
			user:            tnu,
			id:              subnet.ID,
			expectedErr:     false,
			expectedStatus:  http.StatusAccepted,
			persistedStatus: cdbm.SubnetStatusDeleting,
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.NotEqual(t, tc.name, "")
			// Setup echo server/context
			e := echo.New()
			req := httptest.NewRequest(http.MethodDelete, "/", nil)
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()

			ec := e.NewContext(req, rec)
			names := []string{"orgName", "id"}
			ec.SetParamNames(names...)
			values := []string{tc.reqOrgName, tc.id}
			ec.SetParamValues(values...)
			if tc.user != nil {
				ec.Set("user", tc.user)
			}

			if tc.id == legacyTimeoutID {
				// A legacy timeout terminates its workflow only after releasing its block
				// lock and rolling back the tentative Deleting status and history.
				timeoutHistory, err := cdbm.NewStatusDetailDAO(dbSession).GetRecentByEntityIDs(ctx, nil, []string{legacyTimeoutID}, 2)
				require.NoError(t, err)
				require.Len(t, timeoutHistory, 1)
				tscWithTimeout.On("TerminateWorkflow", mock.Anything, "workflow-with-timeout", "", "timeout occurred executing DeleteSubnetV2 workflow for Subnet").Run(func(mock.Arguments) {
					key := cdb.GetAdvisoryLockIDFromString(fmt.Sprintf("%s-%s", vpc1.TenantID, ipb1.ID))
					var unlocked bool
					err := dbSession.DB.QueryRowContext(ctx, "SELECT pg_try_advisory_xact_lock(?)", key).Scan(&unlocked)
					require.NoError(t, err)
					require.True(t, unlocked)
					previous, err := cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(legacyTimeoutID), nil)
					require.NoError(t, err)
					require.Equal(t, cdbm.SubnetStatusReady, previous.Status)
					history, err := cdbm.NewStatusDetailDAO(dbSession).GetRecentByEntityIDs(ctx, nil, []string{legacyTimeoutID}, 2)
					require.NoError(t, err)
					require.Equal(t, timeoutHistory, history)
				}).Return(nil).Once()
				t.Cleanup(func() { tscWithTimeout.AssertExpectations(t) })
			}

			// For an acknowledged legacy delete, the Site wait has its own
			// deadline; the SQL commit keeps the original caller's budget.
			requestCtx := ctx
			var callerDeadline, commitDeadline time.Time
			if tc.id == subnet.ID && tc.persistedStatus == cdbm.SubnetStatusDeleting {
				type legacyDelete struct{}
				callerDeadline = time.Now().Add(3 * cutil.WorkflowContextTimeout)
				var cancel context.CancelFunc
				requestCtx, cancel = context.WithDeadline(context.WithValue(ctx, legacyDelete{}, true), callerDeadline)
				defer cancel()
				dbSession.DB.AddQueryHook(&vpcCreationQueryHook{after: func(queryCtx context.Context, event *bun.QueryEvent) {
					if queryCtx.Value(legacyDelete{}) == true && event.Operation() == "COMMIT" && event.Err == nil {
						commitDeadline, _ = queryCtx.Deadline()
					}
				}})
			}
			ec.SetRequest(ec.Request().WithContext(requestCtx))

			tClient := tempClient
			if tc.tClient != nil {
				tClient = tc.tClient
			}

			clientPool := scp
			if tc.clientPool != nil {
				clientPool = tc.clientPool
			}

			dsh := DeleteSubnetHandler{
				dbSession: dbSession,
				tc:        tClient,
				scp:       clientPool,
				cfg:       cfg,
			}
			deletesBefore := siteDeletes.Load()
			err := dsh.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusAccepted)
			assert.Equal(t, tc.expectedStatus, rec.Code)
			if tc.id == legacyNoBlockID {
				require.Contains(t, rec.Body.String(), "IPv4 block is missing")
				saved, err := cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(tc.id), nil)
				require.NoError(t, err)
				require.Equal(t, cdbm.SubnetStatusReady, saved.Status)
				require.Equal(t, deletesBefore, siteDeletes.Load(), "no ordinary Site delete should be dispatched")
			}
			if !callerDeadline.IsZero() {
				require.Equal(t, callerDeadline, commitDeadline)
				tsc.AssertCalled(t, "ExecuteWorkflow", mock.MatchedBy(func(siteCtx context.Context) bool {
					deadline, ok := siteCtx.Deadline()
					return ok && deadline.Before(commitDeadline.Add(-cutil.WorkflowContextTimeout))
				}), mock.Anything, "DeleteSubnetV2", mock.MatchedBy(func(req *corev1.NetworkSegmentDeletionRequest) bool {
					return req.GetId().GetValue() == tc.id
				}))
			}
			if tc.persistedStatus != "" {
				// These clients implement only ordinary deletion. Check its exact
				// Site ID as well as the committed (or rolled-back) cloud state.
				saved, err := cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(tc.id), nil)
				require.NoError(t, err)
				expectedSiteID := uuid.MustParse(tc.id)
				if tc.id == importedPendingID {
					expectedSiteID = importedSiteID
					require.Equal(t, &importedSiteID, saved.ControllerNetworkSegmentID)
				}
				clientPool.IDClientMap[site.ID.String()].(*tmocks.Client).AssertCalled(t, "ExecuteWorkflow", mock.Anything, mock.Anything,
					"DeleteSubnetV2", mock.MatchedBy(func(req *corev1.NetworkSegmentDeletionRequest) bool {
						return req.GetId().GetValue() == expectedSiteID.String()
					}))
				require.Nil(t, saved.ClaimedVpcID)
				require.Equal(t, tc.persistedStatus, saved.Status)
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}
	t.Run("an interface arriving during settlement cannot hide a confirmed Site drain", func(t *testing.T) {
		body, err := json.Marshal(model.APISubnetCreateRequest{
			Name: "site-started-drain", VpcID: vpc1.ID.String(), IPv4BlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: prefixLen,
		})
		require.NoError(t, err)
		created := testCreateSubnet(t, dbSession, scp, ipamStorage, tnu, tnOrg1, body)
		id := uuid.MustParse(created.ID)
		subnets := cdbm.NewSubnetDAO(dbSession)
		saved, err := subnets.GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		segment := saved.ToProto()
		segment.Config.VpcId.Value = vpc1.GetSiteID().String()
		reportReadySubnet(t, ctx, dbSession, tsc, site.ID, segment)

		// Core's deletion timestamp makes it report TERMINATING before its
		// controller advances. The cloud interface commits while that reply is
		// in flight. Record the drain while preserving the interface's grant.
		segment.Status = &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_TERMINATING}
		result := &corev1.CancelNetworkSegmentCreationResponse{Result: &corev1.CancelNetworkSegmentCreationResponse_CreatedSegment{CreatedSegment: segment}}
		var attached *cdbm.Interface
		mockSubnetCreationCancellation(t, tsc, id, *vpc1.GetSiteID(), testSubnetCIDREntity(t, saved), result, "").Run(func(mock.Arguments) {
			attached, err = cdbm.NewInterfaceDAO(dbSession).Create(ctx, nil, cdbm.InterfaceCreateInput{
				InstanceID: instance.ID, SubnetID: &id, Status: cdbm.InterfaceStatusPending, CreatedBy: tnu.ID,
			})
			require.NoError(t, err)
		})
		rec := httptest.NewRecorder()
		c := echo.New().NewContext(httptest.NewRequest(http.MethodDelete, "/", nil), rec)
		c.SetParamNames("orgName", "id")
		c.SetParamValues(tnOrg1, created.ID)
		c.Set("user", tnu)
		handler := NewDeleteSubnetHandler(dbSession, tempClient, scp, cfg)
		deletesBefore := siteDeletes.Load()
		require.NoError(t, handler.Handle(c))
		require.Equal(t, http.StatusAccepted, rec.Code, rec.Body.String())
		saved, err = subnets.GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		require.Equal(t, cdbm.SubnetStatusDeleting, saved.Status)
		_, err = cdbm.NewInterfaceDAO(dbSession).GetByID(ctx, nil, attached.ID, nil)
		require.NoError(t, err)
		ns := ipam.GetIpamNamespaceForIPBlock(ctx, ipb1.RoutingType, ip.ID.String(), site.ID.String())
		held, err := ipamStorage.ReadPrefix(ctx, testSubnetCIDREntity(t, saved), ns)
		require.NoError(t, err)
		require.Equal(t, testSubnetCIDREntity(t, saved), held.Cidr)
		require.Equal(t, deletesBefore, siteDeletes.Load(), "no ordinary Site delete should be dispatched")
	})
	t.Run("managed DELETE survives a lost site reply", func(t *testing.T) {
		testManagedSubnetDelete(t, dbSession, vpc1, ipbFG, uuid.MustParse(subnetFG.ID), instance.ID, tnu)
	})
}

// testManagedSubnetDelete follows one claimed segment through a refused delete,
// an overlapping retry whose reply is lost, and a successful final retry.
func testManagedSubnetDelete(t *testing.T, db *cdb.Session, vpc *cdbm.Vpc, block *cdbm.IPBlock, id, instanceID uuid.UUID, user *cdbm.User) {
	t.Helper()
	ctx := context.Background()
	client := &tmocks.Client{}
	pool := sc.NewClientPool(nil)
	pool.IDClientMap[vpc.SiteID.String()] = client
	del := NewDeleteSubnetHandler(db, client, pool, common.GetTestConfig())
	subnets := cdbm.NewSubnetDAO(db)
	subnet, err := subnets.GetByID(ctx, nil, id, nil)
	require.NoError(t, err)
	segment := subnet.ToProto()
	segment.Config.VpcId.Value = vpc.GetSiteID().String()
	segment.Status = &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_PROVISIONING}
	match := &corev1.CancelNetworkSegmentCreationResponse{
		Result: &corev1.CancelNetworkSegmentCreationResponse_CreatedSegment{CreatedSegment: segment},
	}
	requireState := func(t *testing.T, status string, history []string) {
		t.Helper()
		saved, err := subnets.GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		require.Equal(t, status, saved.Status)
		details, err := cdbm.NewStatusDetailDAO(db).GetRecentByEntityIDs(ctx, nil, []string{id.String()}, len(history)+1)
		require.NoError(t, err)
		var statuses []string
		for _, detail := range details {
			statuses = append(statuses, detail.Status)
		}
		require.ElementsMatch(t, history, statuses)
		parent, err := cdbm.NewIPBlockDAO(db).GetByID(ctx, nil, block.ID, nil)
		require.NoError(t, err)
		require.True(t, parent.FullGrant)
	}
	cidr := testSubnetCIDREntity(t, subnet)
	settle := func(answer *corev1.CancelNetworkSegmentCreationResponse) *mock.Call {
		t.Helper()
		return mockSubnetCreationCancellation(t, client, id, *vpc.GetSiteID(), cidr, answer, "")
	}
	var callerDeadline time.Time
	ordinary := func(workflowErr error) *mock.Call {
		t.Helper()
		run := &tmocks.WorkflowRun{}
		client.On("ExecuteWorkflow", mock.Anything, mock.Anything, "DeleteSubnetV2",
			mock.MatchedBy(func(req *corev1.NetworkSegmentDeletionRequest) bool { return req.GetId().GetValue() == id.String() })).
			Run(func(args mock.Arguments) {
				options := args.Get(1).(temporalClient.StartWorkflowOptions)
				require.Equal(t, "subnet-delete-"+id.String(), options.ID)
				require.Equal(t, queue.SiteTaskQueue, options.TaskQueue)
				require.Equal(t, cutil.WorkflowExecutionTimeout, options.WorkflowExecutionTimeout)
				require.Equal(t, enums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING, options.WorkflowIDConflictPolicy)
				if !callerDeadline.IsZero() {
					deadline, ok := args.Get(0).(context.Context).Deadline()
					require.True(t, ok)
					require.Equal(t, callerDeadline.Add(-cutil.WorkflowContextNewAfterTimeout), deadline)
				}
				// The intent survives a crash, and another writer cannot change it
				// while this ordinary Site deletion is outstanding.
				saved, err := subnets.GetByID(ctx, nil, id, nil)
				require.NoError(t, err)
				require.Equal(t, cdbm.SubnetStatusDeleting, saved.Status)
				var lockedID uuid.UUID
				err = db.DB.NewRaw("SELECT id FROM subnet WHERE id = ? FOR NO KEY UPDATE NOWAIT", id).Scan(ctx, &lockedID)
				var pgErr *pgconn.PgError
				require.ErrorAs(t, err, &pgErr)
				require.Equal(t, "55P03", pgErr.Code)
			}).Return(run, nil).Once()
		t.Cleanup(func() { run.AssertExpectations(t) })
		return run.On("Get", mock.Anything, mock.Anything).Return(workflowErr).Once()
	}
	sendDelete := func(handler DeleteSubnetHandler, requestCtx context.Context) (*httptest.ResponseRecorder, error) {
		rec := httptest.NewRecorder()
		c := echo.New().NewContext(httptest.NewRequest(http.MethodDelete, "/", nil).WithContext(requestCtx), rec)
		c.SetParamNames("orgName", "id")
		c.SetParamValues(vpc.Org, id.String())
		c.Set("user", user)
		return rec, handler.Handle(c)
	}
	deleteSubnet := func(t *testing.T, requestCtx context.Context, wantCode int) {
		t.Helper()
		rec, err := sendDelete(del, requestCtx)
		require.NoError(t, err)
		require.Equal(t, wantCode, rec.Code, rec.Body.String())
		if wantCode == http.StatusServiceUnavailable || wantCode == http.StatusGatewayTimeout {
			var apiErr cutil.APIError
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &apiErr))
			require.Equal(t, cutil.GetPtr(true), apiErr.Retryable)
		}
	}

	history := []string{cdbm.SubnetStatusPending, cdbm.SubnetStatusDeleting}

	// A definitive refusal and an exact match establish that this subnet exists.
	// Without lifecycle status on the fresh reply, interfaces must still wait.
	withoutStatus := proto.Clone(match).(*corev1.CancelNetworkSegmentCreationResponse)
	withoutStatus.GetCreatedSegment().Status = nil
	refused := skuProxyActivityError("DeleteSubnetOnSite", swe.WrapErr(status.Error(codes.InvalidArgument, "segment still has an interface")))
	lateRequest, cancelLate := context.WithTimeout(ctx, 4*time.Second)
	defer cancelLate()
	var deleteWait context.Context
	settle(match)
	ordinary(refused).Run(func(args mock.Arguments) {
		deleteWait = args.Get(0).(context.Context)
	})
	settle(withoutStatus).Run(func(args mock.Arguments) {
		// Deliver the fresh Core result after that wait expires. The refresh
		// must still be live and leave the enclosing request time to commit.
		require.NotNil(t, deleteWait)
		select {
		case <-deleteWait.Done():
		case <-lateRequest.Done():
			t.Fatal("ordinary Site deletion wait did not expire before the HTTP request")
		}
		require.ErrorIs(t, deleteWait.Err(), context.DeadlineExceeded)
		require.NoError(t, lateRequest.Err())
		refresh := args.Get(0).(context.Context)
		require.NoError(t, refresh.Err())
		refreshDeadline, ok := refresh.Deadline()
		require.True(t, ok)
		requestDeadline, _ := lateRequest.Deadline()
		require.True(t, refreshDeadline.Before(requestDeadline))
	})
	deleteSubnet(t, lateRequest, http.StatusBadRequest)
	history = append(history, cdbm.SubnetStatusPending)
	requireState(t, cdbm.SubnetStatusPending, history)

	// One PATCH reaches the committed Deleting intent before dispatch. A second
	// waits behind the Site call and can edit once a definite refusal restores Ready.
	ready := proto.Clone(match).(*corev1.CancelNetworkSegmentCreationResponse)
	ready.GetCreatedSegment().Status.TenantState = corev1.TenantState_READY
	editedName := subnet.Name + "-edited"
	editedDescription := "Edited while waiting for Site deletion"
	body, err := json.Marshal(model.APISubnetUpdateRequest{Name: &editedName, Description: &editedDescription})
	require.NoError(t, err)
	// PATCH must see the refusal even when the session defaults to repeatable read.
	patchSession := repeatableReadSession(t)
	sendPatch := func(requestCtx context.Context) (*httptest.ResponseRecorder, error) {
		req := httptest.NewRequest(http.MethodPatch, "/", bytes.NewReader(body)).WithContext(requestCtx)
		req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
		rec := httptest.NewRecorder()
		c := echo.New().NewContext(req, rec)
		c.SetParamNames("orgName", "id")
		c.SetParamValues(vpc.Org, id.String())
		c.Set("user", user)
		patch := NewUpdateSubnetHandler(patchSession, client, common.GetTestConfig())
		return rec, patch.Handle(c)
	}

	type deleteBeforeDispatch struct{}
	patchAttempted := false
	db.DB.AddQueryHook(&vpcCreationQueryHook{after: func(queryCtx context.Context, event *bun.QueryEvent) {
		if queryCtx.Value(deleteBeforeDispatch{}) != true || event.Operation() != "COMMIT" || event.Err != nil || patchAttempted {
			return
		}
		patchAttempted = true
		intent, err := subnets.GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		require.Equal(t, cdbm.SubnetStatusDeleting, intent.Status)
		patchCtx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
		defer cancel()
		response, err := sendPatch(patchCtx)
		require.NoError(t, err)
		require.Equal(t, http.StatusConflict, response.Code, response.Body.String())
		current, err := subnets.GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		require.Equal(t, intent.Updated, current.Updated)
		require.Equal(t, intent.Name, current.Name)
		require.Equal(t, intent.Description, current.Description)
	}})

	var patchDone chan struct{}
	var patchResponse *httptest.ResponseRecorder
	var patchErr error
	callerDeadline = time.Now().Add(25 * time.Second)
	settle(match).Run(func(args mock.Arguments) {
		deadline, ok := args.Get(0).(context.Context).Deadline()
		require.True(t, ok)
		require.Equal(t, callerDeadline.Add(-cutil.WorkflowContextNewAfterTimeout), deadline)
	})
	ordinary(refused).Run(func(mock.Arguments) {
		patchCtx, cancelPatch := context.WithTimeout(t.Context(), 10*time.Second)
		patchDone = make(chan struct{})
		go func() {
			defer close(patchDone)
			patchResponse, patchErr = sendPatch(patchCtx)
		}()
		t.Cleanup(func() {
			cancelPatch()
			<-patchDone
		})
		waitForSubnetWriter(t, db, id, `SELECT%FROM "subnet"%FOR UPDATE%`)
	})
	settle(ready)
	bounded, stop := context.WithDeadline(context.WithValue(ctx, deleteBeforeDispatch{}, true), callerDeadline)
	deleteSubnet(t, bounded, http.StatusBadRequest)
	stop()
	callerDeadline = time.Time{}
	require.True(t, patchAttempted)
	require.NotNil(t, patchDone)
	<-patchDone
	require.NoError(t, patchErr)
	require.Equal(t, http.StatusOK, patchResponse.Code, patchResponse.Body.String())
	history = append(history, cdbm.SubnetStatusDeleting, cdbm.SubnetStatusReady)
	requireState(t, cdbm.SubnetStatusReady, history)
	saved, err := subnets.GetByID(ctx, nil, id, nil)
	require.NoError(t, err)
	require.Equal(t, editedName, saved.Name)
	require.Equal(t, &editedDescription, saved.Description)

	// Settlement found the live subnet. Delay the row-lock query until the
	// Site deadline passes, while the HTTP request still has time to respond.
	type delayedAdmission struct{}
	queuedRequest, cancelQueued := context.WithTimeout(context.WithValue(ctx, delayedAdmission{}, true), 4*time.Second)
	defer cancelQueued()
	var siteDeadline time.Time
	settle(ready).Run(func(args mock.Arguments) {
		var ok bool
		siteDeadline, ok = args.Get(0).(context.Context).Deadline()
		require.True(t, ok)
		requestDeadline, _ := queuedRequest.Deadline()
		require.True(t, siteDeadline.Before(requestDeadline))
	})
	waited := false
	db.DB.AddQueryHook(&vpcCreationQueryHook{before: func(queryCtx context.Context, event *bun.QueryEvent) {
		if queryCtx.Value(delayedAdmission{}) == true && strings.HasSuffix(event.Query, "FOR UPDATE") {
			waited = true
			time.Sleep(time.Until(siteDeadline))
		}
	}})
	beforeDelete := len(client.Calls)
	timedOut, err := sendDelete(del, queuedRequest)
	require.NoError(t, err)
	require.True(t, waited)
	require.NoError(t, queuedRequest.Err())
	require.Equal(t, http.StatusGatewayTimeout, timedOut.Code, timedOut.Body.String())
	var admissionError cutil.APIError
	require.NoError(t, json.Unmarshal(timedOut.Body.Bytes(), &admissionError))
	require.Equal(t, cutil.GetPtr(true), admissionError.Retryable)
	require.Len(t, client.Calls, beforeDelete+1, "only creation settlement may reach Site")
	requireState(t, cdbm.SubnetStatusReady, history)

	if !t.Run("queued deletion sees an interface committed after its snapshot", func(t *testing.T) {
		// Hold the Ready claim with the same key-share lock used by admission.
		// DELETE must see the resulting interface after its FOR UPDATE unblocks,
		// even when PostgreSQL defaults to a repeatable-read snapshot.
		writer, err := cdb.BeginTx(ctx, db, nil)
		require.NoError(t, err)
		t.Cleanup(func() { _ = writer.Rollback() })
		attached, err := cdbm.NewInterfaceDAO(db).Create(ctx, writer, cdbm.InterfaceCreateInput{
			InstanceID: instanceID, SubnetID: &id, Status: cdbm.InterfaceStatusPending, CreatedBy: user.ID,
		})
		require.NoError(t, err)
		workerClient := &tmocks.Client{}
		workerPool := sc.NewClientPool(nil)
		workerPool.IDClientMap[vpc.SiteID.String()] = workerClient
		worker := NewDeleteSubnetHandler(repeatableReadSession(t), workerClient, workerPool, common.GetTestConfig())
		mockSubnetCreationCancellation(t, workerClient, id, *vpc.GetSiteID(), cidr, ready, "")
		// Let an unexpected dispatch return so its assertion runs on the subtest goroutine.
		workerClient.On("ExecuteWorkflow", mock.Anything, mock.Anything, "DeleteSubnetV2", mock.Anything).
			Return(nil, errors.New("unexpected Site deletion")).Maybe()
		requestCtx, cancelRequest := context.WithTimeout(t.Context(), 20*time.Second)
		done := make(chan struct{})
		var response *httptest.ResponseRecorder
		var requestErr error
		go func() {
			defer close(done)
			response, requestErr = sendDelete(worker, requestCtx)
		}()
		t.Cleanup(func() {
			cancelRequest()
			<-done
		})
		waitForSubnetWriter(t, db, id, `SELECT%FROM "subnet"%FOR UPDATE%`)
		require.NoError(t, writer.Commit())
		<-done
		t.Cleanup(func() { assert.NoError(t, cdbm.NewInterfaceDAO(db).Delete(ctx, nil, attached.ID)) })
		workerClient.AssertNotCalled(t, "ExecuteWorkflow", mock.Anything, mock.Anything, "DeleteSubnetV2", mock.Anything)
		require.NoError(t, requestErr)
		require.Equal(t, http.StatusBadRequest, response.Code, response.Body.String())
		requireState(t, cdbm.SubnetStatusReady, history)
	}) {
		return
	}

	// A retry starts while the original DELETE is between transactions. Its
	// Site reply is lost, so the original caller must yield without dispatch.
	type olderDelete struct{}
	var otherRan, boundedInterfaceCheck bool
	history = append(history, cdbm.SubnetStatusDeleting)
	settle(match)
	settle(ready)
	client.On("ExecuteWorkflow", mock.Anything, mock.Anything, "DeleteSubnetV2", mock.Anything).
		Return(nil, serviceerror.NewUnavailable("start result unknown")).Once()
	db.DB.AddQueryHook(&vpcCreationQueryHook{after: func(queryCtx context.Context, event *bun.QueryEvent) {
		if queryCtx.Value(olderDelete{}) != true || otherRan {
			return
		}
		if strings.Contains(event.Query, `"interface"`) {
			// The caller supplied no deadline. Admission must already have the server budget.
			_, boundedInterfaceCheck = queryCtx.Deadline()
		}
		if event.Operation() != "COMMIT" || event.Err != nil {
			return
		}
		otherRan = true
		deleteSubnet(t, ctx, http.StatusServiceUnavailable)
	}})
	deleteSubnet(t, context.WithValue(ctx, olderDelete{}, true), http.StatusConflict)
	require.True(t, otherRan)
	require.True(t, boundedInterfaceCheck)
	requireState(t, cdbm.SubnetStatusDeleting, history)

	// Temporal can time out starting the workflow while the HTTP caller still has time.
	settle(ready)
	client.On("ExecuteWorkflow", mock.Anything, mock.Anything, "DeleteSubnetV2", mock.Anything).
		Return(nil, serviceerror.NewDeadlineExceeded("start timed out")).Once()
	deleteSubnet(t, ctx, http.StatusGatewayTimeout)
	requireState(t, cdbm.SubnetStatusDeleting, history)

	// Cancel another caller after its commit and before Site dispatch. The next
	// handler must still recognize the earlier request after a restart.
	settle(ready)
	cancelledCtx := cancelSubnetRequestAfterCommit(t, db, func() {
		requireState(t, cdbm.SubnetStatusDeleting, history)
	})
	beforeCancel := len(client.Calls)
	deleteSubnet(t, cancelledCtx, http.StatusGatewayTimeout)
	require.Len(t, client.Calls, beforeCancel+1, "only creation settlement may reach Site")
	del = NewDeleteSubnetHandler(db, client, pool, common.GetTestConfig())

	t.Run("interface check times out after committing Deleting", func(t *testing.T) {
		type lockedCheck struct{}
		requestCtx, stop := context.WithTimeout(context.WithValue(ctx, lockedCheck{}, true), 3*time.Second)
		defer stop()
		var blocker *cdb.Tx
		var queryTimedOut bool
		db.DB.AddQueryHook(&vpcCreationQueryHook{after: func(queryCtx context.Context, q *bun.QueryEvent) {
			if queryCtx.Value(lockedCheck{}) != true {
				return
			}
			// Hold the interface table only after admission commits. The next
			// transaction must check it again before dispatching to Site.
			if blocker == nil && q.Operation() == "COMMIT" && q.Err == nil {
				var err error
				blocker, err = cdb.BeginTx(ctx, db, nil)
				require.NoError(t, err)
				t.Cleanup(func() { _ = blocker.Rollback() })
				_, err = blocker.GetBunTx().ExecContext(ctx, `LOCK TABLE "interface" IN ACCESS EXCLUSIVE MODE`)
				require.NoError(t, err)
			}
			if strings.Contains(q.Query, `"interface"`) && q.Err != nil && errors.Is(queryCtx.Err(), context.DeadlineExceeded) {
				queryTimedOut = true
			}
		}})
		callsBefore := len(client.Calls)
		settle(ready)
		deleteSubnet(t, requestCtx, http.StatusGatewayTimeout)
		require.True(t, queryTimedOut, "the deadline interrupted the interface check")
		require.Len(t, client.Calls, callsBefore+1, "only initial settlement reached Site")
		requireState(t, cdbm.SubnetStatusDeleting, history)
	})

	// Site refuses the retry, but the earlier request could still delete the
	// segment after Core returns Ready. Interface creation must stay blocked.
	settle(ready)
	ordinary(refused)
	settle(ready)
	rejected, err := sendDelete(del, ctx)
	require.NoError(t, err)
	require.Equal(t, http.StatusBadRequest, rejected.Code, rejected.Body.String())
	require.Contains(t, rejected.Body.String(), "segment still has an interface")
	require.Contains(t, rejected.Body.String(), "earlier deletion is unconfirmed")
	requireState(t, cdbm.SubnetStatusDeleting, history)
	_, err = cdbm.NewInterfaceDAO(db).Create(ctx, nil, cdbm.InterfaceCreateInput{
		InstanceID: instanceID, SubnetID: &id, Status: cdbm.InterfaceStatusPending, CreatedBy: user.ID,
	})
	var notReady *cdbm.SubnetNotReadyError
	require.ErrorAs(t, err, &notReady)
	require.Equal(t, id, notReady.SubnetID)

	// Temporal can reject a workflow start permanently. Keep the claim, but
	// leave automatic retry unclassified until the operator fixes the cause.
	settle(ready)
	client.On("ExecuteWorkflow", mock.Anything, mock.Anything, "DeleteSubnetV2", mock.Anything).
		Return(nil, serviceerror.NewInvalidArgument("invalid workflow configuration")).Once()
	permanent, err := sendDelete(del, ctx)
	require.NoError(t, err)
	require.Equal(t, http.StatusServiceUnavailable, permanent.Code, permanent.Body.String())
	var permanentErr cutil.APIError
	require.NoError(t, json.Unmarshal(permanent.Body.Bytes(), &permanentErr))
	require.Nil(t, permanentErr.Retryable)
	requireState(t, cdbm.SubnetStatusDeleting, history)

	// A refusal alone is insufficient if the follow-up lookup fails. An
	// actual timeout also stays unresolved even when it wraps an old NotFound.
	settle(ready)
	ordinary(refused)
	mockSubnetCreationCancellation(t, client, id, *vpc.GetSiteID(), cidr, nil, swe.ErrTypeNICoUnavailable)
	deleteSubnet(t, ctx, http.StatusServiceUnavailable)
	requireState(t, cdbm.SubnetStatusDeleting, history)
	missing := skuProxyActivityError("DeleteSubnetOnSite", swe.WrapErr(status.Error(codes.NotFound, "segment absent")))
	settle(ready)
	ordinary(tp.NewTimeoutError(enums.TIMEOUT_TYPE_UNSPECIFIED, missing))
	deleteSubnet(t, ctx, http.StatusGatewayTimeout)
	requireState(t, cdbm.SubnetStatusDeleting, history)

	// A fresh typed NotFound is safe after fencing the UUID. An observed Core
	// tombstone also accepts deletion without dispatching a duplicate call.
	settle(ready)
	ordinary(missing)
	deleteSubnet(t, ctx, http.StatusAccepted)
	// A late accepted deletion can commit between the first settlement and
	// the refused retry. The second Core observation must keep the drain.
	segment.Status.TenantState = corev1.TenantState_TERMINATING
	settle(ready)
	ordinary(refused)
	settle(match)
	deleteSubnet(t, ctx, http.StatusAccepted)
	settle(match)
	deleteSubnet(t, ctx, http.StatusAccepted)
	requireState(t, cdbm.SubnetStatusDeleting, history)
	settle(&corev1.CancelNetworkSegmentCreationResponse{Result: &corev1.CancelNetworkSegmentCreationResponse_Cancelled{Cancelled: &emptypb.Empty{}}})
	deleteSubnet(t, ctx, http.StatusAccepted)
	requireState(t, cdbm.SubnetStatusDeleting, history)
	finishSubnetInventory(t, db, client, vpc.SiteID, id)
	_, err = subnets.GetByID(ctx, nil, id, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	freed, err := cdbm.NewIPBlockDAO(db).GetByID(ctx, nil, block.ID, nil)
	require.NoError(t, err)
	require.False(t, freed.FullGrant)
	client.AssertExpectations(t)
}
