// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package subnet

import (
	"bytes"
	"context"
	"database/sql"
	"fmt"
	"reflect"
	"strings"
	"testing"
	"time"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cdbu "github.com/NVIDIA/infra-controller/rest-api/db/pkg/util"
	cipam "github.com/NVIDIA/infra-controller/rest-api/ipam"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	vpactivity "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/activity/vpcprefix"
	sc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
	"github.com/uptrace/bun/extra/bundebug"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/google/uuid"

	"github.com/NVIDIA/infra-controller/rest-api/workflow/internal/config"

	"os"

	"go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"

	"go.temporal.io/sdk/testsuite"

	"github.com/prometheus/client_golang/prometheus"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cwm "github.com/NVIDIA/infra-controller/rest-api/workflow/internal/metrics"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"
)

// testSubnetHookContext scopes fault injection to one inventory call, excluding verification reads.
type testSubnetHookContext struct{}

// testSubnetRestoreHook changes a deletion after its observation and records the
// successful IPAM claim followed by a zero-row conditional restore. The claim
// must roll back while the independently committed deletion remains intact.
type testSubnetRestoreHook struct {
	dbSession      *cdb.Session
	subnetID       uuid.UUID
	blockID        uuid.UUID
	claimCIDR      string
	deletedAt      time.Time
	observedAt     *time.Time
	applied        bool
	changedRows    int64
	claimWritten   bool
	clearAttempted bool
	clearRows      int64
	err            error
}

// BeforeQuery preserves the context; mutation and observations happen after queries finish.
func (h *testSubnetRestoreHook) BeforeQuery(ctx context.Context, _ *bun.QueryEvent) context.Context {
	return ctx
}

// AfterQuery matches scanned models rather than depending on a SELECT's column order.
func (h *testSubnetRestoreHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	if ctx.Value(testSubnetHookContext{}) != h || event.Err != nil || event.Model == nil {
		return
	}
	if _, ok := event.IQuery.(*bun.SelectQuery); ok && !h.applied {
		if rows, ok := event.Model.Value().(*[]cdbm.Subnet); ok {
			for _, row := range *rows {
				if row.ID != h.subnetID || row.Deleted == nil {
					continue
				}
				h.observedAt = row.Deleted
				h.applied = true
				// This independent write represents a later committed deletion, not a workflow marker.
				result, err := h.dbSession.DB.NewUpdate().Model((*cdbm.Subnet)(nil)).
					Set("deleted = ?", h.deletedAt).Where("id = ?", h.subnetID).WhereAllWithDeleted().Exec(context.WithValue(ctx, testSubnetHookContext{}, false))
				h.err = err
				if err == nil {
					h.changedRows, h.err = result.RowsAffected()
				}
				return
			}
		}
	}
	if _, ok := event.IQuery.(*bun.InsertQuery); ok {
		if prefix, ok := event.Model.Value().(*cipam.BunPrefix); ok && prefix.Cidr == h.claimCIDR {
			h.claimWritten = true
		}
	}
	if _, ok := event.IQuery.(*bun.UpdateQuery); ok {
		switch row := event.Model.Value().(type) {
		case *cdbm.IPBlock:
			if row.ID == h.blockID && row.FullGrant {
				h.claimWritten = true
			}
		case *cdbm.Subnet:
			if row.ID == h.subnetID && row.Status == "" && event.Result != nil {
				h.clearAttempted = true
				h.clearRows, h.err = event.Result.RowsAffected()
			}
		}
	}
}

// testSubnetLockHook runs a bounded interleaving at the selected transaction lock.
// Callbacks use an unmarked context so nested activity work does not intercept itself.
type testSubnetLockHook struct {
	lockID   uint64
	blockID  uuid.UUID
	before   func()
	after    func()
	applied  bool
	reloaded *cdbm.IPBlock
}

// BeforeQuery can change decision inputs immediately before inventory takes its lock.
func (h *testSubnetLockHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if ctx.Value(testSubnetHookContext{}) == h && !h.applied && strings.Contains(event.Query, fmt.Sprintf("pg_try_advisory_xact_lock(%d)", h.lockID)) && h.before != nil {
		h.applied = true
		h.before()
	}
	return ctx
}

// AfterQuery can run another activity under the shared key and record a selected block's reload.
func (h *testSubnetLockHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	if ctx.Value(testSubnetHookContext{}) != h || event.Err != nil {
		return
	}
	if !h.applied && strings.Contains(event.Query, fmt.Sprintf("pg_try_advisory_xact_lock(%d)", h.lockID)) && h.after != nil {
		h.applied = true
		h.after()
	}
	if !h.applied || event.Model == nil {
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

func testSubnetInitDB(t *testing.T) *cdb.Session {
	dbSession := cdbu.GetTestDBSession(t, false)
	dbSession.DB.AddQueryHook(bundebug.NewQueryHook(
		bundebug.WithEnabled(false),
		bundebug.FromEnv("BUNDEBUG"),
	))
	return dbSession
}

func testSubnetSetupSchema(t *testing.T, dbSession *cdb.Session) {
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
	// create Domain table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Domain)(nil))
	assert.Nil(t, err)
	// create IPBlock table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.IPBlock)(nil))
	assert.Nil(t, err)
	// create VPC table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Vpc)(nil))
	assert.Nil(t, err)
	// create Subnet table
	err = dbSession.DB.ResetModel(context.Background(), (*cdbm.Subnet)(nil))
	assert.Nil(t, err)
	// setup ipam table
	ipamStorage := cipam.NewBunStorage(dbSession.DB, nil)
	assert.Nil(t, ipamStorage.ApplyDbSchema())
	assert.Nil(t, ipamStorage.DeleteAllPrefixes(context.Background(), ""))
}

// testSubnetSiteBuildInfrastructureProvider Building Infra Provider in DB
func testSubnetSiteBuildInfrastructureProvider(t *testing.T, dbSession *cdb.Session, name string, org string, user *cdbm.User) *cdbm.InfrastructureProvider {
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

// testSubnetBuildSite Building Site in DB
func testSubnetBuildSite(t *testing.T, dbSession *cdb.Session, ip *cdbm.InfrastructureProvider, name string, user *cdbm.User) *cdbm.Site {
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

// testSubnetBuildTenant Building Tenant in DB
func testSubnetBuildTenant(t *testing.T, dbSession *cdb.Session, name string, org string, user *cdbm.User) *cdbm.Tenant {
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

// testSubnetBuildUser Building User in DB
func testSubnetBuildUser(t *testing.T, dbSession *cdb.Session, starfleetID string, org string, roles []string) *cdbm.User {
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

// testSubnetBuildVPC Building VPC in DB
func testSubnetBuildVPC(t *testing.T, dbSession *cdb.Session, name string, ip *cdbm.InfrastructureProvider, tn *cdbm.Tenant, st *cdbm.Site, ct *uuid.UUID, lb map[string]string, user *cdbm.User) *cdbm.Vpc {
	vpcDAO := cdbm.NewVpcDAO(dbSession)

	input := cdbm.VpcCreateInput{
		Name:                      name,
		Description:               cutil.GetPtr("Test VPC"),
		Org:                       tn.Org,
		InfrastructureProviderID:  ip.ID,
		TenantID:                  tn.ID,
		SiteID:                    st.ID,
		NetworkVirtualizationType: cutil.GetPtr(cdbm.VpcEthernetVirtualizer),
		ControllerVpcID:           ct,
		Labels:                    lb,
		Status:                    cdbm.VpcStatusReady,
		CreatedBy:                 *user,
	}

	vpc, err := vpcDAO.Create(context.Background(), nil, input)
	assert.Nil(t, err)

	return vpc
}

// testSubnetBuildDomain Building Domain in DB
func testSubnetBuildDomain(t *testing.T, dbSession *cdb.Session, hostname, org string, user *cdbm.User) *cdbm.Domain {
	domain := &cdbm.Domain{
		ID:        uuid.New(),
		Hostname:  hostname,
		Org:       org,
		Status:    cdbm.DomainStatusPending,
		CreatedBy: user.ID,
	}
	_, err := dbSession.DB.NewInsert().Model(domain).Exec(context.Background())
	assert.Nil(t, err)
	return domain
}

// testSubnetBuildSubnet Building Subnet in DB
func testSubnetBuildSubnet(t *testing.T, dbSession *cdb.Session, name string, tenant *cdbm.Tenant, vpc *cdbm.Vpc, ctrlSegmentID *uuid.UUID, routingType *string, ipv4prefix *string, ipv4gateway *string, ipv4BlockID *uuid.UUID, ipBlockSize int, status string, user *cdbm.User) *cdbm.Subnet {
	subnetDAO := cdbm.NewSubnetDAO(dbSession)

	subnet, err := subnetDAO.Create(context.Background(), nil, cdbm.SubnetCreateInput{
		Name:                       name,
		Description:                cutil.GetPtr("Test Subnet"),
		Org:                        tenant.Org,
		SiteID:                     vpc.SiteID,
		VpcID:                      vpc.ID,
		TenantID:                   tenant.ID,
		ControllerNetworkSegmentID: ctrlSegmentID,
		RoutingType:                routingType,
		IPv4Prefix:                 ipv4prefix,
		IPv4Gateway:                ipv4gateway,
		IPv4BlockID:                ipv4BlockID,
		PrefixLength:               ipBlockSize,
		Status:                     status,
		CreatedBy:                  user.ID,
	})
	assert.Nil(t, err)

	return subnet
}

// testSubnetBuildIPBlock Building IPBlock in DB
func testSubnetBuildIPBlock(t *testing.T, dbSession *cdb.Session, name string, site *cdbm.Site, ip *cdbm.InfrastructureProvider, tenantID *uuid.UUID, routingType, prefix string, blockSize int, protocolVersion string, fullGrant bool, status string, user *cdbm.User) *cdbm.IPBlock {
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

func testBuildNetworkSegment(id, name string, mtu *int32, state corev1.TenantState, segmentType corev1.NetworkSegmentType) *corev1.NetworkSegment {
	seg := &corev1.NetworkSegment{
		Id:       &corev1.NetworkSegmentId{Value: id},
		Metadata: &corev1.Metadata{Name: name},
		Config: &corev1.NetworkSegmentConfig{
			SegmentType: segmentType,
		},
		Status: &corev1.NetworkSegmentStatus{
			TenantState: state,
		},
	}
	if mtu != nil {
		seg.Config.Mtu = mtu
	}
	return seg
}

// TestManageSubnet_DeleteSubnetFromDB checks contention and stale cleanup ownership
// for the distinct child-prefix and full-grant persistence paths.
func TestManageSubnet_DeleteSubnetFromDB(t *testing.T) {
	ctx := context.Background()
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)
	user := testSubnetBuildUser(t, dbSession, "cleanup-user", "cleanup-org", nil)
	provider := testSubnetSiteBuildInfrastructureProvider(t, dbSession, "cleanup-provider", "cleanup-org", user)
	tenant := testSubnetBuildTenant(t, dbSession, "cleanup-tenant", "cleanup-tenant-org", user)
	site := testSubnetBuildSite(t, dbSession, provider, "cleanup-site", user)
	vpc := testSubnetBuildVPC(t, dbSession, "cleanup-vpc", provider, tenant, site, nil, nil, user)
	storage := ipam.NewIpamStorage(dbSession.DB, nil)
	ipamer := cipam.NewWithStorage(storage)
	ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(ctx, cdbm.IPBlockRoutingTypeDatacenterOnly, provider.ID.String(), site.ID.String()))
	manager := ManageSubnet{dbSession: dbSession}

	cases := []struct {
		name          string
		prefix        string
		prefixLength  int
		statusChanged bool
		newerDeletion bool
	}{
		// A child claim changes the IPAM tree beneath the allocated block.
		{name: "child prefix", prefix: "192.0.8.0", prefixLength: 26},
		// An equal-sized claim changes the IPBlock FullGrant marker instead.
		{name: "full grant", prefix: "192.0.9.0", prefixLength: 24},
		// An active row that changed status must retain ownership despite the old Deleting snapshot.
		{name: "preserves a row that is no longer deleting", prefix: "192.0.10.0", prefixLength: 26, statusChanged: true},
		// Matching ID and status cannot authorize an older sweep after restoration and another DELETE.
		{name: "preserves a newer deletion of the same row", prefix: "192.0.11.0", prefixLength: 26, newerDeletion: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			block := testSubnetBuildIPBlock(t, dbSession, tc.name, site, provider, &tenant.ID,
				cdbm.IPBlockRoutingTypeDatacenterOnly, tc.prefix, 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, user)
			_, err := ipam.CreateIpamEntryForIPBlock(ctx, storage, block.Prefix, block.PrefixLength, block.RoutingType, provider.ID.String(), site.ID.String())
			require.NoError(t, err)
			claim, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, storage, block, tc.prefixLength)
			require.NoError(t, err)
			prefix, _, err := ipam.ParseCidrIntoPrefixAndBlockSize(claim.Cidr)
			require.NoError(t, err)
			subnet := testSubnetBuildSubnet(t, dbSession, tc.name, tenant, vpc, nil, &block.RoutingType,
				&prefix, nil, &block.ID, tc.prefixLength, cdbm.SubnetStatusDeleting, user)
			subnet.IPv4Block = block

			// Give the cleanup interleaving its full budget after the fixture is ready.
			ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
			defer cancel()
			if tc.newerDeletion {
				// Finish the first deletion while retaining the sweep's original snapshot.
				var applied bool
				err = cdb.WithTx(ctx, dbSession, func(tx *cdb.Tx) error {
					var deleteErr error
					applied, deleteErr = manager.deleteSubnetFromDB(ctx, tx, subnet)
					return deleteErr
				})
				require.NoError(t, err)
				require.True(t, applied)

				// Restore the same row and exact claim, then accept a new deletion before the old sweep resumes.
				err = cdb.WithTx(ctx, dbSession, func(tx *cdb.Tx) error {
					lockErr := tx.TryAcquireAdvisoryLock(ctx, cdbm.TenantIPBlockLockID(tenant.ID, block.ID), nil)
					if lockErr != nil {
						return lockErr
					}
					restoreStorage := ipam.NewIpamStorage(dbSession.DB, tx.GetBunTx())
					_, restoreErr := ipam.AcquireSpecificChildIpamEntryForIPBlock(ctx, tx, dbSession, restoreStorage, block, claim.Cidr)
					if restoreErr != nil {
						return restoreErr
					}
					dao := cdbm.NewSubnetDAO(dbSession)
					_, restoreErr = dao.Clear(ctx, tx, cdbm.SubnetClearInput{SubnetId: subnet.ID, Deleted: true})
					if restoreErr != nil {
						return restoreErr
					}
					_, restoreErr = dao.Update(ctx, tx, cdbm.SubnetUpdateInput{SubnetId: subnet.ID, Status: cutil.GetPtr(cdbm.SubnetStatusReady)})
					if restoreErr != nil {
						return restoreErr
					}
					_, restoreErr = dao.Update(ctx, tx, cdbm.SubnetUpdateInput{SubnetId: subnet.ID, Status: cutil.GetPtr(cdbm.SubnetStatusDeleting)})
					return restoreErr
				})
				require.NoError(t, err)
			}
			if tc.statusChanged || tc.newerDeletion {
				wantStatus := cdbm.SubnetStatusDeleting
				if tc.statusChanged {
					// Preserve the captured Deleting snapshot while another writer makes the row Ready.
					_, err = cdbm.NewSubnetDAO(dbSession).Update(ctx, nil, cdbm.SubnetUpdateInput{
						SubnetId: subnet.ID, Status: cutil.GetPtr(cdbm.SubnetStatusReady),
					})
					require.NoError(t, err)
					wantStatus = cdbm.SubnetStatusReady
				}
				beforeCleanup, err := cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, subnet.ID, nil)
				require.NoError(t, err)
				require.False(t, beforeCleanup.Updated.Equal(subnet.Updated), "the persisted row must have a newer revision than the sweep")
				tx, err := cdb.BeginTx(ctx, dbSession, nil)
				require.NoError(t, err)
				defer func() { _ = tx.Rollback() }()
				applied, err := manager.deleteSubnetFromDB(ctx, tx, subnet)
				require.NoError(t, err)
				assert.False(t, applied)
				require.NoError(t, tx.Commit())
				current, err := cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, subnet.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, wantStatus, current.Status)
				assert.True(t, beforeCleanup.Updated.Equal(current.Updated), "stale cleanup must leave the newer row untouched")
				_, err = storage.ReadPrefix(ctx, claim.Cidr, claim.Namespace)
				require.NoError(t, err)
				parent, err := storage.ReadPrefix(ctx, fmt.Sprintf("%s/%d", block.Prefix, block.PrefixLength), claim.Namespace)
				require.NoError(t, err)
				assert.EqualValues(t, 1, parent.Usage().AcquiredPrefixes)
				if tc.newerDeletion {
					// A later inventory with the current snapshot can complete this deletion.
					err = cdb.WithTx(ctx, dbSession, func(tx *cdb.Tx) error {
						var deleteErr error
						applied, deleteErr = manager.deleteSubnetFromDB(ctx, tx, current)
						return deleteErr
					})
					require.NoError(t, err)
					assert.True(t, applied)
					_, err = cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, subnet.ID, nil)
					require.ErrorIs(t, err, cdb.ErrDoesNotExist)
					_, err = storage.ReadPrefix(ctx, claim.Cidr, claim.Namespace)
					require.ErrorIs(t, err, sql.ErrNoRows)
					parent, err = storage.ReadPrefix(ctx, fmt.Sprintf("%s/%d", block.Prefix, block.PrefixLength), claim.Namespace)
					require.NoError(t, err)
					assert.Zero(t, parent.Usage().AcquiredPrefixes)
				}
				return
			}

			lockingTx, err := cdb.BeginTx(ctx, dbSession, nil)
			require.NoError(t, err)
			defer func() { _ = lockingTx.Rollback() }()
			lockID := cdbm.TenantIPBlockLockID(tenant.ID, block.ID)
			// A shared holder distinguishes exclusive cleanup from an accidental shared request.
			require.NoError(t, lockingTx.TryAcquireSharedAdvisoryLock(ctx, lockID, nil))
			refusedTx, err := cdb.BeginTx(ctx, dbSession, nil)
			require.NoError(t, err)
			defer func() { _ = refusedTx.Rollback() }()

			applied, err := manager.deleteSubnetFromDB(ctx, refusedTx, subnet)
			assert.False(t, applied)
			require.ErrorIs(t, err, cdb.ErrXactAdvisoryLockFailed)
			require.NoError(t, refusedTx.Rollback(), "the caller owns rollback after refusal")
			// Refusal must preserve both the row and its exact allocation, not just return an error.
			_, err = cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, subnet.ID, nil)
			require.NoError(t, err)
			storedBlock, err := cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, block.ID, nil)
			require.NoError(t, err)
			assert.Equal(t, tc.prefixLength == block.PrefixLength, storedBlock.FullGrant)
			assert.NotNil(t, ipamer.PrefixFrom(ctx, claim.Cidr))

			require.NoError(t, lockingTx.Rollback())
			cleanupTx, err := cdb.BeginTx(ctx, dbSession, nil)
			require.NoError(t, err)
			defer func() { _ = cleanupTx.Rollback() }()
			applied, err = manager.deleteSubnetFromDB(ctx, cleanupTx, subnet)
			assert.True(t, applied)
			require.NoError(t, err)
			require.NoError(t, cleanupTx.Commit())
			_, err = cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, subnet.ID, nil)
			require.ErrorIs(t, err, cdb.ErrDoesNotExist)
			storedBlock, err = cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, block.ID, nil)
			require.NoError(t, err)
			assert.False(t, storedBlock.FullGrant)
			if tc.prefixLength > block.PrefixLength {
				_, err = storage.ReadPrefix(ctx, claim.Cidr, claim.Namespace)
				require.ErrorIs(t, err, sql.ErrNoRows)
			} else {
				assert.NotNil(t, ipamer.PrefixFrom(ctx, claim.Cidr), "the ungranted parent remains available")
			}

			// Reusing the exact claim after cleanup proves both child and parent accounting were returned.
			block, err = cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, block.ID, nil)
			require.NoError(t, err)
			replacementClaim, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, storage, block, tc.prefixLength)
			require.NoError(t, err)
			require.Equal(t, claim.Cidr, replacementClaim.Cidr)
			replacement := testSubnetBuildSubnet(t, dbSession, tc.name+"-replacement", tenant, vpc, nil, &block.RoutingType,
				&prefix, nil, &block.ID, tc.prefixLength, cdbm.SubnetStatusReady, user)

			// The delayed sweep still holds the old active snapshot, but may not release its successor's claim.
			staleTx, err := cdb.BeginTx(ctx, dbSession, nil)
			require.NoError(t, err)
			defer func() { _ = staleTx.Rollback() }()
			applied, err = manager.deleteSubnetFromDB(ctx, staleTx, subnet)
			require.NoError(t, err)
			assert.False(t, applied)
			require.NoError(t, staleTx.Commit())
			_, err = cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, replacement.ID, nil)
			require.NoError(t, err)
			_, err = storage.ReadPrefix(ctx, replacementClaim.Cidr, replacementClaim.Namespace)
			require.NoError(t, err)
			storedBlock, err = cdbm.NewIPBlockDAO(dbSession).GetByID(ctx, nil, block.ID, nil)
			require.NoError(t, err)
			assert.Equal(t, tc.prefixLength == block.PrefixLength, storedBlock.FullGrant)
		})
	}
}

func TestManageSubnet_UpdateSubnetsInDB(t *testing.T) {
	ctx := context.Background()

	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()

	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)

	testSubnetSetupSchema(t, dbSession)

	ipOrg := "test-provider-org"
	ipOrgRoles := []string{"FORGE_PROVIDER_ADMIN"}

	tnOrg := "test-tenant-org"
	tnOrgRoles := []string{"FORGE_TENANT_ADMIN"}

	ipu := testSubnetBuildUser(t, dbSession, "test-starfleet-id-1", ipOrg, ipOrgRoles)
	ip := testSubnetSiteBuildInfrastructureProvider(t, dbSession, "test-infrastructure-provider", ipOrg, ipu)

	tnu := testSubnetBuildUser(t, dbSession, "test-starfleet-id-2", tnOrg, tnOrgRoles)
	tn := testSubnetBuildTenant(t, dbSession, "test-tenant", tnOrg, tnu)

	st := testSubnetBuildSite(t, dbSession, ip, "test-site-1", ipu)
	assert.NotNil(t, st)

	al := testVPCSiteBuildAllocation(t, dbSession, st, tn, "test-allocation", ipu)
	assert.NotNil(t, al)

	vpc := testSubnetBuildVPC(t, dbSession, "test-vpc", ip, tn, st, nil, nil, tnu)
	assert.NotNil(t, vpc)

	ipb := testSubnetBuildIPBlock(t, dbSession, "testipb", st, ip, &tn.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.0.8.0", 22, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	assert.NotNil(t, ipb)

	_, err := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipb.Prefix, ipb.PrefixLength, ipb.RoutingType, ipb.InfrastructureProviderID.String(), ipb.SiteID.String())
	assert.Nil(t, err)

	// Subnet 1 receives updates from Site Controller, namely status update
	subnet1 := testSubnetBuildSubnet(t, dbSession, "test-subnet-1", tn, vpc, cutil.GetPtr(uuid.New()), &ipb.RoutingType, cutil.GetPtr("192.0.1.0"), cutil.GetPtr("192.0.1.0"), nil, 24, cdbm.SubnetStatusProvisioning, tnu)

	// Subnet 2 & FG is in Deleting state and gets deleted when no longer present in Site Controller inventory
	sbPrefix, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, ipamStorage, ipb, 24)
	assert.NoError(t, err)
	ipv4Prefix, _, err := ipam.ParseCidrIntoPrefixAndBlockSize(sbPrefix.Cidr)
	assert.NoError(t, err)
	ipv4Gateway, err := ipam.GetFirstIPFromCidr(sbPrefix.Cidr)
	assert.NoError(t, err)
	subnet2 := testSubnetBuildSubnet(t, dbSession, "test-subnet-2", tn, vpc, cutil.GetPtr(uuid.New()), &ipb.RoutingType, &ipv4Prefix, &ipv4Gateway, &ipb.ID, 24, cdbm.SubnetStatusDeleting, tnu)
	subnet2.IPv4Block = ipb

	// Full Grant subnet deletion
	ipv4PrefixFG := "193.1.1.0"
	ipv4GatewayFG := "193.1.1.1"

	ipbFG := testSubnetBuildIPBlock(t, dbSession, "test-ipb-full-grant", st, ip, &tn.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, ipv4PrefixFG, 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, ipu)
	_, err = ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, ipbFG.Prefix, ipbFG.PrefixLength, ipbFG.RoutingType, ip.ID.String(), st.ID.String())
	assert.NoError(t, err)
	_, err = ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, ipamStorage, ipbFG, 24)
	assert.NoError(t, err)
	subnetFG := testSubnetBuildSubnet(t, dbSession, "test-subnet-FG", tn, vpc, cutil.GetPtr(uuid.New()), &ipb.RoutingType, &ipv4PrefixFG, &ipv4GatewayFG, cutil.GetPtr(ipbFG.ID), 24, cdbm.SubnetStatusDeleting, tnu)
	subnetFG.IPv4Block = ipbFG

	// Subnet 3 is missing from Site Controller inventory but was not requested by user to be deleted, hence gets missing flag set
	subnet3 := testSubnetBuildSubnet(t, dbSession, "test-subnet-3", tn, vpc, cutil.GetPtr(uuid.New()), &ipb.RoutingType, cutil.GetPtr("192.0.1.8"), cutil.GetPtr("192.0.1.8"), nil, 24, cdbm.SubnetStatusProvisioning, tnu)
	// Set created earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE subnet SET created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), subnet3.ID.String())
	assert.NoError(t, err)

	sbPrefix, err = ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, ipamStorage, ipb, 26)
	assert.NoError(t, err)
	ipv4Prefix, _, err = ipam.ParseCidrIntoPrefixAndBlockSize(sbPrefix.Cidr)
	assert.NoError(t, err)
	ipv4Gateway, err = ipam.GetFirstIPFromCidr(sbPrefix.Cidr)
	assert.NoError(t, err)

	// Subnet 4 is missing from Site Controller inventory but does not have controller ID set, hence gets missing flag does not get set
	subnet4 := testSubnetBuildSubnet(t, dbSession, "test-subnet-4", tn, vpc, nil, &ipb.RoutingType, &ipv4Prefix, &ipv4Gateway, &ipb.ID, 26, cdbm.SubnetStatusProvisioning, tnu)

	// Subnet 5 is reported as Ready in Controller inventory but is being deleted, so does not get updated
	subnet5 := testSubnetBuildSubnet(t, dbSession, "test-subnet-5", tn, vpc, cutil.GetPtr(uuid.New()), &ipb.RoutingType, &ipv4Prefix, &ipv4Gateway, &ipb.ID, 26, cdbm.SubnetStatusDeleting, tnu)

	// Subnet 10 is reported as Terminated in Controller inventory but remains Deleting until it disappears from inventory
	subnet10 := testSubnetBuildSubnet(t, dbSession, "test-subnet-10", tn, vpc, cutil.GetPtr(uuid.New()), &ipb.RoutingType, &ipv4Prefix, &ipv4Gateway, &ipb.ID, 26, cdbm.SubnetStatusDeleting, tnu)

	// Subnet 6 was previously missing but is reported as Ready in Controller inventory
	subnet6 := testSubnetBuildSubnet(t, dbSession, "test-subnet-6", tn, vpc, cutil.GetPtr(uuid.New()), &ipb.RoutingType, &ipv4Prefix, &ipv4Gateway, &ipb.ID, 26, cdbm.SubnetStatusError, tnu)

	// Subnet 7 is in Deleting state and has no controller ID, gets deleted on inventory update
	sbPrefix7, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, ipamStorage, ipb, 24)
	assert.NoError(t, err)
	ipv4Prefix7, _, err := ipam.ParseCidrIntoPrefixAndBlockSize(sbPrefix7.Cidr)
	assert.NoError(t, err)
	ipv4Gateway7, err := ipam.GetFirstIPFromCidr(sbPrefix7.Cidr)
	assert.NoError(t, err)
	subnet7 := testSubnetBuildSubnet(t, dbSession, "test-subnet-7", tn, vpc, nil, &ipb.RoutingType, &ipv4Prefix7, &ipv4Gateway7, &ipb.ID, 24, cdbm.SubnetStatusDeleting, tnu)
	subnet7.IPv4Block = ipb

	// Subnet 8 & 9 do not have controller ID, but it was created and inventory returns them
	subnet8 := testSubnetBuildSubnet(t, dbSession, "test-subnet-8", tn, vpc, nil, &ipb.RoutingType, &ipv4Prefix, &ipv4Gateway, &ipb.ID, 26, cdbm.SubnetStatusProvisioning, tnu)

	// Subnet 9 does not have controller ID, but it was created and inventory returns it
	subnet9 := testSubnetBuildSubnet(t, dbSession, "test-subnet-9", tn, vpc, nil, &ipb.RoutingType, &ipv4Prefix, &ipv4Gateway, &ipb.ID, 26, cdbm.SubnetStatusDeleting, tnu)

	subnetDAO := cdbm.NewSubnetDAO(dbSession)
	_, err = subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: subnet6.ID, IsMissingOnSite: cutil.GetPtr(true)})
	assert.NoError(t, err)

	// Build Subnet inventory that is paginated
	// Generate data for 34 Subnets reported from Site Agent while Cloud has 38 Subnets
	pagedSubnets := []*cdbm.Subnet{}
	pagedInvIds := []string{}
	for i := 0; i < 38; i++ {
		subnet := testSubnetBuildSubnet(t, dbSession, fmt.Sprintf("test-vpc-paged-%d", i), tn, vpc, cutil.GetPtr(uuid.New()), &ipb.RoutingType, &ipv4Prefix, &ipv4Gateway, &ipb.ID, 26, cdbm.SubnetStatusProvisioning, tnu)
		// Update creation timestamp to be earlier than inventory processing interval
		_, err = dbSession.DB.Exec("UPDATE subnet SET created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), subnet.ID.String())
		assert.NoError(t, err)
		pagedSubnets = append(pagedSubnets, subnet)
		pagedInvIds = append(pagedInvIds, subnet.ControllerNetworkSegmentID.String())
	}

	pagedCtrlSubnets := []*corev1.NetworkSegment{}
	for i := 0; i < 34; i++ {
		ctrlSubnet := &corev1.NetworkSegment{
			Id:       &corev1.NetworkSegmentId{Value: pagedSubnets[i].ControllerNetworkSegmentID.String()},
			Metadata: &corev1.Metadata{Name: pagedSubnets[i].Name},
		}
		pagedCtrlSubnets = append(pagedCtrlSubnets, ctrlSubnet)
	}

	tSiteClientPool := testTemporalSiteClientPool(t)
	assert.NotNil(t, tSiteClientPool)

	wtc := &tmocks.Client{}

	temporalsuit := testsuite.WorkflowTestSuite{}
	env := temporalsuit.NewTestWorkflowEnvironment()

	mtu := int32(1500)

	type fields struct {
		dbSession      *cdb.Session
		ipamStorage    cipam.Storage
		siteClientPool *sc.ClientPool
		tc             client.Client
		env            *testsuite.TestWorkflowEnvironment
	}

	type args struct {
		ctx             context.Context
		siteID          uuid.UUID
		subnetInventory *corev1.SubnetInventory
	}
	tests := []struct {
		name            string
		fields          fields
		args            args
		updatedSubnet   *cdbm.Subnet
		deletedSubnets  []*cdbm.Subnet
		deletingSubnets []*cdbm.Subnet
		missingSubnets  []*cdbm.Subnet
		restoredSubnet  *cdbm.Subnet
		unpairedSubnets []*cdbm.Subnet
		wantErr         bool
	}{
		{
			name: "test Subnet inventory processing error, non-existent Site",
			fields: fields{
				dbSession:      dbSession,
				ipamStorage:    ipamStorage,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: uuid.New(),
				subnetInventory: &corev1.SubnetInventory{
					Segments: []*corev1.NetworkSegment{
						testBuildNetworkSegment(subnet1.ControllerNetworkSegmentID.String(), "", nil, corev1.TenantState_READY, corev1.NetworkSegmentType_TENANT),
					},
				},
			},
			wantErr: true,
		},
		{
			name: "test Subnet inventory processing success",
			fields: fields{
				dbSession:      dbSession,
				ipamStorage:    ipamStorage,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st.ID,
				subnetInventory: &corev1.SubnetInventory{
					Segments: []*corev1.NetworkSegment{
						testBuildNetworkSegment(subnet1.ControllerNetworkSegmentID.String(), subnet1.Name, &mtu, corev1.TenantState_READY, corev1.NetworkSegmentType_TENANT),
						testBuildNetworkSegment(subnet5.ControllerNetworkSegmentID.String(), subnet5.Name, nil, corev1.TenantState_READY, corev1.NetworkSegmentType_TENANT),
						testBuildNetworkSegment(subnet10.ControllerNetworkSegmentID.String(), subnet10.Name, nil, corev1.TenantState_TERMINATED, corev1.NetworkSegmentType_TENANT),
						testBuildNetworkSegment(subnet6.ControllerNetworkSegmentID.String(), subnet6.Name, nil, corev1.TenantState_READY, corev1.NetworkSegmentType_TENANT),
						testBuildNetworkSegment(uuid.NewString(), subnet8.ID.String(), nil, corev1.TenantState_READY, corev1.NetworkSegmentType_TENANT),
						testBuildNetworkSegment(uuid.NewString(), subnet9.ID.String(), nil, corev1.TenantState_READY, corev1.NetworkSegmentType_TENANT),
					},
				},
			},
			updatedSubnet:   subnet1,
			deletedSubnets:  []*cdbm.Subnet{subnet2, subnetFG, subnet7},
			deletingSubnets: []*cdbm.Subnet{subnet5, subnet10},
			missingSubnets:  []*cdbm.Subnet{subnet3, subnet4},
			restoredSubnet:  subnet6,
			unpairedSubnets: []*cdbm.Subnet{subnet8, subnet9},
			wantErr:         false,
		},
		{
			name: "test paged Subnet inventory processing, empty inventory",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st.ID,
				subnetInventory: &corev1.SubnetInventory{
					Segments:        []*corev1.NetworkSegment{},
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
			name: "test paged Subnet inventory processing, first page",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st.ID,
				subnetInventory: &corev1.SubnetInventory{
					Segments:  pagedCtrlSubnets[0:10],
					Timestamp: timestamppb.Now(),
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 1,
						TotalPages:  4,
						PageSize:    10,
						TotalItems:  34,
						ItemIds:     pagedInvIds[0:34],
					},
				},
			},
		},
		{
			name: "test paged Subnet inventory processing, last page",
			fields: fields{
				dbSession:      dbSession,
				siteClientPool: tSiteClientPool,
				env:            env,
			},
			args: args{
				ctx:    ctx,
				siteID: st.ID,
				subnetInventory: &corev1.SubnetInventory{
					Segments:  pagedCtrlSubnets[30:34],
					Timestamp: timestamppb.Now(),
					InventoryPage: &corev1.InventoryPage{
						CurrentPage: 4,
						TotalPages:  4,
						PageSize:    10,
						TotalItems:  34,
						ItemIds:     pagedInvIds[0:34],
					},
				},
			},
			missingSubnets: pagedSubnets[34:38],
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			ms := NewManageSubnet(tt.fields.dbSession, tt.fields.siteClientPool, wtc)

			mtc := &tmocks.Client{}
			ms.siteClientPool.IDClientMap[vpc.SiteID.String()] = mtc

			_, err := ms.UpdateSubnetsInDB(tt.args.ctx, tt.args.siteID, tt.args.subnetInventory)
			assert.Equal(t, tt.wantErr, err != nil)

			if tt.wantErr {
				return
			}

			subnetDAO := cdbm.NewSubnetDAO(dbSession)

			// Check that Subnet status was updated in DB for Subnet 1
			if tt.updatedSubnet != nil {
				updatedSubnet, serr := subnetDAO.GetByID(ctx, nil, tt.updatedSubnet.ID, nil)
				assert.Nil(t, serr)
				assert.Equal(t, cdbm.SubnetStatusReady, updatedSubnet.Status)
				assert.Equal(t, *updatedSubnet.MTU, int(mtu))
			}

			for _, subnet := range tt.deletedSubnets {
				_, err = subnetDAO.GetByID(ctx, nil, subnet.ID, nil)
				require.Equal(t, cdb.ErrDoesNotExist, err, fmt.Sprintf("Subnet %s should have been deleted", subnet.Name))

				// Check that it's IPAM entry was removed
				if subnet.IPv4Block.PrefixLength != subnet.PrefixLength {
					ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
					ipamer := cipam.NewWithStorage(ipamStorage)
					ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(ctx, ipb.RoutingType, ipb.InfrastructureProviderID.String(), ipb.SiteID.String()))
					pref := ipamer.PrefixFrom(ctx, ipam.GetCidrForIPBlock(ctx, *subnet.IPv4Prefix, subnet.PrefixLength))
					assert.Nil(t, pref)
				}
			}

			// Check that Subnet 3, which is missing from Site inventory has missing flag set and status set to Error
			for _, subnet := range tt.missingSubnets {
				us, serr := subnetDAO.GetByID(ctx, nil, subnet.ID, nil)
				assert.Nil(t, serr)

				if us.ControllerNetworkSegmentID != nil {
					assert.True(t, us.IsMissingOnSite)
					assert.Equal(t, cdbm.SubnetStatusError, us.Status)
				} else {
					assert.False(t, us.IsMissingOnSite)
				}
			}

			// Check that Subnet 6, which was previously marked missing is now restored
			if tt.restoredSubnet != nil {
				us, serr := subnetDAO.GetByID(ctx, nil, tt.restoredSubnet.ID, nil)
				assert.Nil(t, serr)
				assert.NotNil(t, us.ControllerNetworkSegmentID)
				assert.False(t, us.IsMissingOnSite)
				assert.Equal(t, cdbm.SubnetStatusReady, us.Status)
			}

			// Check that Subnets in Deleting state remain Deleting while they are still present in Site inventory
			for _, subnet := range tt.deletingSubnets {
				us, err := subnetDAO.GetByID(ctx, nil, subnet.ID, nil)
				assert.Nil(t, err)
				assert.Equal(t, cdbm.SubnetStatusDeleting, us.Status)
			}

			// Check that Subnet 8 & 9, which previously did not have controller ID, now have it
			for _, subnet := range tt.unpairedSubnets {
				us, serr := subnetDAO.GetByID(ctx, nil, subnet.ID, nil)
				assert.Nil(t, serr)
				assert.NotNil(t, us.ControllerNetworkSegmentID)
			}
		})
	}

	regressionTests := []struct {
		name string
		run  func(*testing.T)
	}{
		{
			name: "cleanup retries after VPC Prefix contention and skips an obsolete sweep",
			run:  testManageSubnetCleanupInterleavings,
		},
		{
			name: "auto creates, replays, and restores Subnets",
			run:  testManageSubnetUpdateSubnetsInDBAutoCreatesAndRestores,
		},
	}
	for _, test := range regressionTests {
		t.Run(test.name, test.run)
	}
}

// testManageSubnetCleanupInterleavings drives the public inventory activity across
// shared-key contention and an obsolete sweep, checking committed claims and lifecycle events.
func testManageSubnetCleanupInterleavings(t *testing.T) {
	ctx := context.Background()
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)
	require.NoError(t, dbSession.DB.ResetModel(ctx, (*cdbm.VpcPrefix)(nil)))
	user := testSubnetBuildUser(t, dbSession, "cleanup-interleave-user", "cleanup-interleave-org", nil)
	provider := testSubnetSiteBuildInfrastructureProvider(t, dbSession, "cleanup-provider", "cleanup-interleave-org", user)
	tenant := testSubnetBuildTenant(t, dbSession, "cleanup-tenant", "cleanup-tenant-org", user)
	site := testSubnetBuildSite(t, dbSession, provider, "cleanup-site", user)
	vpc := testSubnetBuildVPC(t, dbSession, "cleanup-vpc", provider, tenant, site, nil, nil, user)
	block := testSubnetBuildIPBlock(t, dbSession, "cleanup-block", site, provider, &tenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly, "192.0.20.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, user)
	storage := ipam.NewIpamStorage(dbSession.DB, nil)
	parent, err := ipam.CreateIpamEntryForIPBlock(ctx, storage, block.Prefix, block.PrefixLength, block.RoutingType, provider.ID.String(), site.ID.String())
	require.NoError(t, err)
	claim, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, storage, block, 26)
	require.NoError(t, err)
	prefix, _, err := ipam.ParseCidrIntoPrefixAndBlockSize(claim.Cidr)
	require.NoError(t, err)
	subnet := testSubnetBuildSubnet(t, dbSession, "deleting-subnet", tenant, vpc, nil, &block.RoutingType,
		&prefix, nil, &block.ID, 26, cdbm.SubnetStatusDeleting, user)
	peerClaim, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, storage, block, 26)
	require.NoError(t, err)
	peer, err := cdbm.NewVpcPrefixDAO(dbSession).Create(ctx, nil, cdbm.VpcPrefixCreateInput{
		Name: "deleting-vpc-prefix", TenantOrg: tenant.Org, SiteID: site.ID, VpcID: vpc.ID, TenantID: tenant.ID,
		IpBlockID: &block.ID, Prefix: peerClaim.Cidr, PrefixLength: 26, Status: cdbm.VpcPrefixStatusDeleting, CreatedBy: user.ID,
	})
	require.NoError(t, err)
	manager := ManageSubnet{dbSession: dbSession}
	// An empty authoritative page is sufficient to reconcile resources already in Deleting.
	inventory := &corev1.SubnetInventory{InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, InventoryPage: &corev1.InventoryPage{}}

	// Session, schema, and fixture creation must not consume the race's deadline.
	ctx, cancel := context.WithTimeout(ctx, 15*time.Second)
	defer cancel()
	// Run Subnet cleanup while the VPC Prefix activity owns the same key, before either releases IPAM.
	lockHook := &testSubnetLockHook{lockID: cdbm.TenantIPBlockLockID(tenant.ID, block.ID)}
	var blockedEvents []cwm.InventoryObjectLifecycleEvent
	var blockedSubnet *cdbm.Subnet
	var blockedUpdateErr, blockedReadErr, blockedClaimErr error
	lockHook.after = func() {
		// Record evidence while the peer transaction is held; assertions run after it unwinds.
		blockedEvents, blockedUpdateErr = manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
		blockedSubnet, blockedReadErr = cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, subnet.ID, nil)
		_, blockedClaimErr = storage.ReadPrefix(ctx, claim.Cidr, claim.Namespace)
	}

	dbSession.DB.AddQueryHook(lockHook)
	peerManager := vpactivity.NewManageVpcPrefix(dbSession, nil)
	err = peerManager.UpdateVpcPrefixesInDB(context.WithValue(ctx, testSubnetHookContext{}, lockHook), site.ID,
		&corev1.VpcPrefixInventory{InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS})
	require.NoError(t, err)
	require.True(t, lockHook.applied, "the competing activity must run under VPC Prefix cleanup's key")
	require.NoError(t, blockedUpdateErr)
	require.Empty(t, blockedEvents)
	require.NoError(t, blockedReadErr)
	require.NotNil(t, blockedSubnet)
	assert.Equal(t, cdbm.SubnetStatusDeleting, blockedSubnet.Status)
	require.NoError(t, blockedClaimErr)
	_, err = cdbm.NewVpcPrefixDAO(dbSession).GetByID(ctx, nil, peer.ID, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)

	// A later inventory pass completes the deferred cleanup and returns parent capacity.
	events, err := manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
	require.NoError(t, err)
	require.Len(t, events, 1)
	assert.Equal(t, subnet.ID, events[0].ObjectID)
	assert.NotNil(t, events[0].Deleted)
	_, err = cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, subnet.ID, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	deleted, _, err := cdbm.NewSubnetDAO(dbSession).GetAll(ctx, nil,
		cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{subnet.ID}, IncludeDeleted: true}, cdbp.PageInput{}, nil)
	require.NoError(t, err)
	require.Len(t, deleted, 1)
	require.NotNil(t, deleted[0].Deleted, "the completed retry must persist a soft deletion")
	_, err = storage.ReadPrefix(ctx, claim.Cidr, claim.Namespace)
	require.ErrorIs(t, err, sql.ErrNoRows)
	available, err := storage.ReadPrefix(ctx, parent.Cidr, parent.Namespace)
	require.NoError(t, err)
	require.Zero(t, available.Usage().AcquiredPrefixes)

	// A fresh deleting row lets two sweeps observe the same ownership. The first
	// completes and another resource reuses the CIDR before the delayed sweep locks.
	claim, err = ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, storage, block, 26)
	require.NoError(t, err)
	stale := testSubnetBuildSubnet(t, dbSession, "stale-sweep-subnet", tenant, vpc, nil, &block.RoutingType,
		&prefix, nil, &block.ID, 26, cdbm.SubnetStatusDeleting, user)
	var replacement *cdbm.Subnet
	var replacementClaim *cipam.Prefix
	var firstEvents []cwm.InventoryObjectLifecycleEvent
	var cleanupErr, reserveErr, replacementErr error
	staleHook := &testSubnetLockHook{lockID: lockHook.lockID}
	staleHook.before = func() {
		firstEvents, cleanupErr = manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
		if cleanupErr != nil {
			return
		}
		replacementClaim, reserveErr = ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, storage, block, 26)
		if reserveErr != nil {
			return
		}
		replacement, replacementErr = cdbm.NewSubnetDAO(dbSession).Create(ctx, nil, cdbm.SubnetCreateInput{
			Name: "replacement-subnet", Org: tenant.Org, SiteID: site.ID, VpcID: vpc.ID, TenantID: tenant.ID,
			RoutingType: &block.RoutingType, IPv4Prefix: &prefix, IPv4BlockID: &block.ID,
			PrefixLength: 26, Status: cdbm.SubnetStatusReady, CreatedBy: user.ID,
		})
	}

	dbSession.DB.AddQueryHook(staleHook)
	events, err = manager.UpdateSubnetsInDB(context.WithValue(ctx, testSubnetHookContext{}, staleHook), site.ID, inventory)
	require.NoError(t, err)
	require.True(t, staleHook.applied)
	require.NoError(t, cleanupErr)
	require.Len(t, firstEvents, 1)
	require.Equal(t, stale.ID, firstEvents[0].ObjectID)
	require.NoError(t, reserveErr)
	require.NotNil(t, replacementClaim)
	require.Equal(t, claim.Cidr, replacementClaim.Cidr)
	require.NoError(t, replacementErr)
	require.Empty(t, events, "an obsolete sweep must not emit a second deletion event")
	require.NotNil(t, replacement)
	_, err = cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, replacement.ID, nil)
	require.NoError(t, err)
	_, err = storage.ReadPrefix(ctx, claim.Cidr, claim.Namespace)
	require.NoError(t, err)
	available, err = storage.ReadPrefix(ctx, parent.Cidr, parent.Namespace)
	require.NoError(t, err)
	assert.EqualValues(t, 1, available.Usage().AcquiredPrefixes)
}

func testManageSubnetUpdateSubnetsInDBAutoCreatesAndRestores(t *testing.T) {
	ctx := context.Background()
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testSubnetSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	tenantOrg := "test-tenant-org"
	tenantUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
	tenant := testSubnetBuildTenant(t, dbSession, "test-tenant", tenantOrg, tenantUser)
	site := testSubnetBuildSite(t, dbSession, provider, "test-site", providerUser)

	parentVpc := testSubnetBuildVPC(t, dbSession, "parent-vpc", provider, tenant, site, nil, nil, tenantUser)
	controllerVpcID := parentVpc.ID
	ipBlock := testSubnetBuildIPBlock(
		t, dbSession, "test-subnet-ip-block", site, provider, &tenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.0.0", 16,
		cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, tenantUser,
	)
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
	_, err := ipam.CreateIpamEntryForIPBlock(
		ctx, ipamStorage, ipBlock.Prefix, ipBlock.PrefixLength, ipBlock.RoutingType,
		ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	)
	require.NoError(t, err)

	manager := ManageSubnet{dbSession: dbSession}
	subnetDAO := cdbm.NewSubnetDAO(dbSession)
	statusDetailDAO := cdbm.NewStatusDetailDAO(dbSession)

	controllerSegmentID := uuid.MustParse("abcdef01-2345-4678-9abc-def012345678")
	legacySegmentID := uuid.MustParse("abcdef02-2345-4678-9abc-def012345678")
	fnnLinknetSegmentID := uuid.MustParse("abcdef03-2345-4678-9abc-def012345678")
	fnnLinknetCIDR := "10.20.40.0/31"
	// Core owns the FNN allocation before inventory reports it; recovery must not
	// attempt to claim the same prefix for a REST Subnet.
	_, err = ipam.AcquireSpecificChildIpamEntryForIPBlock(
		ctx, nil, dbSession, ipamStorage, ipBlock, fnnLinknetCIDR,
	)
	require.NoError(t, err)

	gateway := "10.20.30.1"
	controllerSegment := &corev1.NetworkSegment{
		Id: &corev1.NetworkSegmentId{Value: controllerSegmentID.String()},
		Config: &corev1.NetworkSegmentConfig{
			VpcId:       &corev1.VpcId{Value: controllerVpcID.String()},
			SegmentType: corev1.NetworkSegmentType_TENANT,
			Prefixes: []*corev1.NetworkPrefix{
				{Prefix: "10.20.30.0/24", Gateway: &gateway},
			},
		},
		Metadata: &corev1.Metadata{
			Name: "site-created-subnet",
		},
		Status: &corev1.NetworkSegmentStatus{
			TenantState: corev1.TenantState_READY,
			Flags:       []corev1.NetworkSegmentFlag{corev1.NetworkSegmentFlag_CAN_STRETCH},
		},
	}
	legacySegment := &corev1.NetworkSegment{
		Id: &corev1.NetworkSegmentId{Value: legacySegmentID.String()},
		Config: &corev1.NetworkSegmentConfig{
			VpcId:       &corev1.VpcId{Value: controllerVpcID.String()},
			SegmentType: corev1.NetworkSegmentType_TENANT,
			Prefixes: []*corev1.NetworkPrefix{
				{Prefix: "10.20.32.0/24", Gateway: cutil.GetPtr("10.20.32.1")},
			},
		},
		Metadata: &corev1.Metadata{Name: "legacy-site-created-subnet"},
		Status:   &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_READY},
	}
	fnnLinknetSegment := &corev1.NetworkSegment{
		Id: &corev1.NetworkSegmentId{Value: fnnLinknetSegmentID.String()},
		Config: &corev1.NetworkSegmentConfig{
			VpcId:       &corev1.VpcId{Value: controllerVpcID.String()},
			SegmentType: corev1.NetworkSegmentType_TENANT,
			Prefixes: []*corev1.NetworkPrefix{
				{Prefix: fnnLinknetCIDR, Gateway: cutil.GetPtr("10.20.40.0")},
			},
		},
		Metadata: &corev1.Metadata{Name: "vpc_prefix_10.20.40.0"},
		Status: &corev1.NetworkSegmentStatus{
			TenantState: corev1.TenantState_READY,
			Flags:       []corev1.NetworkSegmentFlag{corev1.NetworkSegmentFlag_NO_OP},
		},
	}
	inventory := &corev1.SubnetInventory{
		Segments: []*corev1.NetworkSegment{controllerSegment, legacySegment, fnnLinknetSegment},
	}

	if !t.Run("auto creates recoverable Subnets and skips FNN linknets", func(t *testing.T) {
		var logOutput bytes.Buffer
		originalLogger := log.Logger
		log.Logger = zerolog.New(&logOutput)
		defer func() {
			log.Logger = originalLogger
		}()

		_, err := manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
		require.NoError(t, err)
		assert.Contains(t, logOutput.String(), "created or undeleted Subnet from Site inventory")
		assert.NotContains(t, logOutput.String(), "failed to recover Subnet from Site inventory")

		created, err := subnetDAO.GetByID(ctx, nil, controllerSegmentID, nil)
		require.NoError(t, err)
		assert.Equal(t, controllerSegmentID, created.ID)
		assert.Equal(t, parentVpc.ID, created.VpcID)
		assert.Equal(t, tenant.ID, created.TenantID)
		assert.Equal(t, tenantOrg, created.Org)
		assert.Equal(t, site.ID, created.SiteID)
		assert.Equal(t, parentVpc.CreatedBy, created.CreatedBy)
		assert.Equal(t, cdbm.SubnetStatusReady, created.Status)
		assert.Equal(t, "site-created-subnet", created.Name)
		require.NotNil(t, created.IPv4Prefix)
		assert.Equal(t, "10.20.30.0", *created.IPv4Prefix)
		require.NotNil(t, created.IPv4Gateway)
		assert.Equal(t, gateway, *created.IPv4Gateway)
		assert.Equal(t, 24, created.PrefixLength)
		require.NotNil(t, created.IPv4BlockID)
		assert.Equal(t, ipBlock.ID, *created.IPv4BlockID)
		require.NotNil(t, created.ControllerNetworkSegmentID)
		assert.Equal(t, controllerSegmentID, *created.ControllerNetworkSegmentID)

		legacy, err := subnetDAO.GetByID(ctx, nil, legacySegmentID, nil)
		require.NoError(t, err)
		assert.Equal(t, "legacy-site-created-subnet", legacy.Name)

		_, err = subnetDAO.GetByID(ctx, nil, fnnLinknetSegmentID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist)

		ipamer := cipam.NewWithStorage(ipamStorage)
		ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
			ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
		))
		assert.NotNil(t, ipamer.PrefixFrom(ctx, controllerSegment.Config.Prefixes[0].Prefix))
		assert.NotNil(t, ipamer.PrefixFrom(ctx, fnnLinknetCIDR))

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
				*statusDetails[i].Message == "Subnet was found on Site, Ready for use" {
				foundCreateMessage = true
				break
			}
		}
		assert.True(t, foundCreateMessage)
	}) {
		t.FailNow()
	}

	if !t.Run("inventory replay is idempotent", func(t *testing.T) {
		_, err := manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
		require.NoError(t, err)
		subnets, count, err := subnetDAO.GetAll(
			ctx,
			nil,
			cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{controllerSegmentID}},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, subnets, 1)
		assert.Equal(t, 1, count)
	}) {
		t.FailNow()
	}

	t.Run("uppercase inventory ID follows the recovery path", func(t *testing.T) {
		canonicalID := controllerSegment.Id.Value
		controllerSegment.Id.Value = strings.ToUpper(canonicalID)
		require.NotEqual(t, canonicalID, controllerSegment.Id.Value)
		defer func() {
			controllerSegment.Id.Value = canonicalID
		}()

		var logOutput bytes.Buffer
		originalLogger := log.Logger
		log.Logger = zerolog.New(&logOutput)
		defer func() {
			log.Logger = originalLogger
		}()

		_, err := manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
		require.NoError(t, err)

		subnets, count, err := subnetDAO.GetAll(
			ctx,
			nil,
			cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{controllerSegmentID}},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, subnets, 1)
		assert.Equal(t, 1, count)
		assert.Contains(t, logOutput.String(), "created or undeleted Subnet from Site inventory")
	})

	t.Run("inventory skips restore when Site reports TERMINATING", func(t *testing.T) {
		_, err := subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{
			SubnetId:        controllerSegmentID,
			Status:          cutil.GetPtr(cdbm.SubnetStatusDeleting),
			IsMissingOnSite: cutil.GetPtr(true),
		})
		require.NoError(t, err)
		require.NoError(t, ipam.DeleteChildIpamEntryFromCidr(
			ctx, nil, dbSession, ipamStorage, ipBlock, controllerSegment.Config.Prefixes[0].Prefix,
		))
		require.NoError(t, subnetDAO.Delete(ctx, nil, controllerSegmentID))

		deleted, _, err := subnetDAO.GetAll(
			ctx,
			nil,
			cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{controllerSegmentID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, deleted, 1)
		require.NotNil(t, deleted[0].Deleted)
		assert.Equal(t, cdbm.SubnetStatusDeleting, deleted[0].Status)
		deletedAt := *deleted[0].Deleted

		terminatingInventory := &corev1.SubnetInventory{
			Segments: []*corev1.NetworkSegment{
				{
					Id: &corev1.NetworkSegmentId{Value: controllerSegmentID.String()},
					Config: &corev1.NetworkSegmentConfig{
						VpcId:       &corev1.VpcId{Value: controllerVpcID.String()},
						SegmentType: corev1.NetworkSegmentType_TENANT,
						Prefixes: []*corev1.NetworkPrefix{
							{Prefix: controllerSegment.Config.Prefixes[0].Prefix, Gateway: &gateway},
						},
					},
					Metadata: &corev1.Metadata{Name: "site-created-subnet"},
					Status: &corev1.NetworkSegmentStatus{
						TenantState: corev1.TenantState_TERMINATING,
					},
				},
			},
		}
		_, err = manager.UpdateSubnetsInDB(ctx, site.ID, terminatingInventory)
		require.NoError(t, err)

		stillDeleted, _, err := subnetDAO.GetAll(
			ctx,
			nil,
			cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{controllerSegmentID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, stillDeleted, 1)
		require.NotNil(t, stillDeleted[0].Deleted)
		assert.Equal(t, deletedAt, *stillDeleted[0].Deleted)
		assert.Equal(t, cdbm.SubnetStatusDeleting, stillDeleted[0].Status)

		_, err = subnetDAO.GetByID(ctx, nil, controllerSegmentID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist)

		ipamer := cipam.NewWithStorage(ipamStorage)
		ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
			ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
		))
		assert.Nil(t, ipamer.PrefixFrom(ctx, controllerSegment.Config.Prefixes[0].Prefix))
	})

	t.Run("inventory defers restore when delete is newer than the inventory interval", func(t *testing.T) {
		recentlyDeletedSubnetID := uuid.New()
		recentlyDeletedPrefix := "10.20.31.0"
		recentlyDeletedCIDR := "10.20.31.0/24"
		recentlyDeletedGateway := "10.20.31.1"
		_, err := subnetDAO.Create(ctx, nil, cdbm.SubnetCreateInput{
			SubnetID:                   &recentlyDeletedSubnetID,
			Name:                       "recently-deleted-subnet",
			Org:                        tenant.Org,
			SiteID:                     site.ID,
			VpcID:                      parentVpc.ID,
			TenantID:                   tenant.ID,
			ControllerNetworkSegmentID: &recentlyDeletedSubnetID,
			RoutingType:                &ipBlock.RoutingType,
			IPv4Prefix:                 &recentlyDeletedPrefix,
			IPv4Gateway:                &recentlyDeletedGateway,
			IPv4BlockID:                &ipBlock.ID,
			PrefixLength:               24,
			Status:                     cdbm.SubnetStatusDeleting,
			CreatedBy:                  tenantUser.ID,
		})
		require.NoError(t, err)
		require.NoError(t, subnetDAO.Delete(ctx, nil, recentlyDeletedSubnetID))

		deleted, _, err := subnetDAO.GetAll(
			ctx,
			nil,
			cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{recentlyDeletedSubnetID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, deleted, 1)
		require.NotNil(t, deleted[0].Deleted)
		deletedAt := *deleted[0].Deleted

		recentInventory := &corev1.SubnetInventory{
			Segments: []*corev1.NetworkSegment{
				{
					Id: &corev1.NetworkSegmentId{Value: recentlyDeletedSubnetID.String()},
					Config: &corev1.NetworkSegmentConfig{
						VpcId:       &corev1.VpcId{Value: controllerVpcID.String()},
						SegmentType: corev1.NetworkSegmentType_TENANT,
						Prefixes: []*corev1.NetworkPrefix{
							{Prefix: recentlyDeletedCIDR, Gateway: &recentlyDeletedGateway},
						},
					},
					Metadata: &corev1.Metadata{Name: "recently-deleted-subnet"},
					Status:   &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_READY},
				},
			},
		}
		_, err = manager.UpdateSubnetsInDB(ctx, site.ID, recentInventory)
		require.NoError(t, err)

		stillDeleted, _, err := subnetDAO.GetAll(
			ctx,
			nil,
			cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{recentlyDeletedSubnetID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, stillDeleted, 1)
		require.NotNil(t, stillDeleted[0].Deleted)
		assert.Equal(t, deletedAt, *stillDeleted[0].Deleted)

		_, err = subnetDAO.GetByID(ctx, nil, recentlyDeletedSubnetID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist)

		ipamer := cipam.NewWithStorage(ipamStorage)
		ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
			ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
		))
		assert.Nil(t, ipamer.PrefixFrom(ctx, recentlyDeletedCIDR))
	})

	t.Run("inventory restores soft-deleted Subnet", func(t *testing.T) {
		var logOutput bytes.Buffer
		originalLogger := log.Logger
		log.Logger = zerolog.New(&logOutput)
		defer func() {
			log.Logger = originalLogger
		}()

		// Establish the soft-delete precondition here so this subtest can be
		// selected with -run without executing the preceding lifecycle subtests.
		existing, _, err := subnetDAO.GetAll(
			ctx,
			nil,
			cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{controllerSegmentID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		if len(existing) == 0 {
			created, createErr := subnetDAO.Create(ctx, nil, cdbm.SubnetCreateInput{
				SubnetID:                   &controllerSegmentID,
				Name:                       controllerSegment.GetMetadata().GetName(),
				Org:                        tenant.Org,
				SiteID:                     site.ID,
				VpcID:                      parentVpc.ID,
				TenantID:                   tenant.ID,
				ControllerNetworkSegmentID: &controllerSegmentID,
				RoutingType:                &ipBlock.RoutingType,
				IPv4Prefix:                 cutil.GetPtr("10.20.30.0"),
				IPv4Gateway:                &gateway,
				IPv4BlockID:                &ipBlock.ID,
				PrefixLength:               24,
				Status:                     cdbm.SubnetStatusDeleting,
				CreatedBy:                  tenantUser.ID,
			})
			require.NoError(t, createErr)
			existing = []cdbm.Subnet{*created}
		}
		require.Len(t, existing, 1)

		if existing[0].Deleted == nil {
			_, err = subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{
				SubnetId:        controllerSegmentID,
				Status:          cutil.GetPtr(cdbm.SubnetStatusDeleting),
				IsMissingOnSite: cutil.GetPtr(true),
			})
			require.NoError(t, err)

			setupIPAMer := cipam.NewWithStorage(ipamStorage)
			setupIPAMer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
				ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
			))
			if setupIPAMer.PrefixFrom(ctx, controllerSegment.Config.Prefixes[0].Prefix) != nil {
				require.NoError(t, ipam.DeleteChildIpamEntryFromCidr(
					ctx, nil, dbSession, ipamStorage, ipBlock, controllerSegment.Config.Prefixes[0].Prefix,
				))
			}
			require.NoError(t, subnetDAO.Delete(ctx, nil, controllerSegmentID))
		}

		deleted, _, err := subnetDAO.GetAll(
			ctx,
			nil,
			cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{controllerSegmentID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, deleted, 1)
		require.NotNil(t, deleted[0].Deleted)
		require.Equal(t, cdbm.SubnetStatusDeleting, deleted[0].Status)
		// The undelete is deferred while the delete is newer than the staleness threshold, so
		// backdate it past that.
		util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.Subnet)(nil), controllerSegmentID)

		_, err = manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
		require.NoError(t, err)
		assert.Contains(t, logOutput.String(), "created or undeleted Subnet from Site inventory")

		restored, err := subnetDAO.GetByID(ctx, nil, controllerSegmentID, nil)
		require.NoError(t, err)
		assert.Nil(t, restored.Deleted)
		assert.False(t, restored.IsMissingOnSite)
		assert.Equal(t, cdbm.SubnetStatusReady, restored.Status)
		ipamer := cipam.NewWithStorage(ipamStorage)
		ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
			ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
		))
		assert.NotNil(t, ipamer.PrefixFrom(ctx, controllerSegment.Config.Prefixes[0].Prefix))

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
				*statusDetails[i].Message == "Subnet is ready for use" {
				foundReadyMessage = true
				break
			}
		}
		assert.True(t, foundReadyMessage)
	})

	t.Run("inventory skips restore when tenant organization differs", func(t *testing.T) {
		require.NoError(t, ipam.DeleteChildIpamEntryFromCidr(
			ctx, nil, dbSession, ipamStorage, ipBlock, controllerSegment.Config.Prefixes[0].Prefix,
		))
		require.NoError(t, subnetDAO.Delete(ctx, nil, controllerSegmentID))
		deleted, _, err := subnetDAO.GetAll(
			ctx,
			nil,
			cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{controllerSegmentID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, deleted, 1)
		require.NotNil(t, deleted[0].Deleted)
		deletedAt := *deleted[0].Deleted

		_, err = dbSession.DB.NewUpdate().
			Model((*cdbm.Subnet)(nil)).
			Set("org = ?", "other-tenant-org").
			Where("id = ?", controllerSegmentID).
			WhereAllWithDeleted().
			Exec(ctx)
		require.NoError(t, err)

		_, err = manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
		require.NoError(t, err)

		stillDeleted, _, err := subnetDAO.GetAll(
			ctx,
			nil,
			cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{controllerSegmentID}, IncludeDeleted: true},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		require.NoError(t, err)
		require.Len(t, stillDeleted, 1)
		require.NotNil(t, stillDeleted[0].Deleted)
		assert.Equal(t, deletedAt, *stillDeleted[0].Deleted)

		_, err = subnetDAO.GetByID(ctx, nil, controllerSegmentID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
	})
}

func TestNewManageSubnet(t *testing.T) {
	type args struct {
		dbSession      *cdb.Session
		ipamStorage    cipam.Storage
		siteClientPool *sc.ClientPool
		tc             client.Client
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
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
	scp := sc.NewClientPool(tcfg)

	wtc := &tmocks.Client{}

	tests := []struct {
		name string
		args args
		want ManageSubnet
	}{
		{
			name: "test new ManageSubnet instantiation",
			args: args{
				dbSession:      dbSession,
				ipamStorage:    ipamStorage,
				siteClientPool: scp,
				tc:             wtc,
			},
			want: ManageSubnet{
				dbSession:      dbSession,
				siteClientPool: scp,
				tc:             wtc,
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := NewManageSubnet(tt.args.dbSession, tt.args.siteClientPool, wtc); !reflect.DeepEqual(got, tt.want) {
				t.Errorf("NewManageSubnet() = %v, want %v", got, tt.want)
			}
		})
	}
}

func TestManageSubnet_CreateOrUpdateSubnetFromSite(t *testing.T) {
	ctx := context.Background()
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testSubnetSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	site := testSubnetBuildSite(t, dbSession, provider, "test-site", providerUser)

	authorizedTenantOrg := "test-authorized-tenant"
	authorizedTenantUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), authorizedTenantOrg, []string{"FORGE_TENANT_ADMIN"})
	authorizedTenant := testSubnetBuildTenant(t, dbSession, "test-authorized-tenant", authorizedTenantOrg, authorizedTenantUser)

	parentVpc := testSubnetBuildVPC(t, dbSession, "parent-vpc", provider, authorizedTenant, site, nil, nil, authorizedTenantUser)
	controllerVpcID := parentVpc.ID
	ipBlock := testSubnetBuildIPBlock(
		t, dbSession, "test-subnet-ip-block", site, provider, &authorizedTenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly, "10.0.0.0", 8,
		cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, authorizedTenantUser,
	)
	ipamStorage := ipam.NewIpamStorage(dbSession.DB, nil)
	_, err := ipam.CreateIpamEntryForIPBlock(
		ctx, ipamStorage, ipBlock.Prefix, ipBlock.PrefixLength, ipBlock.RoutingType,
		ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	)
	require.NoError(t, err)
	ipamer := cipam.NewWithStorage(ipamStorage)
	ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
		ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	))
	_, err = ipamer.AcquireSpecificChildPrefix(ctx, "10.0.0.0/8", "10.5.0.0/24")
	require.NoError(t, err)
	// This private IP Block is linked to a TenantManaged SitePrefix and deliberately
	// has no IPAM root. Subnet recovery must allocate from the broader tenant IP
	// Block created through Allocation.
	_, err = cdbm.NewIPBlockDAO(dbSession).Create(ctx, nil, cdbm.IPBlockCreateInput{
		Name:                     "private-site-prefix-ip-block",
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
	})
	require.NoError(t, err)
	existingSubnet := testSubnetBuildSubnet(
		t, dbSession, "existing-name", authorizedTenant, parentVpc, nil,
		&ipBlock.RoutingType, cutil.GetPtr("10.0.0.0"), cutil.GetPtr("10.0.0.1"),
		&ipBlock.ID, 24, cdbm.SubnetStatusReady, authorizedTenantUser,
	)

	manager := ManageSubnet{dbSession: dbSession}

	tests := []struct {
		name              string
		controllerSegment *corev1.NetworkSegment
		wantSubnet        bool
		wantName          string
		wantNamePref      string
		parentPending     bool
	}{
		{
			name:          "Pending parent does not authorize a Site Subnet",
			parentPending: true,
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config: &corev1.NetworkSegmentConfig{VpcId: &corev1.VpcId{Value: parentVpc.ID.String()},
					Prefixes: []*corev1.NetworkPrefix{{Prefix: "10.250.0.0/24", Gateway: cutil.GetPtr("10.250.0.1")}}},
				Metadata: &corev1.Metadata{Name: "unconfirmed-parent-subnet"},
			},
		},
		{
			name: "unknown parent VPC is rejected",
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config: &corev1.NetworkSegmentConfig{
					VpcId: &corev1.VpcId{Value: uuid.NewString()},
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "10.1.0.0/24", Gateway: cutil.GetPtr("10.1.0.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: "unknown-vpc-subnet"},
			},
		},
		{
			name: "invalid Controller Segment ID",
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: "not-a-uuid"},
				Config: &corev1.NetworkSegmentConfig{
					VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "10.1.0.0/24", Gateway: cutil.GetPtr("10.1.0.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: "invalid-id-subnet"},
			},
		},
		{
			name: "empty Prefix is rejected",
			controllerSegment: &corev1.NetworkSegment{
				Id:       &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config:   &corev1.NetworkSegmentConfig{VpcId: &corev1.VpcId{Value: controllerVpcID.String()}},
				Metadata: &corev1.Metadata{Name: "missing-prefix"},
			},
		},
		{
			name: "invalid Prefix CIDR is rejected",
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config: &corev1.NetworkSegmentConfig{
					VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "not-an-ip/24", Gateway: cutil.GetPtr("10.1.0.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: "bad-cidr-subnet"},
			},
		},
		{
			name: "empty VPC ID is rejected",
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config: &corev1.NetworkSegmentConfig{
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "10.1.0.0/24", Gateway: cutil.GetPtr("10.1.0.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: "missing-vpc-id"},
			},
		},
		{
			name: "no containing IP Block is rejected",
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config: &corev1.NetworkSegmentConfig{
					VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "192.168.1.0/24", Gateway: cutil.GetPtr("192.168.1.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: "no-ip-block-subnet"},
			},
		},
		{
			name: "already allocated Site CIDR is rejected",
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config: &corev1.NetworkSegmentConfig{
					VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "10.5.0.0/24", Gateway: cutil.GetPtr("10.5.0.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: "allocated-subnet"},
			},
		},
		{
			name: "renames Subnet when active name already exists",
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config: &corev1.NetworkSegmentConfig{
					VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "10.2.0.0/24", Gateway: cutil.GetPtr("10.2.0.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: existingSubnet.Name},
			},
			wantSubnet:   true,
			wantNamePref: existingSubnet.Name + "-recovered-",
		},
		{
			name: "assigns recovered name when metadata name is empty",
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config: &corev1.NetworkSegmentConfig{
					VpcId: &corev1.VpcId{Value: controllerVpcID.String()},
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "10.3.0.0/24", Gateway: cutil.GetPtr("10.3.0.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: ""},
			},
			wantSubnet:   true,
			wantNamePref: "recovered-",
		},
		{
			name: "creates Subnet using parent VPC REST ID as Site VPC ID",
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config: &corev1.NetworkSegmentConfig{
					VpcId: &corev1.VpcId{Value: parentVpc.ID.String()},
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "10.4.0.0/24", Gateway: cutil.GetPtr("10.4.0.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: "rest-id-parent-vpc-subnet"},
			},
			wantSubnet: true,
			wantName:   "rest-id-parent-vpc-subnet",
		},
		{
			// REST keeps no copy of Core Domains, so the Domain a Network
			// Segment uses must not block recovery of its Subnet.
			name: "creates Subnet when the Network Segment uses a Domain",
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config: &corev1.NetworkSegmentConfig{
					VpcId:       &corev1.VpcId{Value: parentVpc.ID.String()},
					SubdomainId: &corev1.DomainId{Value: uuid.NewString()},
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "10.7.0.0/24", Gateway: cutil.GetPtr("10.7.0.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: "domain-subnet"},
			},
			wantSubnet: true,
			wantName:   "domain-subnet",
		},
		{
			name: "ignores more-specific TenantManaged SitePrefix IP Block",
			controllerSegment: &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: uuid.NewString()},
				Config: &corev1.NetworkSegmentConfig{
					VpcId: &corev1.VpcId{Value: parentVpc.ID.String()},
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "10.6.1.0/24", Gateway: cutil.GetPtr("10.6.1.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: "private-site-prefix-overlap-subnet"},
			},
			wantSubnet: true,
			wantName:   "private-site-prefix-overlap-subnet",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if tt.parentPending {
				dao := cdbm.NewVpcDAO(dbSession)
				_, err := dao.Update(ctx, nil, cdbm.VpcUpdateInput{VpcID: parentVpc.ID, Status: cutil.GetPtr(cdbm.VpcStatusPending)})
				require.NoError(t, err)
				t.Cleanup(func() {
					_, err := dao.Update(ctx, nil, cdbm.VpcUpdateInput{VpcID: parentVpc.ID, Status: cutil.GetPtr(cdbm.VpcStatusReady)})
					assert.NoError(t, err)
				})
			}
			subnet := manager.createOrUpdateSubnetFromSite(ctx, site, tt.controllerSegment)
			if tt.parentPending {
				// A nil return alone cannot prove that the transaction made no writes.
				_, err := cdbm.NewSubnetDAO(dbSession).GetByID(ctx, nil, uuid.MustParse(tt.controllerSegment.Id.Value), nil)
				require.ErrorIs(t, err, cdb.ErrDoesNotExist)
				assert.Nil(t, ipamer.PrefixFrom(ctx, tt.controllerSegment.Config.Prefixes[0].Prefix))
				// The same valid inventory becomes importable only after parent confirmation.
				_, err = cdbm.NewVpcDAO(dbSession).Update(ctx, nil, cdbm.VpcUpdateInput{VpcID: parentVpc.ID, Status: cutil.GetPtr(cdbm.VpcStatusReady)})
				require.NoError(t, err)
				require.NotNil(t, manager.createOrUpdateSubnetFromSite(ctx, site, tt.controllerSegment))
				assert.NotNil(t, ipamer.PrefixFrom(ctx, tt.controllerSegment.Config.Prefixes[0].Prefix))
			}
			if tt.wantSubnet {
				require.NotNil(t, subnet)
				assert.Equal(t, cdbm.SubnetStatusReady, subnet.Status)
				assert.Equal(t, authorizedTenant.ID, subnet.TenantID)
				assert.Equal(t, parentVpc.ID, subnet.VpcID)
				require.NotNil(t, subnet.IPv4BlockID)
				assert.Equal(t, ipBlock.ID, *subnet.IPv4BlockID)
				assert.NotNil(t, ipamer.PrefixFrom(ctx, tt.controllerSegment.Config.Prefixes[0].Prefix))
				if tt.wantName != "" {
					assert.Equal(t, tt.wantName, subnet.Name)
				}
				if tt.wantNamePref != "" {
					assert.True(t, len(subnet.Name) > len(tt.wantNamePref))
					assert.Equal(t, tt.wantNamePref, subnet.Name[:len(tt.wantNamePref)])
				}
			} else {
				assert.Nil(t, subnet)
			}
		})
	}

	restoreTests := []struct {
		name                    string
		storedIPBlockStatus     string
		createMoreSpecificBlock bool
		newerDeletion           bool
		fullGrant               bool
		resizeBeforeLock        bool
		expectedRestore         bool
	}{
		{
			name:                    "undelete ignores a newer more-specific IP Block",
			storedIPBlockStatus:     cdbm.IPBlockStatusReady,
			createMoreSpecificBlock: true,
			expectedRestore:         true,
		},
		// The conditional restore rejects a later deletion and rolls back its IPAM claim.
		{
			name:                "undelete preserves a newer deletion and rolls back IPAM",
			storedIPBlockStatus: cdbm.IPBlockStatusReady,
			newerDeletion:       true,
		},
		// Full grants write the block marker rather than a child row; that write must roll back too.
		{
			name:                "undelete preserves a newer deletion and rolls back the full grant",
			storedIPBlockStatus: cdbm.IPBlockStatusReady,
			newerDeletion:       true,
			fullGrant:           true,
		},
		// Equal lengths would otherwise grant a resized block that no longer contains the Site prefix.
		{
			name:                "undelete rechecks containment after the block is resized",
			storedIPBlockStatus: cdbm.IPBlockStatusReady,
			resizeBeforeLock:    true,
		},
		{
			name:                "undelete skips a stored IP Block that is not Ready",
			storedIPBlockStatus: cdbm.IPBlockStatusError,
		},
	}

	for _, test := range restoreTests {
		t.Run(test.name, func(t *testing.T) {
			testCtx := context.Background()
			testDBSession := testSubnetInitDB(t)
			defer testDBSession.Close()
			testSubnetSetupSchema(t, testDBSession)

			testProviderOrg := "test-provider-org"
			testProviderUser := testSubnetBuildUser(t, testDBSession, uuid.NewString(), testProviderOrg, []string{"FORGE_PROVIDER_ADMIN"})
			testProvider := testSubnetSiteBuildInfrastructureProvider(t, testDBSession, "test-provider", testProviderOrg, testProviderUser)
			testTenantOrg := "test-tenant-org"
			testTenantUser := testSubnetBuildUser(t, testDBSession, uuid.NewString(), testTenantOrg, []string{"FORGE_TENANT_ADMIN"})
			testTenant := testSubnetBuildTenant(t, testDBSession, "test-tenant", testTenantOrg, testTenantUser)
			testSite := testSubnetBuildSite(t, testDBSession, testProvider, "test-site", testProviderUser)
			testParentVpc := testSubnetBuildVPC(t, testDBSession, "parent-vpc", testProvider, testTenant, testSite, nil, nil, testTenantUser)
			blockPrefix, blockLength := "10.20.0.0", 16
			if test.fullGrant {
				blockPrefix, blockLength = "10.20.30.0", 24
			}
			storedIPBlock := testSubnetBuildIPBlock(
				t, testDBSession, "stored-ip-block", testSite, testProvider, &testTenant.ID,
				cdbm.IPBlockRoutingTypeDatacenterOnly, blockPrefix, blockLength,
				cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, testTenantUser,
			)

			testIPAMStorage := ipam.NewIpamStorage(testDBSession.DB, nil)
			_, err := ipam.CreateIpamEntryForIPBlock(
				testCtx, testIPAMStorage, storedIPBlock.Prefix, storedIPBlock.PrefixLength,
				storedIPBlock.RoutingType, storedIPBlock.InfrastructureProviderID.String(),
				storedIPBlock.SiteID.String(),
			)
			require.NoError(t, err)

			controllerSegmentID := uuid.New()
			testSubnetDAO := cdbm.NewSubnetDAO(testDBSession)
			_, err = testSubnetDAO.Create(testCtx, nil, cdbm.SubnetCreateInput{
				SubnetID:                   &controllerSegmentID,
				Name:                       "stored-ip-block-subnet",
				Org:                        testTenant.Org,
				SiteID:                     testSite.ID,
				VpcID:                      testParentVpc.ID,
				TenantID:                   testTenant.ID,
				ControllerNetworkSegmentID: &controllerSegmentID,
				RoutingType:                &storedIPBlock.RoutingType,
				IPv4Prefix:                 cutil.GetPtr("10.20.30.0"),
				IPv4Gateway:                cutil.GetPtr("10.20.30.1"),
				IPv4BlockID:                &storedIPBlock.ID,
				PrefixLength:               24,
				Status:                     cdbm.SubnetStatusDeleting,
				CreatedBy:                  testTenantUser.ID,
			})
			require.NoError(t, err)
			err = testSubnetDAO.Delete(testCtx, nil, controllerSegmentID)
			require.NoError(t, err)
			// The undelete is deferred while the delete is newer than the staleness threshold,
			// so backdate it past that.
			util.TestInventoryAgeDeletedTimestamp(testCtx, t, testDBSession, (*cdbm.Subnet)(nil), controllerSegmentID)

			if test.storedIPBlockStatus != cdbm.IPBlockStatusReady {
				_, err = cdbm.NewIPBlockDAO(testDBSession).Update(testCtx, nil, cdbm.IPBlockUpdateInput{
					IPBlockID: storedIPBlock.ID,
					Status:    &test.storedIPBlockStatus,
				})
				require.NoError(t, err)
			}
			if test.createMoreSpecificBlock {
				testSubnetBuildIPBlock(
					t, testDBSession, "more-specific-ip-block", testSite, testProvider, &testTenant.ID,
					cdbm.IPBlockRoutingTypeDatacenterOnly, "10.20.16.0", 20,
					cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, testTenantUser,
				)
			}

			controllerSegment := &corev1.NetworkSegment{
				Id: &corev1.NetworkSegmentId{Value: controllerSegmentID.String()},
				Config: &corev1.NetworkSegmentConfig{
					VpcId: &corev1.VpcId{Value: testParentVpc.ID.String()},
					Prefixes: []*corev1.NetworkPrefix{
						{Prefix: "10.20.30.0/24", Gateway: cutil.GetPtr("10.20.30.1")},
					},
				},
				Metadata: &corev1.Metadata{Name: "stored-ip-block-subnet"},
				Status: &corev1.NetworkSegmentStatus{
					TenantState: corev1.TenantState_READY,
				},
			}

			// Bound the restore and callback SQL only after all fixture writes finish.
			testCtx, cancel := context.WithTimeout(testCtx, 10*time.Second)
			defer cancel()
			var deletionHook *testSubnetRestoreHook
			var resizeHook *testSubnetLockHook
			var resizeErr error
			operationCtx := testCtx
			if test.newerDeletion {
				deletionHook = &testSubnetRestoreHook{
					dbSession: testDBSession, subnetID: controllerSegmentID, blockID: storedIPBlock.ID,
					claimCIDR: "10.20.30.0/24", deletedAt: time.Now().UTC().Truncate(time.Microsecond),
				}
				testDBSession.DB.AddQueryHook(deletionHook)
				operationCtx = context.WithValue(testCtx, testSubnetHookContext{}, deletionHook)
			}
			if test.resizeBeforeLock {
				resizeHook = &testSubnetLockHook{
					lockID: cdbm.TenantIPBlockLockID(testTenant.ID, storedIPBlock.ID), blockID: storedIPBlock.ID,
				}
				resizeHook.before = func() {
					// Replace the allocated block before the waiting import owns its key.
					// The replacement has the Site prefix's length but a disjoint address.
					resizeErr = ipam.DeleteIpamEntryForIPBlock(testCtx, testIPAMStorage, storedIPBlock.Prefix, storedIPBlock.PrefixLength,
						storedIPBlock.RoutingType, testProvider.ID.String(), testSite.ID.String())
					if resizeErr != nil {
						return
					}
					_, resizeErr = cdbm.NewIPBlockDAO(testDBSession).Update(testCtx, nil, cdbm.IPBlockUpdateInput{
						IPBlockID: storedIPBlock.ID, Prefix: cutil.GetPtr("10.99.0.0"), PrefixLength: cutil.GetPtr(24),
					})
					if resizeErr != nil {
						return
					}
					_, resizeErr = ipam.CreateIpamEntryForIPBlock(testCtx, testIPAMStorage, "10.99.0.0", 24,
						storedIPBlock.RoutingType, testProvider.ID.String(), testSite.ID.String())
				}
				testDBSession.DB.AddQueryHook(resizeHook)
				operationCtx = context.WithValue(testCtx, testSubnetHookContext{}, resizeHook)
			}

			testManager := ManageSubnet{dbSession: testDBSession}
			restored := testManager.createOrUpdateSubnetFromSite(operationCtx, testSite, controllerSegment)
			// Check the operation's milestones before any verification query can run.
			if deletionHook != nil {
				require.True(t, deletionHook.applied)
				require.NoError(t, deletionHook.err)
				require.EqualValues(t, 1, deletionHook.changedRows)
				require.NotNil(t, deletionHook.observedAt)
				require.True(t, deletionHook.observedAt.Before(deletionHook.deletedAt))
				require.True(t, deletionHook.claimWritten, "the claim must be written before conditional restore fails")
				require.True(t, deletionHook.clearAttempted)
				require.Zero(t, deletionHook.clearRows)
			}
			if resizeHook != nil {
				require.True(t, resizeHook.applied)
				require.NoError(t, resizeErr)
				require.NotNil(t, resizeHook.reloaded, "the importer must reload the block after taking its allocation key")
				assert.Equal(t, "10.99.0.0", resizeHook.reloaded.Prefix)
				assert.Equal(t, 24, resizeHook.reloaded.PrefixLength)
			}
			if !test.expectedRestore {
				assert.Nil(t, restored)
				deleted, _, getErr := testSubnetDAO.GetAll(
					testCtx,
					nil,
					cdbm.SubnetFilterInput{
						SubnetIDs:      []uuid.UUID{controllerSegmentID},
						IncludeDeleted: true,
					},
					cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
					nil,
				)
				require.NoError(t, getErr)
				require.Len(t, deleted, 1)
				require.NotNil(t, deleted[0].Deleted)
				if test.newerDeletion {
					assert.True(t, deletionHook.deletedAt.Equal(*deleted[0].Deleted))
					assert.Equal(t, cdbm.SubnetStatusDeleting, deleted[0].Status)
					// Both the child row and parent accounting must reflect the rolled-back claim.
					namespace := ipam.GetIpamNamespaceForIPBlock(testCtx, storedIPBlock.RoutingType, testProvider.ID.String(), testSite.ID.String())
					if !test.fullGrant {
						_, readErr := testIPAMStorage.ReadPrefix(testCtx, "10.20.30.0/24", namespace)
						require.ErrorIs(t, readErr, sql.ErrNoRows)
					}
					parent, readErr := testIPAMStorage.ReadPrefix(testCtx, fmt.Sprintf("%s/%d", blockPrefix, blockLength), namespace)
					require.NoError(t, readErr)
					require.Zero(t, parent.Usage().AcquiredPrefixes)
				}
				if test.newerDeletion || test.resizeBeforeLock {
					stored, readErr := cdbm.NewIPBlockDAO(testDBSession).GetByID(testCtx, nil, storedIPBlock.ID, nil)
					require.NoError(t, readErr)
					assert.False(t, stored.FullGrant)
					details, _, detailErr := cdbm.NewStatusDetailDAO(testDBSession).GetAll(testCtx, nil,
						cdbm.StatusDetailFilterInput{EntityIDs: []string{controllerSegmentID.String()}}, cdbp.PageInput{})
					require.NoError(t, detailErr)
					assert.Empty(t, details, "failed restore must not publish a Ready status detail")
					if test.resizeBeforeLock {
						assert.Equal(t, "10.99.0.0", stored.Prefix)
						assert.Equal(t, 24, stored.PrefixLength)
					}
				}

				return
			}
			require.NotNil(t, restored)
			require.NotNil(t, restored.IPv4BlockID)
			assert.Equal(t, storedIPBlock.ID, *restored.IPv4BlockID)

			testIPAMer := cipam.NewWithStorage(testIPAMStorage)
			testIPAMer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
				testCtx, storedIPBlock.RoutingType, storedIPBlock.InfrastructureProviderID.String(),
				storedIPBlock.SiteID.String(),
			))
			assert.NotNil(t, testIPAMer.PrefixFrom(testCtx, controllerSegment.Config.Prefixes[0].Prefix))
		})
	}

	regressionTests := []struct {
		name string
		run  func(*testing.T)
	}{
		{
			name: "rejects host bits in an equal-length CIDR",
			run:  testCreateOrUpdateSubnetRejectsHostBitsEqualLengthCIDR,
		},
		{
			name: "skips a fully granted IP Block",
			run:  testCreateOrUpdateSubnetSkipsFullGrantIPBlock,
		},
		{
			name: "skips undelete when the stored Prefix differs",
			run:  testCreateOrUpdateSubnetSkipsRestoreWhenPrefixDiffers,
		},
		{
			name: "skips a Controller Segment ID owned by another Site",
			run:  testCreateOrUpdateSubnetSkipsIDOwnedByDifferentSite,
		},
	}

	for _, test := range regressionTests {
		t.Run(test.name, test.run)
	}
}

func testCreateOrUpdateSubnetRejectsHostBitsEqualLengthCIDR(t *testing.T) {
	ctx := context.Background()
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testSubnetSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	tenantOrg := "test-tenant-org"
	tenantUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
	tenant := testSubnetBuildTenant(t, dbSession, "test-tenant", tenantOrg, tenantUser)
	site := testSubnetBuildSite(t, dbSession, provider, "test-site", providerUser)

	parentVpc := testSubnetBuildVPC(t, dbSession, "parent-vpc", provider, tenant, site, nil, nil, tenantUser)
	ipBlock := testSubnetBuildIPBlock(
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

	hostBitsSubnetID := uuid.New()
	manager := ManageSubnet{dbSession: dbSession}
	created := manager.createOrUpdateSubnetFromSite(ctx, site, &corev1.NetworkSegment{
		Id: &corev1.NetworkSegmentId{Value: hostBitsSubnetID.String()},
		Config: &corev1.NetworkSegmentConfig{
			VpcId: &corev1.VpcId{Value: parentVpc.ID.String()},
			Prefixes: []*corev1.NetworkPrefix{
				{Prefix: "10.20.0.1/16", Gateway: cutil.GetPtr("10.20.0.2")},
			},
		},
		Metadata: &corev1.Metadata{Name: "host-bits-subnet"},
		Status:   &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_READY},
	})
	assert.Nil(t, created)

	subnetDAO := cdbm.NewSubnetDAO(dbSession)
	_, err = subnetDAO.GetByID(ctx, nil, hostBitsSubnetID, nil)
	assert.ErrorIs(t, err, cdb.ErrDoesNotExist)

	ipBlockDAO := cdbm.NewIPBlockDAO(dbSession)
	reloadedIPBlock, err := ipBlockDAO.GetByID(ctx, nil, ipBlock.ID, nil)
	require.NoError(t, err)
	assert.False(t, reloadedIPBlock.FullGrant)

	childPrefix, err := ipam.CreateChildIpamEntryForIPBlock(
		ctx, nil, dbSession, ipamStorage, reloadedIPBlock, reloadedIPBlock.PrefixLength,
	)
	require.NoError(t, err)
	assert.Equal(t, "10.20.0.0/16", childPrefix.Cidr)
	reloadedIPBlock, err = ipBlockDAO.GetByID(ctx, nil, ipBlock.ID, nil)
	require.NoError(t, err)
	assert.True(t, reloadedIPBlock.FullGrant)
}

func testCreateOrUpdateSubnetSkipsFullGrantIPBlock(t *testing.T) {
	ctx := context.Background()
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testSubnetSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	tenantOrg := "test-tenant-org"
	tenantUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
	tenant := testSubnetBuildTenant(t, dbSession, "test-tenant", tenantOrg, tenantUser)
	site := testSubnetBuildSite(t, dbSession, provider, "test-site", providerUser)

	parentVpc := testSubnetBuildVPC(t, dbSession, "parent-vpc", provider, tenant, site, nil, nil, tenantUser)
	ipBlock := testSubnetBuildIPBlock(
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

	_, err = ipam.CreateChildIpamEntryForIPBlock(
		ctx, nil, dbSession, ipamStorage, ipBlock, ipBlock.PrefixLength,
	)
	require.NoError(t, err)
	ipBlockDAO := cdbm.NewIPBlockDAO(dbSession)
	fullGrantedIPBlock, err := ipBlockDAO.GetByID(ctx, nil, ipBlock.ID, nil)
	require.NoError(t, err)
	require.True(t, fullGrantedIPBlock.FullGrant)

	childSubnetID := uuid.New()
	manager := ManageSubnet{dbSession: dbSession}
	created := manager.createOrUpdateSubnetFromSite(ctx, site, &corev1.NetworkSegment{
		Id: &corev1.NetworkSegmentId{Value: childSubnetID.String()},
		Config: &corev1.NetworkSegmentConfig{
			VpcId: &corev1.VpcId{Value: parentVpc.ID.String()},
			Prefixes: []*corev1.NetworkPrefix{
				{Prefix: "10.20.30.0/24", Gateway: cutil.GetPtr("10.20.30.1")},
			},
		},
		Metadata: &corev1.Metadata{Name: "full-grant-child-subnet"},
		Status:   &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_READY},
	})
	assert.Nil(t, created)

	subnetDAO := cdbm.NewSubnetDAO(dbSession)
	_, err = subnetDAO.GetByID(ctx, nil, childSubnetID, nil)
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

func testCreateOrUpdateSubnetSkipsRestoreWhenPrefixDiffers(t *testing.T) {
	ctx := context.Background()
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testSubnetSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	tenantOrg := "test-tenant-org"
	tenantUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
	tenant := testSubnetBuildTenant(t, dbSession, "test-tenant", tenantOrg, tenantUser)
	site := testSubnetBuildSite(t, dbSession, provider, "test-site", providerUser)

	parentVpc := testSubnetBuildVPC(t, dbSession, "parent-vpc", provider, tenant, site, nil, nil, tenantUser)
	ipBlock := testSubnetBuildIPBlock(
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
	subnetID := uuid.New()
	subnetDAO := cdbm.NewSubnetDAO(dbSession)
	_, err = subnetDAO.Create(ctx, nil, cdbm.SubnetCreateInput{
		SubnetID:                   &subnetID,
		Name:                       "stored-subnet",
		Org:                        tenant.Org,
		SiteID:                     site.ID,
		VpcID:                      parentVpc.ID,
		TenantID:                   tenant.ID,
		ControllerNetworkSegmentID: &subnetID,
		RoutingType:                &ipBlock.RoutingType,
		IPv4Prefix:                 cutil.GetPtr("10.20.30.0"),
		IPv4Gateway:                cutil.GetPtr("10.20.30.1"),
		IPv4BlockID:                &ipBlock.ID,
		PrefixLength:               24,
		Status:                     cdbm.SubnetStatusDeleting,
		CreatedBy:                  tenantUser.ID,
	})
	require.NoError(t, err)
	require.NoError(t, subnetDAO.Delete(ctx, nil, subnetID))

	deleted, _, err := subnetDAO.GetAll(
		ctx,
		nil,
		cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{subnetID}, IncludeDeleted: true},
		cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
		nil,
	)
	require.NoError(t, err)
	require.Len(t, deleted, 1)
	require.NotNil(t, deleted[0].Deleted)
	deletedAt := *deleted[0].Deleted

	manager := ManageSubnet{dbSession: dbSession}
	created := manager.createOrUpdateSubnetFromSite(ctx, site, &corev1.NetworkSegment{
		Id: &corev1.NetworkSegmentId{Value: subnetID.String()},
		Config: &corev1.NetworkSegmentConfig{
			VpcId: &corev1.VpcId{Value: parentVpc.ID.String()},
			Prefixes: []*corev1.NetworkPrefix{
				{Prefix: reportedCIDR, Gateway: cutil.GetPtr("10.20.31.1")},
			},
		},
		Metadata: &corev1.Metadata{Name: "drifted-subnet"},
		Status:   &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_READY},
	})
	assert.Nil(t, created)

	stillDeleted, _, err := subnetDAO.GetAll(
		ctx,
		nil,
		cdbm.SubnetFilterInput{SubnetIDs: []uuid.UUID{subnetID}, IncludeDeleted: true},
		cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
		nil,
	)
	require.NoError(t, err)
	require.Len(t, stillDeleted, 1)
	require.NotNil(t, stillDeleted[0].Deleted)
	assert.Equal(t, deletedAt, *stillDeleted[0].Deleted)
	require.NotNil(t, stillDeleted[0].IPv4Prefix)
	assert.Equal(t, "10.20.30.0", *stillDeleted[0].IPv4Prefix)

	_, err = subnetDAO.GetByID(ctx, nil, subnetID, nil)
	assert.ErrorIs(t, err, cdb.ErrDoesNotExist)

	ipamer := cipam.NewWithStorage(ipamStorage)
	ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
		ctx, ipBlock.RoutingType, ipBlock.InfrastructureProviderID.String(), ipBlock.SiteID.String(),
	))
	assert.Nil(t, ipamer.PrefixFrom(ctx, reportedCIDR))
	assert.Nil(t, ipamer.PrefixFrom(ctx, storedCIDR))
}

func testCreateOrUpdateSubnetSkipsIDOwnedByDifferentSite(t *testing.T) {
	ctx := context.Background()
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	providerOrg := "test-provider-org"
	providerUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), providerOrg, []string{"FORGE_PROVIDER_ADMIN"})
	provider := testSubnetSiteBuildInfrastructureProvider(t, dbSession, "test-provider", providerOrg, providerUser)
	tenantOrg := "test-tenant-org"
	tenantUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), tenantOrg, []string{"FORGE_TENANT_ADMIN"})
	tenant := testSubnetBuildTenant(t, dbSession, "test-tenant", tenantOrg, tenantUser)
	siteA := testSubnetBuildSite(t, dbSession, provider, "test-site-a", providerUser)
	siteB := testSubnetBuildSite(t, dbSession, provider, "test-site-b", providerUser)

	vpcA := testSubnetBuildVPC(t, dbSession, "vpc-a", provider, tenant, siteA, nil, nil, tenantUser)
	vpcB := testSubnetBuildVPC(t, dbSession, "vpc-b", provider, tenant, siteB, nil, nil, tenantUser)

	ipBlockA := testSubnetBuildIPBlock(
		t, dbSession, "ip-block-a", siteA, provider, &tenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly, "10.10.0.0", 16,
		cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, tenantUser,
	)
	ipBlockB := testSubnetBuildIPBlock(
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

	sharedSubnetID := uuid.New()
	prefixA := "10.10.1.0"
	prefixLengthA := 24
	existing, err := cdbm.NewSubnetDAO(dbSession).Create(ctx, nil, cdbm.SubnetCreateInput{
		SubnetID:                   &sharedSubnetID,
		Name:                       "site-a-subnet",
		Org:                        tenant.Org,
		SiteID:                     siteA.ID,
		VpcID:                      vpcA.ID,
		TenantID:                   tenant.ID,
		ControllerNetworkSegmentID: &sharedSubnetID,
		RoutingType:                &ipBlockA.RoutingType,
		IPv4Prefix:                 &prefixA,
		IPv4Gateway:                cutil.GetPtr("10.10.1.1"),
		IPv4BlockID:                &ipBlockA.ID,
		PrefixLength:               prefixLengthA,
		Status:                     cdbm.SubnetStatusReady,
		CreatedBy:                  tenantUser.ID,
	})
	require.NoError(t, err)
	require.Equal(t, sharedSubnetID, existing.ID)
	require.Equal(t, siteA.ID, existing.SiteID)

	manager := ManageSubnet{dbSession: dbSession}
	created := manager.createOrUpdateSubnetFromSite(ctx, siteB, &corev1.NetworkSegment{
		Id: &corev1.NetworkSegmentId{Value: sharedSubnetID.String()},
		Config: &corev1.NetworkSegmentConfig{
			VpcId: &corev1.VpcId{Value: vpcB.ID.String()},
			Prefixes: []*corev1.NetworkPrefix{
				{Prefix: "10.20.1.0/24", Gateway: cutil.GetPtr("10.20.1.1")},
			},
		},
		Metadata: &corev1.Metadata{Name: "site-b-collision-subnet"},
		Status:   &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_READY},
	})
	assert.Nil(t, created)

	subnetDAO := cdbm.NewSubnetDAO(dbSession)
	stillOriginal, err := subnetDAO.GetByID(ctx, nil, sharedSubnetID, nil)
	require.NoError(t, err)
	assert.Equal(t, siteA.ID, stillOriginal.SiteID)
	require.NotNil(t, stillOriginal.IPv4Prefix)
	assert.Equal(t, prefixA, *stillOriginal.IPv4Prefix)
	assert.Equal(t, "site-a-subnet", stillOriginal.Name)
	assert.Nil(t, stillOriginal.Deleted)

	siteBSubnets, _, err := subnetDAO.GetAll(ctx, nil, cdbm.SubnetFilterInput{
		SiteIDs: []uuid.UUID{siteB.ID},
	}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	require.NoError(t, err)
	assert.Empty(t, siteBSubnets)

	ipamer := cipam.NewWithStorage(ipamStorage)
	ipamer.SetNamespace(ipam.GetIpamNamespaceForIPBlock(
		ctx, ipBlockB.RoutingType, ipBlockB.InfrastructureProviderID.String(), ipBlockB.SiteID.String(),
	))
	assert.Nil(t, ipamer.PrefixFrom(ctx, "10.20.1.0/24"))
}

// Test Subnet Metrics - CREATE operations
func Test_SubnetMetrics_Create_PendingToReady(t *testing.T) {
	// Case 1: pending -> ready (should emit metric with duration t2-t1)
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageSubnetLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testSubnetID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour)
	t1 := baseTime                                     // pending started
	t2 := baseTime.Add(150 * time.Millisecond)         // ready achieved
	createTime := baseTime.Add(200 * time.Millisecond) // create event happened
	expectedDuration := t2.Sub(t1)                     // 150ms

	// t1: pending
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusPending, nil, t1)

	// t2: ready
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusReady, nil, t2)

	// Process create event
	ctx := context.Background()
	err := lifecycleMetrics.RecordSubnetStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testSubnetID, Created: &createTime},
	})
	assert.NoError(t, err)

	// Verify metric was emitted with correct duration (150ms)
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_subnet_operation_latency_seconds", 1, map[string]string{
		"operation_type": "create",
		"from_status":    cdbm.SubnetStatusPending,
		"to_status":      cdbm.SubnetStatusReady,
	}, expectedDuration)
}

func Test_SubnetMetrics_Create_PendingErrorReady(t *testing.T) {
	// Case 2: pending -> error -> ready (should emit metric with duration t3-t1, ignoring error)
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageSubnetLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testSubnetID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour)
	t1 := baseTime                                     // pending started
	t2 := baseTime.Add(100 * time.Millisecond)         // error occurred
	t3 := baseTime.Add(250 * time.Millisecond)         // ready achieved
	createTime := baseTime.Add(300 * time.Millisecond) // create event happened
	expectedDuration := t3.Sub(t1)                     // 250ms (ignoring error)

	// t1: pending
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusPending, nil, t1)

	// t2: error
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusError, nil, t2)

	// t3: ready
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusReady, nil, t3)

	// Process create event
	ctx := context.Background()
	err := lifecycleMetrics.RecordSubnetStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testSubnetID, Created: &createTime},
	})
	assert.NoError(t, err)

	// Verify metric was emitted with duration t3-t1 (250ms)
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_subnet_operation_latency_seconds", 1, map[string]string{
		"operation_type": "create",
		"from_status":    cdbm.SubnetStatusPending,
		"to_status":      cdbm.SubnetStatusReady,
	}, expectedDuration)
}

func Test_SubnetMetrics_Create_ReadyErrorReady(t *testing.T) {
	// Case 3: ready -> error -> ready (should NOT emit metric, duplicate ready)
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageSubnetLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testSubnetID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour)
	t1 := baseTime                                     // ready (initial)
	t2 := baseTime.Add(100 * time.Millisecond)         // error occurred
	t3 := baseTime.Add(200 * time.Millisecond)         // ready (duplicate)
	createTime := baseTime.Add(300 * time.Millisecond) // create event happened

	// t1: ready (initial)
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusReady, nil, t1)

	// t2: error
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusError, nil, t2)

	// t3: ready (duplicate)
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusReady, nil, t3)

	// Process create event
	ctx := context.Background()
	err := lifecycleMetrics.RecordSubnetStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testSubnetID, Created: &createTime},
	})
	assert.NoError(t, err)

	// Verify NO metric was emitted (duplicate ready, no pending->ready transition)
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_subnet_operation_latency_seconds", 0, nil, 0)
}

// Test Subnet Metrics - DELETE operations
func Test_SubnetMetrics_Delete_DeletingOnly(t *testing.T) {
	// Case 1: deleting (should emit metric with duration now-t1)
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageSubnetLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testSubnetID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour)
	t1 := baseTime                                     // deleting started
	deleteTime := baseTime.Add(180 * time.Millisecond) // delete happened 180ms later
	expectedDuration := deleteTime.Sub(t1)

	// t1: deleting
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusDeleting, nil, t1)

	// Process delete event
	ctx := context.Background()
	err := lifecycleMetrics.RecordSubnetStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testSubnetID, Deleted: &deleteTime},
	})
	assert.NoError(t, err)

	// Verify metric was emitted with correct duration (180ms)
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_subnet_operation_latency_seconds", 1, map[string]string{
		"operation_type": "delete",
		"from_status":    cdbm.SubnetStatusDeleting,
		"to_status":      cdbm.SubnetStatusDeleted,
	}, expectedDuration)
}

func Test_SubnetMetrics_Delete_MultipleDeletingTerminating(t *testing.T) {
	// Case 2: deleting -> deleting -> deleting (should emit metric with duration now-t1)
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageSubnetLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testSubnetID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour)
	t1 := baseTime                                     // first deleting
	t2 := baseTime.Add(60 * time.Millisecond)          // second deleting
	t3 := baseTime.Add(120 * time.Millisecond)         // third deleting
	deleteTime := baseTime.Add(350 * time.Millisecond) // delete happened
	expectedDuration := deleteTime.Sub(t1)             // should use first deleting timestamp

	// t1: deleting
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusDeleting, nil, t1)

	// t2: deleting
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusDeleting, nil, t2)

	// t3: deleting
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusDeleting, nil, t3)

	// Process delete event
	ctx := context.Background()
	err := lifecycleMetrics.RecordSubnetStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testSubnetID, Deleted: &deleteTime},
	})
	assert.NoError(t, err)

	// Verify metric was emitted (should use first deleting timestamp, duration 350ms)
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_subnet_operation_latency_seconds", 1, map[string]string{
		"operation_type": "delete",
		"from_status":    cdbm.SubnetStatusDeleting,
		"to_status":      cdbm.SubnetStatusDeleted,
	}, expectedDuration)
}

func Test_SubnetMetrics_Delete_NoDeleting(t *testing.T) {
	// Case 3: ready (no deleting, should NOT emit metric)
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	testSubnetSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageSubnetLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testSubnetID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour)
	t1 := baseTime
	deleteTime := baseTime.Add(120 * time.Millisecond)

	// t1: ready (no deleting status)
	util.TestBuildStatusDetailWithTime(t, dbSession, testSubnetID.String(), cdbm.SubnetStatusReady, nil, t1)

	// Process delete event
	ctx := context.Background()
	err := lifecycleMetrics.RecordSubnetStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testSubnetID, Deleted: &deleteTime},
	})
	assert.NoError(t, err)

	// Verify NO metric was emitted (no deleting status found)
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_subnet_operation_latency_seconds", 0, nil, 0)
}
