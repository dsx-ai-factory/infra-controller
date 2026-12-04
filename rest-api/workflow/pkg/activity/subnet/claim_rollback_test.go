// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package subnet

import (
	"context"
	"database/sql"
	"testing"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/stretchr/testify/require"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// testClaimWriteRollbacks rejects the second write in each transaction while the
// original subnet still owns the full block. The next inventory pass can then retry it.
func testClaimWriteRollbacks(t *testing.T, session *cdb.Session, manager ManageSubnet, snapshot *cdbm.Subnet, ready *corev1.NetworkSegment) {
	t.Helper()
	ctx := context.Background()
	dao := cdbm.NewSubnetDAO(session)

	t.Run("Ready waits for its status detail to commit", func(t *testing.T) {
		// The subnet update succeeds within the transaction before this constraint rejects its detail.
		_, err := session.DB.ExecContext(ctx, "ALTER TABLE status_detail ADD CONSTRAINT reject_claim_ready CHECK (entity_id <> ? OR status <> ?)", snapshot.ID.String(), cdbm.SubnetStatusReady)
		require.NoError(t, err)
		t.Cleanup(func() {
			_, err := session.DB.ExecContext(ctx, "ALTER TABLE status_detail DROP CONSTRAINT reject_claim_ready")
			require.NoError(t, err)
		})

		readyAt, err := manager.applyClaimReport(ctx, snapshot, ready)
		var failure *pgconn.PgError
		require.ErrorAs(t, err, &failure)
		require.Equal(t, "23514", failure.Code)
		require.Equal(t, "reject_claim_ready", failure.ConstraintName)
		require.Nil(t, readyAt)

		subnet, err := dao.GetByID(ctx, nil, snapshot.ID, nil)
		require.NoError(t, err)
		require.Equal(t, snapshot.Status, subnet.Status)
		require.Equal(t, snapshot.IsMissingOnSite, subnet.IsMissingOnSite)
		require.Equal(t, snapshot.Updated, subnet.Updated)
	})

	t.Run("prefix release waits for subnet deletion to commit", func(t *testing.T) {
		// FullGrant is cleared before the subnet is soft-deleted.
		requireClaimReleaseRollback(t, session, snapshot)
		block, err := cdbm.NewIPBlockDAO(session).GetByID(ctx, nil, *snapshot.IPv4BlockID, nil)
		require.NoError(t, err)
		require.True(t, block.FullGrant)
	})
}

// requireClaimReleaseRollback fails the subnet delete after IPAM has updated its
// records, so callers can check the exact allocation each transaction must restore.
func requireClaimReleaseRollback(t *testing.T, session *cdb.Session, snapshot *cdbm.Subnet) {
	t.Helper()
	ctx := context.Background()
	_, err := session.DB.ExecContext(ctx, "ALTER TABLE subnet ADD CONSTRAINT reject_claim_delete CHECK (id <> ? OR deleted IS NULL)", snapshot.ID)
	require.NoError(t, err)
	defer func() {
		_, err := session.DB.ExecContext(ctx, "ALTER TABLE subnet DROP CONSTRAINT reject_claim_delete")
		require.NoError(t, err)
	}()

	released, err := ipam.ReleaseSubnetClaim(ctx, session, snapshot, snapshot.Status)
	var failure *pgconn.PgError
	require.ErrorAs(t, err, &failure)
	require.Equal(t, "23514", failure.Code)
	require.Equal(t, "reject_claim_delete", failure.ConstraintName)
	require.False(t, released)
	subnet, err := cdbm.NewSubnetDAO(session).GetByID(ctx, nil, snapshot.ID, nil)
	require.NoError(t, err)
	require.Equal(t, snapshot.Status, subnet.Status)
}

// testChildClaimRollback reloads the IPAM parent and both children after the failed
// transaction closes, then retries only the original child's release.
func testChildClaimRollback(t *testing.T, session *cdb.Session, parent *cdbm.IPBlock, input cdbm.SubnetCreateInput) {
	t.Helper()
	ctx := context.Background()
	storage := ipam.NewIpamStorage(session.DB, nil)
	dao := cdbm.NewSubnetDAO(session)
	block, err := cdbm.NewIPBlockDAO(session).GetByID(ctx, nil, parent.ID, nil)
	require.NoError(t, err)
	require.False(t, block.FullGrant)
	var children []*cdbm.Subnet
	for range 2 {
		child, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, session, storage, block, block.PrefixLength+1)
		require.NoError(t, err)
		prefix, length, err := ipam.ParseCidrIntoPrefixAndBlockSize(child.Cidr)
		require.NoError(t, err)
		id := uuid.New()
		input.SubnetID, input.ControllerNetworkSegmentID, input.Name = &id, &id, child.Cidr
		input.IPv4BlockID, input.IPv4Prefix, input.IPv4Gateway, input.PrefixLength = &block.ID, &prefix, nil, length
		row, err := dao.Create(ctx, nil, input)
		require.NoError(t, err)
		children = append(children, row)
	}
	ns := ipam.GetIpamNamespaceForIPBlock(ctx, block.RoutingType, block.InfrastructureProviderID.String(), block.SiteID.String())
	parentCIDR := ipam.GetCidrForIPBlock(ctx, block.Prefix, block.PrefixLength)
	before, err := storage.ReadPrefix(ctx, parentCIDR, ns)
	require.NoError(t, err)
	target, sibling := children[0], children[1]
	requireClaimReleaseRollback(t, session, target)
	after, err := storage.ReadPrefix(ctx, parentCIDR, ns)
	require.NoError(t, err)
	require.Equal(t, before, after)
	for _, row := range children {
		held, err := storage.ReadPrefix(ctx, *row.GetIPv4CIDR(), ns)
		require.NoError(t, err)
		require.Equal(t, parentCIDR, held.ParentCidr)
	}

	// Retrying frees only the previously blocked child.
	released, err := ipam.ReleaseSubnetClaim(ctx, session, target, target.Status)
	require.NoError(t, err)
	require.True(t, released)
	_, err = storage.ReadPrefix(ctx, *target.GetIPv4CIDR(), ns)
	require.ErrorIs(t, err, sql.ErrNoRows)
	other, err := storage.ReadPrefix(ctx, *sibling.GetIPv4CIDR(), ns)
	require.NoError(t, err)
	require.Equal(t, *sibling.GetIPv4CIDR(), other.Cidr)
	_, err = dao.GetByID(ctx, nil, sibling.ID, nil)
	require.NoError(t, err)
	// The parent has exactly two children. Only the released CIDR can be granted again.
	reused, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, session, storage, block, block.PrefixLength+1)
	require.NoError(t, err)
	require.Equal(t, *target.GetIPv4CIDR(), reused.Cidr)
	_, err = ipam.AcquireSpecificChildIpamEntryForIPBlock(ctx, nil, session, storage, block, other.Cidr)
	require.ErrorContains(t, err, "specific prefix "+other.Cidr+" is not available")
}
