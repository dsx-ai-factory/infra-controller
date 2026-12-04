// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package ipam

import (
	"context"
	"database/sql"
	"errors"
	"fmt"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
)

// ErrSubnetInUse means an instance attached before the claim could be released.
var ErrSubnetInUse = errors.New("subnet is in use by an instance interface")

// ErrSubnetStatusChanged is a claim conflict that can be retried after reloading
// the same subnet. The claim identity and block ownership still match.
var ErrSubnetStatusChanged = fmt.Errorf("subnet status changed: %w", cdbm.ErrSubnetCreationConflict)

// ReleaseSubnetClaim returns the prefix to IPAM and soft-deletes its subnet in one transaction.
// For a preclaimed prefix, the caller confirms Core retired the UUID and the segment is gone.
// Older subnets use absence from a complete inventory after entering Deleting.
// If there is no active subnet row, it returns false and leaves the prefix with its current owner.
func ReleaseSubnetClaim(ctx context.Context, session *cdb.Session, subnet *cdbm.Subnet, expectedStatus string) (bool, error) {
	if subnet.IPv4BlockID == nil {
		return false, fmt.Errorf("subnet %s has no IPv4 block", subnet.ID)
	}
	// An interface can commit while we wait for its subnet row lock. The lookup
	// after acquiring that lock must see the writer's newly committed reference.
	return cdb.WithTxResultOpts(ctx, session, &sql.TxOptions{Isolation: sql.LevelReadCommitted}, func(tx *cdb.Tx) (bool, error) {
		lock := cdb.GetAdvisoryLockIDFromString(fmt.Sprintf("%s-%s", subnet.TenantID, *subnet.IPv4BlockID))
		// Bound the wait behind another allocation so the caller can retry.
		err := tx.TryAcquireAdvisoryLock(ctx, lock, nil)
		if err != nil {
			return false, err
		}
		// Completion and deletion can race after a Site call. Check both the row and its
		// block under the same lock used to grant the prefix.
		current, err := cdbm.NewSubnetDAO(session).GetByIDForUpdate(ctx, tx, subnet.ID)
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return false, nil
		}
		if err != nil {
			return false, err
		}
		if (current.ClaimedVpcID == nil) != (subnet.ClaimedVpcID == nil) || (current.ClaimedVpcID != nil && *current.ClaimedVpcID != *subnet.ClaimedVpcID) ||
			current.SiteID != subnet.SiteID || current.TenantID != subnet.TenantID || current.VpcID != subnet.VpcID ||
			current.IPv4BlockID == nil || *current.IPv4BlockID != *subnet.IPv4BlockID || current.IPv4Prefix == nil ||
			subnet.IPv4Prefix == nil || *current.IPv4Prefix != *subnet.IPv4Prefix || current.PrefixLength != subnet.PrefixLength {
			return false, cdbm.ErrSubnetCreationConflict
		}
		if current.ClaimedVpcID != nil {
			inUse, err := cdbm.NewInterfaceDAO(session).ExistsForSubnet(ctx, tx, current.ID)
			if err != nil {
				return false, err
			}
			if inUse {
				return false, fmt.Errorf("subnet %s: %w", current.ID, ErrSubnetInUse)
			}
		}
		block, err := cdbm.NewIPBlockDAO(session).GetByIDForUpdate(ctx, tx, *current.IPv4BlockID)
		if err != nil {
			return false, err
		}
		if block.SiteID != current.SiteID || block.TenantID == nil || *block.TenantID != current.TenantID {
			return false, fmt.Errorf("IPv4 block %s no longer belongs to subnet %s's site and tenant: %w", block.ID, current.ID, cdbm.ErrSubnetCreationConflict)
		}
		if current.Status != expectedStatus {
			return false, fmt.Errorf("subnet %s changed from %s to %s: %w", current.ID, expectedStatus, current.Status, ErrSubnetStatusChanged)
		}
		cidr := GetCidrForIPBlock(ctx, *current.IPv4Prefix, current.PrefixLength)
		storage := NewIpamStorage(session.DB, tx.GetBunTx())
		err = DeleteChildIpamEntryFromCidr(ctx, tx, session, storage, block, cidr)
		if err != nil {
			return false, err
		}
		err = cdbm.NewSubnetDAO(session).Delete(ctx, tx, current.ID)
		return err == nil, err
	})
}
