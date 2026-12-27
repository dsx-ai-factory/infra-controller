// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package siteprefix

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"maps"
	"net/netip"
	"strings"
	"unicode"
	"unicode/utf8"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"
	"github.com/google/uuid"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"go.temporal.io/sdk/temporal"
)

const (
	sitePrefixMissingMessage         = "SitePrefix missing from Core inventory"
	sitePrefixInventoryStatusMessage = "Reported by Core SitePrefix inventory"
	invalidSitePrefixInventory       = "InvalidSitePrefixInventory"
	sitePrefixNameMaxLength          = 256
)

// ManageSitePrefix reconciles Core SitePrefixes and their absence.
type ManageSitePrefix struct {
	dbSession *cdb.Session
}

// NewManageSitePrefix creates the Cloud inventory receiver.
func NewManageSitePrefix(session *cdb.Session) ManageSitePrefix {
	return ManageSitePrefix{dbSession: session}
}

// UpdateSitePrefixesInDB reconciles each reported prefix in its own transaction.
// It looks up the active IP Block, creates, adopts, or restores one when missing, then
// applies lifecycle without changing REST metadata or the block's Site, owner, or CIDR.
// Eligible final pages also reconcile absent linked blocks: free operator roots
// retire with IPAM, allocated roots unlink, and tenant blocks retire only when
// Deleting (otherwise becoming Error). Recent blocks are protected.
// Per-entry reconciliation errors are logged and skipped; later entries still
// proceed. Invalid inventory, page-level lookup failures, and cancellation return
// errors so the workflow can report or retry the failed collection.
func (manager ManageSitePrefix) UpdateSitePrefixesInDB(ctx context.Context, siteID uuid.UUID, inventory *corev1.SitePrefixInventory) error {
	logger := log.With().Str("Activity", "UpdateSitePrefixesInDB").Str("Site ID", siteID.String()).Logger()
	logger.Info().Msg("starting activity")

	if inventory == nil {
		return invalidSitePrefixTemporalApplicationError("UpdateSitePrefixesInDB called with nil inventory")
	}
	if inventory.InventoryStatus == corev1.InventoryStatus_INVENTORY_STATUS_FAILED {
		logger.Warn().Str("Status Message", inventory.StatusMsg).
			Msg("received failed inventory status from Site Agent, skipping inventory processing")
		return nil
	}
	if inventory.InventoryStatus != corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS {
		return invalidSitePrefixTemporalApplicationError("unsupported SitePrefix inventory status")
	}
	siteDAO := cdbm.NewSiteDAO(manager.dbSession)
	site, err := siteDAO.GetByID(ctx, nil, siteID, nil, false, false)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			logger.Warn().Err(err).Msg("received SitePrefix inventory for unknown or deleted Site")
		} else {
			logger.Error().Err(err).Msg("failed to retrieve Site from DB")
		}
		return err
	}
	page := inventory.InventoryPage
	if page != nil {
		logger.Info().Msgf("Received SitePrefix inventory page: %d of %d, page size: %d, total count: %d",
			page.CurrentPage, page.TotalPages, page.PageSize, page.TotalItems)
	}
	// Load the Site's linked IP Blocks once for reported entries and absence cleanup.
	dao := cdbm.NewIPBlockDAO(manager.dbSession)
	blocks, _, err := dao.GetAll(ctx, nil, cdbm.IPBlockFilterInput{
		SiteIDs: []uuid.UUID{site.ID}, CoreLinkedOnly: true,
	}, paginator.PageInput{Limit: cutil.GetPtr(paginator.TotalLimit)}, nil)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve IP Blocks for Site from DB")
		return err
	}
	existingBlockMap := make(map[uuid.UUID]*cdbm.IPBlock, len(blocks))
	for i := range blocks {
		existingBlockMap[*blocks[i].SitePrefixID] = &blocks[i]
	}
	// Reported identities outside the Site snapshot may belong to another Site.
	// Reject known foreign links before taking any Site-wide locks.
	unknownPrefixIDs := []uuid.UUID{}
	for _, prefix := range inventory.SitePrefixes {
		id, err := uuid.Parse(prefix.GetId().GetValue())
		if err == nil && existingBlockMap[id] == nil {
			unknownPrefixIDs = append(unknownPrefixIDs, id)
		}
	}
	foreignPrefixIDs := map[uuid.UUID]bool{}
	if len(unknownPrefixIDs) > 0 {
		linkedBlocks, _, err := dao.GetAll(ctx, nil, cdbm.IPBlockFilterInput{SitePrefixIDs: unknownPrefixIDs},
			paginator.PageInput{Limit: cutil.GetPtr(paginator.TotalLimit)}, nil)
		if err != nil {
			logger.Error().Err(err).Msg("failed to retrieve IP Blocks for reported SitePrefixes")
			return err
		}
		for _, block := range linkedBlocks {
			if block.SiteID != siteID || block.InfrastructureProviderID != site.InfrastructureProviderID {
				foreignPrefixIDs[*block.SitePrefixID] = true
			}
		}
	}
	reportedSitePrefixIDMap := map[uuid.UUID]bool{}
	for _, strID := range page.GetItemIds() {
		id, err := uuid.Parse(strID)
		if err != nil {
			logger.Warn().Err(err).Str("ID", strID).Msg("failed to parse Site Prefix ID from inventory page")
			continue
		}
		reportedSitePrefixIDMap[id] = true
	}

	for _, prefix := range inventory.SitePrefixes {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		// Invalid payloads still protect their reported identity from absence cleanup.
		reportedID, parseErr := uuid.Parse(prefix.GetId().GetValue())
		if parseErr == nil {
			reportedSitePrefixIDMap[reportedID] = true
		}
		// Validate per entry so a malformed report cannot hold back the rest of
		// the page.
		err := validatePrefix(prefix)
		if err != nil {
			logger.Warn().Err(err).Str("Site Prefix ID", prefix.GetId().GetValue()).
				Msg("received invalid SitePrefix")
			continue
		}
		// Keep one prefix's changes atomic, except retirement cleanup uses a
		// savepoint so a cleanup failure preserves the Deleting lifecycle.
		// A failed prefix must not roll back earlier prefixes in the page.
		id := uuid.MustParse(prefix.GetId().GetValue()) // validated before the transaction
		existing := existingBlockMap[id]
		if foreignPrefixIDs[id] || (existing != nil && (existing.SiteID != siteID || existing.InfrastructureProviderID != site.InfrastructureProviderID)) {
			logger.Warn().Str("Site Prefix ID", prefix.GetId().GetValue()).Msg("skipping SitePrefix linked to another Site or Provider")
			continue
		}
		reconciledBlock, err := cdb.WithTxResult(ctx, manager.dbSession, func(tx *cdb.Tx) (*cdbm.IPBlock, error) {
			// Never hold a Site-wide lock while waiting for an in-flight Core call.
			err := tx.AcquireAdvisoryLock(ctx, cdbm.SitePrefixIPBlockLockID(id), false)
			if err != nil {
				return nil, err
			}
			err = tx.TryAcquireAdvisoryLock(ctx, cdbm.SiteFabricIPBlockLockID(site.InfrastructureProviderID, siteID), nil)
			if err != nil {
				return nil, err
			}
			lockedSite, err := siteDAO.GetByID(ctx, tx, siteID, nil, false, true)
			if err != nil {
				return nil, err
			}
			if lockedSite.InfrastructureProviderID != site.InfrastructureProviderID {
				return nil, invalidSitePrefixTemporalApplicationError("Site provider changed while acquiring inventory lock")
			}
			block := existingBlockMap[id]
			if block != nil {
				// Reload the page snapshot under the row lock before applying lifecycle.
				block, err = dao.GetByIDForUpdate(ctx, tx, block.ID)
				if err != nil && !errors.Is(err, cdb.ErrDoesNotExist) {
					return nil, err
				}
				if errors.Is(err, cdb.ErrDoesNotExist) {
					block = nil
				}
			}
			// The snapshot's Core identity must still own this row after locking.
			if block != nil && (block.SitePrefixID == nil || *block.SitePrefixID != id) {
				return nil, nil
			}
			var tenantID *uuid.UUID
			if prefix.Status.Authority == corev1.SitePrefixAuthority_SITE_PREFIX_AUTHORITY_TENANT_MANAGED {
				tenants, _, err := cdbm.NewTenantDAO(manager.dbSession).GetAll(ctx, tx,
					cdbm.TenantFilterInput{Orgs: []string{prefix.Config.GetTenantOrganizationId()}},
					paginator.PageInput{Limit: cutil.GetPtr(2)}, nil)
				if err != nil {
					return nil, err
				}
				if len(tenants) != 1 {
					return nil, invalidSitePrefixTemporalApplicationError("tenant organization for SitePrefix %s is unknown or ambiguous", id)
				}
				tenantID = &tenants[0].ID
			}
			createdOrRestored := false
			if block == nil {
				block, createdOrRestored, err = manager.createOrUpdateSitePrefixFromSite(ctx, tx, lockedSite, prefix, tenantID)
				if err != nil {
					return nil, err
				}
				if block == nil {
					return nil, nil
				}
			} else {
				// Existing links may change lifecycle, but not ownership or CIDR.
				err = validateIPBlockMatchesSitePrefix(block, lockedSite, prefix, tenantID)
				if err != nil {
					return nil, err
				}
				// A tenant-created IP Block stays Deleting until absent; a delayed report must not revive it.
				if block.TenantID != nil && block.Status == cdbm.IPBlockStatusDeleting {
					return nil, nil
				}
			}

			// REST owns names and descriptions after creation, including on adopted and
			// restored roots, and labels on Managed blocks. Tenant blocks send their labels
			// to Core on create and update, so their labels follow Core. A row written since
			// the Site collected this inventory may hold labels just set through the API, which
			// this snapshot would revert, so it waits for the next inventory.
			if !block.Managed && (createdOrRestored || !lockedSite.IsTimeWithinStaleInventoryThreshold(block.Updated)) {
				block, err = manager.updateIPBlockLabelsFromSitePrefix(ctx, tx, block, prefix)
				if err != nil {
					return nil, err
				}
			}

			// Only lifecycle changes produce status details.
			status := getSitePrefixStatus(prefix.Status.LifecycleState)
			if !block.Managed && block.Status == cdbm.IPBlockStatusDeleting {
				status = cdbm.IPBlockStatusDeleting
			}
			block, err = manager.updateIPBlockStatusInDB(ctx, tx, block, status, sitePrefixInventoryStatusMessage)
			if err != nil {
				return nil, err
			}
			if block.Managed && block.TenantID == nil && status == cdbm.IPBlockStatusDeleting {
				_, err = manager.deleteSiteFabricIPBlockIfUnallocated(ctx, tx, block, logger)
				return nil, err
			}
			return block, nil
		})
		if err != nil {
			if errors.Is(err, cdb.ErrXactAdvisoryLockFailed) {
				logger.Warn().Err(err).Str("Site Prefix ID", prefix.GetId().GetValue()).
					Msg("skipping SitePrefix due to mutation or Site fabric lock contention")
				continue
			}
			var applicationErr *temporal.ApplicationError
			if errors.As(err, &applicationErr) && applicationErr.Type() == invalidSitePrefixInventory {
				logger.Warn().Err(err).Str("Site Prefix ID", prefix.GetId().GetValue()).
					Msg("skipping unreconcilable SitePrefix")
				continue
			}
			logger.Error().Err(err).Str("Site Prefix ID", prefix.GetId().GetValue()).
				Msg("failed to reconcile SitePrefix in DB")
			continue
		}
		if reconciledBlock != nil {
			// Publish the new snapshot only after the per-entry transaction commits.
			existingBlockMap[id] = reconciledBlock
		}
	}

	// Only the final page carries the full ID list used for absence cleanup.
	ipBlocksToDelete := []*cdbm.IPBlock{}
	if util.ShouldReconcileDeletions(page) {
		for id, block := range existingBlockMap {
			if !reportedSitePrefixIDMap[id] {
				ipBlocksToDelete = append(ipBlocksToDelete, block)
			}
		}
	}
	for _, candidate := range ipBlocksToDelete {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		err = cdb.WithTx(ctx, manager.dbSession, func(tx *cdb.Tx) error {
			err := tx.AcquireAdvisoryLock(ctx, cdbm.SitePrefixIPBlockLockID(*candidate.SitePrefixID), false)
			if err != nil {
				return err
			}
			err = tx.TryAcquireAdvisoryLock(ctx, cdbm.SiteFabricIPBlockLockID(site.InfrastructureProviderID, site.ID), nil)
			if err != nil {
				return err
			}
			lockedSite, err := siteDAO.GetByID(ctx, tx, site.ID, nil, false, true)
			if err != nil {
				return err
			}
			block, err := dao.GetByIDForUpdate(ctx, tx, candidate.ID)
			if errors.Is(err, cdb.ErrDoesNotExist) {
				return nil
			}
			if err != nil {
				return err
			}
			if block.SitePrefixID == nil || *block.SitePrefixID != *candidate.SitePrefixID || reportedSitePrefixIDMap[*block.SitePrefixID] ||
				block.SiteID != lockedSite.ID || block.InfrastructureProviderID != lockedSite.InfrastructureProviderID ||
				lockedSite.IsTimeWithinStaleInventoryThreshold(block.Created) ||
				(block.Managed && block.TenantID != nil) {
				return nil
			}
			if block.Managed && block.TenantID == nil {
				_, err = manager.updateIPBlockStatusInDB(ctx, tx, block, cdbm.IPBlockStatusDeleting, sitePrefixMissingMessage)
				if err != nil {
					return err
				}
				inUse, err := manager.deleteSiteFabricIPBlockIfUnallocated(ctx, tx, block, logger)
				if err != nil || !inUse {
					return err
				}
				// Keep Deleting even when unlinking fails, so new allocations stay blocked.
				err = tx.WithSavepoint(ctx, func(sp *cdb.Tx) error {
					_, err := dao.Clear(ctx, sp, cdbm.IPBlockClearInput{IPBlockID: block.ID, SitePrefixID: true})
					return err
				})
				if errors.Is(err, cdb.ErrTransactionSavepoint) {
					return err
				}
				if err != nil {
					logger.Error().Err(err).Str("IP Block ID", block.ID.String()).Msg("failed to unlink Site fabric IP Block; will retry on inventory")
				}
				return nil
			}
			if !block.Managed && block.TenantID != nil {
				if block.Status == cdbm.IPBlockStatusDeleting {
					return dao.Delete(ctx, tx, block.ID)
				}
				_, err = manager.updateIPBlockStatusInDB(ctx, tx, block, cdbm.IPBlockStatusError, sitePrefixMissingMessage)
				return err
			}
			return nil
		})
		if err != nil {
			if errors.Is(err, cdb.ErrXactAdvisoryLockFailed) {
				logger.Warn().Err(err).Str("IP Block ID", candidate.ID.String()).
					Msg("skipping missing SitePrefix due to mutation or Site fabric lock contention")
				continue
			}
			logger.Error().Err(err).Str("IP Block ID", candidate.ID.String()).Msg("failed to reconcile missing SitePrefix")
		}
	}
	logger.Info().Msg("completing activity")
	return ctx.Err()
}

// updateIPBlockLabelsFromSitePrefix replaces the IP Block labels with the labels Core reports
// for its SitePrefix. Absent Core labels clear them.
func (manager ManageSitePrefix) updateIPBlockLabelsFromSitePrefix(ctx context.Context, tx *cdb.Tx, block *cdbm.IPBlock, prefix *corev1.SitePrefix) (*cdbm.IPBlock, error) {
	var labels cdbm.Labels
	labels.FromProto(prefix.Metadata.GetLabels())
	if maps.Equal(block.Labels, labels) {
		return block, nil
	}
	// The DAO does not write nil labels, so an empty map clears them.
	if labels == nil {
		labels = cdbm.Labels{}
	}
	return cdbm.NewIPBlockDAO(manager.dbSession).Update(ctx, tx, cdbm.IPBlockUpdateInput{IPBlockID: block.ID, Labels: labels})
}

func (manager ManageSitePrefix) updateIPBlockStatusInDB(ctx context.Context, tx *cdb.Tx, block *cdbm.IPBlock, status, message string) (*cdbm.IPBlock, error) {
	if block.Status == status {
		return block, nil
	}
	updated, err := cdbm.NewIPBlockDAO(manager.dbSession).Update(ctx, tx, cdbm.IPBlockUpdateInput{IPBlockID: block.ID, Status: &status})
	if err != nil {
		return nil, err
	}
	_, err = cdbm.NewStatusDetailDAO(manager.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{
		EntityID: block.ID.String(), Status: status, Message: &message,
	})
	if err != nil {
		return nil, err
	}
	return updated, nil
}

// deleteSiteFabricIPBlockIfUnallocated deletes a free Site fabric IP Block and its
// IPAM entry together. It reports whether allocations retain the block. The caller
// holds the Site fabric and row locks. Cleanup errors roll back to a savepoint so
// the caller can commit Deleting and retry on a later inventory.
func (manager ManageSitePrefix) deleteSiteFabricIPBlockIfUnallocated(ctx context.Context, tx *cdb.Tx, block *cdbm.IPBlock, logger zerolog.Logger) (bool, error) {
	inUse := false
	err := tx.WithSavepoint(ctx, func(sp *cdb.Tx) error {
		_, allocationCount, err := cdbm.NewAllocationConstraintDAO(manager.dbSession).GetAll(ctx, sp, cdbm.AllocationConstraintFilterInput{
			ResourceType: cutil.GetPtr(cdbm.AllocationResourceTypeIPBlock), ResourceTypeIDs: []uuid.UUID{block.ID},
		}, paginator.PageInput{}, nil)
		if err != nil {
			return err
		}
		storage := ipam.NewIpamStorage(manager.dbSession.DB, sp.GetBunTx())
		cidr := ipam.GetCidrForIPBlock(ctx, block.Prefix, block.PrefixLength)
		namespace := ipam.GetIpamNamespaceForIPBlock(ctx, block.RoutingType, block.InfrastructureProviderID.String(), block.SiteID.String())
		prefix, err := storage.ReadPrefix(ctx, cidr, namespace)
		// Missing IPAM is already cleaned up; REST Allocations still retain the root.
		if err != nil && !errors.Is(err, sql.ErrNoRows) {
			return err
		}
		dao := cdbm.NewIPBlockDAO(manager.dbSession)
		if allocationCount > 0 || block.FullGrant || prefix.HasAllocations() {
			inUse = true
			return nil
		}
		err = ipam.DeleteIpamEntryForIPBlock(ctx, storage, block.Prefix, block.PrefixLength,
			block.RoutingType, block.InfrastructureProviderID.String(), block.SiteID.String())
		if err != nil {
			return err
		}
		return dao.Delete(ctx, sp, block.ID)
	})
	if errors.Is(err, cdb.ErrTransactionSavepoint) {
		return false, err
	}
	if err != nil {
		// Cleanup rolled back, but commit Deleting so allocations remain blocked.
		logger.Error().Err(err).Str("IP Block ID", block.ID.String()).Msg("failed to delete Site fabric IP Block; will retry on inventory")
	}
	return inUse, nil
}

// createOrUpdateSitePrefixFromSite creates, adopts, or restores the IP Block for
// a validated SitePrefix whose ID had no active IP Block in the inventory snapshot.
// It returns a nil block without an error when it skips the SitePrefix, and reports
// whether it wrote the row, which is false for an active row another writer created.
// The caller must hold the Site fabric and Site row locks, and applies lifecycle
// changes in the same transaction.
//
// Adoption links an existing unlinked root with the same CIDR, keeping its REST
// ID, IPAM entry, and Allocations. Restoration undeletes the same IP Block and
// recreates IPAM only for an operator root. A soft-deleted block stays deleted
// while Core reports it as Deleting, and a Tenant block also stays deleted if this
// inventory may predate its deletion. An operator prefix reported as Deleting is
// not created if there is no root to adopt. This never removes IP Blocks or infers absence.
func (manager ManageSitePrefix) createOrUpdateSitePrefixFromSite(ctx context.Context, tx *cdb.Tx, site *cdbm.Site, prefix *corev1.SitePrefix, tenantID *uuid.UUID) (*cdbm.IPBlock, bool, error) {
	id := uuid.MustParse(prefix.GetId().GetValue()) // validated before the transaction
	cidr := netip.MustParsePrefix(prefix.Config.Prefix)
	routingType := cdbm.GetSiteFabricIPBlockRoutingType(cidr)
	family := cdbm.IPBlockProtocolVersionV6
	if cidr.Addr().Is4() {
		family = cdbm.IPBlockProtocolVersionV4
	}
	dao := cdbm.NewIPBlockDAO(manager.dbSession)
	// Recheck under the Site locks for a concurrent creation or a soft-deleted IP Block
	// with this SitePrefix ID, following the inventory create/undelete pattern.
	matches, _, err := dao.GetAll(ctx, tx, cdbm.IPBlockFilterInput{
		SitePrefixIDs: []uuid.UUID{id}, IncludeDeleted: true,
	}, paginator.PageInput{Limit: cutil.GetPtr(paginator.TotalLimit)}, nil)
	if err != nil {
		return nil, false, err
	}
	var existingBlock *cdbm.IPBlock
	if len(matches) > 0 {
		existingBlock = &matches[0]
	}
	logger := log.With().Str("Activity", "UpdateSitePrefixesInDB").Str("Site ID", site.ID.String()).
		Str("Site Prefix ID", id.String()).Logger()
	if existingBlock != nil {
		err := validateIPBlockMatchesSitePrefix(existingBlock, site, prefix, tenantID)
		if err != nil {
			return nil, false, err
		}
		if existingBlock.Deleted == nil {
			block, err := dao.GetByIDForUpdate(ctx, tx, existingBlock.ID)
			if err != nil {
				return nil, false, err
			}
			// Another inventory may have marked this tenant-created IP Block Deleting after the page snapshot.
			if block.TenantID != nil && block.Status == cdbm.IPBlockStatusDeleting {
				return nil, false, nil
			}
			return block, false, nil
		}
		// REST soft-deleted this block while Core still reports its SitePrefix ID.
		if prefix.Status.LifecycleState == corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_DELETING {
			logger.Info().Msg("Skipping retired SitePrefix still reported as Deleting")
			return nil, false, nil
		}
		// As with SpectrumX inventory, a tenant-created IP Block's recent deletion may postdate
		// the snapshot. A later inventory can recover it if Core still reports it.
		if tenantID != nil && site.IsTimeWithinStaleInventoryThreshold(*existingBlock.Deleted) {
			logger.Info().Msg("Not restoring tenant SitePrefix deleted more recently than the inventory interval")
			return nil, false, nil
		}
	}
	name := prefix.Metadata.Name
	if name == "" {
		name = cidr.String()
	}
	if tenantID == nil {
		// Adopt only an exact, compatible, unlinked operator root. Linking it in
		// place preserves its REST ID, IPAM tree, and existing allocations.
		roots, _, err := dao.GetAll(ctx, tx, cdbm.IPBlockFilterInput{SiteIDs: []uuid.UUID{site.ID}, ExcludeDerived: true},
			paginator.PageInput{Limit: cutil.GetPtr(paginator.TotalLimit)}, nil)
		if err != nil {
			return nil, false, err
		}
		var exact []cdbm.IPBlock
		rootNames := make(map[string]bool, len(roots))
		for _, root := range roots {
			rootNames[root.Name] = true
			other, err := netip.ParsePrefix(fmt.Sprintf("%s/%d", root.Prefix, root.PrefixLength))
			if err != nil {
				return nil, false, invalidSitePrefixTemporalApplicationError("existing operator IP Block %s has an invalid prefix", root.ID)
			}
			if other.Masked() == cidr {
				exact = append(exact, root)
			} else if other.Overlaps(cidr) {
				return nil, false, invalidSitePrefixTemporalApplicationError("operator SitePrefix %s overlaps an existing root", id)
			}
		}
		if len(exact) > 1 {
			return nil, false, invalidSitePrefixTemporalApplicationError("operator SitePrefix %s has ambiguous adoption candidates", id)
		}
		if len(exact) == 1 {
			candidate, err := dao.GetByIDForUpdate(ctx, tx, exact[0].ID)
			if err != nil {
				return nil, false, err
			}
			err = validateIPBlockMatchesSitePrefix(candidate, site, prefix, tenantID)
			if err != nil {
				return nil, false, err
			}
			if candidate.SitePrefixID != nil {
				return nil, false, invalidSitePrefixTemporalApplicationError("operator SitePrefix %s matches root %s, which is already linked to SitePrefix %s", id, candidate.ID, *candidate.SitePrefixID)
			}
			if existingBlock != nil {
				return nil, false, invalidSitePrefixTemporalApplicationError("operator SitePrefix %s belongs to deleted IP Block %s, but root %s now has its prefix", id, existingBlock.ID, candidate.ID)
			}
			block, err := dao.LinkSitePrefix(ctx, tx, candidate.ID, id)
			return block, true, err
		}
		if prefix.Status.LifecycleState == corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_DELETING {
			logger.Info().Msg("Skipping operator SitePrefix reported as Deleting with no root to adopt")
			return nil, false, nil
		}
		if existingBlock != nil && rootNames[existingBlock.Name] {
			return nil, false, invalidSitePrefixTemporalApplicationError("operator SitePrefix %s preserved name %q is already used by another root", id, existingBlock.Name)
		}
		if existingBlock == nil && rootNames[name] {
			// Match inventory recovery naming while respecting the IP Block name limit.
			suffix := fmt.Sprintf("-recovered-%s", id.String()[:8])
			name = name[:min(len(name), sitePrefixNameMaxLength-len(suffix))] + suffix
			if rootNames[name] {
				return nil, false, invalidSitePrefixTemporalApplicationError("operator SitePrefix %s recovery name %q is already used by another root", id, name)
			}
		}
	}
	var description *string
	if prefix.Metadata.Description != "" {
		description = &prefix.Metadata.Description
	}
	// Only operator roots need a cloud-IPAM entry here; tenant prefixes are
	// represented by private IP Blocks without a cloud-IPAM tree.
	if tenantID == nil {
		storage := ipam.NewIpamStorage(manager.dbSession.DB, tx.GetBunTx())
		_, err := ipam.CreateIpamEntryForIPBlock(ctx, storage, cidr.Addr().String(), cidr.Bits(),
			routingType, site.InfrastructureProviderID.String(), site.ID.String())
		if err != nil {
			return nil, false, err
		}
	}
	if existingBlock != nil {
		// Restore the soft-deleted IP Block after recreating IPAM for an operator
		// root, or without IPAM for a tenant block. The caller applies lifecycle.
		block, err := dao.Clear(ctx, tx, cdbm.IPBlockClearInput{IPBlockID: existingBlock.ID, Deleted: true})
		return block, true, err
	}
	status := getSitePrefixStatus(prefix.Status.LifecycleState)
	var blockID *uuid.UUID
	if tenantID != nil {
		blockID = &id
	}
	block, err := dao.Create(ctx, tx, cdbm.IPBlockCreateInput{
		IPBlockID: blockID,
		Name:      name, Description: description,
		SiteID: site.ID, InfrastructureProviderID: site.InfrastructureProviderID, TenantID: tenantID,
		SitePrefixID: &id, Prefix: cidr.Addr().String(), PrefixLength: cidr.Bits(),
		Managed:         cutil.GetPtr(tenantID == nil),
		ProtocolVersion: family, RoutingType: routingType,
		Status: status, CreatedBy: &site.CreatedBy,
	})
	if err != nil {
		return nil, false, err
	}
	_, err = cdbm.NewStatusDetailDAO(manager.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{
		EntityID: block.ID.String(), Status: status, Message: cutil.GetPtr(sitePrefixInventoryStatusMessage),
	})
	if err != nil {
		return nil, false, err
	}
	return block, true, nil
}

func validateIPBlockMatchesSitePrefix(block *cdbm.IPBlock, site *cdbm.Site, prefix *corev1.SitePrefix, tenantID *uuid.UUID) error {
	cidr := netip.MustParsePrefix(prefix.Config.Prefix)
	family := cdbm.IPBlockProtocolVersionV6
	if cidr.Addr().Is4() {
		family = cdbm.IPBlockProtocolVersionV4
	}
	expected := cdbm.IPBlock{
		SiteID: site.ID, InfrastructureProviderID: site.InfrastructureProviderID,
		TenantID: tenantID, Managed: tenantID == nil,
		Prefix: cidr.Addr().String(), PrefixLength: cidr.Bits(),
		ProtocolVersion: family, RoutingType: cdbm.GetSiteFabricIPBlockRoutingType(cidr),
	}
	if block.Key() != expected.Key() {
		return invalidSitePrefixTemporalApplicationError("IP Block %s does not match Core SitePrefix %s", block.ID, prefix.GetId().GetValue())
	}
	return nil
}

func getSitePrefixStatus(state corev1.SitePrefixLifecycleState) string {
	return map[corev1.SitePrefixLifecycleState]string{
		corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_PROVISIONING: cdbm.IPBlockStatusProvisioning,
		corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_READY:        cdbm.IPBlockStatusReady,
		corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_DELETING:     cdbm.IPBlockStatusDeleting,
		corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_ERROR:        cdbm.IPBlockStatusError,
	}[state]
}

func invalidSitePrefixTemporalApplicationError(format string, args ...any) error {
	return temporal.NewNonRetryableApplicationError(fmt.Sprintf(format, args...), invalidSitePrefixInventory, nil)
}

func validatePrefix(prefix *corev1.SitePrefix) error {
	if prefix == nil || prefix.Config == nil || prefix.Status == nil || prefix.Metadata == nil {
		return invalidSitePrefixTemporalApplicationError("SitePrefix requires config, status, and metadata")
	}
	id, err := uuid.Parse(prefix.GetId().GetValue())
	if err != nil || id == uuid.Nil || id.String() != prefix.GetId().GetValue() {
		return invalidSitePrefixTemporalApplicationError("SitePrefix requires a canonical, nonzero UUID")
	}
	config, status, metadata := prefix.Config, prefix.Status, prefix.Metadata
	cidr, err := netip.ParsePrefix(config.Prefix)
	if err != nil || cidr != cidr.Masked() || cidr.Addr().Is4In6() {
		return invalidSitePrefixTemporalApplicationError("SitePrefix %s requires a network-aligned CIDR", prefix.GetId().GetValue())
	}
	if config.RoutingScope != corev1.SitePrefixRoutingScope_SITE_PREFIX_ROUTING_SCOPE_DATACENTER_ONLY {
		return invalidSitePrefixTemporalApplicationError("unsupported SitePrefix routing scope")
	}
	minName := 0
	switch status.Authority {
	case corev1.SitePrefixAuthority_SITE_PREFIX_AUTHORITY_OPERATOR_MANAGED:
		if config.TenantOrganizationId != nil || (status.LifecycleState != corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_READY &&
			status.LifecycleState != corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_DELETING) {
			return invalidSitePrefixTemporalApplicationError("operator SitePrefix has an owner or unsupported lifecycle")
		}
	case corev1.SitePrefixAuthority_SITE_PREFIX_AUTHORITY_TENANT_MANAGED:
		minName = 2
		if config.GetTenantOrganizationId() == "" || !cidr.Addr().Is4() || cidr.Bits() < 8 || cidr.Bits() > 31 {
			return invalidSitePrefixTemporalApplicationError("tenant SitePrefix requires an owner and RFC1918 IPv4 /8 through /31")
		}
		if cdbm.GetSiteFabricIPBlockRoutingType(cidr) != cdbm.IPBlockRoutingTypeDatacenterOnly ||
			status.LifecycleState < corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_PROVISIONING ||
			status.LifecycleState > corev1.SitePrefixLifecycleState_SITE_PREFIX_LIFECYCLE_STATE_ERROR {
			return invalidSitePrefixTemporalApplicationError("unsupported tenant SitePrefix range or lifecycle")
		}
	default:
		return invalidSitePrefixTemporalApplicationError("unsupported SitePrefix authority")
	}
	if len(metadata.Name) < minName || len(metadata.Name) > sitePrefixNameMaxLength ||
		strings.ContainsFunc(metadata.Name, func(r rune) bool { return r > unicode.MaxASCII }) ||
		strings.ContainsFunc(metadata.Name, unicode.IsControl) || len(metadata.Description) > 1024 ||
		!utf8.ValidString(metadata.Description) || strings.ContainsRune(metadata.Description, '\x00') || len(metadata.Labels) > 16 {
		return invalidSitePrefixTemporalApplicationError("invalid SitePrefix metadata")
	}
	keys := make(map[string]bool)
	for _, label := range metadata.Labels {
		key := label.GetKey()
		if key == "" || len(key) > 255 || strings.ContainsFunc(key, func(r rune) bool { return r > unicode.MaxASCII }) ||
			len(label.GetValue()) > 255 || keys[key] {
			return invalidSitePrefixTemporalApplicationError("invalid SitePrefix metadata label")
		}
		keys[key] = true
	}
	return nil
}
