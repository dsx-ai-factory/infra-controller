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
	"net/netip"
	"net/url"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cipam "github.com/NVIDIA/infra-controller/rest-api/ipam"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	inventory "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/vpcprefix"
	"github.com/google/uuid"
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

	"go4.org/netipx"
)

type testVpcPrefixLockAttemptHook struct {
	once      sync.Once
	attempted chan<- struct{}
	release   <-chan struct{}
}

func (h *testVpcPrefixLockAttemptHook) BeforeQuery(ctx context.Context, _ *bun.QueryEvent) context.Context {
	return ctx
}

func (h *testVpcPrefixLockAttemptHook) AfterQuery(_ context.Context, event *bun.QueryEvent) {
	if event.Err != nil || !strings.Contains(event.Query, "pg_try_advisory_xact_lock") {
		return
	}
	h.once.Do(func() {
		close(h.attempted)
		<-h.release
	})
}

type testVpcPrefixConcurrentUpdateLockHook struct {
	mu              sync.Mutex
	attempts        int
	firstAttempted  chan<- struct{}
	secondAttempted chan<- struct{}
	releaseFirst    <-chan struct{}
}

func (h *testVpcPrefixConcurrentUpdateLockHook) BeforeQuery(ctx context.Context, _ *bun.QueryEvent) context.Context {
	return ctx
}

func (h *testVpcPrefixConcurrentUpdateLockHook) AfterQuery(_ context.Context, event *bun.QueryEvent) {
	if event.Err != nil || !strings.Contains(event.Query, "pg_try_advisory_xact_lock") {
		return
	}

	h.mu.Lock()
	h.attempts++
	attempt := h.attempts
	switch attempt {
	case 1:
		close(h.firstAttempted)
	case 2:
		close(h.secondAttempted)
	}
	h.mu.Unlock()

	if attempt == 1 {
		<-h.releaseFirst
	}
}

func testVPCPrefixCIDREntity(t *testing.T, vp *cdbm.VpcPrefix) string {
	t.Helper()
	require.NotNil(t, vp)
	p := strings.TrimSpace(vp.Prefix)
	require.NotEmpty(t, p)
	if strings.Contains(p, "/") {
		return p
	}
	return fmt.Sprintf("%s/%d", p, vp.PrefixLength)
}

// testIPv4NthUsableInCIDR returns the nth usable IPv4 address (1-based) inside an IPv4 cidr (/32,/31,/30,… semantics).
func testIPv4NthUsableInCIDR(t *testing.T, cidr string, nth int) string {
	t.Helper()
	pp, err := netip.ParsePrefix(cidr)
	require.NoError(t, err)
	require.True(t, pp.Addr().Is4())
	require.Positive(t, nth)
	bl := int(pp.Bits())

	var usable []netip.Addr
	switch bl {
	case 31:
		r := netipx.RangeOfPrefix(pp.Masked())
		a0 := r.From()
		a1 := r.From().Next()
		usable = append(usable, a0)
		if pp.Contains(a1) {
			usable = append(usable, a1)
		}
	case 32:
		usable = append(usable, pp.Addr())
	default:
		r := netipx.RangeOfPrefix(pp.Masked())
		first := r.From().Next()
		last := r.To().Prev()
		require.True(t, first.IsValid() && last.IsValid())
		for a := first; a.Compare(last) <= 0; a = a.Next() {
			usable = append(usable, a)
		}
	}

	require.GreaterOrEqual(t, len(usable), nth, "prefix %s has fewer than %d usable addresses", cidr, nth)
	return usable[nth-1].String()
}

func testVpcPrefixBuildDomain(t *testing.T, dbSession *cdb.Session, hostname, org string, userID *uuid.UUID) *cdbm.Domain {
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

func testVpcPrefixBuildInterface(t *testing.T, dbSession *cdb.Session, instanceID, subnetID, vpcPrefixID, userID *uuid.UUID) *cdbm.Interface {
	is := &cdbm.Interface{
		ID:          uuid.New(),
		InstanceID:  *instanceID,
		SubnetID:    subnetID,
		VpcPrefixID: vpcPrefixID,
		Status:      cdbm.InterfaceStatusPending,
		CreatedBy:   *userID,
	}
	_, err := dbSession.DB.NewInsert().Model(is).Exec(context.Background())
	assert.Nil(t, err)
	return is
}

func testVpcPrefixBuildVpc(t *testing.T, dbSession *cdb.Session, ip *cdbm.InfrastructureProvider, tenant *cdbm.Tenant, site *cdbm.Site, org, name string, networkVtType *string, status string, controllerVpcID *uuid.UUID) *cdbm.Vpc {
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

func TestVpcPrefixHandler_Create(t *testing.T) {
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

	vpc1 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc2 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant1, site2, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc3 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant1, site2, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc4 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant1, site2, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusPending, nil)
	vpc5 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant1, site3, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc6 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant2, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc7 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant2, site4, tnOrg2, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc8 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant2, site4, tnOrg2, "testVPC8", cutil.GetPtr(cdbm.VpcEthernetVirtualizer), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpcSLAAC := testVpcPrefixBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPCSLAAC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpcMixedAllocation := testVpcPrefixBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPCMixedAllocation", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpcDAO := cdbm.NewVpcDAO(dbSession)
	_, err := vpcDAO.Update(ctx, nil, cdbm.VpcUpdateInput{VpcID: vpcSLAAC.ID, SlaacEnabled: cutil.GetPtr(true)})
	require.NoError(t, err)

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
		"CreateVpcPrefix", mock.Anything).Return(wrun, nil)

	// Mock timeout error
	tsc1 := &tmocks.Client{}
	scp.IDClientMap[site4.ID.String()] = tsc1

	const missingParentPrefix = "10.98.2.0/24"
	var missingParentRequest *corev1.VpcPrefixCreationRequest
	missingParentRun := &tmocks.WorkflowRun{}
	missingParentRun.On("GetID").Return("missing-parent")
	missingParentRun.On("Get", mock.Anything, mock.Anything).Return(swe.WrapErr(status.Error(codes.NotFound, "site prefix not found")))
	tsc1.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"), "CreateVpcPrefix",
		mock.MatchedBy(func(req *corev1.VpcPrefixCreationRequest) bool {
			return req.GetConfig().GetPrefix() == missingParentPrefix
		}),
	).Run(func(args mock.Arguments) {
		missingParentRequest = args.Get(3).(*corev1.VpcPrefixCreationRequest)
	}).Return(missingParentRun, nil).Once()

	wruntimeout := &tmocks.WorkflowRun{}
	wruntimeout.On("GetID").Return("test-workflow-timeout-id")

	wruntimeout.Mock.On("Get", mock.Anything, mock.Anything).Return(tp.NewTimeoutError(enums.TIMEOUT_TYPE_UNSPECIFIED, nil, nil))

	tsc1.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		"CreateVpcPrefix", mock.Anything).Return(wruntimeout, nil)

	tsc1.Mock.On("TerminateWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything).Return(nil)

	ipb1 := testIPBlockBuildIPBlock(t, dbSession, "testipb", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref1, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb1.Prefix, ipb1.PrefixLength, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref1)

	ipbV6 := testIPBlockBuildIPBlock(t, dbSession, "testipbv6", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "2001:db8:100::", 48, cdbm.IPBlockProtocolVersionV6, false, cdbm.IPBlockStatusReady, ipu)
	parentPrefV6, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbV6.Prefix, ipbV6.PrefixLength, ipbV6.RoutingType, ipbV6.InfrastructureProviderID.String(), ipbV6.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPrefV6)

	ipbPending := testIPBlockBuildIPBlock(t, dbSession, "testipbpending", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.172.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusPending, ipu)
	ipbInvalidProtocol := testIPBlockBuildIPBlock(t, dbSession, "testipbinvalidprotocol", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.173.0.0", 16, "invalid", false, cdbm.IPBlockStatusReady, ipu)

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

	okBodyTimeout, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "oktimeout", VpcID: vpc7.ID.String(), IPBlockID: cutil.GetPtr(ipb4.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)

	ipb4FullGrant := testIPBlockBuildIPBlock(t, dbSession, "testipb-full-grant-timeout", site4, ip2, &tenant2.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "168.176.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref4FullGrant, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb4FullGrant.Prefix, ipb4FullGrant.PrefixLength, ipb4FullGrant.RoutingType, ipb4FullGrant.InfrastructureProviderID.String(), ipb4FullGrant.SiteID.String())
	require.NoError(t, err)
	require.NotNil(t, parentPref4FullGrant)
	fullGrantTimeoutBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "full-grant-timeout", VpcID: vpc7.ID.String(), IPBlockID: cutil.GetPtr(ipb4FullGrant.ID.String()), Prefix: cutil.GetPtr("168.176.0.0/16")})
	require.NoError(t, err)

	ipbFG := testIPBlockBuildIPBlock(t, dbSession, "testipbfg", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.170.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPrefFG, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbFG.Prefix, ipbFG.PrefixLength, ipbFG.RoutingType, ipbFG.InfrastructureProviderID.String(), ipbFG.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPrefFG)
	// This record belongs to the same tenant as the valid block. SitePrefixID is
	// what makes it a SitePrefix rather than an Allocation IPBlock.
	tenantSitePrefix := testIPBlockBuildTenantSitePrefix(t, dbSession, "private-site-prefix", site, ip, tenant1, "192.171.0.0", 16, cdbm.IPBlockStatusReady, ipu)

	ipbExplicit := testIPBlockBuildIPBlock(t, dbSession, "explicit-allocation", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPrefExplicit, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbExplicit.Prefix, ipbExplicit.PrefixLength, ipbExplicit.RoutingType, ipbExplicit.InfrastructureProviderID.String(), ipbExplicit.SiteID.String())
	require.NoError(t, err)
	require.NotNil(t, parentPrefExplicit)

	ipbExplicitFG := testIPBlockBuildIPBlock(t, dbSession, "explicit-full-grant", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "10.30.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPrefExplicitFG, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbExplicitFG.Prefix, ipbExplicitFG.PrefixLength, ipbExplicitFG.RoutingType, ipbExplicitFG.InfrastructureProviderID.String(), ipbExplicitFG.SiteID.String())
	require.NoError(t, err)
	require.NotNil(t, parentPrefExplicitFG)

	ipbOccupied := testIPBlockBuildIPBlock(t, dbSession, "occupied-full-grant", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "10.31.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPrefOccupied, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbOccupied.Prefix, ipbOccupied.PrefixLength, ipbOccupied.RoutingType, ipbOccupied.InfrastructureProviderID.String(), ipbOccupied.SiteID.String())
	require.NoError(t, err)
	require.NotNil(t, parentPrefOccupied)

	vpcPrefixLabels := map[string]string{"owner": "networking"}
	okBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{
		Name:         "ok1",
		Labels:       vpcPrefixLabels,
		VpcID:        vpc1.ID.String(),
		IPBlockID:    cutil.GetPtr(ipb1.ID.String()),
		PrefixLength: cutil.GetPtr(24),
	})
	assert.Nil(t, err)

	okBodyFG, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "okFG", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbFG.ID.String()), PrefixLength: cutil.GetPtr(16)})
	assert.Nil(t, err)

	okBodySlash31, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok31", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(31)})
	assert.Nil(t, err)

	errBodySlash32, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "err32", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(32)})
	assert.Nil(t, err)

	okBodyIPv6, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok-v6", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbV6.ID.String()), PrefixLength: cutil.GetPtr(64)})
	assert.Nil(t, err)

	errBodySLAAC64, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "err-slaac-64", VpcID: vpcSLAAC.ID.String(), IPBlockID: cutil.GetPtr(ipbV6.ID.String()), PrefixLength: cutil.GetPtr(64)})
	assert.Nil(t, err)

	errBodyPendingIPBlock, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "err-pending-ip-block", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbPending.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)
	errBodyInvalidIPBlockProtocol, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "err-invalid-ip-block-protocol", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbInvalidProtocol.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)

	okBodyNameClash, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok1", VpcID: vpc2.ID.String(), IPBlockID: cutil.GetPtr(ipb3.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)
	errBodyNameClash, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok1", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)

	errBodyDoesntValidate, err := json.Marshal(struct{ Name string }{Name: "test"})
	assert.Nil(t, err)
	errBodyBadVpcID, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok1", VpcID: uuid.New().String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)
	errBodyBadVpcTenantMismatch, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok1", VpcID: vpc6.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)
	errBodyBadVpcNotFNN, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok1", VpcID: vpc8.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)
	errBodyBadIPBlockID, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok1", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(uuid.New().String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)
	errBodyTenantSitePrefixID, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "private-prefix", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(tenantSitePrefix.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)
	errBodyNoIPBlock, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok1", VpcID: vpc1.ID.String(), PrefixLength: cutil.GetPtr(25)})
	assert.Nil(t, err)

	errBodyBadIPBlockIDTenantMismatch, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok1", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipb2.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)

	errBodyBadIPBlockIDSiteMismatch, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok1", VpcID: vpc3.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)

	errBodyIpamFail, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok1", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(15)})
	assert.Nil(t, err)

	errVpcNotReady, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok4", VpcID: vpc4.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)

	errSiteNotReady, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "ok5", VpcID: vpc5.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(24)})
	assert.Nil(t, err)

	explicitBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "explicit-cidr", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbExplicit.ID.String()), Prefix: cutil.GetPtr("10.20.10.0/24")})
	require.NoError(t, err)
	automaticAfterExplicitBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "automatic-after-explicit", VpcID: vpcMixedAllocation.ID.String(), IPBlockID: cutil.GetPtr(ipbExplicit.ID.String()), PrefixLength: cutil.GetPtr(24)})
	require.NoError(t, err)
	explicitDuplicateBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "explicit-duplicate", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbExplicit.ID.String()), Prefix: cutil.GetPtr("10.20.10.0/24")})
	require.NoError(t, err)
	explicitFullGrantBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "explicit-full-grant", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbExplicitFG.ID.String()), Prefix: cutil.GetPtr("10.30.0.0/16")})
	require.NoError(t, err)
	automaticOccupiedBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "automatic-occupied", VpcID: vpcMixedAllocation.ID.String(), IPBlockID: cutil.GetPtr(ipbOccupied.ID.String()), PrefixLength: cutil.GetPtr(24)})
	require.NoError(t, err)
	explicitAutomaticOverlapBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "explicit-automatic-overlap", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbOccupied.ID.String()), Prefix: cutil.GetPtr("10.31.0.0/24")})
	require.NoError(t, err)
	explicitOccupiedFullGrantBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "explicit-occupied-full-grant", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbOccupied.ID.String()), Prefix: cutil.GetPtr("10.31.0.0/16")})
	require.NoError(t, err)
	explicitOutsideBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "explicit-outside", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbExplicit.ID.String()), Prefix: cutil.GetPtr("10.99.0.0/24")})
	require.NoError(t, err)
	explicitFamilyMismatchBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "explicit-family-mismatch", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbV6.ID.String()), Prefix: cutil.GetPtr("10.40.0.0/24")})
	require.NoError(t, err)

	const nullLabelsPrefix = "192.168.250.0/30"
	nullLabelsBody := fmt.Appendf(nil, `{"name":"null-labels","vpcId":%q,"ipBlockId":%q,"prefix":%q,"labels":null}`,
		vpc1.ID.String(), ipb1.ID.String(), nullLabelsPrefix)

	tenantRoot := testIPBlockBuildTenantSitePrefix(t, dbSession, "tenant-root", site, ip, tenant1, "10.96.0.0", 16, cdbm.IPBlockStatusReady, tnu)
	pendingRoot := testIPBlockBuildTenantSitePrefix(t, dbSession, "pending-tenant-root", site, ip, tenant1, "10.95.0.0", 16, cdbm.IPBlockStatusPending, tnu)
	operatorRoot := testIPBlockBuildIPBlock(t, dbSession, "operator-root", site, ip, nil, cdbm.IPBlockRoutingTypeDatacenterOnly, "10.94.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	_, err = cdbm.NewIPBlockDAO(dbSession).LinkSitePrefix(ctx, nil, operatorRoot.ID, uuid.New())
	require.NoError(t, err)
	smallRoot := testIPBlockBuildTenantSitePrefix(t, dbSession, "small-tenant-root", site, ip, tenant1, "10.97.0.0", 31, cdbm.IPBlockStatusReady, tnu)
	disabledRoot := testIPBlockBuildTenantSitePrefix(t, dbSession, "disabled-tenant-root", site2, ip2, tenant1, "10.96.0.0", 16, cdbm.IPBlockStatusPending, tnu)
	unlinked, err := cdbm.NewIPBlockDAO(dbSession).Create(ctx, nil, cdbm.IPBlockCreateInput{
		Name: "unlinked", SiteID: site.ID, InfrastructureProviderID: ip.ID, TenantID: &tenant1.ID, Managed: cutil.GetPtr(false),
		RoutingType: tenantRoot.RoutingType, ProtocolVersion: tenantRoot.ProtocolVersion, Prefix: "10.99.0.0", PrefixLength: 16,
		Status: cdbm.IPBlockStatusReady, CreatedBy: &tnu.ID,
	})
	require.NoError(t, err)
	uncertainRoot := testIPBlockBuildTenantSitePrefix(t, dbSession, "unknown-create", site4, ip2, tenant2, "10.98.0.0", 16, cdbm.IPBlockStatusReady, tnu)
	testIPBlockBuildAllocation(t, dbSession, site4, tenant2, "site-access", ipu)
	_, err = cdbm.NewSiteDAO(dbSession).Update(ctx, nil, cdbm.SiteUpdateInput{SiteID: site4.ID, Config: &cdbm.SiteConfigUpdateInput{TenantSitePrefix: cutil.GetPtr(true)}})
	require.NoError(t, err)
	testIPBlockBuildAllocation(t, dbSession, site, tenant1, "site-access", ipu)
	testIPBlockBuildAllocation(t, dbSession, site2, tenant1, "site-access", ipu)
	_, err = cdbm.NewSiteDAO(dbSession).Update(ctx, nil, cdbm.SiteUpdateInput{SiteID: site.ID, Config: &cdbm.SiteConfigUpdateInput{TenantSitePrefix: cutil.GetPtr(true)}})
	require.NoError(t, err)
	tenantRequest := func(name string, vpc *cdbm.Vpc, root *cdbm.IPBlock, prefix string) []byte {
		body, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: name, VpcID: vpc.ID.String(), IPBlockID: cutil.GetPtr(root.ID.String()), Prefix: &prefix})
		require.NoError(t, err)
		return body
	}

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
		expectedPrefix     string
		expectedLabels     map[string]string
		unexpectedPrefix   string
		reuseVpc           *cdbm.Vpc
		failParentLookup   bool
		check              func(*testing.T)
		holdRootLock       bool
		recoverTimeout     bool
		site4Calls         []string
		expectedTenantRoot *cdbm.IPBlock
		expectedFullGrant  *cdbm.IPBlock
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
			name:           "error when vpc in request is not fnn",
			reqOrgName:     tnOrg2,
			reqBody:        errBodyBadVpcNotFNN,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when ipblock is not present in request",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyNoIPBlock,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when ipblock in request doesnt exist",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyBadIPBlockID,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "concurrent tenant root creates return a retryable conflict",
			reqOrgName:     tnOrg1,
			reqBody:        tenantRequest("locked-root", vpc1, tenantRoot, "10.96.5.0/24"),
			user:           tnu,
			holdRootLock:   true,
			expectedErr:    true,
			expectedStatus: http.StatusConflict,
		},
		{
			name:           "tenant root requires an explicit CIDR",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyTenantSitePrefixID,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedErrMsg: "Tenant-created IP Blocks require an explicit RFC1918 IPv4 prefix",
		},
		{
			name:           "error when IP Block is not Ready",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyPendingIPBlock,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedErrMsg: "Could not find a Ready tenant IP Block specified by ipBlockId",
		},
		{
			name:           "error when IP Block protocol version is unsupported",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyInvalidIPBlockProtocol,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
			expectedErrMsg: "Could not determine VPC Prefix length limit",
		},
		{
			name:           "error when ipblock in request is not derived for tenant",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyBadIPBlockIDTenantMismatch,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when site is mismatched between ipblock and site",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyBadIPBlockIDSiteMismatch,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when ipam creation for vpcprefix fails",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyIpamFail,
			user:           tnu,
			expectedErr:    true,
			expectedErrMsg: "Could not create IPAM entry for VPC prefix. Details: child prefix length must be at least the source prefix length: got 15, minimum 16",
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "success case",
			reqOrgName:     tnOrg1,
			reqBody:        okBody,
			user:           tnu,
			expectedErr:    false,
			expectedStatus: http.StatusCreated,
			expectedPrefix: "192.168.0.0/24",
			expectedLabels: vpcPrefixLabels,
		},
		{
			name:               "success case with Full Grant",
			reqOrgName:         tnOrg1,
			reqBody:            okBodyFG,
			user:               tnu,
			expectedErr:        false,
			expectedStatus:     http.StatusCreated,
			expectedPrefix:     "192.170.0.0/16",
			verifyChildSpanner: true,
		},
		{
			name:           "success case with /31",
			reqOrgName:     tnOrg1,
			reqBody:        okBodySlash31,
			user:           tnu,
			expectedErr:    false,
			expectedStatus: http.StatusCreated,
			expectedPrefix: "192.168.1.0/31",
		},
		{
			name:           "success case with IPv6 prefix",
			reqOrgName:     tnOrg1,
			reqBody:        okBodyIPv6,
			user:           tnu,
			expectedErr:    false,
			expectedStatus: http.StatusCreated,
			expectedPrefix: "2001:db8:100::/64",
		},
		{
			name:           "tenant exact create recovered after timeout",
			reqOrgName:     tnOrg2,
			user:           tnu,
			reqBody:        tenantRequest("uncertain", vpc7, uncertainRoot, "10.98.1.0/24"),
			expectedStatus: http.StatusInternalServerError,
			expectedErr:    true,
			recoverTimeout: true,
			site4Calls:     []string{"ExecuteWorkflow", "TerminateWorkflow"},
		},
		{
			name:           "Site cannot find the selected tenant parent",
			reqOrgName:     tnOrg2,
			user:           tnu,
			reqBody:        tenantRequest("missing-parent", vpc7, uncertainRoot, missingParentPrefix),
			site4Calls:     []string{"ExecuteWorkflow"},
			expectedStatus: http.StatusNotFound,
			expectedErr:    true,
			expectedErrMsg: "site prefix not found",
			check: func(t *testing.T) {
				require.NotNil(t, missingParentRequest)
				missingParentRun.AssertExpectations(t)
				require.Equal(t, uncertainRoot.SitePrefixID.String(), missingParentRequest.GetSitePrefixId().GetValue())
				_, err := cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(missingParentRequest.GetId().GetValue()), nil)
				require.ErrorIs(t, err, cdb.ErrDoesNotExist)
			},
		},
		{
			name:           "tenant exact child from another owner's root",
			reqOrgName:     tnOrg2,
			user:           tnu,
			reqBody:        tenantRequest("wrong-owner", vpc6, tenantRoot, "10.96.2.0/24"),
			expectedStatus: http.StatusBadRequest,
			expectedErr:    true,
		},
		{
			name: "exact child requires a Ready tenant root", reqOrgName: tnOrg1, user: tnu,
			reqBody:     tenantRequest("pending-root", vpc1, pendingRoot, "10.95.2.0/24"),
			expectedErr: true, expectedStatus: http.StatusBadRequest, expectedErrMsg: "Tenant IP Block must be Ready",
		},
		{
			name: "linked operator root is not a tenant allocation", reqOrgName: tnOrg1, user: tnu,
			reqBody:     tenantRequest("operator-root", vpc1, operatorRoot, "10.94.2.0/24"),
			expectedErr: true, expectedStatus: http.StatusBadRequest, expectedErrMsg: readyVpcPrefixIPBlockNotFound,
		},
		{
			name:           "tenant exact child from another Site",
			reqOrgName:     tnOrg1,
			user:           tnu,
			reqBody:        tenantRequest("wrong-site", vpc1, disabledRoot, "10.96.2.0/24"),
			expectedStatus: http.StatusBadRequest,
			expectedErr:    true,
		},
		{
			name:           "tenant exact child requires a linked root",
			reqOrgName:     tnOrg1,
			user:           tnu,
			reqBody:        tenantRequest("unlinked", vpc1, unlinked, "10.99.1.0/24"),
			expectedStatus: http.StatusBadRequest,
			expectedErr:    true,
		},
		{
			name:             "tenant IP Block lookup failure returns a server error",
			reqOrgName:       tnOrg1,
			user:             tnu,
			reqBody:          tenantRequest("parent-lookup-error", vpc1, tenantRoot, "10.96.3.0/24"),
			failParentLookup: true,
			expectedErr:      true,
			expectedStatus:   http.StatusInternalServerError,
			expectedErrMsg:   "Failed to retrieve IP Block",
		},
		{
			name:               "tenant exact reuse across VPCs",
			reqOrgName:         tnOrg1,
			user:               tnu,
			reqBody:            tenantRequest("first tenant exact child", vpc1, tenantRoot, "10.96.2.0/24"),
			expectedStatus:     http.StatusCreated,
			expectedPrefix:     "10.96.2.0/24",
			expectedTenantRoot: tenantRoot,
			reuseVpc:           vpcMixedAllocation,
		},
		{
			name:               "tenant exact whole slash 31",
			reqOrgName:         tnOrg1,
			user:               tnu,
			reqBody:            tenantRequest("tenant exact whole slash 31", vpc1, smallRoot, "10.97.0.0/31"),
			expectedStatus:     http.StatusCreated,
			expectedPrefix:     "10.97.0.0/31",
			expectedTenantRoot: smallRoot,
		},
		{
			name:           "tenant exact disabled at Site",
			reqOrgName:     tnOrg1,
			user:           tnu,
			reqBody:        tenantRequest("tenant exact disabled at Site", vpc2, disabledRoot, "10.96.2.0/24"),
			expectedStatus: http.StatusPreconditionFailed,
			expectedErr:    true,
		},
		{
			name:           "success with explicit CIDR",
			reqOrgName:     tnOrg1,
			reqBody:        explicitBody,
			user:           tnu,
			expectedStatus: http.StatusCreated,
			expectedIpam:   true,
			expectedPrefix: "10.20.10.0/24",
		},
		{
			name:           "explicit null labels create an unlabeled prefix",
			reqOrgName:     tnOrg1,
			reqBody:        nullLabelsBody,
			user:           tnu,
			expectedStatus: http.StatusCreated,
			expectedIpam:   true,
			expectedPrefix: nullLabelsPrefix,
			expectedLabels: map[string]string{},
		},
		{
			name:             "automatic allocation avoids explicit reservation across VPCs",
			reqOrgName:       tnOrg1,
			reqBody:          automaticAfterExplicitBody,
			user:             tnu,
			expectedStatus:   http.StatusCreated,
			expectedIpam:     true,
			unexpectedPrefix: "10.20.10.0/24",
		},
		{
			name:           "explicit allocation rejects duplicate explicit reservation",
			reqOrgName:     tnOrg1,
			reqBody:        explicitDuplicateBody,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedErrMsg: "Could not reserve requested prefix 10.20.10.0/24",
		},
		{
			name:              "success with explicit whole-block full grant",
			reqOrgName:        tnOrg1,
			reqBody:           explicitFullGrantBody,
			user:              tnu,
			expectedStatus:    http.StatusCreated,
			expectedPrefix:    "10.30.0.0/16",
			expectedFullGrant: ipbExplicitFG,
		},
		{
			name:           "automatic allocation occupies block before explicit full grant",
			reqOrgName:     tnOrg1,
			reqBody:        automaticOccupiedBody,
			user:           tnu,
			expectedStatus: http.StatusCreated,
			expectedIpam:   true,
			expectedPrefix: "10.31.0.0/24",
		},
		{
			name:           "explicit allocation rejects automatic reservation overlap",
			reqOrgName:     tnOrg1,
			reqBody:        explicitAutomaticOverlapBody,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedErrMsg: "Could not reserve requested prefix 10.31.0.0/24",
		},
		{
			name:           "explicit whole-block allocation rejects occupied block",
			reqOrgName:     tnOrg1,
			reqBody:        explicitOccupiedFullGrantBody,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedErrMsg: "Could not reserve requested prefix 10.31.0.0/16",
		},
		{
			name:           "explicit allocation rejects prefix outside block",
			reqOrgName:     tnOrg1,
			reqBody:        explicitOutsideBody,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedErrMsg: "Prefix 10.99.0.0/24 is not contained by the selected IP Block",
		},
		{
			name:           "explicit allocation rejects address family mismatch",
			reqOrgName:     tnOrg1,
			reqBody:        explicitFamilyMismatchBody,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedErrMsg: "Prefix 10.40.0.0/24 does not match the selected IP Block address family",
		},
		{
			name:           "error case with /32",
			reqOrgName:     tnOrg1,
			reqBody:        errBodySlash32,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when SLAAC IPv6 prefix is /64",
			reqOrgName:     tnOrg1,
			reqBody:        errBodySLAAC64,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
			expectedErrMsg: "prefixLength must be at most 63",
		},
		{
			name:           "error when vpcprefix with same name already exists",
			reqOrgName:     tnOrg1,
			reqBody:        errBodyNameClash,
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusConflict,
		},
		{
			name:           "success when VpcPrefix with same name exists, but for another Site",
			reqOrgName:     tnOrg1,
			reqBody:        okBodyNameClash,
			user:           tnu,
			expectedErr:    false,
			expectedStatus: http.StatusCreated,
			expectedPrefix: "192.170.0.0/24",
		},
		{
			name:           "error when vpc from vpcprefix is not ready state",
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
		{
			name:           "vpcprefix creation fails, sync workflow timeout",
			reqOrgName:     tnOrg2,
			reqBody:        okBodyTimeout,
			site4Calls:     []string{"ExecuteWorkflow", "TerminateWorkflow"},
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "explicit full grant rolls back on workflow timeout",
			reqOrgName:     tnOrg2,
			reqBody:        fullGrantTimeoutBody,
			site4Calls:     []string{"ExecuteWorkflow", "TerminateWorkflow"},
			user:           tnu,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.NotEqual(t, tc.name, "")
			cipbh := CreateVpcPrefixHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
				scp:       scp,
			}
			if tc.failParentLookup {
				session := testMachineInitDB(t)
				t.Cleanup(session.Close)
				failed := false
				session.DB.AddQueryHook(tenantIPBlockQueryHook(func(ctx context.Context, event *bun.QueryEvent) context.Context {
					if event.Operation() != "SELECT" || !strings.Contains(event.Query, `FROM "ip_block" AS "ipb"`) {
						return ctx
					}
					failed = true
					queryCtx, cancel := context.WithCancel(ctx)
					cancel()
					return queryCtx
				}))
				cipbh.dbSession = session
				t.Cleanup(func() { assert.True(t, failed, "expected the parent lookup to run") })
			}
			if tc.holdRootLock {
				lock, err := cdb.BeginTx(ctx, dbSession, nil)
				require.NoError(t, err)
				defer func() { require.NoError(t, lock.Rollback()) }()
				require.NoError(t, lock.AcquireAdvisoryLock(ctx, cdbm.SitePrefixIPBlockLockID(*tenantRoot.SitePrefixID), false))
			}
			post := func(body []byte) (echo.Context, *httptest.ResponseRecorder) {
				e := echo.New()
				req := httptest.NewRequest(http.MethodPost, "/", bytes.NewReader(body))
				req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
				rec := httptest.NewRecorder()

				ec := e.NewContext(req, rec)
				ec.SetParamNames("orgName")
				ec.SetParamValues(tc.reqOrgName)
				if tc.user != nil {
					ec.Set("user", tc.user)
				}

				ec.SetRequest(ec.Request().WithContext(ctx))
				require.NoError(t, cipbh.Handle(ec))
				return ec, rec
			}
			tscCallCount := len(tsc.Calls)
			site4CallCount := len(tsc1.Calls)
			ec, rec := post(tc.reqBody)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusCreated)
			require.Equal(t, tc.expectedStatus, rec.Code, rec.Body.String())

			if tc.check != nil {
				tc.check(t)
			}
			if tc.recoverTimeout {
				// Core committed the request while REST observed a workflow timeout.
				call := tsc1.Calls[len(tsc1.Calls)-2]
				require.Equal(t, "CreateVpcPrefix", call.Arguments.Get(2))
				sent := call.Arguments.Get(3).(*corev1.VpcPrefixCreationRequest)
				require.Equal(t, uncertainRoot.SitePrefixID.String(), sent.GetSitePrefixId().GetValue())
				id := uuid.MustParse(sent.GetId().GetValue())
				dao := cdbm.NewVpcPrefixDAO(dbSession)
				_, err := dao.GetByID(ctx, nil, id, nil)
				require.ErrorIs(t, err, cdb.ErrDoesNotExist)
				manager := inventory.NewManageVpcPrefix(dbSession, nil)
				err = manager.UpdateVpcPrefixesInDB(ctx, site4.ID, &corev1.VpcPrefixInventory{VpcPrefixes: []*corev1.VpcPrefix{{
					Id: sent.Id, VpcId: sent.VpcId, Config: sent.Config, Metadata: sent.Metadata, SitePrefixId: sent.SitePrefixId,
					Status: &corev1.VpcPrefixStatus{TenantState: corev1.TenantState_PROVISIONING},
				}}})
				require.NoError(t, err)
				child, err := dao.GetByID(ctx, nil, id, nil)
				require.NoError(t, err)
				assert.Equal(t, vpc7.ID, child.VpcID)
				assert.Equal(t, &uncertainRoot.ID, child.IPBlockID)
				assert.Equal(t, "10.98.1.0/24", child.Prefix)
				assert.Equal(t, cdbm.VpcPrefixStatusProvisioning, child.Status)
				details, _, err := cdbm.NewStatusDetailDAO(dbSession).GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{id.String()}}, paginator.PageInput{})
				require.NoError(t, err)
				require.Len(t, details, 1)
				assert.Equal(t, child.Status, details[0].Status)

			}
			if tc.expectedErr {
				assert.Len(t, tsc.Calls, tscCallCount)
				calls := tsc1.Calls[site4CallCount:]
				require.Len(t, calls, len(tc.site4Calls))
				for i, method := range tc.site4Calls {
					require.Equal(t, method, calls[i].Method)
					if method == "ExecuteWorkflow" {
						assert.Equal(t, "CreateVpcPrefix", calls[i].Arguments.Get(2))
					}
				}
				if tc.expectedErrMsg != "" {
					assert.Contains(t, rec.Body.String(), tc.expectedErrMsg)
				}

				return
			}

			resp := &model.APIVpcPrefix{}
			err := json.Unmarshal(rec.Body.Bytes(), resp)
			assert.Nil(t, err)
			// Validate response fields
			assert.Equal(t, len(resp.StatusHistory), 1)
			assert.Equal(t, cdbm.VpcPrefixStatusProvisioning, resp.Status)
			assert.Equal(t, cdbm.VpcPrefixStatusProvisioning, resp.StatusHistory[0].Status)
			// Validate prefix
			assert.NotNil(t, resp.Prefix)
			actualPrefix := *resp.Prefix
			if tc.expectedPrefix != "" {
				assert.Equal(t, tc.expectedPrefix, actualPrefix)
			}
			if tc.unexpectedPrefix != "" {
				assert.NotEqual(t, tc.unexpectedPrefix, actualPrefix)
			}
			expectedPrefix := netip.MustParsePrefix(actualPrefix)
			assert.Equal(t, expectedPrefix.Bits(), resp.PrefixLength)

			vpcPrefixID, err := uuid.Parse(resp.ID)
			require.NoError(t, err)
			persistedVpcPrefix, err := cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, vpcPrefixID, nil)
			require.NoError(t, err)
			assert.Equal(t, actualPrefix, persistedVpcPrefix.Prefix)
			assert.Equal(t, expectedPrefix.Bits(), persistedVpcPrefix.PrefixLength)
			if tc.expectedLabels != nil {
				assert.Equal(t, model.APILabels(tc.expectedLabels), resp.Labels)
				assert.Equal(t, cdbm.Labels(tc.expectedLabels), persistedVpcPrefix.Labels)
			}

			// Validate ipam exists for vpcprefix
			if tc.expectedIpam {
				parentIPBID := resp.IPBlockID
				parentIPBUUID, err := uuid.Parse(*parentIPBID)
				assert.Nil(t, err)
				ipbDAO := cdbm.NewIPBlockDAO(dbSession)
				parentIPB, err := ipbDAO.GetByID(ctx, nil, parentIPBUUID, nil)
				assert.Nil(t, err)
				ipamer := cipam.NewWithStorage(ipamStorage)
				ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(ctx, parentIPB.RoutingType, parentIPB.InfrastructureProviderID.String(), parentIPB.SiteID.String()))
				pref := ipamer.PrefixFrom(ctx, *resp.Prefix)
				assert.NotNil(t, pref)
			}
			if tc.expectedFullGrant != nil {
				persistedIPBlock, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, tc.expectedFullGrant.ID, nil)
				require.NoError(t, err)
				assert.True(t, persistedIPBlock.FullGrant)
			}

			require.Equal(t, tscCallCount+1, len(tsc.Calls))
			require.Equal(t, "ExecuteWorkflow", tsc.Calls[len(tsc.Calls)-1].Method)
			require.Equal(t, 4, len(tsc.Calls[len(tsc.Calls)-1].Arguments))

			// Check Temporal workflow call arguments
			temporalReq, ok := tsc.Calls[len(tsc.Calls)-1].Arguments[3].(*corev1.VpcPrefixCreationRequest)
			require.True(t, ok)
			assert.Equal(t, resp.ID, temporalReq.GetId().GetValue())
			root := tc.expectedTenantRoot
			if root != nil {
				assert.Equal(t, root.SitePrefixID.String(), temporalReq.GetSitePrefixId().GetValue())
				assert.Equal(t, &root.ID, persistedVpcPrefix.IPBlockID)
				assert.Equal(t, cutil.GetPtr(root.ID.String()), resp.IPBlockID)
				stored, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, root.ID, nil)
				require.NoError(t, err)
				assert.False(t, stored.FullGrant)
				ipamer := cipam.NewWithStorage(ipamStorage)
				ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(ctx, root.RoutingType, root.InfrastructureProviderID.String(), root.SiteID.String()))
				assert.Nil(t, ipamer.PrefixFrom(ctx, actualPrefix))
			} else {
				assert.Nil(t, temporalReq.GetSitePrefixId())
			}
			assert.Equal(t, resp.Name, temporalReq.Metadata.Name)
			assert.Equal(t, *resp.Prefix, temporalReq.Config.Prefix)
			if tc.expectedLabels != nil {
				assert.Len(t, temporalReq.Metadata.Labels, len(tc.expectedLabels))
				for _, label := range temporalReq.Metadata.Labels {
					expected, ok := tc.expectedLabels[label.GetKey()]
					assert.True(t, ok, "unexpected label %q", label.GetKey())
					assert.Equal(t, expected, label.GetValue())
				}
			}

			if tc.reuseVpc != nil {
				_, secondResponse := post(tenantRequest("second tenant exact child", tc.reuseVpc, root, actualPrefix))
				require.Equal(t, http.StatusCreated, secondResponse.Code, secondResponse.Body.String())
				secondCall := tsc.Calls[len(tsc.Calls)-1]
				require.Equal(t, "CreateVpcPrefix", secondCall.Arguments.Get(2))
				secondRequest := secondCall.Arguments.Get(3).(*corev1.VpcPrefixCreationRequest)
				assert.Equal(t, tc.reuseVpc.GetSiteID().String(), secondRequest.GetVpcId().GetValue())
				var second model.APIVpcPrefix
				require.NoError(t, json.Unmarshal(secondResponse.Body.Bytes(), &second))
				require.NotEqual(t, resp.ID, second.ID)
				rows, _, err := cdbm.NewVpcPrefixDAO(dbSession).GetAll(ctx, nil, cdbm.VpcPrefixFilterInput{
					IpBlockIDs: []uuid.UUID{root.ID}, Prefixes: []string{actualPrefix},
				}, paginator.PageInput{}, nil)
				require.NoError(t, err)
				require.Len(t, rows, 2)
				idsByVpc := make(map[uuid.UUID]string)
				for _, row := range rows {
					idsByVpc[row.VpcID] = row.ID.String()
				}
				assert.Equal(t, map[uuid.UUID]string{vpc1.ID: resp.ID, tc.reuseVpc.ID: second.ID}, idsByVpc)
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}

	t.Run("concurrent creates under different roots share the tenant and Site name", func(t *testing.T) {
		otherRoot := testIPBlockBuildTenantSitePrefix(t, dbSession, "other-name-test-root", site, ip, tenant1, "10.88.0.0", 16, cdbm.IPBlockStatusReady, tnu)
		siteClient := &tmocks.Client{}
		pool := sc.NewClientPool(tcfg)
		pool.IDClientMap[site.ID.String()] = siteClient
		handler := NewCreateVpcPrefixHandler(dbSession, tempClient, pool, cfg)
		request := func(method, id string, body []byte, handle echo.HandlerFunc) *httptest.ResponseRecorder {
			req := httptest.NewRequest(method, "/", bytes.NewReader(body))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()
			ec := echo.New().NewContext(req, rec)
			ec.SetParamNames("orgName", "id")
			ec.SetParamValues(tnOrg1, id)
			ec.Set("user", tnu)
			require.NoError(t, handle(ec))
			return rec
		}
		post := func(name string, root *cdbm.IPBlock, cidr string) *httptest.ResponseRecorder {
			return request(http.MethodPost, "", tenantRequest(name, vpc1, root, cidr), handler.Handle)
		}
		const name = "concurrent-prefix"
		const firstCIDR = "10.96.200.0/24"
		// The first request has inserted its row and is waiting for the Site.
		// Run the competing requests while that transaction is still open.
		siteClient.On("ExecuteWorkflow", mock.Anything, mock.Anything, "CreateVpcPrefix", mock.Anything).
			Run(func(args mock.Arguments) {
				if args.Get(3).(*corev1.VpcPrefixCreationRequest).GetConfig().GetPrefix() == firstCIDR {
					duplicate := post(name, otherRoot, "10.88.1.0/24")
					assert.Equal(t, http.StatusConflict, duplicate.Code, duplicate.Body.String())
					distinct := post("other-concurrent-prefix", otherRoot, "10.88.2.0/24")
					require.Equal(t, http.StatusCreated, distinct.Code, distinct.Body.String())
					var child model.APIVpcPrefix
					require.NoError(t, json.Unmarshal(distinct.Body.Bytes(), &child))
					renameBody, err := json.Marshal(model.APIVpcPrefixUpdateRequest{Name: cutil.GetPtr(name)})
					require.NoError(t, err)
					update := NewUpdateVpcPrefixHandler(dbSession, tempClient, pool, cfg)
					rename := request(http.MethodPatch, child.ID, renameBody, update.Handle)
					assert.Equal(t, http.StatusConflict, rename.Code, rename.Body.String())
				}
			}).Return(wrun, nil)
		first := post(name, tenantRoot, firstCIDR)
		require.Equal(t, http.StatusCreated, first.Code, first.Body.String())
		require.Len(t, siteClient.Calls, 2)
		rows, _, err := cdbm.NewVpcPrefixDAO(dbSession).GetAll(ctx, nil, cdbm.VpcPrefixFilterInput{
			Names: []string{name}, SiteIDs: []uuid.UUID{site.ID}, TenantIDs: []uuid.UUID{tenant1.ID},
		}, paginator.PageInput{}, nil)
		require.NoError(t, err)
		require.Len(t, rows, 1)
		assert.Equal(t, firstCIDR, rows[0].Prefix)
	})

	t.Run("workflow failures roll back reservations for reuse", func(t *testing.T) {
		ipamer := cipam.NewWithStorage(ipamStorage)
		ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(ctx, ipb4.RoutingType, ipb4.InfrastructureProviderID.String(), ipb4.SiteID.String()))
		assert.Nil(t, ipamer.PrefixFrom(ctx, "168.175.0.0/24"))

		persistedFullGrantBlock, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, ipb4FullGrant.ID, nil)
		require.NoError(t, err)
		assert.False(t, persistedFullGrantBlock.FullGrant)

		// Replace the timing-out Site client and prove that both reservations
		// can be acquired using the same CIDRs after transaction rollback.
		scp.IDClientMap[site4.ID.String()] = tsc
		explicitRetryBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{
			Name:      "explicit-retry-after-timeout",
			VpcID:     vpc7.ID.String(),
			IPBlockID: cutil.GetPtr(ipb4.ID.String()),
			Prefix:    cutil.GetPtr("168.175.0.0/24"),
		})
		require.NoError(t, err)
		explicitRetry := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg2, explicitRetryBody)
		require.NotNil(t, explicitRetry.Prefix)
		assert.Equal(t, "168.175.0.0/24", *explicitRetry.Prefix)

		fullGrantRetry := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg2, fullGrantTimeoutBody)
		require.NotNil(t, fullGrantRetry.Prefix)
		assert.Equal(t, "168.176.0.0/16", *fullGrantRetry.Prefix)
		persistedFullGrantBlock, err = cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, ipb4FullGrant.ID, nil)
		require.NoError(t, err)
		assert.True(t, persistedFullGrantBlock.FullGrant)
	})

	t.Run("reloads full-grant state after acquiring allocation lock", func(t *testing.T) {
		concurrentIPBlock := testIPBlockBuildIPBlock(t, dbSession, "concurrent-full-grant", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "10.50.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
		parentPrefix, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, concurrentIPBlock.Prefix, concurrentIPBlock.PrefixLength, concurrentIPBlock.RoutingType, concurrentIPBlock.InfrastructureProviderID.String(), concurrentIPBlock.SiteID.String())
		require.NoError(t, err)
		require.NotNil(t, parentPrefix)

		lockID := cdbm.TenantIPBlockLockID(tenant1.ID, concurrentIPBlock.ID)
		lockingTx, err := cdb.BeginTx(ctx, dbSession, nil)
		require.NoError(t, err)
		lockingTxOpen := true
		t.Cleanup(func() {
			if lockingTxOpen {
				assert.NoError(t, lockingTx.Rollback())
			}
		})
		require.NoError(t, lockingTx.AcquireAdvisoryLock(ctx, lockID, false))

		lockAttempted := make(chan struct{})
		releaseHandler := make(chan struct{})
		reader := testProviderGrantRepeatableReadSession(t)
		reader.DB.AddQueryHook(&testVpcPrefixLockAttemptHook{
			attempted: lockAttempted,
			release:   releaseHandler,
		})

		requestBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{
			Name:         "stale-full-grant",
			VpcID:        vpc1.ID.String(),
			IPBlockID:    cutil.GetPtr(concurrentIPBlock.ID.String()),
			PrefixLength: cutil.GetPtr(24),
		})
		require.NoError(t, err)

		e := echo.New()
		req := httptest.NewRequest(http.MethodPost, "/", bytes.NewReader(requestBody))
		req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
		rec := httptest.NewRecorder()
		ec := e.NewContext(req, rec)
		ec.SetParamNames("orgName")
		ec.SetParamValues(tnOrg1)
		ec.Set("user", tnu)

		handlerDone := make(chan error, 1)
		go func() {
			handlerDone <- (CreateVpcPrefixHandler{
				dbSession: reader,
				tc:        tempClient,
				cfg:       cfg,
				scp:       scp,
			}).Handle(ec)
		}()

		select {
		case <-lockAttempted:
		case <-time.After(10 * time.Second):
			t.Fatal("handler did not attempt to acquire the allocation lock")
		}

		transactionalIPAM := ipam.NewIpamStorage(dbSession.DB, lockingTx.GetBunTx())
		_, err = ipam.CreateChildIpamEntryForIPBlock(ctx, lockingTx, dbSession, transactionalIPAM, concurrentIPBlock, concurrentIPBlock.PrefixLength)
		if err != nil {
			close(releaseHandler)
			require.NoError(t, err)
		}
		err = lockingTx.Commit()
		close(releaseHandler)
		require.NoError(t, err)
		lockingTxOpen = false

		select {
		case err = <-handlerDone:
			require.NoError(t, err)
		case <-time.After(10 * time.Second):
			t.Fatal("handler did not finish after the allocation lock was released")
		}
		require.Equal(t, http.StatusBadRequest, rec.Code, rec.Body.String())
		assert.Contains(t, rec.Body.String(), "already has a full grant")

		persistedIPBlock, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, concurrentIPBlock.ID, nil)
		require.NoError(t, err)
		assert.True(t, persistedIPBlock.FullGrant)
		ipamer := cipam.NewWithStorage(ipamStorage)
		ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(ctx, concurrentIPBlock.RoutingType, concurrentIPBlock.InfrastructureProviderID.String(), concurrentIPBlock.SiteID.String()))
		assert.Nil(t, ipamer.PrefixFrom(ctx, "10.50.0.0/24"))
	})
}

func testProviderGrantRepeatableReadSession(t *testing.T) *cdb.Session {
	t.Helper()
	t.Setenv("PGOPTIONS", `-c default_transaction_isolation=repeatable\ read`)
	session := testMachineInitDB(t)
	t.Cleanup(session.Close)
	var isolation string
	require.NoError(t, session.DB.NewRaw("SHOW default_transaction_isolation").Scan(context.Background(), &isolation))
	require.Equal(t, "repeatable read", isolation)
	return session
}

func testCreateVpcPrefix(t *testing.T, dbSession *cdb.Session, scp *sc.ClientPool, ipamStorage cipam.Storage, user *cdbm.User, reqOrgName string, reqBody []byte) *model.APIVpcPrefix {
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
			"CreateVpcPrefix", mock.Anything).Return(wrun, nil)

		// They should all be the same client, so break after the first one.
		break
	}

	tc.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		mock.AnythingOfType("func(internal.Context, uuid.UUID, uuid.UUID) error"), mock.AnythingOfType("uuid.UUID"),
		mock.AnythingOfType("uuid.UUID")).Return(wrun, nil)

	cipbh := CreateVpcPrefixHandler{
		dbSession: dbSession,
		tc:        tc,
		cfg:       common.GetTestConfig(),
		scp:       scp,
	}
	err := cipbh.Handle(ec)
	assert.Nil(t, err)
	assert.Equal(t, http.StatusCreated, rec.Code)
	rsp := &model.APIVpcPrefix{}
	err = json.Unmarshal(rec.Body.Bytes(), rsp)
	assert.Nil(t, err)
	return rsp
}

func testVpcPrefixBuildTenantChild(t *testing.T, session *cdb.Session, site *cdbm.Site, ip *cdbm.InfrastructureProvider, tenant *cdbm.Tenant, vpc *cdbm.Vpc, user *cdbm.User, name, status string) *cdbm.VpcPrefix {
	t.Helper()
	ctx := context.Background()
	root := testIPBlockBuildTenantSitePrefix(t, session, name+"-root", site, ip, tenant, "10.96.0.0", 16, cdbm.IPBlockStatusReady, user)
	child, err := cdbm.NewVpcPrefixDAO(session).Create(ctx, nil, cdbm.VpcPrefixCreateInput{
		Name: name, TenantOrg: tenant.Org, TenantID: tenant.ID, VpcID: vpc.ID, SiteID: site.ID, IpBlockID: &root.ID,
		Prefix: "10.96.1.0/24", PrefixLength: 24, Status: status, CreatedBy: user.ID,
	})
	require.NoError(t, err)
	common.TestBuildStatusDetail(t, session, child.ID.String(), status, nil)
	return child
}

func TestVpcPrefixHandler_GetAll(t *testing.T) {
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

	vpc1 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	vpc2 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant2, site2, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
	assert.NotNil(t, vpc2)
	vpc3 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant1, site2, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))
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
	listLabels := map[string]string{"source": "list"}

	vpDAO := cdbm.NewVpcPrefixDAO(dbSession)
	ss := []cdbm.VpcPrefix{}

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
		vpcprefixBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{
			Name:         fmt.Sprintf("vpcprefix-%02d", i),
			Labels:       listLabels,
			VpcID:        vpcID.String(),
			IPBlockID:    cutil.GetPtr(ipbID.String()),
			PrefixLength: cutil.GetPtr(prefixLen),
		})
		assert.Nil(t, err)
		apiVpcPrefix := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg1, vpcprefixBody)
		assert.NotNil(t, apiVpcPrefix)

		sid, _ := uuid.Parse(apiVpcPrefix.ID)
		s, err := vpDAO.GetByID(ctx, nil, sid, nil)
		assert.Nil(t, err)
		common.TestBuildStatusDetail(t, dbSession, sid.String(), cdbm.VpcPrefixStatusProvisioning, cutil.GetPtr("VPC Prefix is being provisioned on Site"))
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
		queryStatus            []string
		pageNumber             *int
		pageSize               *int
		orderBy                *string
		expectedErr            bool
		expectedStatus         int
		expectedCnt            int
		expectedTotal          *int
		expectedFirstEntry     *cdbm.VpcPrefix
		queryIncludeRelations1 *string
		queryIncludeRelations2 *string
		queryIncludeRelations3 *string
		queryIncludeRelations4 *string
		expectedSiteName       *string
		expectedVpcName        *string
		expectetIPv4Name       *string
		expectedIPv6Name       *string
		retiredParentUsage     bool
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
			name:                   "success when include IP Block relation specified",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			expectedCnt:            paginator.DefaultLimit,
			expectedTotal:          &totalCount,
			queryIncludeRelations1: cutil.GetPtr(cdbm.IPBlockRelationName),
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
			querySearch:    cutil.GetPtr("vpcprefix"),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    paginator.DefaultLimit,
			expectedTotal:  &totalCount,
		},
		{
			name:           "success when query search label specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySearch:    cutil.GetPtr("list"),
			expectedStatus: http.StatusOK,
			expectedCnt:    paginator.DefaultLimit,
			expectedTotal:  &totalCount,
		},
		{
			name:           "success when status filter matches",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryStatus:    []string{cdbm.VpcPrefixStatusProvisioning},
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    paginator.DefaultLimit,
			expectedTotal:  &totalCount,
		},
		{
			name:           "success when status filter matches no VPC Prefixes",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryStatus:    []string{cdbm.VpcPrefixStatusReady},
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    0,
			expectedTotal:  cutil.GetPtr(0),
		},
		{
			// Every VPC Prefix is Provisioning, so a handler that kept only the first value returns none.
			name:           "success when a repeated status filter matches on the last value",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryStatus:    []string{cdbm.VpcPrefixStatusReady, cdbm.VpcPrefixStatusProvisioning},
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    paginator.DefaultLimit,
			expectedTotal:  &totalCount,
		},
		{
			// A handler that kept only the last value returns none.
			name:           "success when a repeated status filter matches on the first value",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryStatus:    []string{cdbm.VpcPrefixStatusProvisioning, cdbm.VpcPrefixStatusReady},
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    paginator.DefaultLimit,
			expectedTotal:  &totalCount,
		},
		{
			name:           "error when a repeated status value is invalid",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryStatus:    []string{cdbm.VpcPrefixStatusProvisioning, "bad-status"},
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when status is invalid",
			reqOrgName:     tnOrg1,
			user:           tnu,
			queryStatus:    []string{"bad-status"},
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "success when query search status specified",
			reqOrgName:     tnOrg1,
			user:           tnu,
			querySearch:    cutil.GetPtr("provisioning"),
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedCnt:    paginator.DefaultLimit,
			expectedTotal:  &totalCount,
		},
		{
			name: "reports usage after tenant parent retirement", reqOrgName: tnOrg1, user: tnu,
			querySearch: cutil.GetPtr("retired-parent-child"), expectedStatus: http.StatusOK, expectedCnt: 1, retiredParentUsage: true,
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
			if tc.retiredParentUsage {
				child := testVpcPrefixBuildTenantChild(t, dbSession, site, ip, tenant1, vpc1, tnu, *tc.querySearch, cdbm.VpcPrefixStatusDeleting)
				require.NoError(t, cdbm.NewIPBlockDAO(dbSession).Delete(ctx, nil, *child.IPBlockID))
				q.Set("includeUsageStats", "true")
			}
			if tc.queryVpcID != nil {
				q.Add("vpcId", *tc.queryVpcID)
			}
			if tc.querySearch != nil {
				q.Add("query", *tc.querySearch)
			}
			for _, status := range tc.queryStatus {
				q.Add("status", status)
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

			path := fmt.Sprintf("/v2/org/%s/nico/vpcprefix?%s", tc.reqOrgName, q.Encode())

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

			gash := GetAllVpcPrefixHandler{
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

			resp := []model.APIVpcPrefix{}
			err = json.Unmarshal(rec.Body.Bytes(), &resp)
			assert.Nil(t, err)
			require.Len(t, resp, tc.expectedCnt)
			if tc.retiredParentUsage {
				assert.Equal(t, *tc.querySearch, resp[0].Name)
				assert.Equal(t, cdbm.VpcPrefixStatusDeleting, resp[0].Status)
				require.NotNil(t, resp[0].UsageStats)
				assert.Zero(t, resp[0].UsageStats.AcquiredIPs)
				return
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
				assert.Equal(t, tc.expectedFirstEntry.ID.String(), resp[0].ID)
			}

			if tc.queryIncludeRelations1 != nil || tc.queryIncludeRelations2 != nil || tc.queryIncludeRelations3 != nil || tc.queryIncludeRelations4 != nil {
				if tc.expectedVpcName != nil {
					assert.Equal(t, *tc.expectedVpcName, resp[0].Vpc.Name)
				}
				if tc.expectetIPv4Name != nil {
					assert.Equal(t, *tc.expectetIPv4Name, resp[0].IPBlock.Name)
				}
				if tc.expectedSiteName != nil {
					assert.Equal(t, *tc.expectedSiteName, resp[0].Site.Name)
				}
			} else {
				if len(resp) > 0 {
					assert.Nil(t, resp[0].Vpc)
					assert.Nil(t, resp[0].IPBlock)
				}
			}

			for _, apisn := range resp {
				assert.Equal(t, 2, len(apisn.StatusHistory))
				assert.Equal(t, model.APILabels(listLabels), apisn.Labels)
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}
}

func TestVpcPrefixHandler_Get(t *testing.T) {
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
	vpc1 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))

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
	getLabels := map[string]string{"source": "get"}
	parentIpbBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{
		Name:         "ok1",
		Labels:       getLabels,
		VpcID:        vpc1.ID.String(),
		IPBlockID:    cutil.GetPtr(ipb1.ID.String()),
		PrefixLength: cutil.GetPtr(prefixLen),
	})
	assert.Nil(t, err)

	vpcprefix := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg1, parentIpbBody)

	ifaceWorkloadBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{
		Name: "iface-usage-stats", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(prefixLen)})
	require.NoError(t, err)
	vpcprefixWithIfaceWorkload := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg1, ifaceWorkloadBody)

	ipbV6 := testIPBlockBuildIPBlock(t, dbSession, "testipbv6", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "2001:db8:200::", 48, cdbm.IPBlockProtocolVersionV6, false, cdbm.IPBlockStatusReady, ipu)
	parentPrefV6, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbV6.Prefix, ipbV6.PrefixLength, ipbV6.RoutingType, ipbV6.InfrastructureProviderID.String(), ipbV6.SiteID.String())
	require.NoError(t, err)
	require.NotNil(t, parentPrefV6)
	ipv6Body, err := json.Marshal(model.APIVpcPrefixCreateRequest{
		Name: "ipv6-usage-stats", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbV6.ID.String()), PrefixLength: cutil.GetPtr(64)})
	require.NoError(t, err)
	vpcprefixIPv6 := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg1, ipv6Body)

	alWorkload := common.TestBuildAllocation(t, dbSession, site, tenant1, "get-vpfx-usage-iface-alloc", ipu)
	itWorkload := common.TestBuildInstanceType(t, dbSession, "get-vpfx-iface-it", cutil.GetPtr(uuid.New()), site, nil, ipu)
	common.TestBuildAllocationConstraint(t, dbSession, alWorkload, itWorkload, nil, 5, ipu)
	mWorkload := common.TestBuildMachine(t, dbSession, ip, site, &itWorkload.ID, cutil.GetPtr("get-vpfx-iface-mt"), cdbm.MachineStatusReady)
	_ = common.TestBuildMachineInstanceType(t, dbSession, mWorkload, itWorkload)
	osWorkload := common.TestBuildOperatingSystem(t, dbSession, "get-vpfx-iface-os", tenant1, cdbm.OperatingSystemStatusReady, tnu)

	vpWorkloadID := uuid.MustParse(vpcprefixWithIfaceWorkload.ID)
	vpWorkloadEnt, err := cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, vpWorkloadID, nil)
	require.NoError(t, err)

	cidr := testVPCPrefixCIDREntity(t, vpWorkloadEnt)
	chosenIfaceIPv4 := testIPv4NthUsableInCIDR(t, cidr, 20)

	instWorkload := common.TestBuildInstance(t, dbSession, "get-vpfx-iface-inst", tenant1.ID, ip.ID, site.ID, itWorkload.ID, vpc1.ID, cutil.GetPtr(mWorkload.ID), osWorkload.ID)

	ifWorkload := common.TestBuildInterface(t, dbSession, instWorkload.ID, nil, &vpWorkloadID, true, nil, nil, nil, cutil.GetPtr(cdbm.InterfaceStatusReady), tnu)
	_, err = cdbm.NewInterfaceDAO(dbSession).Update(ctx, nil, cdbm.InterfaceUpdateInput{
		InterfaceID: ifWorkload.ID,
		IpAddresses: []string{chosenIfaceIPv4},
	})
	require.NoError(t, err)

	tenantChild := testVpcPrefixBuildTenantChild(t, dbSession, site, ip, tenant1, vpc1, tnu, "tenant-child", cdbm.VpcPrefixStatusReady)

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	tests := []struct {
		name                            string
		reqOrgName                      string
		user                            *cdbm.User
		id                              string
		expectedErr                     bool
		expectedStatus                  int
		queryIncludeRelations1          *string
		queryIncludeRelations2          *string
		queryIncludeRelations3          *string
		queryIncludeUsageStats          *string
		expectedVpcName                 *string
		expectetIPName                  *string
		retireParent                    bool
		expectUsageStatsNonNil          bool
		expectUsageStatsNil             bool
		verifyUsageAcquisitionFromIface bool
		verifyChildSpanner              bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     tnOrg1,
			user:           nil,
			id:             vpcprefix.ID,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			user:           tnu,
			id:             vpcprefix.ID,
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when vpcprefix id is invalid uuid",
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
			id:             vpcprefix.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when vpcprefix tenant does not match org",
			reqOrgName:     tnOrg2,
			user:           tnu,
			id:             vpcprefix.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified vpcprefix doesnt exist",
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
			id:             vpcprefix.ID,
			expectedErr:    false,
			expectedStatus: http.StatusOK,
		},
		{
			name:                   "success case when include VPC/Tenant relation",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			id:                     vpcprefix.ID,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			queryIncludeRelations1: cutil.GetPtr(cdbm.VpcRelationName),
			expectedVpcName:        &vpc1.Name,
			verifyChildSpanner:     true,
		},
		{
			name:                   "success case when include IP Block relation",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			id:                     vpcprefix.ID,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			queryIncludeRelations1: cutil.GetPtr(cdbm.IPBlockRelationName),
			expectetIPName:         &ipb1.Name,
		},
		{
			name:                   "error when includeUsageStats query invalid",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			id:                     vpcprefix.ID,
			expectedErr:            true,
			expectedStatus:         http.StatusBadRequest,
			queryIncludeUsageStats: cutil.GetPtr("not-a-bool"),
		},
		{
			name:                   "success case when includeUsageStats true",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			id:                     vpcprefix.ID,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			queryIncludeUsageStats: cutil.GetPtr("true"),
			expectUsageStatsNonNil: true,
		},
		{
			name:                            "success case when includeUsageStats true with ethernet iface and IPv4 in prefix",
			reqOrgName:                      tnOrg1,
			user:                            tnu,
			id:                              vpcprefixWithIfaceWorkload.ID,
			expectedErr:                     false,
			expectedStatus:                  http.StatusOK,
			queryIncludeUsageStats:          cutil.GetPtr("true"),
			expectUsageStatsNonNil:          true,
			verifyUsageAcquisitionFromIface: true,
		},
		{
			name:                   "success case when includeUsageStats true for IPv6 prefix",
			reqOrgName:             tnOrg1,
			user:                   tnu,
			id:                     vpcprefixIPv6.ID,
			expectedErr:            false,
			expectedStatus:         http.StatusOK,
			queryIncludeUsageStats: cutil.GetPtr("true"),
			expectUsageStatsNil:    true,
		},
		{
			name: "returns tenant child usage with creation disabled", reqOrgName: tnOrg1, user: tnu, id: tenantChild.ID.String(),
			expectedStatus: http.StatusOK, queryIncludeUsageStats: cutil.GetPtr("true"), expectUsageStatsNonNil: true,
		},
		{
			name: "returns tenant child usage after parent retirement", reqOrgName: tnOrg1, user: tnu, id: tenantChild.ID.String(),
			expectedStatus: http.StatusOK, queryIncludeUsageStats: cutil.GetPtr("true"), expectUsageStatsNonNil: true, retireParent: true,
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.NotEqual(t, tc.name, "")
			// Setup echo server/context
			e := echo.New()

			if tc.retireParent {
				_, err := cdbm.NewVpcPrefixDAO(dbSession).Update(ctx, nil, cdbm.VpcPrefixUpdateInput{VpcPrefixID: tenantChild.ID, Status: cutil.GetPtr(cdbm.VpcPrefixStatusDeleting)})
				require.NoError(t, err)
				require.NoError(t, cdbm.NewIPBlockDAO(dbSession).Delete(ctx, nil, *tenantChild.IPBlockID))
			}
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

			tah := GetVpcPrefixHandler{
				dbSession: dbSession,
				tc:        tempClient,
				cfg:       cfg,
			}
			err := tah.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusOK)
			assert.Equal(t, tc.expectedStatus, rec.Code)
			if !tc.expectedErr {
				rsp := &model.APIVpcPrefix{}
				err := json.Unmarshal(rec.Body.Bytes(), rsp)
				assert.Nil(t, err)
				// validate response fields
				assert.Equal(t, 1, len(rsp.StatusHistory))
				if tc.id == vpcprefix.ID {
					assert.Equal(t, model.APILabels(getLabels), rsp.Labels)
				}

				expanded := tc.queryIncludeRelations1 != nil || tc.queryIncludeRelations2 != nil || tc.queryIncludeRelations3 != nil || tc.expectUsageStatsNonNil || tc.expectUsageStatsNil
				if expanded {
					if tc.expectedVpcName != nil {
						assert.Equal(t, *tc.expectedVpcName, rsp.Vpc.Name)
					}
					if tc.expectetIPName != nil {
						assert.Equal(t, *tc.expectetIPName, rsp.IPBlock.Name)
					}
					if tc.expectUsageStatsNonNil {
						if tc.retireParent {
							assert.Nil(t, rsp.IPBlock)
							assert.Equal(t, cdbm.VpcPrefixStatusDeleting, rsp.Status)
						} else {
							require.NotNil(t, rsp.IPBlock)
						}
						require.NotNil(t, rsp.UsageStats)
					}
					if tc.id == tenantChild.ID.String() {
						require.NotNil(t, rsp.UsageStats)
						assert.Zero(t, rsp.UsageStats.AcquiredIPs)
					}
					if tc.expectUsageStatsNil {
						require.NotNil(t, rsp.IPBlock)
						assert.Nil(t, rsp.UsageStats)
					}
					if tc.verifyUsageAcquisitionFromIface {
						require.NotNil(t, rsp.UsageStats)
						assert.Greater(t, rsp.UsageStats.AcquiredPrefixes, uint64(0),
							"Ethernet interface IPv4 in vpc_prefix should consume at least one /31 via ephemeral IPAM")
						if rsp.UsageStats.AvailablePrefixes != nil {
							assert.LessOrEqual(t, len(rsp.UsageStats.AvailablePrefixes), 10)
						}
					}
				} else {
					assert.Nil(t, rsp.Vpc)
					assert.Nil(t, rsp.IPBlock)
				}
				if !expanded && !tc.expectedErr {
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

func TestVpcPrefixHandler_Update(t *testing.T) {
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

	vpc1 := testVpcPrefixBuildVpc(t, dbSession, ip, tenant1, site, tnOrg1, "testVPC", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))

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

	wid := "test-workflow-id"
	wrun := &tmocks.WorkflowRun{}
	wrun.On("GetID").Return(wid)

	wrun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)

	for _, tsc := range scp.IDClientMap {
		tsc.(*tmocks.Client).Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
			"UpdateVpcPrefix", mock.Anything).Return(wrun, nil)

		// They should all be the same client, so break after the first one.
		break
	}

	tsc.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		mock.AnythingOfType("func(internal.Context, uuid.UUID, uuid.UUID) error"), mock.AnythingOfType("uuid.UUID"),
		mock.AnythingOfType("uuid.UUID")).Return(wrun, nil)

	ipb1 := testIPBlockBuildIPBlock(t, dbSession, "testipb", site, ip, &tenant1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref1, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb1.Prefix, ipb1.PrefixLength, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref1)
	prefixLen := 24
	vpcprefixBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{
		Name:         "test-vpcprefix-1",
		Labels:       map[string]string{"owner": "original"},
		VpcID:        vpc1.ID.String(),
		IPBlockID:    cutil.GetPtr(ipb1.ID.String()),
		PrefixLength: cutil.GetPtr(prefixLen),
	})
	assert.Nil(t, err)

	vpcprefixBody2, err := json.Marshal(model.APIVpcPrefixCreateRequest{
		Name:         "test-vpcprefix-2",
		Labels:       map[string]string{"preserved": "true"},
		VpcID:        vpc1.ID.String(),
		IPBlockID:    cutil.GetPtr(ipb1.ID.String()),
		PrefixLength: cutil.GetPtr(prefixLen),
	})
	assert.Nil(t, err)

	tscCallCount := 0

	vpcprefix := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg1, vpcprefixBody)
	tscCallCount++

	vpcprefix2 := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg1, vpcprefixBody2)
	tscCallCount++

	errBody1, err := json.Marshal(model.APIAllocationUpdateRequest{Name: cutil.GetPtr("a")})
	assert.Nil(t, err)

	errBodyNameClash, err := json.Marshal(model.APIVpcPrefixUpdateRequest{Name: cutil.GetPtr("test-vpcprefix-2")})
	assert.Nil(t, err)

	errBodyPrefixModification, err := json.Marshal(model.APIVpcPrefixUpdateRequest{
		Name:   cutil.GetPtr("must-not-be-applied"),
		Prefix: vpcprefix.Prefix,
	})
	require.NoError(t, err)

	okBody1, err := json.Marshal(model.APIVpcPrefixUpdateRequest{
		Name:   cutil.GetPtr("test-vpcprefix-updated-1"),
		Labels: map[string]string{"owner": "networking"},
	})
	assert.Nil(t, err)

	clearLabelsBody, err := json.Marshal(model.APIVpcPrefixUpdateRequest{
		Labels: map[string]string{},
	})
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
		expectedStoredName string
		expectedPrefix     string
		expectedLabels     map[string]string
		verifyChildSpanner bool
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     tnOrg1,
			reqBody:        okBody1,
			user:           nil,
			id:             vpcprefix.ID,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			reqBody:        okBody1,
			user:           tnu,
			id:             vpcprefix.ID,
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when reqBody doesnt bind",
			reqOrgName:     tnOrg1,
			reqBody:        []byte("BadBody"),
			user:           tnu,
			id:             vpcprefix.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when reqBody validation fails",
			reqOrgName:     tnOrg1,
			reqBody:        errBody1,
			user:           tnu,
			id:             vpcprefix.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when vpcprefix id is invalid uuid",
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
			id:             vpcprefix.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when vpcprefix tenant does not match org",
			reqOrgName:     tnOrg2,
			user:           tnu,
			id:             vpcprefix.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified vpcprefix doesnt exist",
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
			id:             vpcprefix.ID,
			expectedErr:    true,
			expectedStatus: http.StatusConflict,
		},
		{
			name:               "prefix modification is rejected without applying name",
			reqOrgName:         tnOrg1,
			reqBody:            errBodyPrefixModification,
			user:               tnu,
			id:                 vpcprefix.ID,
			expectedErr:        true,
			expectedStatus:     http.StatusBadRequest,
			expectedStoredName: "test-vpcprefix-1",
			expectedPrefix:     *vpcprefix.Prefix,
		},
		{
			name:           "explicit null labels preserve stored labels while applying a name change",
			reqOrgName:     tnOrg1,
			reqBody:        []byte(`{"name":"test-vpcprefix-renamed","labels":null}`),
			user:           tnu,
			id:             vpcprefix.ID,
			expectedStatus: http.StatusOK,
			expectedName:   "test-vpcprefix-renamed",
			expectedLabels: map[string]string{"owner": "original"},
		},
		{
			name:           "success when name is updated with non-clashing value",
			reqOrgName:     tnOrg1,
			reqBody:        okBody1,
			user:           tnu,
			id:             vpcprefix.ID,
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedName:   "test-vpcprefix-updated-1",
			expectedDesc:   nil,
			expectedLabels: map[string]string{"owner": "networking"},
		},
		{
			name:           "empty labels clear labels and null name preserves the name",
			reqOrgName:     tnOrg1,
			reqBody:        clearLabelsBody,
			user:           tnu,
			id:             vpcprefix.ID,
			expectedStatus: http.StatusOK,
			expectedName:   "test-vpcprefix-updated-1",
			expectedLabels: map[string]string{},
		},
		{
			name:           "omitted labels preserve stored labels when the name is unchanged",
			reqOrgName:     tnOrg1,
			reqBody:        []byte(`{"name":"test-vpcprefix-2"}`),
			user:           tnu,
			id:             vpcprefix2.ID,
			expectedErr:    false,
			expectedStatus: http.StatusOK,
			expectedName:   "test-vpcprefix-2",
			expectedLabels: map[string]string{"preserved": "true"},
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

			tah := UpdateVpcPrefixHandler{
				dbSession: dbSession,
				tc:        tempClient,
				scp:       scp,
				cfg:       cfg,
			}
			var previousUpdated time.Time
			if !tc.expectedErr {
				predecessor, getErr := cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(tc.id), nil)
				require.NoError(t, getErr)
				previousUpdated = predecessor.Updated
			}
			err := tah.Handle(ec)
			assert.Nil(t, err)
			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusOK)
			require.Equal(t, tc.expectedStatus, rec.Code, rec.Body.String())

			if tc.expectedErr {
				if tc.expectedStoredName != "" {
					vpcPrefixID, err := uuid.Parse(tc.id)
					require.NoError(t, err)
					persisted, err := cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, vpcPrefixID, nil)
					require.NoError(t, err)
					assert.Equal(t, tc.expectedStoredName, persisted.Name)
					assert.Equal(t, tc.expectedPrefix, persisted.Prefix)
				}
				return
			}

			resp := &model.APIVpcPrefix{}
			err = json.Unmarshal(rec.Body.Bytes(), resp)
			assert.Nil(t, err)
			// validate response fields
			assert.Equal(t, 1, len(resp.StatusHistory))
			assert.Equal(t, tc.expectedName, resp.Name)
			assert.Equal(t, model.APILabels(tc.expectedLabels), resp.Labels)

			assert.False(t, resp.Updated.Equal(previousUpdated), "updated timestamp did not change: previous=%v actual=%v", previousUpdated, resp.Updated)

			vpcPrefixID, err := uuid.Parse(tc.id)
			require.NoError(t, err)
			persistedVpcPrefix, err := cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, vpcPrefixID, nil)
			require.NoError(t, err)
			assert.Equal(t, tc.expectedName, persistedVpcPrefix.Name)
			assert.Equal(t, cdbm.Labels(tc.expectedLabels), persistedVpcPrefix.Labels)

			require.Equal(t, tscCallCount+1, len(tsc.Calls))
			tscCallCount++
			require.Equal(t, "ExecuteWorkflow", tsc.Calls[len(tsc.Calls)-1].Method)
			require.Equal(t, 4, len(tsc.Calls[len(tsc.Calls)-1].Arguments))

			// Check Temporal workflow call arguments
			temporalReq, ok := tsc.Calls[len(tsc.Calls)-1].Arguments[3].(*corev1.VpcPrefixUpdateRequest)
			require.True(t, ok)
			assert.Equal(t, resp.Name, temporalReq.Metadata.Name)
			require.Len(t, temporalReq.Metadata.Labels, len(tc.expectedLabels))
			if len(tc.expectedLabels) == 1 {
				for key, value := range tc.expectedLabels {
					assert.Equal(t, key, temporalReq.Metadata.Labels[0].GetKey())
					assert.Equal(t, value, temporalReq.Metadata.Labels[0].GetValue())
				}
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}

	t.Run("concurrent empty and label updates keep Core and REST labels consistent", func(t *testing.T) {
		firstLockAttempted := make(chan struct{})
		secondLockAttempted := make(chan struct{})
		releaseFirst := make(chan struct{})
		dbSession.DB.AddQueryHook(&testVpcPrefixConcurrentUpdateLockHook{
			firstAttempted:  firstLockAttempted,
			secondAttempted: secondLockAttempted,
			releaseFirst:    releaseFirst,
		})

		type updateResult struct {
			response *httptest.ResponseRecorder
			err      error
		}
		results := make(chan updateResult, 2)
		runUpdate := func(body string) {
			e := echo.New()
			req := httptest.NewRequest(http.MethodPatch, "/", strings.NewReader(body))
			req.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			rec := httptest.NewRecorder()
			ec := e.NewContext(req, rec)
			ec.SetParamNames("orgName", "id")
			ec.SetParamValues(tnOrg1, vpcprefix2.ID)
			ec.Set("user", tnu)
			ec.SetRequest(ec.Request().WithContext(ctx))

			handler := UpdateVpcPrefixHandler{
				dbSession: dbSession,
				tc:        tempClient,
				scp:       scp,
				cfg:       cfg,
			}
			results <- updateResult{response: rec, err: handler.Handle(ec)}
		}

		finalLabels := map[string]string{"owner": "concurrent"}
		labelUpdateBody, err := json.Marshal(model.APIVpcPrefixUpdateRequest{Labels: finalLabels})
		require.NoError(t, err)
		callsBefore := len(tsc.Calls)

		go runUpdate(`{}`)
		<-firstLockAttempted
		go runUpdate(string(labelUpdateBody))
		<-secondLockAttempted
		close(releaseFirst)

		firstResult := <-results
		secondResult := <-results
		require.NoError(t, firstResult.err)
		require.NoError(t, secondResult.err)
		assert.Equal(t, http.StatusOK, firstResult.response.Code, firstResult.response.Body.String())
		assert.Equal(t, http.StatusOK, secondResult.response.Code, secondResult.response.Body.String())

		persisted, err := cdbm.NewVpcPrefixDAO(dbSession).GetByID(
			ctx,
			nil,
			uuid.MustParse(vpcprefix2.ID),
			nil,
		)
		require.NoError(t, err)
		assert.Equal(t, cdbm.Labels(finalLabels), persisted.Labels)

		require.Equal(t, callsBefore+2, len(tsc.Calls))
		lastRequest, ok := tsc.Calls[len(tsc.Calls)-1].Arguments[3].(*corev1.VpcPrefixUpdateRequest)
		require.True(t, ok)
		var coreLabels cdbm.Labels
		coreLabels.FromProto(lastRequest.GetMetadata().GetLabels())
		assert.Equal(t, cdbm.Labels(finalLabels), coreLabels)
	})
}

func TestVpcPrefixHandler_Delete(t *testing.T) {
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

	tn1 := testMachineBuildTenant(t, dbSession, tnOrg1, "tenant-1")
	tn2 := testMachineBuildTenant(t, dbSession, tnOrg2, "tenant-2")

	_ = common.TestBuildTenantSite(t, dbSession, tn1, site, tnu)

	al1 := common.TestBuildAllocation(t, dbSession, site, tn1, "test-allocation-1", ipu)
	it1 := common.TestBuildInstanceType(t, dbSession, "test-instance-type-1", cutil.GetPtr(uuid.New()), site, nil, ipu)
	common.TestBuildAllocationConstraint(t, dbSession, al1, it1, nil, 5, ipu)

	m1 := common.TestBuildMachine(t, dbSession, ip, site, &it1.ID, cutil.GetPtr("test-controller-machine-type"), cdbm.MachineStatusReady)
	_ = common.TestBuildMachineInstanceType(t, dbSession, m1, it1)

	os1 := common.TestBuildOperatingSystem(t, dbSession, "test-operating-system-1", tn1, cdbm.OperatingSystemStatusReady, tnu)
	vpc1 := testVpcPrefixBuildVpc(t, dbSession, ip, tn1, site, tnOrg1, "test-vpc-1", cutil.GetPtr(cdbm.VpcFNN), cdbm.VpcStatusReady, cutil.GetPtr(uuid.New()))

	cfg := common.GetTestConfig()

	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)

	// Mock per-Site client for st1
	tsc := &tmocks.Client{}

	// Prepare client pool for sync calls to Site
	tcfg, _ := cfg.GetTemporalConfig()

	// Capture the execution and caller budgets while injecting a workflow-wait timeout.
	scpWithTimeout := sc.NewClientPool(tcfg)
	tscWithTimeout := &tmocks.Client{}
	scpWithTimeout.IDClientMap[site.ID.String()] = tscWithTimeout
	scpWithTimeout.IDClientMap[site2.ID.String()] = tscWithTimeout
	var timeoutOriginal *cdbm.VpcPrefix
	var timeoutOriginalDetails []cdbm.StatusDetail
	var timeoutCause error
	var timeoutStartContext, timeoutWaitContext context.Context
	var timeoutStartBounded, timeoutTerminationBounded bool
	var timeoutStartBudget, timeoutTerminationBudget time.Duration
	var timeoutOptions temporalClient.StartWorkflowOptions
	var timeoutTerminationTarget, timeoutTerminationRun string
	var timeoutTerminationErr, timeoutReadErr, timeoutDetailReadErr, timeoutBeginErr, timeoutLockErr, timeoutEndErr error
	var timeoutStored *cdbm.VpcPrefix
	var timeoutStoredDetails []cdbm.StatusDetail
	wrunTimeout := &tmocks.WorkflowRun{}
	wrunTimeout.On("GetID").Return("workflow-with-timeout")
	wrunTimeout.On("GetRunID").Return("run-with-timeout")
	wrunTimeout.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		timeoutWaitContext = args.Get(0).(context.Context)
	}).Return(func(context.Context, interface{}) error { return timeoutCause })
	tscWithTimeout.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		"DeleteVpcPrefix", mock.Anything).Run(func(args mock.Arguments) {
		// Record observations without stopping a handler that still owns a transaction.
		timeoutStartContext = args.Get(0).(context.Context)
		deadline, bounded := timeoutStartContext.Deadline()
		timeoutStartBounded = bounded
		timeoutStartBudget = time.Until(deadline)
		timeoutOptions = args.Get(1).(temporalClient.StartWorkflowOptions)
	}).Return(wrunTimeout, nil)
	tscWithTimeout.On("TerminateWorkflow", mock.Anything, mock.Anything, mock.Anything, "timeout occurred executing DeleteVpcPrefix workflow for VPCPrefix").Run(func(args mock.Arguments) {
		terminationContext := args.Get(0).(context.Context)
		timeoutTerminationErr = terminationContext.Err()
		deadline, bounded := terminationContext.Deadline()
		timeoutTerminationBounded = bounded
		timeoutTerminationBudget = time.Until(deadline)
		timeoutTerminationTarget = args.String(1)
		timeoutTerminationRun = args.String(2)
		// Read and probe now so later assertions measure state at termination, not after Handle.
		timeoutStored, timeoutReadErr = cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, timeoutOriginal.ID, nil)
		timeoutStoredDetails, _, timeoutDetailReadErr = cdbm.NewStatusDetailDAO(dbSession).GetAll(ctx, nil,
			cdbm.StatusDetailFilterInput{EntityIDs: []string{timeoutOriginal.ID.String()}}, paginator.PageInput{})
		lockTx, lockErr := cdb.BeginTx(ctx, dbSession, nil)
		timeoutBeginErr = lockErr
		if lockErr != nil {
			return
		}
		timeoutLockErr = lockTx.AcquireAdvisoryLock(ctx,
			cdbm.TenantIPBlockLockID(timeoutOriginal.TenantID, *timeoutOriginal.IPBlockID), false)
		timeoutEndErr = lockTx.Rollback()
	}).Return(serviceerror.NewNotFound("run closed"))

	// Cancel the real wait context while Get returns an unrelated error to exercise context state.
	cancelRequestCtx, cancelRequest := context.WithCancel(ctx)
	defer cancelRequest()
	scpWithCancellation := sc.NewClientPool(tcfg)
	tscWithCancellation := &tmocks.Client{}
	scpWithCancellation.IDClientMap[site.ID.String()] = tscWithCancellation
	var canceledWaitErr, canceledTerminationErr error
	wrunCanceled := &tmocks.WorkflowRun{}
	wrunCanceled.On("GetID").Return("workflow-with-cancellation")
	wrunCanceled.On("GetRunID").Return("run-with-cancellation")
	wrunCanceled.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		waitCtx := args.Get(0).(context.Context)
		cancelRequest()
		select {
		case <-waitCtx.Done():
			canceledWaitErr = waitCtx.Err()
		case <-time.After(time.Second):
			// A broken parent-context link must fail without waiting for the workflow budget.
			canceledWaitErr = errors.New("workflow wait did not observe request cancellation")
		}
	}).Return(errors.New("workflow result unavailable after cancellation"))
	tscWithCancellation.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		"DeleteVpcPrefix", mock.Anything).Return(wrunCanceled, nil)
	tscWithCancellation.On("TerminateWorkflow", mock.Anything, mock.Anything, mock.Anything, "timeout occurred executing DeleteVpcPrefix workflow for VPCPrefix").Run(func(args mock.Arguments) {
		canceledTerminationErr = args.Get(0).(context.Context).Err()
	}).Return(nil)

	// A start timeout has no returned workflow run to terminate, but still rolls back Deleting.
	scpWithStartError := sc.NewClientPool(tcfg)
	tscWithStartError := &tmocks.Client{}
	scpWithStartError.IDClientMap[site.ID.String()] = tscWithStartError
	tscWithStartError.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		"DeleteVpcPrefix", mock.Anything).Return(nil, context.DeadlineExceeded)

	// Temporal workflow Core gRPC error mock
	scpWithCoreGRPCError := sc.NewClientPool(tcfg)
	tscWithCoreGRPCError := &tmocks.Client{}

	scpWithCoreGRPCError.IDClientMap[site.ID.String()] = tscWithCoreGRPCError
	scpWithCoreGRPCError.IDClientMap[site2.ID.String()] = tscWithCoreGRPCError

	wrunWithCoreGRPCError := &tmocks.WorkflowRun{}
	wrunWithCoreGRPCError.On("GetID").Return("workflow-with-core-grpc-error")
	wrunWithCoreGRPCError.On("GetRunID").Return("run-with-core-grpc-error")

	wrunWithCoreGRPCError.Mock.On("Get", mock.Anything, mock.Anything).Return(tp.NewNonRetryableApplicationError("core gRPC failed precondition", swe.ErrTypeNICoFailedPrecondition, errors.New("core gRPC failed precondition")))

	tscWithCoreGRPCError.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		"DeleteVpcPrefix", mock.Anything).Return(wrunWithCoreGRPCError, nil)

	tscWithCoreGRPCError.Mock.On("TerminateWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything).Return(nil)

	// Temporal workflow success mocking
	tempClient := &tmocks.Client{}
	scp := sc.NewClientPool(tcfg)
	scp.IDClientMap[site.ID.String()] = tsc
	scp.IDClientMap[site2.ID.String()] = tsc

	wid := "test-workflow-id"
	wrun := &tmocks.WorkflowRun{}
	wrun.On("GetID").Return(wid)
	wrun.On("GetRunID").Return("test-delete-run-id")

	wrun.Mock.On("Get", mock.Anything, mock.Anything).Return(nil)

	tempClient.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		mock.AnythingOfType("func(internal.Context, uuid.UUID, uuid.UUID) error"), mock.AnythingOfType("uuid.UUID"),
		mock.AnythingOfType("uuid.UUID")).Return(wrun, nil)

	tsc.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
		"DeleteVpcPrefix", mock.Anything).Return(wrun, nil)

	ipb1 := testIPBlockBuildIPBlock(t, dbSession, "test-ip-block-1", site, ip, &tn1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	parentPref1, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb1.Prefix, ipb1.PrefixLength, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String())
	assert.Nil(t, err)
	assert.NotNil(t, parentPref1)

	ipb2 := testIPBlockBuildIPBlock(t, dbSession, "test-ip-block-2", site2, ip2, &tn2.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	_, err = ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb2.Prefix, ipb2.PrefixLength, ipb2.RoutingType, ipb2.InfrastructureProviderID.String(), ipb2.SiteID.String())
	assert.Nil(t, err)

	ipbFG := testIPBlockBuildIPBlock(t, dbSession, "test-ip-block-full-grant", site, ip, &tn1.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.170.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	_, err = ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbFG.Prefix, ipbFG.PrefixLength, ipbFG.RoutingType, ipbFG.InfrastructureProviderID.String(), ipbFG.SiteID.String())
	assert.Nil(t, err)

	prefixLen := 24

	okBody, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "test-vpc-prefix-1", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(prefixLen)})
	assert.Nil(t, err)

	okBody2, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "test-vpc-prefix-2", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(prefixLen)})
	assert.Nil(t, err)
	okBody3, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "test-vpc-prefix-3", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipb1.ID.String()), PrefixLength: cutil.GetPtr(prefixLen)})
	assert.Nil(t, err)

	okBodyFG, err := json.Marshal(model.APIVpcPrefixCreateRequest{Name: "test-vpc-prefix-full-grant", VpcID: vpc1.ID.String(), IPBlockID: cutil.GetPtr(ipbFG.ID.String()), PrefixLength: cutil.GetPtr(ipbFG.PrefixLength)})
	assert.Nil(t, err)

	vpcp1 := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg1, okBody)
	timeoutOriginal, err = cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(vpcp1.ID), nil)
	require.NoError(t, err)
	timeoutOriginalDetails, _, err = cdbm.NewStatusDetailDAO(dbSession).GetAll(ctx, nil,
		cdbm.StatusDetailFilterInput{EntityIDs: []string{vpcp1.ID}}, paginator.PageInput{})
	require.NoError(t, err)

	vpcp2 := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg1, okBody2)
	vpcp2ID := uuid.MustParse(vpcp2.ID)
	vpcp3 := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg1, okBody3)
	vpcp3ID := uuid.MustParse(vpcp3.ID)

	vpcp1FG := testCreateVpcPrefix(t, dbSession, scp, ipamStorage, tnu, tnOrg1, okBodyFG)
	fullGrantBlock, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, ipbFG.ID, nil)
	require.NoError(t, err)
	require.True(t, fullGrantBlock.FullGrant, "the deletion fixture must occupy the whole block")

	ins1 := common.TestBuildInstance(t, dbSession, "test-instance-1", tn1.ID, ip.ID, site.ID, it1.ID, vpc1.ID, cutil.GetPtr(m1.ID), os1.ID)
	dualStackInterface := common.TestBuildInterface(t, dbSession, ins1.ID, nil, &vpcp2ID, true, nil, nil, nil, cutil.GetPtr(cdbm.InterfaceStatusReady), tnu)
	_, err = cdbm.NewInterfaceDAO(dbSession).Update(ctx, nil, cdbm.InterfaceUpdateInput{
		InterfaceID:          dualStackInterface.ID,
		SecondaryVpcPrefixID: &vpcp3ID,
	})
	require.NoError(t, err)

	tenantChild := testVpcPrefixBuildTenantChild(t, dbSession, site, ip, tn1, vpc1, tnu, "tenant-child", cdbm.VpcPrefixStatusReady)

	// OTEL Spanner configuration
	ctx = common.TestCommonTraceProviderSetup(t, ctx)

	// Both timeout sources must release the transaction before terminating the exact run.
	checkTimeout := func(t *testing.T) {
		tscWithTimeout.AssertNumberOfCalls(t, "TerminateWorkflow", 1)
		_, inheritedDeadline := ctx.Deadline()
		require.False(t, inheritedDeadline, "the handler must supply the workflow deadline")
		require.NotNil(t, timeoutStartContext)
		require.Same(t, timeoutStartContext, timeoutWaitContext)
		require.True(t, timeoutStartBounded)
		require.Greater(t, timeoutStartBudget, cutil.WorkflowExecutionTimeout,
			"the caller must leave time to receive the server's execution timeout")
		require.LessOrEqual(t, timeoutStartBudget, cutil.WorkflowContextTimeout)
		require.Equal(t, cutil.WorkflowExecutionTimeout, timeoutOptions.WorkflowExecutionTimeout)
		require.NoError(t, timeoutTerminationErr)
		require.True(t, timeoutTerminationBounded)
		require.Positive(t, timeoutTerminationBudget)
		require.LessOrEqual(t, timeoutTerminationBudget, cutil.WorkflowContextNewAfterTimeout)
		require.Equal(t, "workflow-with-timeout", timeoutTerminationTarget)
		require.Equal(t, "run-with-timeout", timeoutTerminationRun)
		require.NoError(t, timeoutReadErr)
		require.NotNil(t, timeoutStored)
		require.Equal(t, timeoutOriginal.Status, timeoutStored.Status)
		require.Equal(t, timeoutOriginal.Updated, timeoutStored.Updated)
		require.NoError(t, timeoutDetailReadErr)
		require.ElementsMatch(t, timeoutOriginalDetails, timeoutStoredDetails)
		require.NoError(t, timeoutBeginErr)
		require.NoError(t, timeoutLockErr)
		require.NoError(t, timeoutEndErr)
	}

	tests := []struct {
		name               string
		reqOrgName         string
		user               *cdbm.User
		id                 string
		allocation         *model.APIAllocation
		expectedErr        bool
		expectedStatus     int
		expectedErrorMsg   *string
		deleteInstanceID   *uuid.UUID
		deleteVpcPrefixID  *uuid.UUID
		holdParentLock     bool
		verifyChildSpanner bool
		tClient            *tmocks.Client
		clientPool         *sc.ClientPool
		lockIPBlock        bool
		workflowError      error
		requestContext     context.Context
		check              func(*testing.T)
	}{
		{
			name:           "error when user not found in request context",
			reqOrgName:     tnOrg1,
			user:           nil,
			id:             vpcp1.ID,
			expectedErr:    true,
			expectedStatus: http.StatusInternalServerError,
		},
		{
			name:           "error when user not found in org",
			reqOrgName:     "SomeOrg",
			user:           tnu,
			id:             vpcp1.ID,
			expectedErr:    true,
			expectedStatus: http.StatusForbidden,
		},
		{
			name:           "error when vpcprefix id is invalid uuid",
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
			id:             vpcp1.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		{
			name:           "error when specified vpcprefix doesnt exist",
			reqOrgName:     tnOrg1,
			user:           tnu,
			id:             uuid.New().String(),
			expectedErr:    true,
			expectedStatus: http.StatusNotFound,
		},
		{
			name:           "error when vpcprefix tenant does not match org",
			reqOrgName:     tnOrg2,
			user:           tnu,
			id:             vpcp1.ID,
			expectedErr:    true,
			expectedStatus: http.StatusBadRequest,
		},
		// A start timeout must not attempt termination without an identified workflow run.
		{
			name:             "workflow start timeout rolls back without termination",
			reqOrgName:       tnOrg1,
			user:             tnu,
			id:               vpcp1.ID,
			expectedErr:      true,
			expectedStatus:   http.StatusInternalServerError,
			expectedErrorMsg: cutil.GetPtr("Failed to start sync workflow to delete VPC prefix on Site: context deadline exceeded"),
			clientPool:       scpWithStartError,
			tClient:          tscWithStartError,
			check: func(t *testing.T) {
				tscWithStartError.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
				tscWithStartError.AssertNotCalled(t, "TerminateWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything)
				stored, err := cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, timeoutOriginal.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, timeoutOriginal.Status, stored.Status)
				assert.Equal(t, timeoutOriginal.Updated, stored.Updated)
				details, _, err := cdbm.NewStatusDetailDAO(dbSession).GetAll(ctx, nil,
					cdbm.StatusDetailFilterInput{EntityIDs: []string{vpcp1.ID}}, paginator.PageInput{})
				require.NoError(t, err)
				assert.ElementsMatch(t, timeoutOriginalDetails, details)
			},
		},
		// A server execution timeout retains the same rollback and cleanup contract as local expiry.
		{
			name:               "Temporal workflow timeout rolls back before termination",
			expectedErrorMsg:   cutil.GetPtr("Failed to perform VPCPrefix DeleteVpcPrefix - timeout occurred executing workflow on Site"),
			reqOrgName:         tnOrg1,
			user:               tnu,
			id:                 vpcp1.ID,
			expectedErr:        true,
			expectedStatus:     http.StatusInternalServerError,
			verifyChildSpanner: true,
			clientPool:         scpWithTimeout,
			tClient:            tscWithTimeout,
			workflowError:      tp.NewTimeoutError(enums.TIMEOUT_TYPE_START_TO_CLOSE, nil, nil),
			check:              checkTimeout,
		},
		// Local waiting can expire without a server timeout response and still needs exact-run cleanup.
		{
			name:               "local workflow deadline rolls back before termination",
			expectedErrorMsg:   cutil.GetPtr("Failed to perform VPCPrefix DeleteVpcPrefix - timeout occurred executing workflow on Site"),
			reqOrgName:         tnOrg1,
			user:               tnu,
			id:                 vpcp1.ID,
			expectedErr:        true,
			expectedStatus:     http.StatusInternalServerError,
			verifyChildSpanner: true,
			clientPool:         scpWithTimeout,
			tClient:            tscWithTimeout,
			workflowError:      context.DeadlineExceeded,
			check:              checkTimeout,
		},
		// An unrelated Get error still needs exact-run termination when the caller canceled its wait.
		{
			name:             "canceled workflow context terminates despite unrelated wait error",
			expectedErrorMsg: cutil.GetPtr("Failed to perform VPCPrefix DeleteVpcPrefix - timeout occurred executing workflow on Site"),
			reqOrgName:       tnOrg1,
			user:             tnu,
			id:               vpcp1.ID,
			expectedErr:      true,
			expectedStatus:   http.StatusInternalServerError,
			clientPool:       scpWithCancellation,
			tClient:          tscWithCancellation,
			requestContext:   cancelRequestCtx,
			check: func(t *testing.T) {
				require.ErrorIs(t, canceledWaitErr, context.Canceled)
				require.NoError(t, canceledTerminationErr)
				tscWithCancellation.AssertNumberOfCalls(t, "TerminateWorkflow", 1)
				tscWithCancellation.AssertCalled(t, "TerminateWorkflow", mock.Anything,
					"workflow-with-cancellation", "run-with-cancellation", mock.Anything)

				// Parent cancellation may roll back asynchronously. Observe eventual rollback with
				// a live context, without asserting that the lock was free at termination time.
				observeCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
				defer cancel()
				tx, err := cdb.BeginTx(observeCtx, dbSession, nil)
				require.NoError(t, err)
				defer func() { assert.NoError(t, tx.Rollback()) }()
				// Nonblocking attempts let the observation context bound SQL and retry backoff.
				require.NoError(t, tx.TryAcquireAdvisoryLock(observeCtx,
					cdbm.TenantIPBlockLockID(timeoutOriginal.TenantID, *timeoutOriginal.IPBlockID),
					&cdb.LockRetryOptions{Retries: cutil.GetPtr(0)}))
				stored, err := cdbm.NewVpcPrefixDAO(dbSession).GetByID(observeCtx, tx, timeoutOriginal.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, timeoutOriginal.Status, stored.Status)
				assert.Equal(t, timeoutOriginal.Updated, stored.Updated)
				details, _, err := cdbm.NewStatusDetailDAO(dbSession).GetAll(observeCtx, tx,
					cdbm.StatusDetailFilterInput{EntityIDs: []string{vpcp1.ID}}, paginator.PageInput{})
				require.NoError(t, err)
				assert.ElementsMatch(t, timeoutOriginalDetails, details)
			},
		},
		{
			name:               "error when Temporal workflow core gRPC precondition error occurs",
			reqOrgName:         tnOrg1,
			user:               tnu,
			id:                 vpcp1.ID,
			expectedErr:        true,
			expectedStatus:     http.StatusPreconditionFailed,
			verifyChildSpanner: true,
			clientPool:         scpWithCoreGRPCError,
			tClient:            tscWithCoreGRPCError,
		},
		{
			name:             "error when VPC Prefix is used by an Instance Interface",
			reqOrgName:       tnOrg1,
			user:             tnu,
			id:               vpcp2.ID,
			expectedErr:      true,
			expectedStatus:   http.StatusBadRequest,
			expectedErrorMsg: cutil.GetPtr("VPC Prefix is being used by one or more Instances and cannot be deleted"),
		},
		{
			name:             "error when VPC Prefix is used as a secondary dual-stack prefix",
			reqOrgName:       tnOrg1,
			user:             tnu,
			id:               vpcp3.ID,
			expectedErr:      true,
			expectedStatus:   http.StatusBadRequest,
			expectedErrorMsg: cutil.GetPtr("VPC Prefix is being used by one or more Instances and cannot be deleted"),
		},
		// Deletion shares the allocation key and must request exclusive access.
		{
			name:             "error when the Tenant IP Block has a shared lock",
			reqOrgName:       tnOrg1,
			user:             tnu,
			id:               vpcp1.ID,
			expectedErr:      true,
			expectedStatus:   http.StatusInternalServerError,
			expectedErrorMsg: cutil.GetPtr("Failed to delete VPC Prefix, DB lock error"),
			lockIPBlock:      true,
		},
		{
			name:               "success when deleting VPC Prefix",
			reqOrgName:         tnOrg1,
			user:               tnu,
			id:                 vpcp1.ID,
			expectedErr:        false,
			expectedStatus:     http.StatusAccepted,
			verifyChildSpanner: true,
		},
		{
			name:           "success when deleting VPC Prefix with full grant",
			reqOrgName:     tnOrg1,
			user:           tnu,
			id:             vpcp1FG.ID,
			expectedErr:    false,
			expectedStatus: http.StatusAccepted,
			check: func(t *testing.T) {
				// DELETE only requests Site deletion; inventory cleanup returns the full grant later.
				block, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, ipbFG.ID, nil)
				require.NoError(t, err)
				assert.True(t, block.FullGrant)
			},
		},
		{
			name: "sibling deletion holds the tenant root lock", reqOrgName: tnOrg1, user: tnu, id: tenantChild.ID.String(),
			expectedErr: true, expectedStatus: http.StatusConflict, expectedErrorMsg: cutil.GetPtr(tenantIPBlockLockConflictMessage), holdParentLock: true,
		},
		{
			name: "deletes tenant child with creation disabled after lock release", reqOrgName: tnOrg1, user: tnu, id: tenantChild.ID.String(),
			expectedStatus: http.StatusAccepted,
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

			requestCtx := ctx
			if tc.requestContext != nil {
				requestCtx = tc.requestContext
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

			var before *cdbm.VpcPrefix
			var noSiteCalls *tmocks.Client
			if tc.workflowError != nil {
				timeoutCause = tc.workflowError
				// Each timeout row must prove its own termination, including when run alone.
				tscWithTimeout.Calls = nil
			}
			if tc.lockIPBlock {
				var readErr error
				before, readErr = cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(tc.id), nil)
				require.NoError(t, readErr)
				lockingTx, lockErr := cdb.BeginTx(ctx, dbSession, nil)
				require.NoError(t, lockErr)
				defer func() { assert.NoError(t, lockingTx.Rollback()) }()
				require.NoError(t, lockingTx.TryAcquireSharedAdvisoryLock(ctx, cdbm.TenantIPBlockLockID(before.TenantID, *before.IPBlockID), nil))
				noSiteCalls = &tmocks.Client{}
				clientPool = sc.NewClientPool(tcfg)
				clientPool.IDClientMap[site.ID.String()] = noSiteCalls
			}

			dsh := DeleteVpcPrefixHandler{
				dbSession: dbSession,
				tc:        tClient,
				scp:       clientPool,
				cfg:       cfg,
			}
			if tc.holdParentLock {
				lock, err := cdb.BeginTx(ctx, dbSession, nil)
				require.NoError(t, err)
				t.Cleanup(func() { require.NoError(t, lock.Rollback()) })
				parent, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, lock, *tenantChild.IPBlockID, nil)
				require.NoError(t, err)
				require.NoError(t, lock.AcquireAdvisoryLock(ctx, cdbm.SitePrefixIPBlockLockID(*parent.SitePrefixID), false))
			}
			err := dsh.Handle(ec)
			assert.Nil(t, err)

			assert.Equal(t, tc.expectedErr, rec.Code != http.StatusAccepted)
			assert.Equal(t, tc.expectedStatus, rec.Code)
			if tc.check != nil {
				tc.check(t)
			}

			if tc.lockIPBlock {
				// Refusal leaves both status and Site untouched; the later success case deletes this row.
				after, readErr := cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, before.ID, nil)
				require.NoError(t, readErr)
				assert.Equal(t, before.Status, after.Status)
				assert.Equal(t, before.Updated, after.Updated)
				noSiteCalls.AssertNotCalled(t, "ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything)
			}

			if tc.expectedErr {
				if tc.expectedErrorMsg != nil {
					assert.Contains(t, rec.Body.String(), *tc.expectedErrorMsg)
				}
			} else {
				vpDAO := cdbm.NewVpcPrefixDAO(dbSession)
				id1, err := uuid.Parse(tc.id)
				assert.Nil(t, err)
				usb, err := vpDAO.GetByID(ctx, nil, id1, nil)
				assert.Nil(t, err)
				assert.Equal(t, cdbm.VpcPrefixStatusDeleting, usb.Status)
			}

			if tc.verifyChildSpanner {
				span := oteltrace.SpanFromContext(ec.Request().Context())
				assert.True(t, span.SpanContext().IsValid())
			}
		})
	}
}
