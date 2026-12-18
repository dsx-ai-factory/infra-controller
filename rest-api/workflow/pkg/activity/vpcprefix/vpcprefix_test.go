// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package vpcprefix

import (
	"bytes"
	"context"
	"database/sql"
	"errors"
	"fmt"
	"reflect"
	"strings"
	"testing"
	"testing/synctest"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cdbu "github.com/NVIDIA/infra-controller/rest-api/db/pkg/util"
	cipam "github.com/NVIDIA/infra-controller/rest-api/ipam"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	sc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/queue"
	cwu "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
	"github.com/uptrace/bun/extra/bundebug"
	"go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/google/uuid"

	"github.com/NVIDIA/infra-controller/rest-api/workflow/internal/config"

	"os"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	"go.temporal.io/sdk/testsuite"
)

// testVpcPrefixResizeContext limits the resize hook to one inventory call.
type testVpcPrefixResizeContext struct{}

// testVpcPrefixResizeHook replaces the selected block before acquisition and records its locked reload.
type testVpcPrefixResizeHook struct {
	lockID   uint64
	blockID  uuid.UUID
	resize   func() error
	applied  bool
	err      error
	reloaded *cdbm.IPBlock
}

// BeforeQuery applies the resize before inventory takes the shared allocation key.
// The test checks its result after the inventory transaction has unwound.
func (h *testVpcPrefixResizeHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if ctx.Value(testVpcPrefixResizeContext{}) == h && !h.applied && strings.Contains(event.Query, fmt.Sprintf("pg_try_advisory_xact_lock(%d)", h.lockID)) {
		h.applied = true
		h.err = h.resize()
	}
	return ctx
}

// AfterQuery records the importer's successful block reload, excluding fixture and verification reads.
func (h *testVpcPrefixResizeHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	if ctx.Value(testVpcPrefixResizeContext{}) != h || !h.applied || event.Err != nil || event.Model == nil {
		return
	}
	if _, ok := event.IQuery.(*bun.SelectQuery); !ok {
		return
	}
	block, ok := event.Model.Value().(*cdbm.IPBlock)
	if ok && block.ID == h.blockID {
		snapshot := *block
		h.reloaded = &snapshot
	}
}

// testVpcPrefixCleanupLockContext limits the lock probe to one cleanup call.
type testVpcPrefixCleanupLockContext struct{}

// testVpcPrefixCleanupLockHook records whether cleanup holds the allocation key when it reloads the row.
type testVpcPrefixCleanupLockHook struct {
	dbSession *cdb.Session
	prefixID  uuid.UUID
	lockID    uint64
	observed  bool
	err       error
}

// BeforeQuery preserves the context so the probe runs only after the row is scanned.
func (h *testVpcPrefixCleanupLockHook) BeforeQuery(ctx context.Context, _ *bun.QueryEvent) context.Context {
	return ctx
}

// AfterQuery probes the key from another transaction at the successful GetByID reload.
// Assertions wait until the cleanup transaction unwinds.
func (h *testVpcPrefixCleanupLockHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	if ctx.Value(testVpcPrefixCleanupLockContext{}) != h || h.observed || event.Err != nil || event.Model == nil {
		return
	}
	if _, ok := event.IQuery.(*bun.SelectQuery); !ok {
		return
	}
	prefix, ok := event.Model.Value().(*cdbm.VpcPrefix)
	if !ok || prefix.ID != h.prefixID {
		return
	}
	h.observed = true
	h.err = cdb.WithTx(ctx, h.dbSession, func(tx *cdb.Tx) error {
		// A single nonblocking attempt is enough to prove the lock is already held.
		return tx.TryAcquireAdvisoryLock(ctx, h.lockID, &cdb.LockRetryOptions{Retries: cutil.GetPtr(1)})
	})
}

// testTemporalSiteClientPool Building site client pool
func testTemporalSiteClientPool(t *testing.T) *sc.ClientPool {

	keyPath, certPath := config.SetupTestCerts(t)
	defer os.Remove(keyPath)
	defer os.Remove(certPath)

	cfg := config.NewConfig()
	cfg.SetTemporalCertPath(certPath)
	cfg.SetTemporalKeyPath(keyPath)
	cfg.SetTemporalCaPath(certPath)

	tcfg, err := cfg.GetTemporalConfig()
	assert.NoError(t, err)

	tSiteClientPool := sc.NewClientPool(tcfg)
	return tSiteClientPool
}

func testVpcPrefixInitDB(t *testing.T) *cdb.Session {
	dbSession := cdbu.GetTestDBSession(t, false)
	dbSession.DB.AddQueryHook(bundebug.NewQueryHook(
		bundebug.WithEnabled(false),
		bundebug.FromEnv("BUNDEBUG"),
	))
	return dbSession
}

func testVPCPrefixSetupSchema(t *testing.T, dbSession *cdb.Session) {
	// create Infrastructure Provider table
	err := dbSession.DB.ResetModel(context.Background(), (*cdbm.InfrastructureProvider)(nil))
	assert.Nil(t, err)
	// create Site table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Site)(nil))
	assert.Nil(t, err)
	// create Tenant table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Tenant)(nil))
	assert.Nil(t, err)
	// create User table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.User)(nil))
	assert.Nil(t, err)
	// create Allocation table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Allocation)(nil))
	assert.Nil(t, err)
	// create Status Details table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.StatusDetail)(nil))
	assert.Nil(t, err)
	require.NoError(t, dbSession.DB.ResetModel(context.Background(),
		(*cdbm.NVLinkLogicalPartition)(nil), (*cdbm.NetworkSecurityGroup)(nil), (*cdbm.IPBlock)(nil)))
	// create VPC table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Vpc)(nil))
	assert.Nil(t, err)
	// create VPCPrefix table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.VpcPrefix)(nil))
	assert.Nil(t, err)
	// ensure the shared IPAM schema exists even when another package reset the test DB
	ipamDB := cipam.NewBunStorage(dbSession.DB, nil)
	err = ipamDB.ApplyDbSchema()
	require.NoError(t, err)
}

// testVPCSiteBuildInfrastructureProvider Building Infra Provider in DB
func testVPCSiteBuildInfrastructureProvider(t *testing.T, dbSession *cdb.Session, name string, org string, user *cdbm.User) *cdbm.InfrastructureProvider {
	ipDAO := cdbm.NewInfrastructureProviderDAO(dbSession)

	ip, err := ipDAO.Create(context.Background(), nil, cdbm.InfrastructureProviderCreateInput{
		Name:        name,
		DisplayName: cutil.GetPtr("Test Provider"),
		Org:         org,
		CreatedBy:   user.ID,
	})
	assert.Nil(t, err)

	return ip
}

// testVPCBuildSite Building Site in DB
func testVPCBuildSite(t *testing.T, dbSession *cdb.Session, ip *cdbm.InfrastructureProvider, name string, user *cdbm.User) *cdbm.Site {
	stDAO := cdbm.NewSiteDAO(dbSession)

	st, err := stDAO.Create(context.Background(), nil, cdbm.SiteCreateInput{
		Name:                        name,
		DisplayName:                 cutil.GetPtr("Test Site"),
		Description:                 cutil.GetPtr("Test Site Description"),
		Org:                         ip.Org,
		InfrastructureProviderID:    ip.ID,
		SiteControllerVersion:       cutil.GetPtr("1.0.0"),
		SiteAgentVersion:            cutil.GetPtr("1.0.0"),
		RegistrationToken:           cutil.GetPtr("1234-5678-9012-3456"),
		RegistrationTokenExpiration: cutil.GetPtr(cdb.GetCurTime()),
		IsInfinityEnabled:           false,
		IsSerialConsoleEnabled:      false,
		Status:                      cdbm.SiteStatusPending,
		CreatedBy:                   user.ID,
	})
	assert.Nil(t, err)

	return st
}

// testVPCBuildTenant Building Tenant in DB
func testVPCBuildTenant(t *testing.T, dbSession *cdb.Session, name string, org string, user *cdbm.User) *cdbm.Tenant {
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

// testVPCBuildUser Building User in DB
func testVPCBuildUser(t *testing.T, dbSession *cdb.Session, starfleetID string, org string, roles []string) *cdbm.User {
	uDAO := cdbm.NewUserDAO(dbSession)

	u, err := uDAO.Create(context.Background(), nil, cdbm.UserCreateInput{
		AuxiliaryID: nil,
		StarfleetID: &starfleetID,
		Email:       cutil.GetPtr("jdoe@test.com"),
		FirstName:   cutil.GetPtr("John"),
		LastName:    cutil.GetPtr("Doe"),
		OrgData: cdbm.OrgData{
			org: cdbm.Org{
				ID:      123,
				Name:    org,
				OrgType: "ENTERPRISE",
				Roles:   roles,
			},
		},
	})
	assert.Nil(t, err)

	return u
}

// testVPCSiteBuildAllocation Building Site Allocation in DB
func testVPCSiteBuildAllocation(t *testing.T, dbSession *cdb.Session, st *cdbm.Site, tn *cdbm.Tenant, name string, user *cdbm.User) *cdbm.Allocation {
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

// testVPCBuildVPC Building VPC in DB
func testVPCBuildVPC(t *testing.T, dbSession *cdb.Session, name string, ip *cdbm.InfrastructureProvider, tn *cdbm.Tenant, st *cdbm.Site, controllerID *uuid.UUID, lb map[string]string, user *cdbm.User, status string) *cdbm.Vpc {
	vpcDAO := cdbm.NewVpcDAO(dbSession)

	input := cdbm.VpcCreateInput{
		ID:                        controllerID,
		Name:                      name,
		Description:               cutil.GetPtr("Test VPC"),
		Org:                       tn.Org,
		InfrastructureProviderID:  ip.ID,
		TenantID:                  tn.ID,
		SiteID:                    st.ID,
		NetworkVirtualizationType: cutil.GetPtr(cdbm.VpcEthernetVirtualizer),
		ControllerVpcID:           controllerID,
		Labels:                    lb,
		Status:                    status,
		CreatedBy:                 *user,
	}

	vpc, err := vpcDAO.Create(context.Background(), nil, input)
	assert.Nil(t, err)

	return vpc
}

// testVPCPrefixBuildIPBlock Building IPBlock in DB
func testVPCPrefixBuildIPBlock(t *testing.T, dbSession *cdb.Session, name string, site *cdbm.Site, ip *cdbm.InfrastructureProvider, tenantID *uuid.UUID, routingType, prefix string, blockSize int, protocolVersion string, fullGrant bool, status string, user *cdbm.User) *cdbm.IPBlock {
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

func testVPCBuildVPCPrefix(t *testing.T, dbSession *cdb.Session, name string, st *cdbm.Site, tenant *cdbm.Tenant, vpcID uuid.UUID, ipv4BlockID *uuid.UUID, prefix *string, prefixLength *int, status string, user *cdbm.User) *cdbm.VpcPrefix {
	vpcPrefixDAO := cdbm.NewVpcPrefixDAO(dbSession)

	vpcprefix, err := vpcPrefixDAO.Create(context.Background(), nil, cdbm.VpcPrefixCreateInput{Name: name, TenantOrg: tenant.Org, SiteID: st.ID, VpcID: vpcID, TenantID: tenant.ID, IpBlockID: ipv4BlockID, Prefix: *prefix, PrefixLength: *prefixLength, Status: status, CreatedBy: user.ID})
	assert.Nil(t, err)

	return vpcprefix
}

func TestManageVpcPrefix_UpdateVpcPrefixesInDB(t *testing.T) {
	ctx := context.Background()

	dbSession := testVpcPrefixInitDB(t)
	defer dbSession.Close()

	testVPCPrefixSetupSchema(t, dbSession)

	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)

	ipOrg := "test-provider-org"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := testVPCBuildUser(t, dbSession, uuid.NewString(), ipOrg, ipRoles)
	ip := testVPCSiteBuildInfrastructureProvider(t, dbSession, "test-provider", ipOrg, ipu)

	tnOrg := "test-tenant-org"
	tnRoles := []string{"FORGE_TENANT_ADMIN"}

	tnu := testVPCBuildUser(t, dbSession, uuid.NewString(), tnOrg, tnRoles)
	tn := testVPCBuildTenant(t, dbSession, "test-tenant", tnOrg, tnu)

	st := testVPCBuildSite(t, dbSession, ip, "test-site", ipu)
	st2 := testVPCBuildSite(t, dbSession, ip, "test-site-2", ipu)
	st3 := testVPCBuildSite(t, dbSession, ip, "test-site-3", ipu)

	vpc1 := testVPCBuildVPC(t, dbSession, "test-vpc-1", ip, tn, st, cutil.GetPtr(uuid.New()), nil, tnu, cdbm.VpcStatusReady)

	ipb1 := testVPCPrefixBuildIPBlock(t, dbSession, "testipb", st, ip, &tn.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, tnu)
	assert.NotNil(t, ipb1)

	_, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb1.Prefix, ipb1.PrefixLength, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String())
	assert.Nil(t, err)

	vpcPrefix1 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-1", st, tn, vpc1.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tnu)

	vpc2 := testVPCBuildVPC(t, dbSession, "test-vpc-2", ip, tn, st, cutil.GetPtr(uuid.New()), nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix2 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-2", st, tn, vpc2.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tnu)

	vpc3 := testVPCBuildVPC(t, dbSession, "test-vpc-3", ip, tn, st, cutil.GetPtr(uuid.New()), nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix3 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-3", st, tn, vpc3.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusDeleting, tnu)

	vpc4 := testVPCBuildVPC(t, dbSession, "test-vpc-4", ip, tn, st, cutil.GetPtr(uuid.New()), nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix4 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-4", st, tn, vpc4.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusDeleting, tnu)

	// VPC Prefix 5 and 6 are missing and will be deleted
	prefix5, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, ipamStorage, ipb1, 28)
	assert.NoError(t, err)
	_, prefix5Len, err := ipam.ParseCidrIntoPrefixAndBlockSize(prefix5.Cidr)
	assert.NoError(t, err)

	vpc5 := testVPCBuildVPC(t, dbSession, "test-vpc-5", ip, tn, st, cutil.GetPtr(uuid.New()), nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix5 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-5", st, tn, vpc5.ID, &ipb1.ID, &prefix5.Cidr, &prefix5Len, cdbm.VpcPrefixStatusDeleting, tnu)
	vpcPrefix5.IPBlock = ipb1

	prefix6, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, ipamStorage, ipb1, 28)
	assert.NoError(t, err)
	_, prefix6Len, err := ipam.ParseCidrIntoPrefixAndBlockSize(prefix6.Cidr)
	assert.NoError(t, err)

	vpc6 := testVPCBuildVPC(t, dbSession, "test-vpc-6", ip, tn, st, nil, nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix6 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-6", st, tn, vpc6.ID, &ipb1.ID, &prefix6.Cidr, &prefix6Len, cdbm.VpcPrefixStatusDeleting, tnu)
	vpcPrefix6.IPBlock = ipb1

	vpc7 := testVPCBuildVPC(t, dbSession, "test-vpc-7", ip, tn, st, cutil.GetPtr(uuid.New()), nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix7 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-7", st, tn, vpc7.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tnu)

	// Set created earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE vpc_prefix SET created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), vpcPrefix7.ID.String())
	assert.NoError(t, err)

	vpc8 := testVPCBuildVPC(t, dbSession, "test-vpc-8", ip, tn, st, cutil.GetPtr(uuid.New()), nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix8 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-8", st, tn, vpc8.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tnu)

	vpc9 := testVPCBuildVPC(t, dbSession, "test-vpc-9", ip, tn, st, nil, nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix9 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-9", st, tn, vpc9.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tnu)

	vpc10 := testVPCBuildVPC(t, dbSession, "test-vpc-10", ip, tn, st, nil, nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix10 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-10", st, tn, vpc10.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusDeleting, tnu)

	vpc11 := testVPCBuildVPC(t, dbSession, "test-vpc-11", ip, tn, st, cutil.GetPtr(uuid.New()), nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix11 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-11", st, tn, vpc11.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tnu)

	vpc12 := testVPCBuildVPC(t, dbSession, "test-vpc-12", ip, tn, st, cutil.GetPtr(uuid.New()), nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix12 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-12", st, tn, vpc12.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusProvisioning, tnu)

	vpc13 := testVPCBuildVPC(t, dbSession, "test-vpc-13", ip, tn, st, cutil.GetPtr(uuid.New()), nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix13 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-13", st, tn, vpc13.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tnu)

	vpc14 := testVPCBuildVPC(t, dbSession, "test-vpc-14", ip, tn, st, cutil.GetPtr(uuid.New()), nil, tnu, cdbm.VpcStatusReady)
	vpcPrefix14 := testVPCBuildVPCPrefix(t, dbSession, "test-vpcprefix-14", st, tn, vpc14.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusDeleting, tnu)

	// Set created earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE vpc_prefix SET created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), vpcPrefix11.ID.String())
	assert.NoError(t, err)

	vpcPrefixDAO := cdbm.NewVpcPrefixDAO(dbSession)
	vpcPrefix8, err = vpcPrefixDAO.Update(ctx, nil, cdbm.VpcPrefixUpdateInput{VpcPrefixID: vpcPrefix8.ID, Status: cutil.GetPtr(cdbm.VpcStatusReady), IsMissingOnSite: cutil.GetPtr(true)})
	assert.NoError(t, err)

	tSiteClientPool := testTemporalSiteClientPool(t)
	assert.NotNil(t, tSiteClientPool)

	temporalsuit := testsuite.WorkflowTestSuite{}
	env := temporalsuit.NewTestWorkflowEnvironment()

	// Build VpcPrefix inventory that is paginated
	// Generate data for 34 VpcPrefix reported from Site Agent while Cloud has 38 VpcPrefixes
	pagedVpcPrefixes := []*cdbm.VpcPrefix{}
	pagedInvIds := []string{}

	for i := 0; i < 38; i++ {
		vpc := testVPCBuildVPC(t, dbSession, fmt.Sprintf("test-vpc-paged-%d", i), ip, tn, st3, cutil.GetPtr(uuid.New()), map[string]string{}, tnu, cdbm.VpcStatusReady)
		vpcPrefix := testVPCBuildVPCPrefix(t, dbSession, fmt.Sprintf("test-vpc-prefix-paged-%d", i), st3, tn, vpc.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tnu)
		// Update creation timestamp to be earlier than inventory processing interval
		_, err = dbSession.DB.Exec("UPDATE vpc_prefix SET created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval*2)), vpcPrefix.ID.String())
		assert.NoError(t, err)
		pagedVpcPrefixes = append(pagedVpcPrefixes, vpcPrefix)
		pagedInvIds = append(pagedInvIds, vpcPrefix.ID.String())
	}

	pagedCtrlVpcPrefixes := []*corev1.VpcPrefix{}
	for i := 0; i < 34; i++ {
		ctrlVpcPrefix := &corev1.VpcPrefix{
			Id:   &corev1.VpcPrefixId{Value: pagedVpcPrefixes[i].ID.String()},
			Name: pagedVpcPrefixes[i].Name,
		}
		pagedCtrlVpcPrefixes = append(pagedCtrlVpcPrefixes, ctrlVpcPrefix)
	}

	type fields struct {
		dbSession      *cdb.Session
		siteClientPool *sc.ClientPool
		env            *testsuite.TestWorkflowEnvironment
	}

	type args struct {
		ctx                context.Context
		siteID             uuid.UUID
		vpcPrefixInventory *corev1.VpcPrefixInventory
	}

	tests := []struct {
		name                string
		fields              fields
		args                args
		updatedVpcPrefix    *cdbm.VpcPrefix
		deletingVpcPrefixes []*cdbm.VpcPrefix
		readyVpcPrefixes    []*cdbm.VpcPrefix
		deletedVpcPrefixes  []*cdbm.VpcPrefix
		missingVpcPrefixes  []*cdbm.VpcPrefix
		restoredVpcPrefixes []*cdbm.VpcPrefix
		unpairedVpcPrefixes []*cdbm.VpcPrefix
		wantErr             bool
	}{
		{
			name: "test Vpc Prefix inventory processing error, non-existent Site",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: uuid.New(),
				vpcPrefixInventory: &corev1.VpcPrefixInventory{
					VpcPrefixes: []*corev1.VpcPrefix{},
				},
			},
			wantErr: true,
		},
		{
			name: "test Vpc Prefix inventory processing success",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st.ID,
				vpcPrefixInventory: &corev1.VpcPrefixInventory{
					VpcPrefixes: []*corev1.VpcPrefix{
						{
							Id:   &corev1.VpcPrefixId{Value: vpcPrefix1.ID.String()},
							Name: vpcPrefix1.ID.String(),
						},
						{
							Id:   &corev1.VpcPrefixId{Value: vpcPrefix2.ID.String()},
							Name: vpcPrefix2.ID.String(),
						},
						{
							Id:   &corev1.VpcPrefixId{Value: vpcPrefix3.ID.String()},
							Name: vpcPrefix3.ID.String(),
						},
						{
							Id:   &corev1.VpcPrefixId{Value: vpcPrefix4.ID.String()},
							Name: vpcPrefix4.ID.String(),
						},
						{
							Id:   &corev1.VpcPrefixId{Value: vpcPrefix8.ID.String()},
							Name: vpcPrefix8.ID.String(),
						},
						{
							Id:   &corev1.VpcPrefixId{Value: vpcPrefix9.ID.String()},
							Name: vpcPrefix9.ID.String(),
						},
						{
							Id:   &corev1.VpcPrefixId{Value: vpcPrefix10.ID.String()},
							Name: vpcPrefix10.ID.String(),
						},
						{
							Id:     &corev1.VpcPrefixId{Value: vpcPrefix12.ID.String()},
							Name:   vpcPrefix12.ID.String(),
							Status: &corev1.VpcPrefixStatus{TenantState: corev1.TenantState_READY},
						},
						{
							Id:     &corev1.VpcPrefixId{Value: vpcPrefix13.ID.String()},
							Name:   vpcPrefix13.ID.String(),
							Status: &corev1.VpcPrefixStatus{TenantState: corev1.TenantState_TERMINATING},
						},
						{
							Id:     &corev1.VpcPrefixId{Value: vpcPrefix14.ID.String()},
							Name:   vpcPrefix14.ID.String(),
							Status: &corev1.VpcPrefixStatus{TenantState: corev1.TenantState_TERMINATED},
						},
					},
				},
			},
			updatedVpcPrefix:    vpcPrefix12,
			deletingVpcPrefixes: []*cdbm.VpcPrefix{vpcPrefix3, vpcPrefix4, vpcPrefix10, vpcPrefix13, vpcPrefix14},
			deletedVpcPrefixes:  []*cdbm.VpcPrefix{vpcPrefix5, vpcPrefix6},
			missingVpcPrefixes:  []*cdbm.VpcPrefix{vpcPrefix7, vpcPrefix11},
			restoredVpcPrefixes: []*cdbm.VpcPrefix{vpcPrefix8},
			wantErr:             false,
		},
		{
			name: "test paged Vpc Prefix inventory processing, empty inventory",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st2.ID,
				vpcPrefixInventory: &corev1.VpcPrefixInventory{
					VpcPrefixes:     []*corev1.VpcPrefix{},
					Timestamp:       timestamppb.Now(),
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 1,
						TotalPages:  0,
						PageSize:    25,
						TotalItems:  0,
						ItemIds:     []string{},
					},
				},
			},
		},
		{
			name: "test paged Vpc Prefix inventory processing, first page",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st3.ID,
				vpcPrefixInventory: &corev1.VpcPrefixInventory{
					VpcPrefixes: pagedCtrlVpcPrefixes[0:10],
					Timestamp:   timestamppb.Now(),
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 1,
						TotalPages:  4,
						PageSize:    10,
						TotalItems:  34,
						ItemIds:     pagedInvIds[0:34],
					},
				},
			},
			readyVpcPrefixes: pagedVpcPrefixes[0:34],
		},
		{
			name: "test paged Vpc Prefix inventory processing, last page",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st3.ID,
				vpcPrefixInventory: &corev1.VpcPrefixInventory{
					VpcPrefixes: pagedCtrlVpcPrefixes[30:34],
					Timestamp:   timestamppb.Now(),
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 4,
						TotalPages:  4,
						PageSize:    10,
						TotalItems:  34,
						ItemIds:     pagedInvIds[0:34],
					},
				},
			},
			readyVpcPrefixes:   pagedVpcPrefixes[0:34],
			missingVpcPrefixes: pagedVpcPrefixes[34:38],
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mv := ManageVpcPrefix{
				dbSession:      tt.fields.dbSession,
				siteClientPool: tt.fields.siteClientPool,
			}

			err := mv.UpdateVpcPrefixesInDB(tt.args.ctx, tt.args.siteID, tt.args.vpcPrefixInventory)
			assert.Equal(t, tt.wantErr, err != nil)

			if tt.wantErr {
				return
			}

			vpcPrefixDAO := cdbm.NewVpcPrefixDAO(dbSession)
			// Check that VPC Prefix status was updated in DB
			if tt.updatedVpcPrefix != nil {
				updatedVPCPrefix, _ := vpcPrefixDAO.GetByID(ctx, nil, tt.updatedVpcPrefix.ID, nil)
				assert.Equal(t, cdbm.VpcPrefixStatusReady, updatedVPCPrefix.Status)
			}

			for _, vpcPrefix := range tt.readyVpcPrefixes {
				rv, _ := vpcPrefixDAO.GetByID(ctx, nil, vpcPrefix.ID, nil)
				assert.False(t, rv.IsMissingOnSite)
				assert.Equal(t, cdbm.VpcPrefixStatusReady, rv.Status)
			}

			for _, vpcPrefix := range tt.deletingVpcPrefixes {
				rv, _ := vpcPrefixDAO.GetByID(ctx, nil, vpcPrefix.ID, nil)
				assert.False(t, rv.IsMissingOnSite)
				assert.Equal(t, cdbm.VpcPrefixStatusDeleting, rv.Status)
			}

			for _, vpcPrefix := range tt.deletedVpcPrefixes {
				_, err = vpcPrefixDAO.GetByID(ctx, nil, vpcPrefix.ID, nil)
				require.Equal(t, cdb.ErrDoesNotExist, err, fmt.Sprintf("VPC Prefix %s should have been deleted", vpcPrefix.Name))

				// Check that corresponding IPAM entry was removed
				if vpcPrefix.IPBlock.PrefixLength != vpcPrefix.PrefixLength {
					ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
					ipamer := cipam.NewWithStorage(ipamStorage)
					ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(ctx, ipb1.RoutingType, ipb1.InfrastructureProviderID.String(), ipb1.SiteID.String()))
					pref := ipamer.PrefixFrom(ctx, vpcPrefix.Prefix)
					assert.Nil(t, pref)
				}
			}

			for _, vpcprefix := range tt.missingVpcPrefixes {
				uv, _ := vpcPrefixDAO.GetByID(ctx, nil, vpcprefix.ID, nil)
				assert.True(t, uv.IsMissingOnSite)
			}

			for _, vpcprefix := range tt.restoredVpcPrefixes {
				rv, _ := vpcPrefixDAO.GetByID(ctx, nil, vpcprefix.ID, nil)
				assert.False(t, rv.IsMissingOnSite)
				assert.Equal(t, cdbm.VpcPrefixStatusReady, rv.Status)
			}

		})
	}

	regressionTests := []struct {
		name string
		run  func(*testing.T)
	}{
		{
			name: "auto creates, replays, and restores VPC Prefixes",
			run:  testManageVpcPrefixUpdateVpcPrefixesInDBAutoCreatesAndRestores,
		},
		{
			name: "waits for one VPC to claim the reported controller ID",
			run:  testVpcPrefixRecoveryWaitsForVpc,
		},
		{
			name: "retries a mixed-parent page and recovers each child under its own root",
			run:  testMixedParentVpcPrefixRecovery,
		},
		{
			name: "batches operator roots and retries the failed batch",
			run:  testBatchedOperatorRootRecovery,
		},
		{
			name: "reports conflicting live inventory status and accepts a fresh observation",
			run:  testConcurrentVpcPrefixStatus,
		},
		{
			name: "updates tenant child status while a sibling deletion holds the parent lock",
			run:  testTenantVpcPrefixSiblingStatus,
		},
		{
			name: "preserves tenant child deletion and provider IPAM after root retirement",
			run:  testTenantVpcPrefixRetirement,
		},
		{
			name: "skips provider recovery when its grant retires after candidate selection",
			run:  testProviderVpcPrefixRecoveryAfterRetirement,
		},
		{
			name: "cleans up children of retired provider allocations",
			run:  testRetiredProviderVpcPrefixCleanup,
		},
		{
			name: "updates VPC Prefix name and labels from Site",
			run:  testManageVpcPrefixUpdateVpcPrefixesInDBUpdatesMetadataFromSite,
		},
	}
	for _, test := range regressionTests {
		t.Run(test.name, test.run)
	}
}

type tenantVpcPrefixFixture struct {
	session   *cdb.Session
	vpc       *cdbm.Vpc
	allocated *cdbm.IPBlock
	ipamer    cipam.Ipamer
	rootID    uuid.UUID
	childID   uuid.UUID
	child     *corev1.VpcPrefix
}

func newTenantVpcPrefixFixture(t *testing.T) tenantVpcPrefixFixture {
	t.Helper()
	ctx := context.Background()
	session := testVpcPrefixInitDB(t)
	t.Cleanup(session.Close)
	testVPCPrefixSetupSchema(t, session)
	user := testVPCBuildUser(t, session, uuid.NewString(), "provider", []string{"FORGE_PROVIDER_ADMIN"})
	provider := testVPCSiteBuildInfrastructureProvider(t, session, "provider", "provider", user)
	site := testVPCBuildSite(t, session, provider, "site", user)
	tenant := testVPCBuildTenant(t, session, "tenant", "tenant", user)
	controllerVpcID := uuid.New()
	vpc := testVPCBuildVPC(t, session, "vpc", provider, tenant, site, &controllerVpcID, nil, user, cdbm.VpcStatusReady)
	allocated := testVPCPrefixBuildIPBlock(t, session, "allocated", site, provider, &tenant.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.0.0", 16, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, user)
	storage := ipam.NewIpamStorage(session.DB, nil)
	_, err := ipam.CreateIpamEntryForIPBlock(ctx, storage, allocated.Prefix, allocated.PrefixLength, allocated.RoutingType, provider.ID.String(), site.ID.String())
	require.NoError(t, err)
	namespace := ipam.GetIpamNamespaceForIPBlock(ctx, allocated.RoutingType, provider.ID.String(), site.ID.String())
	ipamer := cipam.NewWithStorage(storage)
	ipamer.SetNamespace(namespace)

	rootID, childID := uuid.New(), uuid.New()
	child := &corev1.VpcPrefix{
		Id: &corev1.VpcPrefixId{Value: childID.String()}, VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
		SitePrefixId: &corev1.SitePrefixId{Value: rootID.String()},
		Config:       &corev1.VpcPrefixConfig{Prefix: "10.20.1.0/24"}, Status: &corev1.VpcPrefixStatus{TenantState: corev1.TenantState_READY},
	}
	return tenantVpcPrefixFixture{
		session: session, vpc: vpc, allocated: allocated, ipamer: ipamer,
		rootID: rootID, childID: childID, child: child,
	}
}

func (f tenantVpcPrefixFixture) publishRetiringRoot(t *testing.T) *cdbm.IPBlock {
	t.Helper()
	root, err := cdbm.NewIPBlockDAO(f.session).Create(context.Background(), nil, cdbm.IPBlockCreateInput{
		Name: "tenant-root", SiteID: f.vpc.SiteID, InfrastructureProviderID: f.vpc.InfrastructureProviderID, TenantID: &f.vpc.TenantID,
		SitePrefixID: &f.rootID, Managed: cutil.GetPtr(false), RoutingType: f.allocated.RoutingType,
		ProtocolVersion: f.allocated.ProtocolVersion, Prefix: "10.0.0.0", PrefixLength: 8, Status: cdbm.IPBlockStatusDeleting, CreatedBy: &f.vpc.CreatedBy,
	})
	require.NoError(t, err)
	return root
}

func isCoreLimitRequest(req grpcproxy.Request) bool {
	var version corev1.VersionRequest
	return req.FullMethod == corev1.Forge_Version_FullMethodName &&
		protojson.Unmarshal(req.RequestJSON, &version) == nil && version.GetDisplayConfig()
}

func mockVpcPrefixCoreLimit(t *testing.T, tc *tmocks.Client, limit uint32, calls int) *mock.Call {
	t.Helper()
	matches := mock.MatchedBy(isCoreLimitRequest)
	payload, err := protojson.Marshal(&corev1.BuildInfo{RuntimeConfig: &corev1.RuntimeConfig{MaxFindByIds: limit}})
	require.NoError(t, err)
	run := &tmocks.WorkflowRun{}
	run.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		args.Get(1).(*grpcproxy.Response).ResponseJSON = payload
	}).Return(nil).Times(calls)
	return tc.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, matches).Return(run, nil).Times(calls)
}

func testBatchedOperatorRootRecovery(t *testing.T) {
	ctx := context.Background()
	f := newTenantVpcPrefixFixture(t)
	inventory := &corev1.VpcPrefixInventory{}
	parents := map[string]*corev1.SitePrefix{}
	for i := range 3 {
		parentID := &corev1.SitePrefixId{Value: uuid.NewString()}
		parents[parentID.Value] = &corev1.SitePrefix{
			Id: parentID, Config: &corev1.SitePrefixConfig{Prefix: fmt.Sprintf("10.20.%d.0/24", i)},
			Status: &corev1.SitePrefixStatus{Authority: corev1.SitePrefixAuthority_SITE_PREFIX_AUTHORITY_OPERATOR_MANAGED},
		}
		inventory.VpcPrefixes = append(inventory.VpcPrefixes, &corev1.VpcPrefix{
			Id: &corev1.VpcPrefixId{Value: uuid.NewString()}, VpcId: f.child.VpcId, SitePrefixId: parentID,
			Config: &corev1.VpcPrefixConfig{Prefix: fmt.Sprintf("10.20.%d.0/26", i)}, Status: f.child.Status,
		})
	}
	pool := testTemporalSiteClientPool(t)
	tc := &tmocks.Client{}
	pool.IDClientMap[f.vpc.SiteID.String()] = tc
	tc.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.MatchedBy(isCoreLimitRequest)).Return(nil, context.DeadlineExceeded).Once()
	mockVpcPrefixCoreLimit(t, tc, 2, 2)
	lookup := mock.MatchedBy(func(req grpcproxy.Request) bool {
		return req.FullMethod == corev1.Forge_FindSitePrefixesByIds_FullMethodName
	})
	var batchSizes []int
	var response []byte
	prepareResponse := func(args mock.Arguments) {
		var ids corev1.SitePrefixesByIdsRequest
		require.NoError(t, protojson.Unmarshal(args.Get(3).(grpcproxy.Request).RequestJSON, &ids))
		batchSizes = append(batchSizes, len(ids.SitePrefixIds))
		require.LessOrEqual(t, len(ids.SitePrefixIds), 2)
		list := &corev1.SitePrefixList{}
		for _, id := range ids.SitePrefixIds {
			require.Contains(t, parents, id.Value)
			list.SitePrefixes = append(list.SitePrefixes, parents[id.Value])
		}
		var err error
		response, err = protojson.Marshal(list)
		require.NoError(t, err)
	}
	run := &tmocks.WorkflowRun{}
	run.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		args.Get(1).(*grpcproxy.Response).ResponseJSON = response
	}).Return(nil).Twice()
	expectLookup := func() *mock.Call {
		return tc.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, lookup).Run(prepareResponse).Once()
	}
	expectLookup().Return(run, nil)
	expectLookup().Return(nil, context.DeadlineExceeded)
	expectLookup().Return(run, nil)

	manager := NewManageVpcPrefix(f.session, pool)
	dao := cdbm.NewVpcPrefixDAO(f.session)
	for _, wantRecovered := range []int{0, 2, 3} {
		require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, f.vpc.SiteID, inventory))
		recovered := 0
		for _, entry := range inventory.VpcPrefixes {
			row, err := dao.GetByID(ctx, nil, uuid.MustParse(entry.Id.Value), nil)
			if errors.Is(err, cdb.ErrDoesNotExist) {
				require.Nil(t, f.ipamer.PrefixFrom(ctx, entry.Config.Prefix))
				continue
			}
			require.NoError(t, err)
			require.Equal(t, &f.allocated.ID, row.IPBlockID)
			require.NotNil(t, f.ipamer.PrefixFrom(ctx, entry.Config.Prefix))
			recovered++
		}
		require.Equal(t, wantRecovered, recovered)
	}
	require.Equal(t, []int{2, 1, 1}, batchSizes)
	tc.AssertExpectations(t)
	run.AssertExpectations(t)
}

func testVpcPrefixRecoveryWaitsForVpc(t *testing.T) {
	ctx := context.Background()
	f := newTenantVpcPrefixFixture(t)
	root := f.publishRetiringRoot(t)
	vpcs := cdbm.NewVpcDAO(f.session)
	prefixes := cdbm.NewVpcPrefixDAO(f.session)
	tc := &tmocks.Client{}
	pool := testTemporalSiteClientPool(t)
	pool.IDClientMap[f.vpc.SiteID.String()] = tc
	manager := NewManageVpcPrefix(f.session, pool)
	unlinked := &corev1.VpcPrefix{
		Id: &corev1.VpcPrefixId{Value: uuid.NewString()}, VpcId: f.child.VpcId,
		SitePrefixId: &corev1.SitePrefixId{Value: uuid.NewString()},
		Config:       &corev1.VpcPrefixConfig{Prefix: "10.20.2.0/24"}, Status: f.child.Status,
	}
	requireDeferred := func() {
		t.Helper()
		page := &corev1.VpcPrefixInventory{VpcPrefixes: []*corev1.VpcPrefix{f.child, unlinked}}
		require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, f.vpc.SiteID, page))
		tc.AssertNumberOfCalls(t, "ExecuteWorkflow", 0)
		_, err := prefixes.GetByID(ctx, nil, f.childID, nil)
		require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	}

	// The REST primary key alone does not confirm a Site-reported VPC.
	_, err := vpcs.Clear(ctx, nil, cdbm.VpcClearInput{VpcID: f.vpc.ID, ControllerVpcID: true})
	require.NoError(t, err)
	requireDeferred()

	_, err = vpcs.Update(ctx, nil, cdbm.VpcUpdateInput{VpcID: f.vpc.ID, ControllerVpcID: &f.vpc.ID})
	require.NoError(t, err)
	legacy, err := vpcs.Create(ctx, nil, cdbm.VpcCreateInput{
		Name: "legacy", Org: f.vpc.Org, TenantID: f.vpc.TenantID, SiteID: f.vpc.SiteID,
		InfrastructureProviderID: f.vpc.InfrastructureProviderID, CreatedBy: cdbm.User{ID: f.vpc.CreatedBy},
		ControllerVpcID: &f.vpc.ID, Status: cdbm.VpcStatusReady,
	})
	require.NoError(t, err)
	requireDeferred()

	// Once only the historical VPC matches, persist its REST primary key.
	_, err = vpcs.Clear(ctx, nil, cdbm.VpcClearInput{VpcID: f.vpc.ID, ControllerVpcID: true})
	require.NoError(t, err)
	inventory := &corev1.VpcPrefixInventory{VpcPrefixes: []*corev1.VpcPrefix{f.child}}
	require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, f.vpc.SiteID, inventory))
	child, err := prefixes.GetByID(ctx, nil, f.childID, nil)
	require.NoError(t, err)
	require.Equal(t, legacy.ID, child.VpcID)
	require.Equal(t, &root.ID, child.IPBlockID)
}

func testMixedParentVpcPrefixRecovery(t *testing.T) {
	ctx := context.Background()
	f := newTenantVpcPrefixFixture(t)
	// Both the reverse lookup and the recovery transaction receive the historical controller ID.
	controllerID := uuid.New()
	_, err := cdbm.NewVpcDAO(f.session).Update(ctx, nil, cdbm.VpcUpdateInput{VpcID: f.vpc.ID, ControllerVpcID: &controllerID})
	require.NoError(t, err)
	child := f.child
	child.VpcId.Value = controllerID.String()
	operatorID, providerChildID := uuid.New(), uuid.New()
	providerChild := &corev1.VpcPrefix{
		Id: &corev1.VpcPrefixId{Value: providerChildID.String()}, VpcId: child.VpcId,
		SitePrefixId: &corev1.SitePrefixId{Value: operatorID.String()},
		Config:       &corev1.VpcPrefixConfig{Prefix: "10.20.2.0/24"}, Status: child.Status,
	}
	outsideChild := &corev1.VpcPrefix{
		Id: &corev1.VpcPrefixId{Value: uuid.NewString()}, VpcId: child.VpcId, SitePrefixId: providerChild.SitePrefixId,
		Config: &corev1.VpcPrefixConfig{Prefix: "10.20.128.0/24"}, Status: child.Status,
	}
	noGrant := &corev1.VpcPrefix{
		Id: &corev1.VpcPrefixId{Value: uuid.NewString()}, VpcId: child.VpcId, SitePrefixId: &corev1.SitePrefixId{Value: uuid.NewString()},
		Config: &corev1.VpcPrefixConfig{Prefix: "192.168.0.0/24"}, Status: child.Status,
	}
	inventory := &corev1.VpcPrefixInventory{VpcPrefixes: []*corev1.VpcPrefix{child, providerChild, outsideChild, noGrant}}
	tc := &tmocks.Client{}
	pool := testTemporalSiteClientPool(t)
	pool.IDClientMap[f.vpc.SiteID.String()] = tc
	manager := NewManageVpcPrefix(f.session, pool)
	dao := cdbm.NewVpcPrefixDAO(f.session)

	mockVpcPrefixCoreLimit(t, tc, 2, 2)
	lookup := mock.MatchedBy(func(req grpcproxy.Request) bool {
		var ids corev1.SitePrefixesByIdsRequest
		if req.FullMethod != corev1.Forge_FindSitePrefixesByIds_FullMethodName || protojson.Unmarshal(req.RequestJSON, &ids) != nil {
			return false
		}
		if len(ids.SitePrefixIds) != 2 {
			return false
		}
		first, second := ids.SitePrefixIds[0].GetValue(), ids.SitePrefixIds[1].GetValue()
		return (first == f.rootID.String() && second == operatorID.String()) || (first == operatorID.String() && second == f.rootID.String())
	})
	options := mock.MatchedBy(func(opts client.StartWorkflowOptions) bool {
		return opts.TaskQueue == queue.SiteTaskQueue && opts.WorkflowExecutionTimeout > 0 && opts.WorkflowExecutionTimeout <= 5*time.Second
	})
	tc.On("ExecuteWorkflow", mock.Anything, options, grpcproxy.Core.WorkflowName, lookup).Return(nil, context.DeadlineExceeded).Once()
	require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, f.vpc.SiteID, inventory))
	for _, entry := range inventory.VpcPrefixes {
		_, err := dao.GetByID(ctx, nil, uuid.MustParse(entry.Id.Value), nil)
		require.ErrorIs(t, err, cdb.ErrDoesNotExist)
		require.Nil(t, f.ipamer.PrefixFrom(ctx, entry.Config.Prefix))
	}
	response, err := protojson.Marshal(&corev1.SitePrefixList{SitePrefixes: []*corev1.SitePrefix{
		{Id: child.SitePrefixId, Config: &corev1.SitePrefixConfig{Prefix: "10.0.0.0/8", TenantOrganizationId: &f.vpc.Org},
			Status: &corev1.SitePrefixStatus{Authority: corev1.SitePrefixAuthority_SITE_PREFIX_AUTHORITY_TENANT_MANAGED}},
		{Id: providerChild.SitePrefixId, Config: &corev1.SitePrefixConfig{Prefix: "10.20.0.0/17"},
			Status: &corev1.SitePrefixStatus{Authority: corev1.SitePrefixAuthority_SITE_PREFIX_AUTHORITY_OPERATOR_MANAGED}},
	}})
	require.NoError(t, err)
	run := &tmocks.WorkflowRun{}
	run.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		args.Get(1).(*grpcproxy.Response).ResponseJSON = response
	}).Return(nil).Once()
	tc.On("ExecuteWorkflow", mock.Anything, options, grpcproxy.Core.WorkflowName, lookup).Return(run, nil).Once()
	require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, f.vpc.SiteID, inventory))
	recovered, err := dao.GetByID(ctx, nil, providerChildID, nil)
	require.NoError(t, err)
	assert.Equal(t, &f.allocated.ID, recovered.IPBlockID)
	assert.Equal(t, f.vpc.ID, recovered.VpcID)
	assert.Equal(t, providerChild.Config.Prefix, recovered.Prefix)
	require.NotNil(t, f.ipamer.PrefixFrom(ctx, providerChild.Config.Prefix))
	require.Nil(t, f.ipamer.PrefixFrom(ctx, child.Config.Prefix))
	tc.AssertExpectations(t)
	run.AssertExpectations(t)
	_, err = dao.GetByID(ctx, nil, uuid.MustParse(outsideChild.Id.Value), nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	require.Nil(t, f.ipamer.PrefixFrom(ctx, outsideChild.Config.Prefix))
	inventory.VpcPrefixes = []*corev1.VpcPrefix{child, providerChild}
	_, err = dao.GetByID(ctx, nil, f.childID, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)

	root := f.publishRetiringRoot(t)
	require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, f.vpc.SiteID, inventory))
	stored, err := dao.GetByID(ctx, nil, f.childID, nil)
	require.NoError(t, err)
	assert.Equal(t, &root.ID, stored.IPBlockID)
	assert.Equal(t, f.vpc.ID, stored.VpcID)
	assert.Equal(t, f.vpc.TenantID, stored.TenantID)
	assert.Equal(t, child.Config.Prefix, stored.Prefix)
	assert.Nil(t, f.ipamer.PrefixFrom(ctx, stored.Prefix))
}

// Seed the already-observed child independently of the mixed-page recovery scenario.
func (f tenantVpcPrefixFixture) createObservedChild(t *testing.T, root *cdbm.IPBlock, status string) *cdbm.VpcPrefix {
	t.Helper()
	child, err := cdbm.NewVpcPrefixDAO(f.session).Create(context.Background(), nil, cdbm.VpcPrefixCreateInput{
		VpcPrefixID: &f.childID, VpcID: f.vpc.ID, SiteID: f.vpc.SiteID, TenantID: f.vpc.TenantID, TenantOrg: f.vpc.Org,
		IpBlockID: &root.ID, Name: "tenant-child", Prefix: f.child.GetConfig().GetPrefix(), PrefixLength: 24,
		Status: status, CreatedBy: f.vpc.CreatedBy,
	})
	require.NoError(t, err)
	return child
}

func testConcurrentVpcPrefixStatus(t *testing.T) {
	ctx := context.Background()
	f := newTenantVpcPrefixFixture(t)
	child := f.createObservedChild(t, f.publishRetiringRoot(t), cdbm.VpcPrefixStatusProvisioning)
	manager := NewManageVpcPrefix(f.session, nil)
	require.NoError(t, manager.updateVpcPrefixStatusInDB(ctx, child, cdbm.VpcPrefixStatusReady, "ready"))
	var logOutput bytes.Buffer
	originalLogger := log.Logger
	log.Logger = zerolog.New(&logOutput)
	t.Cleanup(func() { log.Logger = originalLogger })
	err := manager.updateVpcPrefixStatusInDB(ctx, child, cdbm.VpcPrefixStatusError, "failed")
	require.NoError(t, err)
	assert.Contains(t, logOutput.String(), "deferring stale VPC Prefix status observation")
	assert.Contains(t, logOutput.String(), child.ID.String())
	dao := cdbm.NewVpcPrefixDAO(f.session)
	current, err := dao.GetByID(ctx, nil, child.ID, nil)
	require.NoError(t, err)
	require.Equal(t, cdbm.VpcPrefixStatusReady, current.Status)
	details, _, err := cdbm.NewStatusDetailDAO(f.session).GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{child.ID.String()}}, cdbp.PageInput{})
	require.NoError(t, err)
	for _, detail := range details {
		require.NotEqual(t, cdbm.VpcPrefixStatusError, detail.Status)
	}
	require.NoError(t, manager.updateVpcPrefixStatusInDB(ctx, current, cdbm.VpcPrefixStatusError, "failed"))
	current, err = dao.GetByID(ctx, nil, child.ID, nil)
	require.NoError(t, err)
	assert.Equal(t, cdbm.VpcPrefixStatusError, current.Status)
	require.NoError(t, dao.Delete(ctx, nil, child.ID))
	require.NoError(t, manager.updateVpcPrefixStatusInDB(ctx, child, cdbm.VpcPrefixStatusReady, "late observation"))
}

func testTenantVpcPrefixSiblingStatus(t *testing.T) {
	ctx := context.Background()
	f := newTenantVpcPrefixFixture(t)
	root := f.publishRetiringRoot(t)
	child := f.createObservedChild(t, root, cdbm.VpcPrefixStatusReady)

	lock, err := cdb.BeginTx(ctx, f.session, nil)
	require.NoError(t, err)
	t.Cleanup(func() { require.NoError(t, lock.Rollback()) })
	require.NoError(t, lock.AcquireAdvisoryLock(ctx, cdbm.TenantIPBlockLockID(f.vpc.TenantID, root.ID), false))
	f.child.Status.TenantState = corev1.TenantState_CONFIGURING
	manager := NewManageVpcPrefix(f.session, nil)
	require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, f.vpc.SiteID, &corev1.VpcPrefixInventory{VpcPrefixes: []*corev1.VpcPrefix{f.child}}))
	stored, err := cdbm.NewVpcPrefixDAO(f.session).GetByID(ctx, nil, child.ID, nil)
	require.NoError(t, err)
	require.Equal(t, cdbm.VpcPrefixStatusProvisioning, stored.Status)
}

type providerGrantQueryHook func(context.Context, *bun.QueryEvent)

func (hook providerGrantQueryHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	hook(ctx, event)
	return ctx
}

func (providerGrantQueryHook) AfterQuery(context.Context, *bun.QueryEvent) {}

func testProviderVpcPrefixRecoveryAfterRetirement(t *testing.T) {
	ctx := context.Background()
	f := newTenantVpcPrefixFixture(t)
	f.child.SitePrefixId = nil
	t.Setenv("PGOPTIONS", `-c default_transaction_isolation=repeatable\ read`)
	reader := testVpcPrefixInitDB(t)
	t.Cleanup(reader.Close)
	var isolation string
	require.NoError(t, reader.DB.NewRaw("SHOW default_transaction_isolation").Scan(ctx, &isolation))
	require.Equal(t, "repeatable read", isolation)

	key := cdbm.TenantIPBlockLockID(f.vpc.TenantID, f.allocated.ID)
	lockQuery := fmt.Sprintf("SELECT pg_try_advisory_xact_lock(%d)", key)
	retired := false
	reader.DB.AddQueryHook(providerGrantQueryHook(func(ctx context.Context, event *bun.QueryEvent) {
		if event.Query != lockQuery || retired {
			return
		}
		err := cdb.WithTx(ctx, f.session, func(tx *cdb.Tx) error {
			err := tx.AcquireAdvisoryLock(ctx, key, false)
			if err != nil {
				return err
			}
			return cdbm.NewIPBlockDAO(f.session).Delete(ctx, tx, f.allocated.ID)
		})
		require.NoError(t, err)
		retired = true
	}))
	manager := NewManageVpcPrefix(reader, nil)
	require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, f.vpc.SiteID, &corev1.VpcPrefixInventory{VpcPrefixes: []*corev1.VpcPrefix{f.child}}))
	require.True(t, retired)
	_, err := cdbm.NewVpcPrefixDAO(f.session).GetByID(ctx, nil, f.childID, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	require.Nil(t, f.ipamer.PrefixFrom(ctx, f.child.GetConfig().GetPrefix()))
}

func testRetiredProviderVpcPrefixCleanup(t *testing.T) {
	tests := []struct {
		name               string
		childCIDR          string
		reservationParent  string
		wantReconciliation bool
	}{
		{name: "full grant", childCIDR: "10.20.0.0/16"},
		{name: "released child", childCIDR: "10.20.1.0/24"},
		{name: "ambiguous reservation requires operator reconciliation", childCIDR: "10.20.1.0/24", reservationParent: "10.20.0.0/16", wantReconciliation: true},
		{name: "reallocated under another parent", childCIDR: "10.20.1.0/24", reservationParent: "10.20.0.0/17"},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			f := newTenantVpcPrefixFixture(t)
			block := f.allocated
			blockCIDR := ipam.GetCidrForIPBlock(ctx, block.Prefix, block.PrefixLength)
			storage := ipam.NewIpamStorage(f.session.DB, nil)
			_, bits, err := ipam.ParseCidrIntoPrefixAndBlockSize(tc.childCIDR)
			require.NoError(t, err)
			if tc.childCIDR == blockCIDR {
				_, err = ipam.CreateChildIpamEntryForIPBlock(ctx, nil, f.session, storage, block, bits)
				require.NoError(t, err)
			}
			dao := cdbm.NewVpcPrefixDAO(f.session)
			child, err := dao.Create(ctx, nil, cdbm.VpcPrefixCreateInput{
				Name: "provider-child", VpcID: f.vpc.ID, SiteID: f.vpc.SiteID, TenantID: f.vpc.TenantID,
				TenantOrg: f.vpc.Org, IpBlockID: &block.ID, Prefix: tc.childCIDR, PrefixLength: bits,
				Status: cdbm.VpcPrefixStatusDeleting, CreatedBy: f.vpc.CreatedBy,
			})
			require.NoError(t, err)
			require.NoError(t, cdbm.NewIPBlockDAO(f.session).Delete(ctx, nil, block.ID))
			if tc.reservationParent != "" && tc.reservationParent != blockCIDR {
				_, err = f.ipamer.AcquireSpecificChildPrefix(ctx, blockCIDR, tc.reservationParent)
				require.NoError(t, err)
			}
			if tc.reservationParent != "" {
				_, err = f.ipamer.AcquireSpecificChildPrefix(ctx, tc.reservationParent, tc.childCIDR)
				require.NoError(t, err)
			}
			manager := NewManageVpcPrefix(f.session, nil)
			require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, child.SiteID, &corev1.VpcPrefixInventory{}))
			_, err = dao.GetByID(ctx, nil, child.ID, nil)
			require.ErrorIs(t, err, cdb.ErrDoesNotExist)
			require.NotNil(t, f.ipamer.PrefixFrom(ctx, blockCIDR))
			if tc.reservationParent != "" {
				retained := f.ipamer.PrefixFrom(ctx, tc.childCIDR)
				require.NotNil(t, retained)
				assert.Equal(t, tc.reservationParent, retained.ParentCidr)
			}
			require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, child.SiteID, &corev1.VpcPrefixInventory{}))
			details, _, err := cdbm.NewStatusDetailDAO(f.session).GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{child.ID.String()}}, cdbp.PageInput{})
			require.NoError(t, err)
			if tc.wantReconciliation {
				require.Len(t, details, 1)
				assert.Equal(t, cdbm.VpcPrefixStatusDeleted, details[0].Status)
				require.NotNil(t, details[0].Message)
				// The operator guide uses this pattern to find reservations after workflow logs expire.
				assert.Regexp(t, "^IPAM reservation .* was retained after provider IP Block ", *details[0].Message)
				assert.Contains(t, *details[0].Message, child.Prefix)
				assert.Contains(t, *details[0].Message, block.ID.String())
				assert.Contains(t, *details[0].Message, ipam.GetIpamNamespaceForIPBlock(ctx, block.RoutingType, block.InfrastructureProviderID.String(), block.SiteID.String()))
			} else {
				assert.Empty(t, details)
			}
		})
	}
}

func testTenantVpcPrefixRetirement(t *testing.T) {
	ctx := context.Background()
	f := newTenantVpcPrefixFixture(t)
	root := f.publishRetiringRoot(t)
	child := f.createObservedChild(t, root, cdbm.VpcPrefixStatusProvisioning)
	manager := NewManageVpcPrefix(f.session, nil)
	dao := cdbm.NewVpcPrefixDAO(f.session)

	// A provider allocation may independently reserve the same range.
	_, err := f.ipamer.AcquireSpecificChildPrefix(ctx, "10.20.0.0/16", child.Prefix)
	require.NoError(t, err)
	_, err = dao.Update(ctx, nil, cdbm.VpcPrefixUpdateInput{VpcPrefixID: child.ID, Status: cutil.GetPtr(cdbm.VpcPrefixStatusDeleting)})
	require.NoError(t, err)
	// Inventory may already have read the child when DELETE commits.
	require.NoError(t, manager.updateVpcPrefixStatusInDB(ctx, child, cdbm.VpcPrefixStatusReady, "stale Ready inventory"))
	require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, f.vpc.SiteID, &corev1.VpcPrefixInventory{VpcPrefixes: []*corev1.VpcPrefix{f.child}}))
	stored, err := dao.GetByID(ctx, nil, child.ID, nil)
	require.NoError(t, err)
	assert.Equal(t, cdbm.VpcPrefixStatusDeleting, stored.Status)

	require.NoError(t, cdbm.NewIPBlockDAO(f.session).Delete(ctx, nil, root.ID))
	lock, err := cdb.BeginTx(ctx, f.session, nil)
	require.NoError(t, err)
	func() {
		defer func() { require.NoError(t, lock.Rollback()) }()
		require.NoError(t, lock.AcquireAdvisoryLock(ctx, cdbm.SitePrefixIPBlockLockID(*root.SitePrefixID), false))
		require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, f.vpc.SiteID, &corev1.VpcPrefixInventory{}))
		pending, err := dao.GetByID(ctx, nil, child.ID, nil)
		require.NoError(t, err)
		require.Equal(t, cdbm.VpcPrefixStatusDeleting, pending.Status)
	}()
	require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, f.vpc.SiteID, &corev1.VpcPrefixInventory{}))
	_, err = dao.GetByID(ctx, nil, child.ID, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	assert.NotNil(t, f.ipamer.PrefixFrom(ctx, child.Prefix))
}

func TestLookupOperatorRoots(t *testing.T) {
	tests := []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "slow configuration lookup leaves time for the first batch and bounds the page", run: func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				tc := &tmocks.Client{}
				checkBudget := func(args mock.Arguments, want time.Duration) {
					t.Helper()
					deadline, ok := args.Get(0).(context.Context).Deadline()
					require.True(t, ok)
					require.Equal(t, want, time.Until(deadline))
					wfTimeout := args.Get(1).(client.StartWorkflowOptions).WorkflowExecutionTimeout
					require.Less(t, wfTimeout, want)
					activityTimeout := args.Get(3).(grpcproxy.Request).ActivityTimeout
					require.Positive(t, activityTimeout)
					require.Less(t, activityTimeout, wfTimeout)
				}
				mockVpcPrefixCoreLimit(t, tc, 1, 1).Run(func(args mock.Arguments) {
					checkBudget(args, 5*time.Second)
					time.Sleep(4 * time.Second)
				})
				lookup := mock.MatchedBy(func(req grpcproxy.Request) bool {
					return req.FullMethod == corev1.Forge_FindSitePrefixesByIds_FullMethodName
				})
				run := &tmocks.WorkflowRun{}
				run.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
					time.Sleep(4 * time.Second)
					args.Get(1).(*grpcproxy.Response).ResponseJSON = []byte("{}")
				}).Return(nil).Once()
				tc.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, lookup).
					Run(func(args mock.Arguments) { checkBudget(args, 5*time.Second) }).Return(run, nil).Once()

				_, err := lookupOperatorRoots(context.Background(), tc, map[uuid.UUID]bool{uuid.New(): true, uuid.New(): true, uuid.New(): true})
				require.ErrorIs(t, err, context.DeadlineExceeded)
				tc.AssertNumberOfCalls(t, "ExecuteWorkflow", 2)
				tc.AssertExpectations(t)
				run.AssertExpectations(t)
			})
		}},
		{name: "zero Core limit defers every requested parent", run: func(t *testing.T) {
			tc := &tmocks.Client{}
			mockVpcPrefixCoreLimit(t, tc, 0, 1)
			roots, err := lookupOperatorRoots(context.Background(), tc, map[uuid.UUID]bool{uuid.New(): true})
			require.ErrorContains(t, err, "max_find_by_ids must be greater than zero")
			require.Empty(t, roots)
			tc.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
			tc.AssertExpectations(t)
		}},
	}
	for _, tt := range tests {
		t.Run(tt.name, tt.run)
	}
}

func TestVerifiedOperatorRoots(t *testing.T) {
	id := uuid.New()
	operator := corev1.SitePrefixAuthority_SITE_PREFIX_AUTHORITY_OPERATOR_MANAGED
	newRoot := func(id uuid.UUID, cidr string, authority corev1.SitePrefixAuthority, owner *string) *corev1.SitePrefix {
		return &corev1.SitePrefix{
			Id: &corev1.SitePrefixId{Value: id.String()}, Status: &corev1.SitePrefixStatus{Authority: authority},
			Config: &corev1.SitePrefixConfig{Prefix: cidr, TenantOrganizationId: owner},
		}
	}
	valid := newRoot(id, "10.0.0.0/8", operator, nil)
	tenant := newRoot(id, "10.0.0.0/8", corev1.SitePrefixAuthority_SITE_PREFIX_AUTHORITY_TENANT_MANAGED, cutil.GetPtr("tenant"))
	tests := []struct {
		name    string
		parents []*corev1.SitePrefix
	}{
		{"conflicting records", []*corev1.SitePrefix{valid, tenant}},
		{"operator with tenant owner", []*corev1.SitePrefix{newRoot(id, "10.0.0.0/8", operator, cutil.GetPtr("tenant"))}},
		{"misaligned operator range", []*corev1.SitePrefix{newRoot(id, "10.1.0.0/8", operator, nil)}},
		{"unspecified authority", []*corev1.SitePrefix{newRoot(id, "10.0.0.0/8", corev1.SitePrefixAuthority_SITE_PREFIX_AUTHORITY_UNSPECIFIED, nil)}},
		{"unrequested parent", []*corev1.SitePrefix{newRoot(uuid.New(), "10.0.0.0/8", operator, nil)}},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			require.Empty(t, verifiedOperatorRoots(map[uuid.UUID]bool{id: true}, tc.parents))
		})
	}
}

func TestNewManageVpcPrefix(t *testing.T) {
	type args struct {
		dbSession      *cdb.Session
		siteClientPool *sc.ClientPool
	}

	dbSession := &cdb.Session{}
	keyPath, certPath := config.SetupTestCerts(t)
	defer os.Remove(keyPath)
	defer os.Remove(certPath)

	cfg := config.NewConfig()
	cfg.SetTemporalCertPath(certPath)
	cfg.SetTemporalKeyPath(keyPath)
	cfg.SetTemporalCaPath(certPath)
	tcfg, err := cfg.GetTemporalConfig()
	assert.NoError(t, err)
	scp := sc.NewClientPool(tcfg)

	tests := []struct {
		name string
		args args
		want ManageVpcPrefix
	}{
		{
			name: "test new ManageVpcPrefix instantiation",
			args: args{
				dbSession:      dbSession,
				siteClientPool: scp,
			},
			want: ManageVpcPrefix{
				dbSession:      dbSession,
				siteClientPool: scp,
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := NewManageVpcPrefix(tt.args.dbSession, tt.args.siteClientPool); !reflect.DeepEqual(got, tt.want) {
				t.Errorf("NewManageVpcPrefix() = %v, want %v", got, tt.want)
			}
		})
	}
}

func testManageVpcPrefixUpdateVpcPrefixesInDBAutoCreatesAndRestores(t *testing.T) {
	ctx := context.Background()
	dbSession := testVpcPrefixInitDB(t)
	defer dbSession.Close()
	testVPCPrefixSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testVPCBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testVPCSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	tenantOrg := "test-tenant-org"
	tenantUser := testVPCBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
	tenant := testVPCBuildTenant(t, dbSession, "test-tenant", tenantOrg, tenantUser)
	site := testVPCBuildSite(t, dbSession, provider, "test-site", providerUser)

	parentVpc := testVPCBuildVPC(
		t, dbSession, "parent-vpc", provider, tenant, site, cutil.GetPtr(uuid.New()), nil, tenantUser, cdbm.VpcStatusReady,
	)
	controllerVpcID := parentVpc.ID
	ipBlock := testVPCPrefixBuildIPBlock(
		t, dbSession, "test-vpc-prefix-ip-block", site, provider, &tenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.0.0", 16,
		cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, tenantUser,
	)
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
	_, err := ipam.CreateIpamEntryForIPBlock(
		ctx, ipamStorage, ipBlock.Prefix, ipBlock.PrefixLength, ipBlock.RoutingType,
		ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	)
	require.NoError(t, err)

	manager := ManageVpcPrefix{dbSession: dbSession}
	vpcPrefixDAO := cdbm.NewVpcPrefixDAO(dbSession)
	statusDetailDAO := cdbm.NewStatusDetailDAO(dbSession)

	controllerVpcPrefixID := uuid.MustParse("abcdef01-2345-4678-9abc-def012345678")
	controllerVpcPrefix := &corev1.VpcPrefix{
		Id:    &corev1.VpcPrefixId{Value: controllerVpcPrefixID.String()},
		VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
		Config: &corev1.VpcPrefixConfig{
			Prefix: "10.20.30.0/24",
		},
		Metadata: &corev1.Metadata{
			Name: "site-created-vpc-prefix",
		},
		Status: &corev1.VpcPrefixStatus{
			TenantState: corev1.TenantState_READY,
		},
	}
	inventory := &corev1.VpcPrefixInventory{
		VpcPrefixes: []*corev1.VpcPrefix{controllerVpcPrefix},
	}

	if !t.Run("auto creates VPC Prefix from inventory", func(t *testing.T) {
		var logOutput bytes.Buffer
		originalLogger := log.Logger
		log.Logger = zerolog.New(&logOutput)
		defer func() {
			log.Logger = originalLogger
		}()

		err := manager.UpdateVpcPrefixesInDB(ctx, site.ID, inventory)
		require.NoError(t, err)
		assert.Contains(t, logOutput.String(), "created or undeleted VPC Prefix from Site inventory")

		created, err := vpcPrefixDAO.GetByID(ctx, nil, controllerVpcPrefixID, nil)
		require.NoError(t, err)
		assert.Equal(t, controllerVpcPrefixID, created.ID)
		assert.Equal(t, parentVpc.ID, created.VpcID)
		assert.Equal(t, tenant.ID, created.TenantID)
		assert.Equal(t, tenantOrg, created.Org)
		assert.Equal(t, site.ID, created.SiteID)
		assert.Equal(t, parentVpc.CreatedBy, created.CreatedBy)
		assert.Equal(t, cdbm.VpcPrefixStatusReady, created.Status)
		assert.Equal(t, "site-created-vpc-prefix", created.Name)
		assert.Equal(t, "10.20.30.0/24", created.Prefix)
		assert.Equal(t, 24, created.PrefixLength)
		require.NotNil(t, created.IPBlockID)
		assert.Equal(t, ipBlock.ID, *created.IPBlockID)

		ipamer := cipam.NewWithStorage(ipamStorage)
		ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
			ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
		))
		assert.NotNil(t, ipamer.PrefixFrom(ctx, controllerVpcPrefix.Config.Prefix))

		statusDetails, _, statusErr := statusDetailDAO.GetAll(
			ctx,
			nil,
			cdbm.StatusDetailFilterInput{EntityIDs: []string{created.ID.String()}},
			cdbp.PageInput{},
		)
		require.NoError(t, statusErr)
		require.NotEmpty(t, statusDetails)
		foundCreateMessage := false
		for i := range statusDetails {
			if statusDetails[i].Message != nil &&
				*statusDetails[i].Message == "VPC Prefix was found on Site, Ready for use" {
				foundCreateMessage = true
				break
			}
		}
		assert.True(t, foundCreateMessage)
	}) {
		t.FailNow()
	}

	if !t.Run("inventory replay is idempotent", func(t *testing.T) {
		err := manager.UpdateVpcPrefixesInDB(ctx, site.ID, inventory)
		require.NoError(t, err)
		prefixes, count, err := vpcPrefixDAO.GetAll(
			ctx,
			nil,
			cdbm.VpcPrefixFilterInput{VpcPrefixIDs: []uuid.UUID{controllerVpcPrefixID}},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, prefixes, 1)
		assert.Equal(t, 1, count)
	}) {
		t.FailNow()
	}

	t.Run("uppercase inventory ID follows the recovery path", func(t *testing.T) {
		canonicalID := controllerVpcPrefix.Id.Value
		controllerVpcPrefix.Id.Value = strings.ToUpper(canonicalID)
		require.NotEqual(t, canonicalID, controllerVpcPrefix.Id.Value)
		defer func() {
			controllerVpcPrefix.Id.Value = canonicalID
		}()

		var logOutput bytes.Buffer
		originalLogger := log.Logger
		log.Logger = zerolog.New(&logOutput)
		defer func() {
			log.Logger = originalLogger
		}()

		err := manager.UpdateVpcPrefixesInDB(ctx, site.ID, inventory)
		require.NoError(t, err)

		prefixes, count, err := vpcPrefixDAO.GetAll(
			ctx,
			nil,
			cdbm.VpcPrefixFilterInput{VpcPrefixIDs: []uuid.UUID{controllerVpcPrefixID}},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, prefixes, 1)
		assert.Equal(t, 1, count)
		assert.Contains(t, logOutput.String(), "created or undeleted VPC Prefix from Site inventory")
	})

	t.Run("inventory skips restore when Site reports TERMINATING", func(t *testing.T) {
		_, err := vpcPrefixDAO.Update(ctx, nil, cdbm.VpcPrefixUpdateInput{
			// Seed Deleting: that is the status the REST delete path leaves before soft-delete.
			VpcPrefixID:     controllerVpcPrefixID,
			Status:          cutil.GetPtr(cdbm.VpcPrefixStatusDeleting),
			IsMissingOnSite: cutil.GetPtr(true),
		})
		require.NoError(t, err)
		require.NoError(t, ipam.DeleteChildIpamEntryFromCidr(
			ctx, nil, dbSession, ipamStorage, ipBlock, controllerVpcPrefix.Config.Prefix,
		))
		require.NoError(t, vpcPrefixDAO.Delete(ctx, nil, controllerVpcPrefixID))
		// The undelete is deferred while the delete is newer than the staleness threshold, so
		// backdate it past that.
		cwu.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.VpcPrefix)(nil), controllerVpcPrefixID)

		deleted, _, err := vpcPrefixDAO.GetAll(
			ctx,
			nil,
			cdbm.VpcPrefixFilterInput{VpcPrefixIDs: []uuid.UUID{controllerVpcPrefixID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, deleted, 1)
		require.NotNil(t, deleted[0].Deleted)
		assert.Equal(t, cdbm.VpcPrefixStatusDeleting, deleted[0].Status)
		deletedAt := *deleted[0].Deleted

		terminatingInventory := &corev1.VpcPrefixInventory{
			VpcPrefixes: []*corev1.VpcPrefix{
				{
					Id:    &corev1.VpcPrefixId{Value: controllerVpcPrefixID.String()},
					VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
					Config: &corev1.VpcPrefixConfig{
						Prefix: controllerVpcPrefix.Config.Prefix,
					},
					Metadata: &corev1.Metadata{
						Name: "site-created-vpc-prefix",
					},
					Status: &corev1.VpcPrefixStatus{
						TenantState: corev1.TenantState_TERMINATING,
					},
				},
			},
		}
		err = manager.UpdateVpcPrefixesInDB(ctx, site.ID, terminatingInventory)
		require.NoError(t, err)

		stillDeleted, _, err := vpcPrefixDAO.GetAll(
			ctx,
			nil,
			cdbm.VpcPrefixFilterInput{VpcPrefixIDs: []uuid.UUID{controllerVpcPrefixID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, stillDeleted, 1)
		require.NotNil(t, stillDeleted[0].Deleted)
		assert.Equal(t, deletedAt, *stillDeleted[0].Deleted)
		assert.Equal(t, cdbm.VpcPrefixStatusDeleting, stillDeleted[0].Status)

		_, err = vpcPrefixDAO.GetByID(ctx, nil, controllerVpcPrefixID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist)

		ipamer := cipam.NewWithStorage(ipamStorage)
		ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
			ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
		))
		assert.Nil(t, ipamer.PrefixFrom(ctx, controllerVpcPrefix.Config.Prefix))
	})

	t.Run("inventory restores soft-deleted VPC Prefix", func(t *testing.T) {
		var logOutput bytes.Buffer
		originalLogger := log.Logger
		log.Logger = zerolog.New(&logOutput)
		defer func() {
			log.Logger = originalLogger
		}()

		// Depends on the preceding TERMINATING subtest leaving the row soft-deleted with
		// Status=Deleting. Do not soft-delete here, that would hide failures in the prior case.
		existing, _, err := vpcPrefixDAO.GetAll(
			ctx,
			nil,
			cdbm.VpcPrefixFilterInput{VpcPrefixIDs: []uuid.UUID{controllerVpcPrefixID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, existing, 1)
		require.NotNil(t, existing[0].Deleted, "expected the prefix to be soft-deleted by the preceding subtest")
		require.Equal(t, cdbm.VpcPrefixStatusDeleting, existing[0].Status)

		deleted, _, err := vpcPrefixDAO.GetAll(
			ctx,
			nil,
			cdbm.VpcPrefixFilterInput{VpcPrefixIDs: []uuid.UUID{controllerVpcPrefixID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, deleted, 1)
		require.NotNil(t, deleted[0].Deleted)
		assert.Equal(t, cdbm.VpcPrefixStatusDeleting, deleted[0].Status)

		// The Site reports no labels, so the ones stored before the delete must go.
		_, err = dbSession.DB.NewUpdate().Table("vpc_prefix").
			Set("labels = ?", cdbm.Labels{"owner": "before-delete"}).
			Where("id = ?", controllerVpcPrefixID).
			Exec(ctx)
		require.NoError(t, err)

		// The original name and two recovery suffixes were claimed before restoration.
		original := strings.Repeat("é", 128)
		_, err = dbSession.DB.NewUpdate().Table("vpc_prefix").Set("name = ?", original).Where("id = ?", controllerVpcPrefixID).Exec(ctx)
		require.NoError(t, err)
		suffix := "-recovered-" + controllerVpcPrefixID.String()[:8]
		fallback := strings.Repeat("é", (256-len(suffix))/2) + suffix
		testVPCBuildVPCPrefix(t, dbSession, original, site, tenant, parentVpc.ID, &ipBlock.ID, cutil.GetPtr("10.20.91.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tenantUser)
		testVPCBuildVPCPrefix(t, dbSession, fallback, site, tenant, parentVpc.ID, &ipBlock.ID, cutil.GetPtr("10.20.92.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tenantUser)
		numbered := strings.Repeat("é", (256-len(suffix)-2)/2) + suffix
		testVPCBuildVPCPrefix(t, dbSession, numbered+"-2", site, tenant, parentVpc.ID, &ipBlock.ID, cutil.GetPtr("10.20.93.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tenantUser)
		err = manager.UpdateVpcPrefixesInDB(ctx, site.ID, inventory)
		require.NoError(t, err)
		assert.Contains(t, logOutput.String(), "created or undeleted VPC Prefix from Site inventory")

		restored, err := vpcPrefixDAO.GetByID(ctx, nil, controllerVpcPrefixID, nil)
		require.NoError(t, err)
		assert.Nil(t, restored.Deleted)
		assert.Equal(t, numbered+"-3", restored.Name)
		assert.Empty(t, restored.Labels)
		assert.False(t, restored.IsMissingOnSite)
		assert.Equal(t, cdbm.VpcPrefixStatusReady, restored.Status)
		ipamer := cipam.NewWithStorage(ipamStorage)
		ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
			ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
		))
		assert.NotNil(t, ipamer.PrefixFrom(ctx, controllerVpcPrefix.Config.Prefix))

		statusDetails, _, statusErr := statusDetailDAO.GetAll(
			ctx,
			nil,
			cdbm.StatusDetailFilterInput{EntityIDs: []string{restored.ID.String()}},
			cdbp.PageInput{},
		)
		require.NoError(t, statusErr)
		foundReadyMessage := false
		for i := range statusDetails {
			if statusDetails[i].Message != nil &&
				*statusDetails[i].Message == "VPC Prefix is ready for use" {
				foundReadyMessage = true
				break
			}
		}
		assert.True(t, foundReadyMessage)
	})

	t.Run("inventory skips restore when tenant organization differs", func(t *testing.T) {
		require.NoError(t, ipam.DeleteChildIpamEntryFromCidr(
			ctx, nil, dbSession, ipamStorage, ipBlock, controllerVpcPrefix.Config.Prefix,
		))
		require.NoError(t, vpcPrefixDAO.Delete(ctx, nil, controllerVpcPrefixID))
		deleted, _, err := vpcPrefixDAO.GetAll(
			ctx,
			nil,
			cdbm.VpcPrefixFilterInput{VpcPrefixIDs: []uuid.UUID{controllerVpcPrefixID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, deleted, 1)
		require.NotNil(t, deleted[0].Deleted)
		deletedAt := *deleted[0].Deleted

		_, err = dbSession.DB.NewUpdate().
			Model((*cdbm.VpcPrefix)(nil)).
			Set("org = ?", "other-tenant-org").
			Where("id = ?", controllerVpcPrefixID).
			WhereAllWithDeleted().
			Exec(ctx)
		require.NoError(t, err)

		err = manager.UpdateVpcPrefixesInDB(ctx, site.ID, inventory)
		require.NoError(t, err)

		stillDeleted, _, err := vpcPrefixDAO.GetAll(
			ctx,
			nil,
			cdbm.VpcPrefixFilterInput{VpcPrefixIDs: []uuid.UUID{controllerVpcPrefixID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, stillDeleted, 1)
		require.NotNil(t, stillDeleted[0].Deleted)
		assert.Equal(t, deletedAt, *stillDeleted[0].Deleted)

		_, err = vpcPrefixDAO.GetByID(ctx, nil, controllerVpcPrefixID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
	})
}

func testManageVpcPrefixUpdateVpcPrefixesInDBUpdatesMetadataFromSite(t *testing.T) {
	ctx := context.Background()
	dbSession := testVpcPrefixInitDB(t)
	defer dbSession.Close()
	testVPCPrefixSetupSchema(t, dbSession)

	providerOrg := "drift-provider-org"
	providerUser := testVPCBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testVPCSiteBuildInfrastructureProvider(t, dbSession, "drift-provider", providerOrg, providerUser)
	tenantOrg := "drift-tenant-org"
	tenantUser := testVPCBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
	tenant := testVPCBuildTenant(t, dbSession, "drift-tenant", tenantOrg, tenantUser)
	site := testVPCBuildSite(t, dbSession, provider, "drift-site", providerUser)
	vpc := testVPCBuildVPC(t, dbSession, "drift-vpc", provider, tenant, site, cutil.GetPtr(uuid.New()), nil, tenantUser, cdbm.VpcStatusReady)
	vpcPrefixDAO := cdbm.NewVpcPrefixDAO(dbSession)

	restLabels := map[string]string{"owner": "rest"}
	siteLabels := []*corev1.Label{{Key: "owner", Value: cutil.GetPtr("site")}}

	tests := []struct {
		name string
		// recent leaves the row's Updated time inside the stale inventory threshold.
		recent     bool
		restName   string
		restLabels map[string]string
		siteName   string
		siteLabels []*corev1.Label
		wantName   string
		wantLabels cdbm.Labels
	}{
		{
			name:       "name and labels changed on Site replace the REST values",
			restName:   "rest-prefix",
			restLabels: restLabels,
			siteName:   "site-prefix",
			siteLabels: siteLabels,
			wantName:   "site-prefix",
			wantLabels: cdbm.Labels{"owner": "site"},
		},
		{
			name:       "labels removed on Site are cleared in REST",
			restName:   "cleared-prefix",
			restLabels: restLabels,
			siteName:   "cleared-prefix",
			wantName:   "cleared-prefix",
			wantLabels: cdbm.Labels{},
		},
		{
			name:       "row changed within the stale inventory threshold is left alone",
			recent:     true,
			restName:   "recent-prefix",
			siteName:   "recent-prefix-on-site",
			siteLabels: siteLabels,
			wantName:   "recent-prefix",
			wantLabels: cdbm.Labels{},
		},
		{
			name:       "Site name used by another VPC Prefix is not copied",
			restName:   "conflict-prefix",
			restLabels: restLabels,
			siteName:   "taken-prefix",
			siteLabels: siteLabels,
			wantName:   "conflict-prefix",
			wantLabels: cdbm.Labels{"owner": "site"},
		},
		{
			name:       "empty Site name keeps the REST name",
			restName:   "unnamed-on-site-prefix",
			restLabels: restLabels,
			siteLabels: siteLabels,
			wantName:   "unnamed-on-site-prefix",
			wantLabels: cdbm.Labels{"owner": "site"},
		},
	}

	newVpcPrefix := func(name, prefix string, labels map[string]string) *cdbm.VpcPrefix {
		created, cerr := vpcPrefixDAO.Create(ctx, nil, cdbm.VpcPrefixCreateInput{
			Name:         name,
			TenantOrg:    tenant.Org,
			SiteID:       site.ID,
			VpcID:        vpc.ID,
			TenantID:     tenant.ID,
			Labels:       labels,
			Prefix:       prefix,
			PrefixLength: 24,
			Status:       cdbm.VpcPrefixStatusReady,
			CreatedBy:    tenantUser.ID,
		})
		require.NoError(t, cerr)
		return created
	}
	age := func(id uuid.UUID) {
		_, uerr := dbSession.DB.NewUpdate().Table("vpc_prefix").
			Set("updated = ?", time.Now().Add(-24*time.Hour)).
			Where("id = ?", id).
			Exec(ctx)
		require.NoError(t, uerr)
	}

	takenPrefix := newVpcPrefix("taken-prefix", "10.89.0.0/24", nil)
	age(takenPrefix.ID)
	inventory := &corev1.VpcPrefixInventory{VpcPrefixes: []*corev1.VpcPrefix{{
		Id:       &corev1.VpcPrefixId{Value: takenPrefix.ID.String()},
		VpcId:    &corev1.VpcId{Value: vpc.ID.String()},
		Config:   &corev1.VpcPrefixConfig{Prefix: takenPrefix.Prefix},
		Metadata: &corev1.Metadata{Name: takenPrefix.Name},
		Status:   &corev1.VpcPrefixStatus{TenantState: corev1.TenantState_READY},
	}}}

	ids := make([]uuid.UUID, len(tests))
	for i, tc := range tests {
		created := newVpcPrefix(tc.restName, fmt.Sprintf("10.%d.0.0/24", 90+i), tc.restLabels)
		if !tc.recent {
			age(created.ID)
		}
		ids[i] = created.ID
		inventory.VpcPrefixes = append(inventory.VpcPrefixes, &corev1.VpcPrefix{
			Id:       &corev1.VpcPrefixId{Value: created.ID.String()},
			VpcId:    &corev1.VpcId{Value: vpc.ID.String()},
			Config:   &corev1.VpcPrefixConfig{Prefix: created.Prefix},
			Metadata: &corev1.Metadata{Name: tc.siteName, Labels: tc.siteLabels},
			Status:   &corev1.VpcPrefixStatus{TenantState: corev1.TenantState_READY},
		})
	}

	// No Site client is registered: inventory must not send REST metadata back to the Site.
	manager := ManageVpcPrefix{dbSession: dbSession, siteClientPool: testTemporalSiteClientPool(t)}
	require.NoError(t, manager.UpdateVpcPrefixesInDB(ctx, site.ID, inventory))

	for i, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			persisted, gerr := vpcPrefixDAO.GetByID(ctx, nil, ids[i], nil)
			require.NoError(t, gerr)
			assert.Equal(t, tc.wantName, persisted.Name)
			assert.Equal(t, tc.wantLabels, persisted.Labels)
		})
	}
}

func TestManageVpcPrefix_CreateOrUpdateVpcPrefixFromSite(t *testing.T) {
	ctx := context.Background()
	dbSession := testVpcPrefixInitDB(t)
	defer dbSession.Close()
	testVPCPrefixSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testVPCBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testVPCSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	site := testVPCBuildSite(t, dbSession, provider, "test-site", providerUser)

	authorizedTenantOrg := "test-authorized-tenant"
	authorizedTenantUser := testVPCBuildUser(t, dbSession, uuid.NewString(), authorizedTenantOrg, []string{"FORGE_TENANT_ADMIN"})
	authorizedTenant := testVPCBuildTenant(t, dbSession, "test-authorized-tenant", authorizedTenantOrg, authorizedTenantUser)

	parentVpc := testVPCBuildVPC(
		t, dbSession, "parent-vpc", provider, authorizedTenant, site, cutil.GetPtr(uuid.New()), nil, authorizedTenantUser, cdbm.VpcStatusReady,
	)
	controllerVpcID := parentVpc.ID
	ipBlock := testVPCPrefixBuildIPBlock(
		t, dbSession, "test-vpc-prefix-ip-block", site, provider, &authorizedTenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly, "10.0.0.0", 8,
		cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, authorizedTenantUser,
	)
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
	_, err := ipam.CreateIpamEntryForIPBlock(
		ctx, ipamStorage, ipBlock.Prefix, ipBlock.PrefixLength, ipBlock.RoutingType,
		ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	)
	require.NoError(t, err)
	_, err = cdbm.NewIPBlockDAO(dbSession).Create(
		ctx,
		nil,
		cdbm.IPBlockCreateInput{
			Name:                     "tenant-site-prefix",
			SiteID:                   site.ID,
			InfrastructureProviderID: provider.ID,
			TenantID:                 &authorizedTenant.ID,
			SitePrefixID:             cutil.GetPtr(uuid.New()),
			Managed:                  cutil.GetPtr(false),
			RoutingType:              cdbm.IPBlockRoutingTypeDatacenterOnly,
			Prefix:                   "10.6.0.0",
			PrefixLength:             16,
			ProtocolVersion:          cdbm.IPBlockProtocolVersionV4,
			Status:                   cdbm.IPBlockStatusReady,
			CreatedBy:                &authorizedTenantUser.ID,
		},
	)
	require.NoError(t, err)
	operatorID := uuid.New()
	blocks := cdbm.NewIPBlockDAO(dbSession)
	operator, err := blocks.Create(ctx, nil, cdbm.IPBlockCreateInput{
		Name: "operator-root", SiteID: site.ID, InfrastructureProviderID: provider.ID,
		RoutingType: ipBlock.RoutingType, ProtocolVersion: ipBlock.ProtocolVersion, Prefix: "10.0.0.0", PrefixLength: 8,
		Status: cdbm.IPBlockStatusReady, CreatedBy: &providerUser.ID,
	})
	require.NoError(t, err)
	foreignTenant := testVPCBuildTenant(t, dbSession, "other", "other", providerUser)
	foreignID := uuid.New()
	_, err = cdbm.NewIPBlockDAO(dbSession).Create(ctx, nil, cdbm.IPBlockCreateInput{
		Name: "other-tenant-root", SiteID: site.ID, InfrastructureProviderID: provider.ID, TenantID: &foreignTenant.ID,
		SitePrefixID: &foreignID, Managed: cutil.GetPtr(false), RoutingType: ipBlock.RoutingType, ProtocolVersion: ipBlock.ProtocolVersion,
		Prefix: "10.0.0.0", PrefixLength: 8, Status: cdbm.IPBlockStatusReady, CreatedBy: &providerUser.ID,
	})
	require.NoError(t, err)
	ipamer := cipam.NewWithStorage(ipamStorage)
	ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
		ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	))
	_, err = ipamer.AcquireSpecificChildPrefix(ctx, "10.0.0.0/8", "10.5.0.0/24")
	require.NoError(t, err)
	existingPrefix := testVPCBuildVPCPrefix(
		t, dbSession, "existing-name", site, authorizedTenant, parentVpc.ID, nil,
		cutil.GetPtr("10.0.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, authorizedTenantUser,
	)

	manager := ManageVpcPrefix{dbSession: dbSession}

	tests := []struct {
		name                string
		controllerVpcPrefix *corev1.VpcPrefix
		wantVpcPrefix       bool
		wantName            string
		wantNamePref        string
		linkOperatorRoot    bool
		wantLabels          cdbm.Labels
	}{
		{
			name: "unknown parent VPC is rejected",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id:    &corev1.VpcPrefixId{Value: uuid.NewString()},
				VpcId: &corev1.VpcId{Value: uuid.NewString()},
				Config: &corev1.VpcPrefixConfig{
					Prefix: "10.1.0.0/24",
				},
				Metadata: &corev1.Metadata{Name: "unknown-vpc-prefix"},
			},
		},
		{
			name: "invalid controller VPC Prefix ID",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id:    &corev1.VpcPrefixId{Value: "not-a-uuid"},
				VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
				Config: &corev1.VpcPrefixConfig{
					Prefix: "10.1.0.0/24",
				},
				Metadata: &corev1.Metadata{Name: "invalid-id-prefix"},
			},
		},
		{
			name: "empty prefix is rejected",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id:       &corev1.VpcPrefixId{Value: uuid.NewString()},
				VpcId:    &corev1.VpcId{Value: controllerVpcID.String()},
				Config:   &corev1.VpcPrefixConfig{Prefix: ""},
				Metadata: &corev1.Metadata{Name: "missing-prefix"},
			},
		},
		{
			name: "invalid prefix CIDR is rejected",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id:       &corev1.VpcPrefixId{Value: uuid.NewString()},
				VpcId:    &corev1.VpcId{Value: controllerVpcID.String()},
				Config:   &corev1.VpcPrefixConfig{Prefix: "not-a-cidr"},
				Metadata: &corev1.Metadata{Name: "bad-cidr-prefix"},
			},
		},
		{
			name: "empty VPC ID is rejected",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id:       &corev1.VpcPrefixId{Value: uuid.NewString()},
				Config:   &corev1.VpcPrefixConfig{Prefix: "10.1.0.0/24"},
				Metadata: &corev1.Metadata{Name: "missing-vpc-id"},
			},
		},
		{
			name: "no containing IP Block is rejected",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id:       &corev1.VpcPrefixId{Value: uuid.NewString()},
				VpcId:    &corev1.VpcId{Value: controllerVpcID.String()},
				Config:   &corev1.VpcPrefixConfig{Prefix: "192.168.1.0/24"},
				Metadata: &corev1.Metadata{Name: "no-ip-block-prefix"},
			},
		},
		{
			name: "already allocated Site CIDR is rejected",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id:       &corev1.VpcPrefixId{Value: uuid.NewString()},
				VpcId:    &corev1.VpcId{Value: controllerVpcID.String()},
				Config:   &corev1.VpcPrefixConfig{Prefix: "10.5.0.0/24"},
				Metadata: &corev1.Metadata{Name: "allocated-prefix"},
			},
		},
		{
			name: "renames VPC Prefix when active name already exists",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id:    &corev1.VpcPrefixId{Value: uuid.NewString()},
				VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
				Config: &corev1.VpcPrefixConfig{
					Prefix: "10.2.0.0/24",
				},
				Metadata: &corev1.Metadata{Name: existingPrefix.Name},
			},
			wantVpcPrefix: true,
			wantNamePref:  existingPrefix.Name + "-recovered-",
		},
		{
			name: "assigns recovered name when metadata name is empty",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id:    &corev1.VpcPrefixId{Value: uuid.NewString()},
				VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
				Config: &corev1.VpcPrefixConfig{
					Prefix: "10.3.0.0/24",
				},
				Metadata: &corev1.Metadata{Name: ""},
			},
			wantVpcPrefix: true,
			wantNamePref:  "recovered-",
		},
		{
			name: "creates VPC Prefix using parent VPC REST ID as site VPC ID",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id:    &corev1.VpcPrefixId{Value: uuid.NewString()},
				VpcId: &corev1.VpcId{Value: parentVpc.ID.String()},
				Config: &corev1.VpcPrefixConfig{
					Prefix: "10.4.0.0/24",
				},
				Metadata: &corev1.Metadata{
					Name: "rest-id-parent-vpc-prefix",
					Labels: []*corev1.Label{{
						Key:   "owner",
						Value: cutil.GetPtr("networking"),
					}},
				},
			},
			wantVpcPrefix: true,
			wantName:      "rest-id-parent-vpc-prefix",
			wantLabels:    cdbm.Labels{"owner": "networking"},
		},
		{
			name:             "reported operator root recovers through the tenant's provider allocation once linked",
			linkOperatorRoot: true,
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id: &corev1.VpcPrefixId{Value: uuid.NewString()}, VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
				SitePrefixId: &corev1.SitePrefixId{Value: operatorID.String()}, Config: &corev1.VpcPrefixConfig{Prefix: "10.7.1.0/24"},
			},
			wantVpcPrefix: true,
		},
		{
			name: "another tenant's exact root cannot fall back to a provider allocation",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id: &corev1.VpcPrefixId{Value: uuid.NewString()}, VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
				SitePrefixId: &corev1.SitePrefixId{Value: foreignID.String()}, Config: &corev1.VpcPrefixConfig{Prefix: "10.7.2.0/24"},
			},
		},
		{
			name: "ignores a more-specific TenantManaged SitePrefix without legacy IPAM",
			controllerVpcPrefix: &corev1.VpcPrefix{
				Id:    &corev1.VpcPrefixId{Value: uuid.NewString()},
				VpcId: &corev1.VpcId{Value: parentVpc.ID.String()},
				Config: &corev1.VpcPrefixConfig{
					Prefix: "10.6.1.0/24",
				},
				Metadata: &corev1.Metadata{Name: "tenant-site-prefix-child"},
			},
			wantVpcPrefix: true,
			wantName:      "tenant-site-prefix-child",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if tt.linkOperatorRoot {
				require.Nil(t, manager.createOrUpdateVpcPrefixFromSite(ctx, site, nil, tt.controllerVpcPrefix))
				require.Nil(t, ipamer.PrefixFrom(ctx, tt.controllerVpcPrefix.Config.Prefix))
				_, err := blocks.LinkSitePrefix(ctx, nil, operator.ID, operatorID)
				require.NoError(t, err)
			}
			vpcPrefix := manager.createOrUpdateVpcPrefixFromSite(ctx, site, nil, tt.controllerVpcPrefix)
			if tt.wantVpcPrefix {
				require.NotNil(t, vpcPrefix)
				assert.Equal(t, cdbm.VpcPrefixStatusReady, vpcPrefix.Status)
				assert.Equal(t, authorizedTenant.ID, vpcPrefix.TenantID)
				assert.Equal(t, parentVpc.ID, vpcPrefix.VpcID)
				require.NotNil(t, vpcPrefix.IPBlockID)
				assert.Equal(t, ipBlock.ID, *vpcPrefix.IPBlockID)
				assert.NotNil(t, ipamer.PrefixFrom(ctx, tt.controllerVpcPrefix.Config.Prefix))
				if tt.wantName != "" {
					assert.Equal(t, tt.wantName, vpcPrefix.Name)
				}
				if tt.wantNamePref != "" {
					assert.True(t, len(vpcPrefix.Name) > len(tt.wantNamePref))
					assert.Equal(t, tt.wantNamePref, vpcPrefix.Name[:len(tt.wantNamePref)])
				}
				if tt.wantLabels != nil {
					assert.Equal(t, tt.wantLabels, vpcPrefix.Labels)
				}
			} else {
				assert.Nil(t, vpcPrefix)
			}
		})
	}

	storedIPBlockTests := []struct {
		name                    string
		storedIPBlockStatus     string
		createMoreSpecificBlock bool
		resizeBeforeLock        bool
		expectedRestore         bool
	}{
		{
			name:                    "undelete ignores a newer more-specific IP Block",
			storedIPBlockStatus:     cdbm.IPBlockStatusReady,
			createMoreSpecificBlock: true,
			expectedRestore:         true,
		},
		{
			name:                "undelete skips a stored IP Block that is not Ready",
			storedIPBlockStatus: cdbm.IPBlockStatusError,
		},
		// Equal lengths must not fully grant a replacement block outside the reported Site CIDR.
		{
			name:                "undelete rechecks containment after the block is resized",
			storedIPBlockStatus: cdbm.IPBlockStatusReady,
			resizeBeforeLock:    true,
		},
	}

	for _, test := range storedIPBlockTests {
		t.Run(test.name, func(t *testing.T) {
			testCtx := context.Background()
			testDBSession := testVpcPrefixInitDB(t)
			defer testDBSession.Close()
			testVPCPrefixSetupSchema(t, testDBSession)

			testProviderOrg := "test-provider-org"
			testProviderUser := testVPCBuildUser(t, testDBSession, uuid.NewString(), testProviderOrg, []string{"FORGE_PROVIDER_ADMIN"})
			testProvider := testVPCSiteBuildInfrastructureProvider(t, testDBSession, "test-provider", testProviderOrg, testProviderUser)
			testTenantOrg := "test-tenant-org"
			testTenantUser := testVPCBuildUser(t, testDBSession, uuid.NewString(), testTenantOrg, []string{"FORGE_TENANT_ADMIN"})
			testTenant := testVPCBuildTenant(t, testDBSession, "test-tenant", testTenantOrg, testTenantUser)
			testSite := testVPCBuildSite(t, testDBSession, testProvider, "test-site", testProviderUser)
			testParentVpc := testVPCBuildVPC(
				t, testDBSession, "parent-vpc", testProvider, testTenant, testSite, cutil.GetPtr(uuid.New()), nil, testTenantUser, cdbm.VpcStatusReady,
			)
			storedIPBlock := testVPCPrefixBuildIPBlock(
				t, testDBSession, "stored-ip-block", testSite, testProvider, &testTenant.ID,
				cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.0.0", 16,
				cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, testTenantUser,
			)

			testIPAMStorage := ipam.NewIpamStorage(testDBSession.DB, nil)
			_, err := ipam.CreateIpamEntryForIPBlock(
				testCtx, testIPAMStorage, storedIPBlock.Prefix, storedIPBlock.PrefixLength,
				storedIPBlock.RoutingType, storedIPBlock.InfrastructureProviderID.String(),
				storedIPBlock.SiteID.String(),
			)
			require.NoError(t, err)

			controllerVpcPrefixID := uuid.New()
			testVpcPrefixDAO := cdbm.NewVpcPrefixDAO(testDBSession)
			_, err = testVpcPrefixDAO.Create(testCtx, nil, cdbm.VpcPrefixCreateInput{
				VpcPrefixID:  &controllerVpcPrefixID,
				Name:         "stored-ip-block-prefix",
				TenantOrg:    testTenant.Org,
				SiteID:       testSite.ID,
				VpcID:        testParentVpc.ID,
				TenantID:     testTenant.ID,
				IpBlockID:    &storedIPBlock.ID,
				Prefix:       "10.20.30.0/24",
				PrefixLength: 24,
				Status:       cdbm.VpcPrefixStatusDeleting,
				CreatedBy:    testTenantUser.ID,
			})
			require.NoError(t, err)
			err = testVpcPrefixDAO.Delete(testCtx, nil, controllerVpcPrefixID)
			require.NoError(t, err)
			// The undelete is deferred while the delete is newer than the staleness threshold,
			// so backdate it past that.
			cwu.TestInventoryAgeDeletedTimestamp(testCtx, t, testDBSession, (*cdbm.VpcPrefix)(nil), controllerVpcPrefixID)

			if test.storedIPBlockStatus != cdbm.IPBlockStatusReady {
				_, err = cdbm.NewIPBlockDAO(testDBSession).Update(testCtx, nil, cdbm.IPBlockUpdateInput{
					IPBlockID: storedIPBlock.ID,
					Status:    &test.storedIPBlockStatus,
				})
				require.NoError(t, err)
			}
			if test.createMoreSpecificBlock {
				testVPCPrefixBuildIPBlock(
					t, testDBSession, "more-specific-ip-block", testSite, testProvider, &testTenant.ID,
					cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.16.0", 20,
					cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, testTenantUser,
				)
			}

			controllerVpcPrefix := &corev1.VpcPrefix{
				Id:    &corev1.VpcPrefixId{Value: controllerVpcPrefixID.String()},
				VpcId: &corev1.VpcId{Value: testParentVpc.ID.String()},
				Config: &corev1.VpcPrefixConfig{
					Prefix: "10.20.30.0/24",
				},
				Metadata: &corev1.Metadata{Name: "stored-ip-block-prefix"},
				Status: &corev1.VpcPrefixStatus{
					TenantState: corev1.TenantState_READY,
				},
			}

			operationCtx := testCtx
			var resizeHook *testVpcPrefixResizeHook
			if test.resizeBeforeLock {
				boundedCtx, cancel := context.WithTimeout(testCtx, 10*time.Second)
				defer cancel()
				resizeHook = &testVpcPrefixResizeHook{
					lockID: cdbm.TenantIPBlockLockID(testTenant.ID, storedIPBlock.ID), blockID: storedIPBlock.ID,
				}
				resizeHook.resize = func() error {
					// Commit a valid disjoint replacement under the same key before the importer owns it.
					// Matching the reported /24 length exercises the full-grant branch if containment is skipped.
					return cdb.WithTx(boundedCtx, testDBSession, func(tx *cdb.Tx) error {
						lockErr := tx.AcquireAdvisoryLock(boundedCtx, resizeHook.lockID, false)
						if lockErr != nil {
							return lockErr
						}
						storage := ipam.NewIpamStorage(testDBSession.DB, tx.GetBunTx())
						deleteErr := ipam.DeleteIpamEntryForIPBlock(boundedCtx, storage, storedIPBlock.Prefix, storedIPBlock.PrefixLength,
							storedIPBlock.RoutingType, testProvider.ID.String(), testSite.ID.String())
						if deleteErr != nil {
							return deleteErr
						}
						_, updateErr := cdbm.NewIPBlockDAO(testDBSession).Update(boundedCtx, tx, cdbm.IPBlockUpdateInput{
							IPBlockID: storedIPBlock.ID, Prefix: cutil.GetPtr("10.99.0.0"), PrefixLength: cutil.GetPtr(24),
						})
						if updateErr != nil {
							return updateErr
						}
						_, createErr := ipam.CreateIpamEntryForIPBlock(boundedCtx, storage, "10.99.0.0", 24,
							storedIPBlock.RoutingType, testProvider.ID.String(), testSite.ID.String())
						return createErr
					})
				}
				testDBSession.DB.AddQueryHook(resizeHook)
				operationCtx = context.WithValue(boundedCtx, testVpcPrefixResizeContext{}, resizeHook)
			}

			testManager := ManageVpcPrefix{dbSession: testDBSession}
			restored := testManager.createOrUpdateVpcPrefixFromSite(operationCtx, testSite, nil, controllerVpcPrefix)
			if resizeHook != nil {
				// Observe the injected commit and locked read before any verification query can run.
				require.True(t, resizeHook.applied)
				require.NoError(t, resizeHook.err)
				require.NotNil(t, resizeHook.reloaded)
				assert.Equal(t, "10.99.0.0", resizeHook.reloaded.Prefix)
				assert.Equal(t, 24, resizeHook.reloaded.PrefixLength)
			}
			if !test.expectedRestore {
				assert.Nil(t, restored)
				deleted, _, getErr := testVpcPrefixDAO.GetAll(
					testCtx,
					nil,
					cdbm.VpcPrefixFilterInput{
						VpcPrefixIDs:   []uuid.UUID{controllerVpcPrefixID},
						IncludeDeleted: true,
					},
					cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
					nil,
				)
				require.NoError(t, getErr)
				require.Len(t, deleted, 1)
				assert.NotNil(t, deleted[0].Deleted)
				if test.resizeBeforeLock {
					assert.Equal(t, cdbm.VpcPrefixStatusDeleting, deleted[0].Status)
					stored, readErr := cdbm.NewIPBlockDAO(testDBSession).GetByID(testCtx, nil, storedIPBlock.ID, nil)
					require.NoError(t, readErr)
					assert.False(t, stored.FullGrant, "the replacement block must remain unclaimed")
					namespace := ipam.GetIpamNamespaceForIPBlock(testCtx, stored.RoutingType, testProvider.ID.String(), testSite.ID.String())
					parent, parentErr := testIPAMStorage.ReadPrefix(testCtx, "10.99.0.0/24", namespace)
					require.NoError(t, parentErr)
					assert.Zero(t, parent.Usage().AcquiredPrefixes)
					_, claimErr := testIPAMStorage.ReadPrefix(testCtx, controllerVpcPrefix.Config.Prefix, namespace)
					require.ErrorIs(t, claimErr, sql.ErrNoRows)
				}
				return
			}
			require.NotNil(t, restored)
			require.NotNil(t, restored.IPBlockID)
			assert.Equal(t, storedIPBlock.ID, *restored.IPBlockID)

			testIPAMer := cipam.NewWithStorage(testIPAMStorage)
			testIPAMer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
				testCtx, storedIPBlock.RoutingType, storedIPBlock.InfrastructureProviderID.String(),
				storedIPBlock.SiteID.String(),
			))
			assert.NotNil(t, testIPAMer.PrefixFrom(testCtx, controllerVpcPrefix.Config.Prefix))
		})
	}

	regressionTests := []struct {
		name string
		run  func(*testing.T)
	}{
		{
			name: "rejects host bits in an equal-length CIDR",
			run:  testCreateOrUpdateVpcPrefixRejectsHostBitsEqualLengthCIDR,
		},
		{
			name: "skips a fully granted IP Block",
			run:  testCreateOrUpdateVpcPrefixSkipsFullGrantIPBlock,
		},
		{
			name: "skips undelete when the stored Prefix differs",
			run:  testCreateOrUpdateVpcPrefixSkipsRestoreWhenPrefixDiffers,
		},
		{
			name: "skips a controller ID owned by another Site",
			run:  testCreateOrUpdateVpcPrefixSkipsIDOwnedByDifferentSite,
		},
	}

	for _, test := range regressionTests {
		t.Run(test.name, test.run)
	}
}

func testCreateOrUpdateVpcPrefixRejectsHostBitsEqualLengthCIDR(t *testing.T) {
	// Regression: a non-canonical equal-length CIDR (host bits set) must not leave the
	// parent IPBlock with FullGrant=true after a soft-skip commits the transaction.
	ctx := context.Background()
	dbSession := testVpcPrefixInitDB(t)
	defer dbSession.Close()
	testVPCPrefixSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testVPCBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testVPCSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	tenantOrg := "test-tenant-org"
	tenantUser := testVPCBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
	tenant := testVPCBuildTenant(t, dbSession, "test-tenant", tenantOrg, tenantUser)
	site := testVPCBuildSite(t, dbSession, provider, "test-site", providerUser)

	parentVpc := testVPCBuildVPC(
		t, dbSession, "parent-vpc", provider, tenant, site, cutil.GetPtr(uuid.New()), nil, tenantUser, cdbm.VpcStatusReady,
	)
	ipBlock := testVPCPrefixBuildIPBlock(
		t, dbSession, "test-full-grant-ip-block", site, provider, &tenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.0.0", 16,
		cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, tenantUser,
	)
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
	_, err := ipam.CreateIpamEntryForIPBlock(
		ctx, ipamStorage, ipBlock.Prefix, ipBlock.PrefixLength, ipBlock.RoutingType,
		ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	)
	require.NoError(t, err)

	hostBitsVpcPrefixID := uuid.New()
	manager := ManageVpcPrefix{dbSession: dbSession}
	created := manager.createOrUpdateVpcPrefixFromSite(ctx, site, nil, &corev1.VpcPrefix{
		Id:    &corev1.VpcPrefixId{Value: hostBitsVpcPrefixID.String()},
		VpcId: &corev1.VpcId{Value: parentVpc.ID.String()},
		Config: &corev1.VpcPrefixConfig{
			// netip.ParsePrefix accepts this; Masked() form is 10.20.0.0/16.
			Prefix: "10.20.0.1/16",
		},
		Metadata: &corev1.Metadata{Name: "host-bits-vpc-prefix"},
		Status:   &corev1.VpcPrefixStatus{TenantState: corev1.TenantState_READY},
	})
	assert.Nil(t, created)

	vpcPrefixDAO := cdbm.NewVpcPrefixDAO(dbSession)
	_, err = vpcPrefixDAO.GetByID(ctx, nil, hostBitsVpcPrefixID, nil)
	assert.ErrorIs(t, err, cdb.ErrDoesNotExist)

	ipBlockDAO := cdbm.NewIPBlockDAO(dbSession)
	reloadedIPBlock, err := ipBlockDAO.GetByID(ctx, nil, ipBlock.ID, nil)
	require.NoError(t, err)
	assert.False(t, reloadedIPBlock.FullGrant)

	// A normal REST-style full-grant create on the same IPBlock must still succeed.
	childPrefix, err := ipam.CreateChildIpamEntryForIPBlock(
		ctx, nil, dbSession, ipamStorage, reloadedIPBlock, reloadedIPBlock.PrefixLength,
	)
	require.NoError(t, err)
	assert.Equal(t, "10.20.0.0/16", childPrefix.Cidr)
	reloadedIPBlock, err = ipBlockDAO.GetByID(ctx, nil, ipBlock.ID, nil)
	require.NoError(t, err)
	assert.True(t, reloadedIPBlock.FullGrant)
}

func testCreateOrUpdateVpcPrefixSkipsFullGrantIPBlock(t *testing.T) {
	// Regression: FullGrant lives only in the REST DB, so the ipam library reports a fully
	// granted IPBlock as empty. Recovery must not carve a child CIDR out of it.
	ctx := context.Background()
	dbSession := testVpcPrefixInitDB(t)
	defer dbSession.Close()
	testVPCPrefixSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testVPCBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testVPCSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	tenantOrg := "test-tenant-org"
	tenantUser := testVPCBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
	tenant := testVPCBuildTenant(t, dbSession, "test-tenant", tenantOrg, tenantUser)
	site := testVPCBuildSite(t, dbSession, provider, "test-site", providerUser)

	parentVpc := testVPCBuildVPC(
		t, dbSession, "parent-vpc", provider, tenant, site, cutil.GetPtr(uuid.New()), nil, tenantUser, cdbm.VpcStatusReady,
	)
	ipBlock := testVPCPrefixBuildIPBlock(
		t, dbSession, "test-full-grant-ip-block", site, provider, &tenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.0.0", 16,
		cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, tenantUser,
	)
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
	_, err := ipam.CreateIpamEntryForIPBlock(
		ctx, ipamStorage, ipBlock.Prefix, ipBlock.PrefixLength, ipBlock.RoutingType,
		ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	)
	require.NoError(t, err)

	// Full-grant the whole IPBlock the way the REST create path does.
	_, err = ipam.CreateChildIpamEntryForIPBlock(
		ctx, nil, dbSession, ipamStorage, ipBlock, ipBlock.PrefixLength,
	)
	require.NoError(t, err)
	ipBlockDAO := cdbm.NewIPBlockDAO(dbSession)
	fullGrantedIPBlock, err := ipBlockDAO.GetByID(ctx, nil, ipBlock.ID, nil)
	require.NoError(t, err)
	require.True(t, fullGrantedIPBlock.FullGrant)

	childVpcPrefixID := uuid.New()
	manager := ManageVpcPrefix{dbSession: dbSession}
	created := manager.createOrUpdateVpcPrefixFromSite(ctx, site, nil, &corev1.VpcPrefix{
		Id:    &corev1.VpcPrefixId{Value: childVpcPrefixID.String()},
		VpcId: &corev1.VpcId{Value: parentVpc.ID.String()},
		Config: &corev1.VpcPrefixConfig{
			Prefix: "10.20.30.0/24",
		},
		Metadata: &corev1.Metadata{Name: "full-grant-child-vpc-prefix"},
		Status:   &corev1.VpcPrefixStatus{TenantState: corev1.TenantState_READY},
	})
	assert.Nil(t, created)

	vpcPrefixDAO := cdbm.NewVpcPrefixDAO(dbSession)
	_, err = vpcPrefixDAO.GetByID(ctx, nil, childVpcPrefixID, nil)
	assert.ErrorIs(t, err, cdb.ErrDoesNotExist)

	ipamer := cipam.NewWithStorage(ipamStorage)
	ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
		ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	))
	assert.Nil(t, ipamer.PrefixFrom(ctx, "10.20.30.0/24"))

	reloadedIPBlock, err := ipBlockDAO.GetByID(ctx, nil, ipBlock.ID, nil)
	require.NoError(t, err)
	assert.True(t, reloadedIPBlock.FullGrant)
}

func testCreateOrUpdateVpcPrefixSkipsRestoreWhenPrefixDiffers(t *testing.T) {
	// Soft-deleted row stores 10.20.30.0/24; Site reports the same controller UUID with a
	// different CIDR in the same IPBlock. Undelete must not acquire the reported CIDR.
	ctx := context.Background()
	dbSession := testVpcPrefixInitDB(t)
	defer dbSession.Close()
	testVPCPrefixSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testVPCBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testVPCSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	tenantOrg := "test-tenant-org"
	tenantUser := testVPCBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
	tenant := testVPCBuildTenant(t, dbSession, "test-tenant", tenantOrg, tenantUser)
	site := testVPCBuildSite(t, dbSession, provider, "test-site", providerUser)

	parentVpc := testVPCBuildVPC(
		t, dbSession, "parent-vpc", provider, tenant, site, cutil.GetPtr(uuid.New()), nil, tenantUser, cdbm.VpcStatusReady,
	)
	ipBlock := testVPCPrefixBuildIPBlock(
		t, dbSession, "test-prefix-mismatch-ip-block", site, provider, &tenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.0.0", 16,
		cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, tenantUser,
	)
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
	_, err := ipam.CreateIpamEntryForIPBlock(
		ctx, ipamStorage, ipBlock.Prefix, ipBlock.PrefixLength, ipBlock.RoutingType,
		ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	)
	require.NoError(t, err)

	storedCIDR := "10.20.30.0/24"
	reportedCIDR := "10.20.31.0/24"
	vpcPrefixID := uuid.New()
	vpcPrefixDAO := cdbm.NewVpcPrefixDAO(dbSession)
	_, err = vpcPrefixDAO.Create(ctx, nil, cdbm.VpcPrefixCreateInput{
		VpcPrefixID:  &vpcPrefixID,
		Name:         "stored-vpc-prefix",
		TenantOrg:    tenant.Org,
		SiteID:       site.ID,
		VpcID:        parentVpc.ID,
		TenantID:     tenant.ID,
		IpBlockID:    &ipBlock.ID,
		Prefix:       storedCIDR,
		PrefixLength: 24,
		Status:       cdbm.VpcPrefixStatusDeleting,
		CreatedBy:    tenantUser.ID,
	})
	require.NoError(t, err)
	require.NoError(t, vpcPrefixDAO.Delete(ctx, nil, vpcPrefixID))

	deleted, _, err := vpcPrefixDAO.GetAll(
		ctx,
		nil,
		cdbm.VpcPrefixFilterInput{VpcPrefixIDs: []uuid.UUID{vpcPrefixID}, IncludeDeleted: true},
		cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
		nil,
	)
	require.NoError(t, err)
	require.Len(t, deleted, 1)
	require.NotNil(t, deleted[0].Deleted)
	deletedAt := *deleted[0].Deleted

	manager := ManageVpcPrefix{dbSession: dbSession}
	created := manager.createOrUpdateVpcPrefixFromSite(ctx, site, nil, &corev1.VpcPrefix{
		Id:    &corev1.VpcPrefixId{Value: vpcPrefixID.String()},
		VpcId: &corev1.VpcId{Value: parentVpc.ID.String()},
		Config: &corev1.VpcPrefixConfig{
			Prefix: reportedCIDR,
		},
		Metadata: &corev1.Metadata{Name: "drifted-vpc-prefix"},
		Status:   &corev1.VpcPrefixStatus{TenantState: corev1.TenantState_READY},
	})
	assert.Nil(t, created)

	stillDeleted, _, err := vpcPrefixDAO.GetAll(
		ctx,
		nil,
		cdbm.VpcPrefixFilterInput{VpcPrefixIDs: []uuid.UUID{vpcPrefixID}, IncludeDeleted: true},
		cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
		nil,
	)
	require.NoError(t, err)
	require.Len(t, stillDeleted, 1)
	require.NotNil(t, stillDeleted[0].Deleted)
	assert.Equal(t, deletedAt, *stillDeleted[0].Deleted)
	assert.Equal(t, storedCIDR, stillDeleted[0].Prefix)

	_, err = vpcPrefixDAO.GetByID(ctx, nil, vpcPrefixID, nil)
	assert.ErrorIs(t, err, cdb.ErrDoesNotExist)

	ipamer := cipam.NewWithStorage(ipamStorage)
	ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
		ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	))
	assert.Nil(t, ipamer.PrefixFrom(ctx, reportedCIDR))
	assert.Nil(t, ipamer.PrefixFrom(ctx, storedCIDR))
}

// TestManageVpcPrefix_DeleteVpcPrefixFromDB protects current ownership when cleanup uses an older inventory row.
func TestManageVpcPrefix_DeleteVpcPrefixFromDB(t *testing.T) {
	tests := []struct {
		name        string
		change      string
		wantError   bool
		wantDeleted bool
		wantClaim   bool
		wantStatus  string
	}{
		{name: "rejects a missing parent ID", change: "missing parent", wantError: true, wantClaim: true, wantStatus: cdbm.VpcPrefixStatusDeleting},
		// Cleanup must load the relation itself after acquiring the allocation lock.
		{name: "reloads the allocation and deletes the prefix", wantDeleted: true},
		// Legacy Deleted status still owns its IPAM claim until inventory removes the row.
		{name: "releases a prefix in legacy Deleted status", change: "deleted status", wantDeleted: true},
		// A previously Deleting snapshot cannot remove a row that is active again.
		{name: "preserves a row that is no longer deleting", change: "ready", wantClaim: true, wantStatus: cdbm.VpcPrefixStatusReady},
		// Another sweep and claimant can complete before this stale snapshot reaches the lock.
		{name: "preserves a replacement claim after an earlier cleanup", change: "replacement", wantDeleted: true, wantClaim: true},
		// The same UUID can return to Deleting after restoration; its newer allocation must survive an old sweep.
		{name: "preserves a restored row that is deleting again", change: "restored", wantClaim: true, wantStatus: cdbm.VpcPrefixStatusDeleting},
		// A shared holder distinguishes the required exclusive lock from another shared acquisition.
		{name: "defers while the tenant block lock is held", change: "locked", wantError: true, wantClaim: true, wantStatus: cdbm.VpcPrefixStatusDeleting},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			ctx := context.Background()
			dbSession := testVpcPrefixInitDB(t)
			defer dbSession.Close()
			testVPCPrefixSetupSchema(t, dbSession)

			providerOrg := "test-provider-org"
			providerUser := testVPCBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
			provider := testVPCSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
			tenantOrg := "test-tenant-org"
			tenantUser := testVPCBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
			tenant := testVPCBuildTenant(t, dbSession, "test-tenant", tenantOrg, tenantUser)
			site := testVPCBuildSite(t, dbSession, provider, "test-site", providerUser)
			parentVpc := testVPCBuildVPC(
				t, dbSession, "parent-vpc", provider, tenant, site, nil, nil, tenantUser, cdbm.VpcStatusReady,
			)
			ipBlock := testVPCPrefixBuildIPBlock(
				t, dbSession, "delete-ip-block", site, provider, &tenant.ID,
				cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.0.0", 16,
				cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, tenantUser,
			)

			ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
			_, err := ipam.CreateIpamEntryForIPBlock(
				ctx, ipamStorage, ipBlock.Prefix, ipBlock.PrefixLength, ipBlock.RoutingType,
				ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
			)
			require.NoError(t, err)

			prefix := "10.20.30.0/24"
			prefixLength := 24
			_, err = ipam.AcquireSpecificChildIpamEntryForIPBlock(
				ctx, nil, dbSession, ipamStorage, ipBlock, prefix,
			)
			require.NoError(t, err)

			vpcPrefix := testVPCBuildVPCPrefix(
				t, dbSession, "delete-vpc-prefix", site, tenant, parentVpc.ID, &ipBlock.ID,
				&prefix, &prefixLength, cdbm.VpcPrefixStatusDeleting, tenantUser,
			)
			require.Nil(t, vpcPrefix.IPBlock, "cleanup must reload the allocation relation")
			manager := ManageVpcPrefix{dbSession: dbSession}
			vpcPrefixDAO := cdbm.NewVpcPrefixDAO(dbSession)
			// Bound the interleaving after schema and allocation fixtures are ready.
			ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
			defer cancel()
			var replacementID uuid.UUID
			var restoredSnapshot *cdbm.VpcPrefix
			switch test.change {
			case "missing parent":
				vpcPrefix.IPBlockID = nil
			case "deleted status":
				// Cleanup of the legacy terminal status uses its current snapshot, with the claim still held.
				vpcPrefix, err = vpcPrefixDAO.Update(ctx, nil, cdbm.VpcPrefixUpdateInput{VpcPrefixID: vpcPrefix.ID, Status: cutil.GetPtr(cdbm.VpcPrefixStatusDeleted)})
				require.NoError(t, err)
			case "ready":
				// Retain the old Deleting object while the persisted status changes.
				_, err = vpcPrefixDAO.Update(ctx, nil, cdbm.VpcPrefixUpdateInput{VpcPrefixID: vpcPrefix.ID, Status: cutil.GetPtr(cdbm.VpcPrefixStatusReady)})
				require.NoError(t, err)
			case "replacement":
				// Complete the first cleanup, then assign the exact released CIDR to another row.
				err = cdb.WithTx(ctx, dbSession, func(tx *cdb.Tx) error {
					return manager.deleteVpcPrefixFromDB(ctx, tx, vpcPrefix, zerolog.Nop())
				})
				require.NoError(t, err)
				_, err = ipam.AcquireSpecificChildIpamEntryForIPBlock(ctx, nil, dbSession, ipamStorage, ipBlock, prefix)
				require.NoError(t, err)
				replacement := testVPCBuildVPCPrefix(t, dbSession, "replacement-vpc-prefix", site, tenant, parentVpc.ID, &ipBlock.ID, &prefix, &prefixLength, cdbm.VpcPrefixStatusReady, tenantUser)
				replacementID = replacement.ID
			case "restored":
				// Finish the original deletion before restoring the same row and exact claim.
				err = cdb.WithTx(ctx, dbSession, func(tx *cdb.Tx) error {
					return manager.deleteVpcPrefixFromDB(ctx, tx, vpcPrefix, zerolog.Nop())
				})
				require.NoError(t, err)
				_, err = vpcPrefixDAO.GetByID(ctx, nil, vpcPrefix.ID, nil)
				require.ErrorIs(t, err, cdb.ErrDoesNotExist)
				err = cdb.WithTx(ctx, dbSession, func(tx *cdb.Tx) error {
					lockErr := tx.TryAcquireAdvisoryLock(ctx, cdbm.TenantIPBlockLockID(tenant.ID, ipBlock.ID), nil)
					if lockErr != nil {
						return lockErr
					}
					freshBlock, restoreErr := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, tx, ipBlock.ID, nil)
					if restoreErr != nil {
						return restoreErr
					}
					txStorage := ipam.NewIpamStorage(dbSession.DB, tx.GetBunTx())
					_, restoreErr = ipam.AcquireSpecificChildIpamEntryForIPBlock(ctx, tx, dbSession, txStorage, freshBlock, prefix)
					if restoreErr != nil {
						return restoreErr
					}
					_, restoreErr = vpcPrefixDAO.Clear(ctx, tx, cdbm.VpcPrefixClearInput{VpcPrefixID: vpcPrefix.ID, Deleted: true})
					if restoreErr != nil {
						return restoreErr
					}
					_, restoreErr = vpcPrefixDAO.Update(ctx, tx, cdbm.VpcPrefixUpdateInput{VpcPrefixID: vpcPrefix.ID, Status: cutil.GetPtr(cdbm.VpcPrefixStatusReady)})
					if restoreErr != nil {
						return restoreErr
					}
					restoredSnapshot, restoreErr = vpcPrefixDAO.Update(ctx, tx, cdbm.VpcPrefixUpdateInput{VpcPrefixID: vpcPrefix.ID, Status: cutil.GetPtr(cdbm.VpcPrefixStatusDeleting)})
					return restoreErr
				})
				require.NoError(t, err)
				require.False(t, restoredSnapshot.Updated.Equal(vpcPrefix.Updated), "restoration must advance the deletion snapshot's revision")
			case "locked":
				lockingTx, lockErr := cdb.BeginTx(ctx, dbSession, nil)
				require.NoError(t, lockErr)
				defer lockingTx.RollbackWithLog(ctx, zerolog.Nop())
				lockErr = lockingTx.TryAcquireSharedAdvisoryLock(ctx, cdbm.TenantIPBlockLockID(tenant.ID, ipBlock.ID), nil)
				require.NoError(t, lockErr)
			}

			var lockHook *testVpcPrefixCleanupLockHook
			operationCtx := ctx
			if test.change == "" {
				// The successful cleanup must reload ownership after taking the key.
				lockHook = &testVpcPrefixCleanupLockHook{
					dbSession: dbSession, prefixID: vpcPrefix.ID,
					lockID: cdbm.TenantIPBlockLockID(tenant.ID, ipBlock.ID),
				}
				dbSession.DB.AddQueryHook(lockHook)
				operationCtx = context.WithValue(ctx, testVpcPrefixCleanupLockContext{}, lockHook)
			}
			tx, err := cdb.BeginTx(ctx, dbSession, nil)
			require.NoError(t, err)
			defer tx.RollbackWithLog(ctx, zerolog.Nop())
			err = manager.deleteVpcPrefixFromDB(operationCtx, tx, vpcPrefix, zerolog.Nop())
			if test.wantError {
				if test.change == "missing parent" {
					require.ErrorContains(t, err, "no persisted parent IP Block ID")
				} else {
					require.ErrorIs(t, err, cdb.ErrXactAdvisoryLockFailed)
				}
				// The caller must still own rollback after a refused cleanup.
				require.NoError(t, tx.Rollback())
			} else {
				require.NoError(t, err)
				require.NoError(t, tx.Commit())
			}
			if lockHook != nil {
				require.True(t, lockHook.observed, "the cleanup must reload its VPC Prefix row")
				require.ErrorIs(t, lockHook.err, cdb.ErrXactAdvisoryLockFailed, "the allocation key must be held during the reload")
			}

			current, getErr := vpcPrefixDAO.GetByID(ctx, nil, vpcPrefix.ID, nil)
			if test.wantDeleted {
				require.ErrorIs(t, getErr, cdb.ErrDoesNotExist)
			} else {
				require.NoError(t, getErr)
				assert.Equal(t, test.wantStatus, current.Status)
			}
			if restoredSnapshot != nil {
				assert.True(t, current.Updated.Equal(restoredSnapshot.Updated), "stale cleanup must preserve the restored revision")
				assert.Equal(t, prefix, current.Prefix)
				assert.Equal(t, restoredSnapshot.IPBlockID, current.IPBlockID)
			}
			if replacementID != uuid.Nil {
				replacement, replacementErr := vpcPrefixDAO.GetByID(ctx, nil, replacementID, nil)
				require.NoError(t, replacementErr)
				assert.Equal(t, prefix, replacement.Prefix)
				assert.Equal(t, cdbm.VpcPrefixStatusReady, replacement.Status)
			}

			// Check both the child row and the parent's allocation map, not just PrefixFrom's nil result.
			namespace := ipam.GetIpamNamespaceForIPBlock(ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String())
			_, childErr := ipamStorage.ReadPrefix(ctx, prefix, namespace)
			parent, parentErr := ipamStorage.ReadPrefix(ctx, "10.20.0.0/16", namespace)
			require.NoError(t, parentErr)
			if test.wantClaim {
				require.NoError(t, childErr)
				assert.EqualValues(t, 1, parent.Usage().AcquiredPrefixes)
			} else {
				require.ErrorIs(t, childErr, sql.ErrNoRows)
				assert.Zero(t, parent.Usage().AcquiredPrefixes)
			}
			if restoredSnapshot != nil {
				// A later sweep with the current revision must still complete deletion and return capacity.
				err = cdb.WithTx(ctx, dbSession, func(tx *cdb.Tx) error {
					return manager.deleteVpcPrefixFromDB(ctx, tx, current, zerolog.Nop())
				})
				require.NoError(t, err)
				_, err = vpcPrefixDAO.GetByID(ctx, nil, vpcPrefix.ID, nil)
				require.ErrorIs(t, err, cdb.ErrDoesNotExist)
				_, err = ipamStorage.ReadPrefix(ctx, prefix, namespace)
				require.ErrorIs(t, err, sql.ErrNoRows)
				parent, err = ipamStorage.ReadPrefix(ctx, "10.20.0.0/16", namespace)
				require.NoError(t, err)
				assert.Zero(t, parent.Usage().AcquiredPrefixes)
			}
		})
	}
}

func testCreateOrUpdateVpcPrefixSkipsIDOwnedByDifferentSite(t *testing.T) {
	// Same controller UUID under another site must skip cleanly, not unique-constraint-fail every cycle.
	ctx := context.Background()
	dbSession := testVpcPrefixInitDB(t)
	defer dbSession.Close()
	testVPCPrefixSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testVPCBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testVPCSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	tenantOrg := "test-tenant-org"
	tenantUser := testVPCBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
	tenant := testVPCBuildTenant(t, dbSession, "test-tenant", tenantOrg, tenantUser)
	siteA := testVPCBuildSite(t, dbSession, provider, "test-site-a", providerUser)
	siteB := testVPCBuildSite(t, dbSession, provider, "test-site-b", providerUser)

	vpcA := testVPCBuildVPC(t, dbSession, "vpc-a", provider, tenant, siteA, nil, nil, tenantUser, cdbm.VpcStatusReady)
	vpcB := testVPCBuildVPC(t, dbSession, "vpc-b", provider, tenant, siteB, cutil.GetPtr(uuid.New()), nil, tenantUser, cdbm.VpcStatusReady)

	ipBlockA := testVPCPrefixBuildIPBlock(
		t, dbSession, "ip-block-a", siteA, provider, &tenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly, "10.10.0.0", 16,
		cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, tenantUser,
	)
	ipBlockB := testVPCPrefixBuildIPBlock(
		t, dbSession, "ip-block-b", siteB, provider, &tenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.0.0", 16,
		cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, tenantUser,
	)
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
	_, err := ipam.CreateIpamEntryForIPBlock(
		ctx, ipamStorage, ipBlockB.Prefix, ipBlockB.PrefixLength, ipBlockB.RoutingType,
		ipBlockB.InfrastructureProviderID.String(), ipBlockB.SiteID.String(),
	)
	require.NoError(t, err)

	sharedVpcPrefixID := uuid.New()
	prefixA := "10.10.1.0/24"
	prefixLengthA := 24
	existing, err := cdbm.NewVpcPrefixDAO(dbSession).Create(ctx, nil, cdbm.VpcPrefixCreateInput{
		VpcPrefixID:  &sharedVpcPrefixID,
		Name:         "site-a-vpc-prefix",
		TenantOrg:    tenant.Org,
		SiteID:       siteA.ID,
		VpcID:        vpcA.ID,
		TenantID:     tenant.ID,
		IpBlockID:    &ipBlockA.ID,
		Prefix:       prefixA,
		PrefixLength: prefixLengthA,
		Status:       cdbm.VpcPrefixStatusReady,
		CreatedBy:    tenantUser.ID,
	})
	require.NoError(t, err)
	require.Equal(t, sharedVpcPrefixID, existing.ID)
	require.Equal(t, siteA.ID, existing.SiteID)

	manager := ManageVpcPrefix{dbSession: dbSession}
	created := manager.createOrUpdateVpcPrefixFromSite(ctx, siteB, nil, &corev1.VpcPrefix{
		Id:    &corev1.VpcPrefixId{Value: sharedVpcPrefixID.String()},
		VpcId: &corev1.VpcId{Value: vpcB.ID.String()},
		Config: &corev1.VpcPrefixConfig{
			Prefix: "10.20.1.0/24",
		},
		Metadata: &corev1.Metadata{Name: "site-b-collision-vpc-prefix"},
		Status:   &corev1.VpcPrefixStatus{TenantState: corev1.TenantState_READY},
	})
	assert.Nil(t, created)

	vpcPrefixDAO := cdbm.NewVpcPrefixDAO(dbSession)
	stillOriginal, err := vpcPrefixDAO.GetByID(ctx, nil, sharedVpcPrefixID, nil)
	require.NoError(t, err)
	assert.Equal(t, siteA.ID, stillOriginal.SiteID)
	assert.Equal(t, prefixA, stillOriginal.Prefix)
	assert.Equal(t, "site-a-vpc-prefix", stillOriginal.Name)
	assert.Nil(t, stillOriginal.Deleted)

	siteBPrefixes, _, err := vpcPrefixDAO.GetAll(ctx, nil, cdbm.VpcPrefixFilterInput{
		SiteIDs: []uuid.UUID{siteB.ID},
	}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	require.NoError(t, err)
	assert.Empty(t, siteBPrefixes)

	ipamer := cipam.NewWithStorage(ipamStorage)
	ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
		ctx, ipBlockB.RoutingType, ipBlockB.InfrastructureProviderID.String(), ipBlockB.SiteID.String(),
	))
	assert.Nil(t, ipamer.PrefixFrom(ctx, "10.20.1.0/24"))
}
