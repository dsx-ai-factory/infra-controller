// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package operatingsystem

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"time"
	"unicode/utf8"

	mapset "github.com/deckarep/golang-set/v2"
	"github.com/google/uuid"
	"github.com/rs/zerolog/log"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"

	sc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
)

const (
	MsgOsImageSynced = "Operating System successfully synced to Site"
)

var (
	// ControllerOsImageStatusMap is a list of valid status for the Controller Os Image
	ControllerOsImageStatusMap = map[corev1.OsImageStatus]bool{
		corev1.OsImageStatus_ImageInProgress:    true,
		corev1.OsImageStatus_ImageUninitialized: true,
		corev1.OsImageStatus_ImageDisabled:      true,
		corev1.OsImageStatus_ImageReady:         true,
		corev1.OsImageStatus_ImageFailed:        true,
	}
)

// ManageOsImage is an activity wrapper for managing Operating System lifecycle for a Site and allows
// injecting DB access
type ManageOsImage struct {
	dbSession      *cdb.Session
	siteClientPool *sc.ClientPool
}

// Activity functions

// UpdateOsImagesInDB takes information pushed by Site Agent for a collection of image based OSs associated with the Site and updates the DB
func (mos ManageOsImage) UpdateOsImagesInDB(ctx context.Context, siteID uuid.UUID, osImageInventory *corev1.OsImageInventory) ([]uuid.UUID, error) {
	logger := log.With().Str("Activity", "UpdateOsImagesInDB").Str("Site ID", siteID.String()).Logger()

	logger.Info().Msg("starting activity")

	stDAO := cdbm.NewSiteDAO(mos.dbSession)

	site, err := stDAO.GetByID(ctx, nil, siteID, nil, false, false)
	if err != nil {
		if err == cdb.ErrDoesNotExist {
			logger.Warn().Err(err).Msg("received Os Image inventory for unknown or deleted Site")
		} else {
			logger.Error().Err(err).Msg("failed to retrieve Site from DB")
		}
		return nil, err
	}

	if osImageInventory.InventoryStatus == corev1.InventoryStatus_INVENTORY_STATUS_FAILED {
		logger.Warn().Msg("received failed inventory status from Site Agent, skipping inventory processing")
		return nil, nil
	}

	ossaDAO := cdbm.NewOperatingSystemSiteAssociationDAO(mos.dbSession)

	existingOssas, _, err := ossaDAO.GetAll(
		ctx,
		nil,
		cdbm.OperatingSystemSiteAssociationFilterInput{
			SiteIDs: []uuid.UUID{site.ID},
		},
		cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
		[]string{cdbm.OperatingSystemRelationName},
	)
	if err != nil {
		logger.Error().Err(err).Msg("failed to get OS Image Site Associations for Site from DB")
		return nil, err
	}

	// Construct a map ID of Operating System Site Association to Operating System.
	//
	// iPXE and Templated iPXE OS associations share the operating_system_site_association
	// table but are reconciled exclusively by the OperatingSystem inventory path
	// (UpdateOperatingSystemsInDB). They never appear in the OS Image inventory, so
	// including them here would repeatedly (and wrongly) flag them as "missing on Site"
	// and flip their status to Error every cycle. Restrict this reconcile to image-based
	// OS associations.
	existingOsImageMap := make(map[string]*cdbm.OperatingSystemSiteAssociation)
	for _, ossa := range existingOssas {
		if ossa.OperatingSystem != nil && cdbm.IsIPXEType(ossa.OperatingSystem.Type) {
			continue
		}
		curossa := ossa
		existingOsImageMap[ossa.OperatingSystemID.String()] = &curossa
	}

	reportedOsImageIDMap := map[uuid.UUID]bool{}

	if osImageInventory.InventoryPage != nil {
		logger.Info().Msgf("Received OS Image inventory page: %d of %d, page size: %d, total count: %d",
			osImageInventory.InventoryPage.CurrentPage, osImageInventory.InventoryPage.TotalPages,
			osImageInventory.InventoryPage.PageSize, osImageInventory.InventoryPage.TotalItems)

		for _, strId := range osImageInventory.InventoryPage.ItemIds {
			id, serr := uuid.Parse(strId)
			if serr != nil {
				logger.Error().Err(serr).Str("ID", strId).Msg("failed to parse OS Image ID from inventory page")
				continue
			}
			reportedOsImageIDMap[id] = true
		}
	}

	updatedOperatingSystemMap := map[uuid.UUID]bool{}

	// Iterate through OS Image Inventory and update DB
	for _, controllerOsImage := range osImageInventory.OsImages {
		if controllerOsImage != nil && controllerOsImage.Attributes != nil {

			osImageIDStr := controllerOsImage.Attributes.Id.GetValue()
			slogger := logger.With().Str("OS Image ID", osImageIDStr).Logger()

			ossa, ok := existingOsImageMap[osImageIDStr]
			if !ok || ossa.OperatingSystem == nil || ossa.OperatingSystem.Deleted != nil {
				ossa, err = mos.createOrUpdateOperatingSystemFromSite(ctx, site, controllerOsImage)
				if err != nil {
					slogger.Error().Err(err).Msg("failed to recover OS Image from Site inventory")
					continue
				}
				if ossa == nil {
					continue
				}
				existingOsImageMap[osImageIDStr] = ossa
				updatedOperatingSystemMap[ossa.OperatingSystemID] = true
				slogger.Info().Msg("created or undeleted OS Image and Site association from Site inventory")
			}

			reportedOsImageIDMap[ossa.OperatingSystemID] = true

			if ossa.Status == cdbm.OperatingSystemSiteAssociationStatusDeleting {
				if ossa.IsMissingOnSite {
					_, serr := ossaDAO.Update(ctx, nil, cdbm.OperatingSystemSiteAssociationUpdateInput{
						OperatingSystemSiteAssociationID: ossa.ID,
						IsMissingOnSite:                  cutil.GetPtr(false),
						ExpectedStatus:                   &ossa.Status,
						ExpectedIsMissingOnSite:          &ossa.IsMissingOnSite,
					})
					if serr != nil && !errors.Is(serr, cdb.ErrDoesNotExist) {
						slogger.Error().Err(serr).Msg("failed to clear missing flag for deleting OS Image Site Association")
					}
				}
				continue
			}

			// Update Operating System Site Association status if necessary
			ossaStatus := cdbm.OperatingSystemSiteAssociationStatusSyncing
			ossaStatusMessage := controllerOsImage.StatusMessage

			ok = ControllerOsImageStatusMap[controllerOsImage.Status]
			if !ok {
				slogger.Error().Str("OS Image Status", controllerOsImage.Status.String()).Msg("received unknown OS Image status from Site Agent")
			}

			switch controllerOsImage.Status {
			case corev1.OsImageStatus_ImageInProgress, corev1.OsImageStatus_ImageUninitialized, corev1.OsImageStatus_ImageDisabled:
				ossaStatusMessage = cutil.GetPtr("OS Image is still syncing")
			case corev1.OsImageStatus_ImageReady:
				ossaStatus = cdbm.OperatingSystemSiteAssociationStatusSynced
				ossaStatusMessage = cutil.GetPtr("OS Image is ready to use")
			case corev1.OsImageStatus_ImageFailed:
				ossaStatus = cdbm.OperatingSystemSiteAssociationStatusError
				if ossaStatusMessage == nil || *ossaStatusMessage == "" {
					ossaStatusMessage = cutil.GetPtr("OS Image failed to sync on Site")
				}
			}

			if ossaStatus != ossa.Status || ossa.IsMissingOnSite {
				updated, serr := mos.recordImageInventoryState(ctx, ossa, ossaStatus, false, ossaStatusMessage)
				if serr != nil {
					slogger.Error().Err(serr).Msg("failed to record OS Image Site Association inventory")
				}
				if updated {
					updatedOperatingSystemMap[ossa.OperatingSystemID] = true
				}
			}
		} else if controllerOsImage == nil {
			logger.Warn().Msg("unable to recover OS Image from Site: inventory record is nil")
		} else {
			logger.Warn().Msg("unable to recover OS Image from Site: inventory record has no attributes")
		}
	}

	// Populate list of ossas that were not found
	ossasToDelete := []*cdbm.OperatingSystemSiteAssociation{}

	// If inventory paging is enabled, we only need to do this once and we do it on the last page
	if util.ShouldReconcileDeletions(osImageInventory.GetInventoryPage()) {
		for _, ossa := range existingOsImageMap {
			found := false
			_, found = reportedOsImageIDMap[ossa.OperatingSystemID]
			if !found || ossa.Status == cdbm.OperatingSystemSiteAssociationStatusDeleting {
				// The OS Image was not found in the Os Image Inventory, so add it to list of OS Image to potentially delete
				ossasToDelete = append(ossasToDelete, ossa)
			}
		}
	}

	// Process all Operating Site Associations in DB
	for _, ossa := range ossasToDelete {
		slogger := logger.With().Str("OS Image Site Association ID", ossa.ID.String()).Logger()

		// A missing association can be removed when successful inventory confirms
		// absence and the parent still has a committed DELETE.
		deletingParent := osImageInventory.InventoryStatus == corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS &&
			ossa.OperatingSystem != nil && ossa.OperatingSystem.Status == cdbm.OperatingSystemStatusDeleting
		if ossa.Status == cdbm.OperatingSystemSiteAssociationStatusDeleting || deletingParent {
			// Keep the association available for the next inventory if locking or finalization fails.
			serr := cdb.WithTx(ctx, mos.dbSession, func(tx *cdb.Tx) error {
				err := tx.TryAcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(ossa.OperatingSystemID.String()), nil)
				if err != nil {
					return err
				}
				if ossa.Status != cdbm.OperatingSystemSiteAssociationStatusDeleting {
					// PATCH can update the parent without the advisory lock. Lock the
					// Deleting row through cleanup or retry on the next inventory.
					_, err := cdbm.NewOperatingSystemDAO(mos.dbSession).GetByIDForUpdate(ctx, tx, ossa.OperatingSystemID, cdbm.OperatingSystemStatusDeleting)
					if errors.Is(err, cdb.ErrDoesNotExist) {
						return nil
					}
					if err != nil {
						return err
					}
				}
				err = ossaDAO.Delete(ctx, tx, ossa.ID)
				if err != nil {
					return err
				}
				return mos.updateOperatingSystemStatusInDB(ctx, tx, ossa.OperatingSystemID)
			})
			if serr != nil {
				slogger.Error().Err(serr).Msg("failed to delete Operating System Site Association and update Operating System status in DB")
			}
		} else {
			// Was this created within inventory receipt interval? If so, we may be processing an older inventory
			if site.IsTimeWithinStaleInventoryThreshold(ossa.Created) {
				continue
			}

			updated, serr := mos.recordImageInventoryState(ctx, ossa, cdbm.OperatingSystemSiteAssociationStatusError, true, cutil.GetPtr("Operating System is missing on Site"))
			if serr != nil {
				slogger.Error().Err(serr).Msg("failed to record missing OS Image Site Association")
			}

			if updated {
				updatedOperatingSystemMap[ossa.OperatingSystemID] = true
			}
		}
	}

	updatedOsIDs := []uuid.UUID{}
	for osID := range updatedOperatingSystemMap {
		updatedOsIDs = append(updatedOsIDs, osID)
	}

	return updatedOsIDs, nil
}

// createOrUpdateOperatingSystemFromSite recovers a tenant-owned image Operating System
// and its Site association from Site inventory. The Site already has the image, so recovery
// persists REST state only and never dispatches a create workflow back to the Site.
func (mos ManageOsImage) createOrUpdateOperatingSystemFromSite(ctx context.Context, site *cdbm.Site, controllerOsImage *corev1.OsImage) (*cdbm.OperatingSystemSiteAssociation, error) {
	logger := log.With().
		Str("Activity", "UpdateOsImagesInDB").
		Str("Site ID", site.ID.String()).
		Logger()

	if controllerOsImage == nil {
		logger.Warn().Msg("unable to recover OS Image from Site: inventory record is nil")
		return nil, nil
	}
	if controllerOsImage.Attributes == nil {
		logger.Warn().Msg("unable to recover OS Image from Site: inventory record has no attributes")
		return nil, nil
	}
	attributes := controllerOsImage.Attributes
	controllerID := attributes.GetId().GetValue()
	tenantOrg := attributes.GetTenantOrganizationId()
	logger = logger.With().
		Str("OS Image ID", controllerID).
		Str("Tenant Org", tenantOrg).
		Logger()

	osID, err := uuid.Parse(controllerID)
	if err != nil {
		logger.Warn().Err(err).Msg("unable to recover OS Image from Site: ID is not a valid UUID")
		return nil, nil
	}

	if tenantOrg == "" {
		logger.Warn().Msg("unable to recover OS Image from Site: Tenant organization ID is empty")
		return nil, nil
	}
	if attributes.GetSourceUrl() == "" {
		logger.Warn().Msg("unable to recover OS Image from Site: source URL is empty")
		return nil, nil
	}
	if attributes.GetDigest() == "" {
		logger.Warn().Msg("unable to recover OS Image from Site: digest is empty")
		return nil, nil
	}

	return cdb.WithTxResult(ctx, mos.dbSession, func(tx *cdb.Tx) (*cdbm.OperatingSystemSiteAssociation, error) {
		tenants, _, tenantErr := cdbm.NewTenantDAO(mos.dbSession).GetAll(
			ctx,
			tx,
			cdbm.TenantFilterInput{Orgs: []string{tenantOrg}},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		if tenantErr != nil {
			return nil, fmt.Errorf("unable to recover OS Image from Site: failed to retrieve Tenant, DB error: %w", tenantErr)
		}
		if len(tenants) == 0 {
			logger.Warn().Msg("unable to recover OS Image from Site: Tenant was not found")
			return nil, nil
		}
		tenant := &tenants[0]

		if lockErr := tx.TryAcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(osID.String()), nil); lockErr != nil {
			return nil, lockErr
		}
		if lockErr := tx.TryAcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString("image-operating-system-recovery-"+tenant.ID.String()), nil); lockErr != nil {
			return nil, lockErr
		}

		osDAO := cdbm.NewOperatingSystemDAO(mos.dbSession)
		existingOperatingSystems, _, osErr := osDAO.GetAll(
			ctx,
			tx,
			cdbm.OperatingSystemFilterInput{
				OperatingSystemIds: []uuid.UUID{osID},
				IncludeDeleted:     true,
			},
			cdbp.PageInput{Limit: cutil.GetPtr(1)},
			nil,
		)
		if osErr != nil {
			return nil, fmt.Errorf("unable to recover OS Image from Site: failed to retrieve Operating System, DB error: %w", osErr)
		}

		var existingOS *cdbm.OperatingSystem
		if len(existingOperatingSystems) > 0 {
			existingOS = &existingOperatingSystems[0]
			if existingOS.Type != cdbm.OperatingSystemTypeImage ||
				existingOS.TenantID == nil ||
				*existingOS.TenantID != tenant.ID ||
				existingOS.Org != tenantOrg {
				logger.Warn().Msg("unable to recover OS Image from Site: existing Operating System ownership or type differs")
				return nil, nil
			}
			if existingOS.Deleted == nil && existingOS.Status == cdbm.OperatingSystemStatusDeleting {
				logger.Info().Msg("not recovering OS Image while Operating System deletion is in progress")
				return nil, nil
			}
			if existingOS.Deleted != nil && site.IsTimeWithinStaleInventoryThreshold(*existingOS.Deleted) {
				logger.Info().Msg("not undeleting OS Image yet because it was deleted within the inventory staleness window")
				return nil, nil
			}
		}

		ossaDAO := cdbm.NewOperatingSystemSiteAssociationDAO(mos.dbSession)
		associations, _, associationErr := ossaDAO.GetAll(
			ctx,
			tx,
			cdbm.OperatingSystemSiteAssociationFilterInput{
				OperatingSystemIDs: []uuid.UUID{osID},
				SiteIDs:            []uuid.UUID{site.ID},
				IncludeDeleted:     true,
			},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		if associationErr != nil {
			return nil, fmt.Errorf("unable to recover OS Image from Site: failed to retrieve Site association, DB error: %w", associationErr)
		}

		var activeAssociation *cdbm.OperatingSystemSiteAssociation
		var deletedAssociation *cdbm.OperatingSystemSiteAssociation
		for i := range associations {
			association := &associations[i]
			if association.Deleted == nil {
				activeAssociation = association
				continue
			}
			if deletedAssociation == nil || association.Deleted.After(*deletedAssociation.Deleted) {
				deletedAssociation = association
			}
		}
		if existingOS != nil && existingOS.Deleted == nil && activeAssociation != nil {
			return activeAssociation, nil
		}
		if deletedAssociation != nil && site.IsTimeWithinStaleInventoryThreshold(*deletedAssociation.Deleted) {
			logger.Info().Msg("not undeleting OS Image Site association yet because it was deleted within the inventory staleness window")
			return nil, nil
		}

		recoveredName := ""
		if existingOS != nil && existingOS.Deleted == nil {
			recoveredName = existingOS.Name
		} else {
			recoveredName = attributes.GetName()
			nameLength := utf8.RuneCountInString(recoveredName)
			if nameLength < 2 || nameLength > 256 || strings.TrimSpace(recoveredName) != recoveredName {
				recoveredName = "recovered-" + osID.String()[:8]
			}
			baseName := recoveredName
			for attempt := 1; ; attempt++ {
				matches, _, nameErr := osDAO.GetAll(
					ctx,
					tx,
					cdbm.OperatingSystemFilterInput{
						TenantIDs: []uuid.UUID{tenant.ID},
						Names:     []string{recoveredName},
					},
					cdbp.PageInput{Limit: cutil.GetPtr(1)},
					nil,
				)
				if nameErr != nil {
					return nil, fmt.Errorf("unable to recover OS Image from Site: failed to validate name uniqueness, DB error: %w", nameErr)
				}
				if len(matches) == 0 {
					break
				}

				suffix := "-recovered-" + osID.String()[:8]
				if attempt > 1 {
					suffix = fmt.Sprintf("%s-%d", suffix, attempt)
				}
				maxBaseRunes := 256 - len([]rune(suffix))
				baseRunes := []rune(baseName)
				if len(baseRunes) > maxBaseRunes {
					baseRunes = baseRunes[:maxBaseRunes]
				}
				recoveredName = string(baseRunes) + suffix
			}
		}

		statusMessage := cutil.GetPtr("Operating System was found on Site, syncing")
		operatingSystemRecovered := false
		if existingOS == nil {
			imageURL := attributes.GetSourceUrl()
			imageSHA := attributes.GetDigest()
			created, createErr := osDAO.Create(ctx, tx, cdbm.OperatingSystemCreateInput{
				ID:                 osID,
				Name:               recoveredName,
				Description:        attributes.Description,
				Org:                tenantOrg,
				TenantID:           &tenant.ID,
				OsType:             cdbm.OperatingSystemTypeImage,
				ImageURL:           &imageURL,
				ImageSHA:           &imageSHA,
				ImageAuthType:      attributes.AuthType,
				ImageAuthToken:     attributes.AuthToken,
				ImageDisk:          attributes.BootDisk,
				RootFsId:           attributes.RootfsId,
				RootFsLabel:        attributes.RootfsLabel,
				EnableBlockStorage: attributes.GetCreateVolume(),
				Status:             cdbm.OperatingSystemStatusSyncing,
				CreatedBy:          tenant.CreatedBy,
			})
			if createErr != nil {
				return nil, fmt.Errorf("unable to recover OS Image from Site: failed to create Operating System, DB error: %w", createErr)
			}
			existingOS = created
			operatingSystemRecovered = true
			if _, statusErr := cdbm.NewStatusDetailDAO(mos.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{
				EntityID: osID.String(),
				Status:   cdbm.OperatingSystemStatusSyncing,
				Message:  statusMessage,
			}); statusErr != nil {
				return nil, fmt.Errorf("unable to recover OS Image from Site: failed to create Operating System status detail, DB error: %w", statusErr)
			}
		} else if existingOS.Deleted != nil {
			clearInput := cdbm.OperatingSystemClearInput{
				OperatingSystemId: existingOS.ID,
				Description:       attributes.Description == nil,
				ImageAuthType:     attributes.AuthType == nil,
				ImageAuthToken:    attributes.AuthToken == nil,
				ImageDisk:         attributes.BootDisk == nil,
				RootFsId:          attributes.RootfsId == nil,
				RootFsLabel:       attributes.RootfsLabel == nil,
				DeactivationNote:  true,
				Deleted:           true,
			}
			if _, clearErr := osDAO.Clear(ctx, tx, clearInput); clearErr != nil {
				return nil, fmt.Errorf("unable to recover OS Image from Site: failed to undelete Operating System, DB error: %w", clearErr)
			}
			imageURL := attributes.GetSourceUrl()
			imageSHA := attributes.GetDigest()
			osType := cdbm.OperatingSystemTypeImage
			status := cdbm.OperatingSystemStatusSyncing
			isActive := true
			enableBlockStorage := attributes.GetCreateVolume()
			updated, updateErr := osDAO.Update(ctx, tx, cdbm.OperatingSystemUpdateInput{
				OperatingSystemId:  existingOS.ID,
				Name:               &recoveredName,
				Description:        attributes.Description,
				Org:                &tenantOrg,
				TenantID:           &tenant.ID,
				OsType:             &osType,
				ImageURL:           &imageURL,
				ImageSHA:           &imageSHA,
				ImageAuthType:      attributes.AuthType,
				ImageAuthToken:     attributes.AuthToken,
				ImageDisk:          attributes.BootDisk,
				RootFsId:           attributes.RootfsId,
				RootFsLabel:        attributes.RootfsLabel,
				EnableBlockStorage: &enableBlockStorage,
				IsActive:           &isActive,
				Status:             &status,
			})
			if updateErr != nil {
				return nil, fmt.Errorf("unable to recover OS Image from Site: failed to refresh Operating System, DB error: %w", updateErr)
			}
			existingOS = updated
			operatingSystemRecovered = true
			if _, statusErr := cdbm.NewStatusDetailDAO(mos.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{
				EntityID: osID.String(),
				Status:   cdbm.OperatingSystemStatusSyncing,
				Message:  statusMessage,
			}); statusErr != nil {
				return nil, fmt.Errorf("unable to recover OS Image from Site: failed to create Operating System status detail, DB error: %w", statusErr)
			}
		}

		var association *cdbm.OperatingSystemSiteAssociation
		if activeAssociation != nil {
			association = activeAssociation
			if operatingSystemRecovered {
				syncing := cdbm.OperatingSystemSiteAssociationStatusSyncing
				notMissing := false
				updated, updateErr := ossaDAO.Update(ctx, tx, cdbm.OperatingSystemSiteAssociationUpdateInput{
					OperatingSystemSiteAssociationID: association.ID,
					Status:                           &syncing,
					IsMissingOnSite:                  &notMissing,
				})
				if updateErr != nil {
					return nil, fmt.Errorf("unable to recover OS Image from Site: failed to refresh Site association, DB error: %w", updateErr)
				}
				association = updated
			}
		} else if deletedAssociation != nil {
			restored, clearErr := ossaDAO.Clear(ctx, tx, cdbm.OperatingSystemSiteAssociationClearInput{
				OperatingSystemSiteAssociationID: deletedAssociation.ID,
				Deleted:                          true,
			})
			if clearErr != nil {
				return nil, fmt.Errorf("unable to recover OS Image from Site: failed to undelete Site association, DB error: %w", clearErr)
			}
			association = restored
			syncing := cdbm.OperatingSystemSiteAssociationStatusSyncing
			notMissing := false
			updated, updateErr := ossaDAO.Update(ctx, tx, cdbm.OperatingSystemSiteAssociationUpdateInput{
				OperatingSystemSiteAssociationID: association.ID,
				Status:                           &syncing,
				IsMissingOnSite:                  &notMissing,
			})
			if updateErr != nil {
				return nil, fmt.Errorf("unable to recover OS Image from Site: failed to refresh Site association, DB error: %w", updateErr)
			}
			association = updated
		} else {
			created, createErr := ossaDAO.Create(ctx, tx, cdbm.OperatingSystemSiteAssociationCreateInput{
				OperatingSystemID: existingOS.ID,
				SiteID:            site.ID,
				Status:            cdbm.OperatingSystemSiteAssociationStatusSyncing,
				CreatedBy:         tenant.CreatedBy,
			})
			if createErr != nil {
				return nil, fmt.Errorf("unable to recover OS Image from Site: failed to create Site association, DB error: %w", createErr)
			}
			association = created
		}

		versioned, versionErr := ossaDAO.GenerateAndUpdateVersion(ctx, tx, association.ID)
		if versionErr != nil {
			return nil, fmt.Errorf("unable to recover OS Image from Site: failed to generate Site association version, DB error: %w", versionErr)
		}
		if _, statusErr := cdbm.NewStatusDetailDAO(mos.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{
			EntityID: association.ID.String(),
			Status:   cdbm.OperatingSystemSiteAssociationStatusSyncing,
			Message:  statusMessage,
		}); statusErr != nil {
			return nil, fmt.Errorf("unable to recover OS Image from Site: failed to create Site association status detail, DB error: %w", statusErr)
		}

		return versioned, nil
	})
}

// recordImageInventoryState commits the observation and its status history
// together, returning true only after commit. A changed status or missing flag,
// or a deleted association, returns false without writing. Clearing only the
// missing flag leaves status history unchanged.
func (mos ManageOsImage) recordImageInventoryState(ctx context.Context, ossa *cdbm.OperatingSystemSiteAssociation, status string, missing bool, message *string) (bool, error) {
	return cdb.WithTxResult(ctx, mos.dbSession, func(tx *cdb.Tx) (bool, error) {
		_, err := cdbm.NewOperatingSystemSiteAssociationDAO(mos.dbSession).Update(ctx, tx, cdbm.OperatingSystemSiteAssociationUpdateInput{
			OperatingSystemSiteAssociationID: ossa.ID,
			Status:                           &status,
			IsMissingOnSite:                  &missing,
			ExpectedStatus:                   &ossa.Status,
			ExpectedIsMissingOnSite:          &ossa.IsMissingOnSite,
		})
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return false, nil
		}
		if err != nil {
			return false, err
		}
		if !missing && status == ossa.Status {
			return true, nil
		}
		_, err = cdbm.NewStatusDetailDAO(mos.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{
			EntityID: ossa.ID.String(), Status: status, Message: message,
		})
		return true, err
	})
}

// UpdateOperatingSystemStatusInDB is helper function to write Operating System updates to DB
func (mos ManageOsImage) UpdateOperatingSystemStatusInDB(ctx context.Context, osID uuid.UUID) error {
	logger := log.With().Str("Activity", "UpdateOperatingSystemStatusInDB").Str("Operating System ID", osID.String()).Logger()

	logger.Info().Msg("starting activity")

	err := cdb.WithTx(ctx, mos.dbSession, func(tx *cdb.Tx) error {
		// Share the API delete lock before reading status. Otherwise a readiness
		// update can wait behind deletion, then overwrite Deleting with stale Ready.
		err := tx.TryAcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(osID.String()), nil)
		if err != nil {
			return err
		}

		return mos.updateOperatingSystemStatusInDB(ctx, tx, osID)
	})
	if err != nil {
		return err
	}

	logger.Info().Msg("successfully completed activity")

	return nil
}

// updateOperatingSystemStatusInDB requires the caller to hold the OS advisory lock in tx.
func (mos ManageOsImage) updateOperatingSystemStatusInDB(ctx context.Context, tx *cdb.Tx, osID uuid.UUID) error {
	logger := log.With().Str("Activity", "UpdateOperatingSystemStatusInDB").Str("Operating System ID", osID.String()).Logger()

	osDAO := cdbm.NewOperatingSystemDAO(mos.dbSession)

	os, err := osDAO.GetByID(ctx, tx, osID, nil)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			logger.Warn().Err(err).Msg("received request for unknown or deleted Operating System")
			return nil
		}
		logger.Error().Err(err).Msg("failed to retrieve Operating System from DB")
		return err
	}

	logger.Info().Msg("retrieved Operating System from DB")

	var osStatus *string
	var osMessage *string

	ossaDAO := cdbm.NewOperatingSystemSiteAssociationDAO(mos.dbSession)
	ossas, ossaTotal, err := ossaDAO.GetAll(
		ctx,
		tx,
		cdbm.OperatingSystemSiteAssociationFilterInput{
			OperatingSystemIDs: []uuid.UUID{osID},
		},
		cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
		nil,
	)
	if err != nil {
		logger.Error().Err(err).Msg("failed to get Operating System Site Associations from DB for Operating System")
		return err
	}

	// Operating System is in deleting state
	if os.Status == cdbm.OperatingSystemStatusDeleting {
		if ossaTotal == 0 {
			return osDAO.Delete(ctx, tx, osID)
		}

		// One or more associations left to delete from Sites
		return nil
	}

	statusCountMap := map[string]int{}
	for _, dbossa := range ossas {
		statusCountMap[dbossa.Status]++
	}

	switch {
	case statusCountMap[cdbm.OperatingSystemSiteAssociationStatusError] > 0:
		osStatus = cutil.GetPtr(cdbm.OperatingSystemStatusError)
		osMessage = cutil.GetPtr("Failed to sync Operating System to one or more Sites")
	case statusCountMap[cdbm.OperatingSystemSiteAssociationStatusSyncing] > 0:
		osStatus = cutil.GetPtr(cdbm.OperatingSystemStatusSyncing)
		osMessage = cutil.GetPtr("Operating System syncing to one or more Sites")
	default:
		osStatus = cutil.GetPtr(cdbm.OperatingSystemStatusReady)
		osMessage = cutil.GetPtr("Operating System successfully synced to all Sites")
	}
	if os.Status == *osStatus {
		return nil
	}

	// Update status
	_, err = osDAO.Update(
		ctx,
		tx,
		cdbm.OperatingSystemUpdateInput{
			OperatingSystemId: osID,
			Status:            osStatus,
		},
	)
	if err != nil {
		return err
	}

	statusDetailDAO := cdbm.NewStatusDetailDAO(mos.dbSession)
	_, err = statusDetailDAO.Create(ctx, tx, cdbm.StatusDetailCreateInput{EntityID: osID.String(), Status: *osStatus, Message: osMessage})
	if err != nil {
		return err
	}

	return nil
}

// UpdateOperatingSystemsInDB reconciles the operating_system table for a Site based on Operating Systems reported from Site
func (mos ManageOsImage) UpdateOperatingSystemsInDB(ctx context.Context, siteID uuid.UUID, operatingSystemInventory *corev1.OperatingSystemInventory) error {
	logger := log.With().Str("Activity", "UpdateOperatingSystemsInDB").Str("Site ID", siteID.String()).Logger()
	logger.Info().Msg("Starting activity")

	if operatingSystemInventory == nil {
		return errors.New("UpdateOperatingSystemsInDB called with nil inventory")
	}

	if operatingSystemInventory.InventoryStatus == corev1.InventoryStatus_INVENTORY_STATUS_FAILED {
		logger.Warn().Msg("Received failed inventory status from Site Agent, skipping")
		return nil
	}

	stDAO := cdbm.NewSiteDAO(mos.dbSession)
	site, err := stDAO.GetByID(ctx, nil, siteID, nil, false, false)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			logger.Warn().Err(err).Msg("Received inventory for unknown or deleted Site")
		} else {
			logger.Error().Err(err).Msg("Failed to retrieve Site from DB")
		}
		return err
	}

	// Resolve the reporting Site's provider. It is used as the owner for OSes
	// reported without tenant_organization_id; OSes that carry a tenant org are
	// attributed to the matching REST tenant below.
	logger.Debug().Str("InfrastructureProviderID", site.InfrastructureProviderID.String()).Msg("Resolved Infrastructure Provider from Site")

	osDAO := cdbm.NewOperatingSystemDAO(mos.dbSession)
	ossaDAO := cdbm.NewOperatingSystemSiteAssociationDAO(mos.dbSession)
	itsaDAO := cdbm.NewIpxeTemplateSiteAssociationDAO(mos.dbSession)

	// Collect the UUIDs of all reported OS records (active only — the new Find APIs do not
	// return deleted records). Site and REST share the same UUID as PK.
	reportedOSIDs := mapset.NewSet[uuid.UUID]()
	for _, reportedOS := range operatingSystemInventory.GetOperatingSystems() {
		if reportedOS == nil {
			logger.Error().Msg("Received nil OS record in inventory, skipping")
			continue
		}

		controllerOSID := reportedOS.GetId().GetValue()
		if controllerOSID == "" {
			logger.Error().Msg("Received OS record with empty ID, skipping")
			continue
		}

		reportedOSID, parseErr := uuid.Parse(controllerOSID)
		if parseErr != nil {
			logger.Error().Err(parseErr).Str("ControllerOperatingSystemID", controllerOSID).Msg("Received OS record with invalid UUID, skipping")
			continue
		}
		reportedOSIDs.Add(reportedOSID)
	}

	// The complete set this run reports as present on the Site, which is what deletion below
	// reads. A paged run carries it in InventoryPage.ItemIds while each page holds only a
	// subset of the records, and an unpaged run reports it as the records themselves, so the
	// union is complete either way. reportedOSIDs stays the page's own records because the
	// lookups below are scoped to them.
	siteReportedOSIDs := reportedOSIDs.Clone()
	for _, strID := range operatingSystemInventory.GetInventoryPage().GetItemIds() {
		id, perr := uuid.Parse(strID)
		if perr != nil {
			logger.Error().Err(perr).Str("ID", strID).Msg("Failed to parse OS ID from inventory page, skipping")
			continue
		}
		siteReportedOSIDs.Add(id)
	}

	// Fetch DB records matching the reported IDs (including soft-deleted so we can detect
	// the case where REST already deleted an OS that Site still reports active).
	existingOSes, _, err := osDAO.GetAll(ctx, nil, cdbm.OperatingSystemFilterInput{
		OperatingSystemIds: reportedOSIDs.ToSlice(),
		IncludeDeleted:     true,
	}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)

	if err != nil {
		logger.Error().Err(err).Msg("Failed to get Operating Systems from DB")
		return err
	}

	existingOSByID := map[uuid.UUID]*cdbm.OperatingSystem{}
	for i := range existingOSes {
		existingOSByID[existingOSes[i].ID] = &existingOSes[i]
	}

	// Track multi-site (REST source-of-truth) OS IDs that need aggregate status
	// recomputation from their per-site controller states.
	multiSiteOSIDs := map[uuid.UUID]struct{}{}

	// Cache org -> tenant id resolutions for this inventory cycle so several OSes
	// owned by the same tenant do not each trigger a tenant lookup.
	tenantDAO := cdbm.NewTenantDAO(mos.dbSession)
	tenantOrgToID := map[string]*uuid.UUID{}

	// Create or update OSes based on the Site inventory.
	for _, reportedOS := range operatingSystemInventory.GetOperatingSystems() {
		if reportedOS == nil || reportedOS.GetId().GetValue() == "" {
			continue
		}

		reportedOSID, parseErr := uuid.Parse(reportedOS.GetId().GetValue())
		if parseErr != nil {
			continue
		}

		slogger := logger.With().Str("ControllerOperatingSystemID", reportedOSID.String()).Logger()

		// A missing or malformed Updated yields the zero time, so the
		// coreUpdated.After(existingOS.Updated) check below stays false and no
		// timestamp-driven definition update is performed for this OS this cycle
		// (other reconciliation reasons still apply). Log it so bad input from the
		// Site is visible rather than silently suppressing updates.
		coreUpdated, tsErr := time.Parse(time.RFC3339, reportedOS.Updated)
		if tsErr != nil {
			slogger.Warn().Err(tsErr).Str("Updated", reportedOS.Updated).Msg("Operating System has missing/invalid Updated timestamp from Site; skipping timestamp-based definition update")
		}

		ipxeTemplateParams := []cdbm.OperatingSystemIpxeParameter{}
		for _, param := range reportedOS.IpxeTemplateParameters {
			ipxeTemplateParam := cdbm.OperatingSystemIpxeParameter{}
			ipxeTemplateParam.FromProto(param)
			ipxeTemplateParams = append(ipxeTemplateParams, ipxeTemplateParam)
		}

		ipxeTemplateArtifacts := []cdbm.OperatingSystemIpxeArtifact{}
		for _, artifact := range reportedOS.IpxeTemplateArtifacts {
			ipxeTemplateArtifact := cdbm.OperatingSystemIpxeArtifact{}
			ipxeTemplateArtifact.FromProto(artifact)
			ipxeTemplateArtifacts = append(ipxeTemplateArtifacts, ipxeTemplateArtifact)
		}

		osType := cdbm.OperatingSystemTypeFromProtoMap[reportedOS.Type]
		if osType == "" {
			slogger.Error().Str("Type", reportedOS.Type.String()).Msg("Received unknown OS type from Site, skipping")
			continue
		}

		// Ownership is derived from nico-core's optional tenant_organization_id:
		// when present the OS is tenant-owned (org + resolved tenant id); when absent
		// it is provider-owned (the reporting Site's org + infrastructure provider).
		// These values feed both the create path and the single-site update/backfill.
		//
		// Strict attribution: if tenant_organization_id is set but does not resolve to
		// a known REST tenant, ownership cannot be attributed, so the OS is neither
		// imported nor updated this cycle (rather than being stored orphaned and thus
		// invisible to every caller). It is retried on the next inventory cycle once
		// the tenant exists.
		ownerOrg := site.Org
		ownerProviderID := &site.InfrastructureProviderID
		var ownerTenantID *uuid.UUID
		if tenantOrg := reportedOS.GetTenantOrganizationId(); tenantOrg != "" {
			ownerOrg = tenantOrg
			ownerProviderID = nil
			tenantID, cached := tenantOrgToID[tenantOrg]
			if !cached {
				tenants, _, terr := tenantDAO.GetAll(ctx, nil, cdbm.TenantFilterInput{
					Orgs: []string{tenantOrg},
				}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
				switch {
				case terr != nil:
					// Transient lookup failure: do not cache, so later Operating
					// Systems for this org retry resolution this cycle.
					slogger.Error().Err(terr).Str("TenantOrg", tenantOrg).Msg("Failed to resolve tenant for Operating System; skipping this cycle")
				case len(tenants) == 0:
					slogger.Error().Str("TenantOrg", tenantOrg).Msg("No REST tenant matches Operating System's tenant_organization_id; skipping OS (cannot attribute ownership)")
					tenantOrgToID[tenantOrg] = tenantID
				default:
					if len(tenants) > 1 {
						slogger.Warn().Str("TenantOrg", tenantOrg).Msg("Multiple tenants found for Operating System org; using first")
					}
					tenantID = cutil.GetPtr(tenants[0].ID)
					tenantOrgToID[tenantOrg] = tenantID
				}
			}
			if tenantID == nil {
				// tenant_organization_id is set but unknown to REST: skip rather than
				// create/update an unattributable (orphaned) Operating System.
				continue
			}
			ownerTenantID = tenantID
		}

		existingOS, found := existingOSByID[reportedOSID]
		if !found {
			// Templated iPXE OS: require a non-empty template reference that is
			// available at this site before creating the OS record. Skip silently
			// if it is missing, invalid, or not associated with the Site.
			if osType == cdbm.OperatingSystemTypeTemplatedIPXE {
				if reportedOS.IpxeTemplateId.GetValue() == "" {
					slogger.Warn().Msg("Templated iPXE Operating System has no iPXE template reference, skipping")
					continue
				}
				ipxeTemplateID, serr := uuid.Parse(reportedOS.IpxeTemplateId.GetValue())
				if serr != nil {
					slogger.Error().Err(serr).Str("IpxeTemplateID", reportedOS.IpxeTemplateId.GetValue()).Msg("Invalid iPXE template UUID in Operating System, skipping")
					continue
				}

				_, serr = itsaDAO.GetByIpxeTemplateIDAndSiteID(ctx, nil, ipxeTemplateID, siteID, nil)
				if serr != nil {
					if errors.Is(serr, cdb.ErrDoesNotExist) {
						slogger.Warn().Str("IpxeTemplateID", ipxeTemplateID.String()).Msg("iPXE Template Association does not exist for Site, skipping")
						continue
					}
					slogger.Error().Err(serr).Msg("Failed to retrieve IpxeTemplateSiteAssociation, DB error")
					continue
				}
			}

			// New OS discovered from Site. Ownership follows nico-core's optional
			// tenant_organization_id (resolved above): tenant-owned when present,
			// otherwise provider-owned (the reporting Site's provider). A newly
			// discovered OS starts with exactly one associated Site, so it is
			// bidirectionally synced (core-driven) until more sites are added.

			// Create site association linking the OS to the reporting site.
			ossaStatus := cdbm.OperatingSystemSiteAssociationStatusFromProtoMap[reportedOS.Status]
			if ossaStatus == "" {
				slogger.Warn().Str("Status", reportedOS.Status.String()).Msg("Received unknown status from Site, using `Syncing` as default")
				ossaStatus = cdbm.OperatingSystemSiteAssociationStatusSyncing
			}

			// Build the create input: definition fields come from the reported proto
			// (FromProto); ID and ownership come from the Site sync context.
			osInput := cdbm.OperatingSystemCreateInput{}
			osInput.FromProto(reportedOS)
			osInput.ID = reportedOSID
			osInput.Org = ownerOrg
			osInput.InfrastructureProviderID = ownerProviderID
			osInput.TenantID = ownerTenantID

			// The OS definition, the (optional) inactive correction, and the per-site
			// association are dependent writes: commit them together so a later
			// failure cannot leave a partially-created OS.
			txErr := cdb.WithTx(ctx, mos.dbSession, func(tx *cdb.Tx) error {
				if _, serr := osDAO.Create(ctx, tx, osInput); serr != nil {
					slogger.Error().Err(serr).Msg("Failed to create Operating System, DB error")
					return serr
				}

				if !reportedOS.IsActive {
					// TODO: Allow creation of inactive OSes
					if _, serr := osDAO.Update(ctx, tx, cdbm.OperatingSystemUpdateInput{
						OperatingSystemId: reportedOSID,
						IsActive:          cutil.GetPtr(false),
					}); serr != nil {
						slogger.Error().Err(serr).Msg("Failed to set Operating System to inactive on creation")
						return serr
					}
				}

				if _, serr := ossaDAO.Create(ctx, tx, cdbm.OperatingSystemSiteAssociationCreateInput{
					OperatingSystemID: reportedOSID,
					SiteID:            siteID,
					Status:            ossaStatus,
				}); serr != nil {
					slogger.Error().Err(serr).Msg("Failed to create site association for new OS")
					return serr
				}

				return nil
			})
			if txErr != nil {
				// The inner DAO failures log their own specifics; this also
				// surfaces begin/commit failures, which WithTx returns but no
				// inner handler logs, so they aren't swallowed silently here.
				slogger.Error().Err(txErr).Msg("Failed to create Operating System in transaction, skipping")
				continue
			}

			// Newly-created OS: definition and per-site association have just been
			// written with the reported state. Skip the existing-OS update path
			// below (it dereferences existingOS which is nil here); a brand new OS
			// has a single associated Site, so it is not a multi-site (REST-owned)
			// record and needs no aggregate-status recomputation this cycle.
			continue
		}

		// REST layer has already soft-deleted this OS (user-initiated)
		// Do not restore it even if Site still reports it as active (the delete push to Site may be in-flight)
		if existingOS.Deleted != nil {
			continue
		}

		// Update or create the per-site association for every OS type. The
		// definition update below is gated on the association count (computed after
		// this association is ensured): a single associated Site is bidirectional
		// (core-driven), while multiple associated Sites make REST the source of
		// truth so we only record the Site's controller state.
		controllerState := cdbm.OperatingSystemStatusFromProtoMap[reportedOS.Status]
		if controllerState == "" {
			slogger.Warn().Str("Status", reportedOS.Status.String()).Msg("Received unknown status from Site, using `Syncing` as default")
			controllerState = cdbm.OperatingSystemStatusSyncing
		}

		ossaStatus := cdbm.OperatingSystemSiteAssociationStatusFromProtoMap[reportedOS.Status]
		if ossaStatus == "" {
			slogger.Warn().Str("Status", reportedOS.Status.String()).Msg("Received unknown status from Site, using `Syncing` as default")
			ossaStatus = cdbm.OperatingSystemSiteAssociationStatusSyncing
		}

		ossa, serr := ossaDAO.GetByOperatingSystemIDAndSiteID(ctx, nil, reportedOSID, siteID, nil)
		if serr != nil {
			if !errors.Is(serr, cdb.ErrDoesNotExist) {
				slogger.Error().Err(serr).Msg("Failed to retrieve Operating System Site Association, DB error")
				continue
			}

			// Operating System Site Association is missing, create it
			_, serr := ossaDAO.Create(ctx, nil, cdbm.OperatingSystemSiteAssociationCreateInput{
				OperatingSystemID: reportedOSID,
				SiteID:            siteID,
				Status:            ossaStatus,
				ControllerState:   &controllerState,
			})
			if serr != nil {
				slogger.Error().Err(serr).Msg("Failed to create Operating System Site Association")
				continue
			}
		} else {
			// Update existing Operating System Site Association
			_, uerr := ossaDAO.Update(ctx, nil, cdbm.OperatingSystemSiteAssociationUpdateInput{
				OperatingSystemSiteAssociationID: ossa.ID,
				Status:                           &ossaStatus,
				ControllerState:                  &controllerState,
			})
			if uerr != nil {
				slogger.Error().Err(uerr).Msg("Failed to update Operating System Site Association")
				continue
			}
		}

		// Decide the source of truth from the association count (now that this
		// Site's association is ensured): exactly one associated Site means the OS
		// is bidirectionally synced and nico-core drives the definition; two or more
		// make REST the source of truth, so we only recompute aggregate status.
		osAssocs, _, cerr := ossaDAO.GetAll(ctx, nil, cdbm.OperatingSystemSiteAssociationFilterInput{
			OperatingSystemIDs: []uuid.UUID{reportedOSID},
		}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
		if cerr != nil {
			slogger.Error().Err(cerr).Msg("Failed to count Operating System Site Associations, skipping definition update")
			continue
		}
		isSingleSite := len(osAssocs) == 1
		if !isSingleSite {
			multiSiteOSIDs[reportedOSID] = struct{}{}
		}

		// Single-site OS: nico-core is the source of truth for the definition.
		// Backfill only fills missing ownership values (it never reassigns an
		// existing owner) so a provider-owned record cannot silently be re-homed.
		needsOwnershipBackfill := isSingleSite &&
			((existingOS.Org == "" && ownerOrg != "") ||
				(ownerProviderID != nil && existingOS.InfrastructureProviderID == nil) ||
				(ownerTenantID != nil && existingOS.TenantID == nil))
		needsIsActiveCorrection := isSingleSite && existingOS.IsActive != reportedOS.IsActive

		if isSingleSite && (coreUpdated.After(existingOS.Updated) || needsOwnershipBackfill || needsIsActiveCorrection) {
			controllerState := cdbm.OperatingSystemStatusFromProtoMap[reportedOS.Status]
			if controllerState == "" {
				slogger.Warn().Str("Status", reportedOS.Status.String()).Msg("Received unknown status from Site, using `Syncing` as default")
				controllerState = cdbm.OperatingSystemStatusSyncing
			}

			// Templated iPXE OS: require a non-empty template reference that is
			// available at this site before overwriting the OS record. Skip the
			// update if it is missing, invalid, or not associated with the Site.
			// Other OS types carry no template reference.
			var ipxeTemplateID *string
			if osType == cdbm.OperatingSystemTypeTemplatedIPXE {
				if reportedOS.IpxeTemplateId.GetValue() == "" {
					slogger.Warn().Msg("Templated iPXE Operating System has no iPXE template reference, skipping update")
					continue
				}
				parsedTemplateID, serr := uuid.Parse(reportedOS.IpxeTemplateId.GetValue())
				if serr != nil {
					slogger.Error().Err(serr).Str("IpxeTemplateID", reportedOS.IpxeTemplateId.GetValue()).Msg("Invalid iPXE template UUID in Operating System, skipping update")
					continue
				}
				if _, serr = itsaDAO.GetByIpxeTemplateIDAndSiteID(ctx, nil, parsedTemplateID, siteID, nil); serr != nil {
					if errors.Is(serr, cdb.ErrDoesNotExist) {
						slogger.Warn().Str("IpxeTemplateID", parsedTemplateID.String()).Msg("iPXE Template Association does not exist for Site, skipping update")
						continue
					}
					slogger.Error().Err(serr).Msg("Failed to retrieve IpxeTemplateSiteAssociation, DB error")
					continue
				}
				ipxeTemplateID = cutil.GetPtr(reportedOS.IpxeTemplateId.GetValue())
			}

			updateInput := cdbm.OperatingSystemUpdateInput{
				OperatingSystemId:        existingOS.ID,
				Name:                     &reportedOS.Name,
				Org:                      &ownerOrg,
				TenantID:                 ownerTenantID,
				InfrastructureProviderID: ownerProviderID,
				OsType:                   &osType,
				Description:              reportedOS.Description,
				UserData:                 reportedOS.UserData,
				IpxeScript:               reportedOS.IpxeScript,
				AllowOverride:            &reportedOS.AllowOverride,
				PhoneHomeEnabled:         &reportedOS.PhoneHomeEnabled,
				IsActive:                 &reportedOS.IsActive,
				IpxeTemplateId:           ipxeTemplateID,
				IpxeTemplateParameters:   &ipxeTemplateParams,
				IpxeTemplateArtifacts:    &ipxeTemplateArtifacts,
				IpxeOSHash:               reportedOS.IpxeTemplateDefinitionHash,
				Status:                   &controllerState,
			}
			// Ownership is mutually exclusive: exactly one of TenantID /
			// InfrastructureProviderID is populated. Update only writes the active
			// owner column (the inactive one is nil and thus left unchanged), so
			// when ownership flips we must explicitly clear the now-inactive column
			// to avoid leaving both populated. Update + Clear run in one transaction.
			var ownerClearInput *cdbm.OperatingSystemClearInput
			switch {
			case ownerTenantID != nil && existingOS.InfrastructureProviderID != nil:
				ownerClearInput = &cdbm.OperatingSystemClearInput{OperatingSystemId: existingOS.ID, InfrastructureProviderID: true}
			case ownerProviderID != nil && existingOS.TenantID != nil:
				ownerClearInput = &cdbm.OperatingSystemClearInput{OperatingSystemId: existingOS.ID, TenantID: true}
			}

			uerr := cdb.WithTx(ctx, mos.dbSession, func(tx *cdb.Tx) error {
				if _, serr := osDAO.Update(ctx, tx, updateInput); serr != nil {
					return serr
				}
				if ownerClearInput != nil {
					if _, serr := osDAO.Clear(ctx, tx, *ownerClearInput); serr != nil {
						return serr
					}
				}
				return nil
			})
			if uerr != nil {
				slogger.Error().Err(uerr).Msg("Failed to update Operating System, DB error")
				continue
			}
		}
	}

	// Deletion propagation: Site's Find APIs return only active records, so any iPXE OS
	// in our DB that is NOT in this inventory was deleted in nico-core. Soft-delete it here.
	// Image-based OSes are not managed by this inventory, so we restrict to iPXE types only.
	// Only single-site OSes (exactly one associated Site) are bidirectionally synced and
	// therefore subject to deletion-by-absence; multi-site OSes are REST-owned and must
	// not be deleted from Site inventory, and raw iPXE OSes have no associations at all.
	if util.ShouldReconcileDeletions(operatingSystemInventory.GetInventoryPage()) {
		// Scope deletion to the reporting Site: only OSes associated with this Site
		// are candidates, so an OS that lives at a different Site is not soft-deleted
		// just because it is absent from this Site's inventory.
		siteOssas, _, derr := ossaDAO.GetAll(ctx, nil, cdbm.OperatingSystemSiteAssociationFilterInput{
			SiteIDs: []uuid.UUID{siteID},
		}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
		if derr != nil {
			logger.Error().Err(derr).Msg("Failed to fetch Operating System Site Associations for deletion reconciliation")
			return derr
		}
		candidateOSIDs := make([]uuid.UUID, 0, len(siteOssas))
		// Deletion below requires a single association, so this Site's association is the only
		// one and its creation time is when the OS became known to the Site.
		assocCreatedByOS := make(map[uuid.UUID]time.Time, len(siteOssas))
		for _, ossa := range siteOssas {
			candidateOSIDs = append(candidateOSIDs, ossa.OperatingSystemID)
			assocCreatedByOS[ossa.OperatingSystemID] = ossa.Created
		}

		if len(candidateOSIDs) > 0 {
			// Count total associations per candidate OS across all Sites: only OSes
			// with a single associated Site are bidirectionally synced (core-driven)
			// and thus eligible for reconciliation-by-absence.
			allAssocs, _, derr := ossaDAO.GetAll(ctx, nil, cdbm.OperatingSystemSiteAssociationFilterInput{
				OperatingSystemIDs: candidateOSIDs,
			}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
			if derr != nil {
				logger.Error().Err(derr).Msg("Failed to count Operating System Site Associations for deletion reconciliation")
				return derr
			}
			assocCountByOS := map[uuid.UUID]int{}
			for _, ossa := range allAssocs {
				assocCountByOS[ossa.OperatingSystemID]++
			}

			// Restrict to iPXE-type OSes (Image OSes are not managed by this inventory).
			candidateOSes, _, derr := osDAO.GetAll(ctx, nil, cdbm.OperatingSystemFilterInput{
				OperatingSystemIds: candidateOSIDs,
				OsTypes:            []string{cdbm.OperatingSystemTypeIPXE, cdbm.OperatingSystemTypeTemplatedIPXE},
			}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
			if derr != nil {
				logger.Error().Err(derr).Msg("Failed to fetch iPXE Operating Systems from DB for deletion reconciliation")
				return derr
			}

			for _, ipxeOS := range candidateOSes {
				// Only single-site (bidirectional) OSes are subject to deletion-by-absence.
				if assocCountByOS[ipxeOS.ID] != 1 {
					continue
				}

				slogger := logger.With().Str("OperatingSystemID", ipxeOS.ID.String()).Logger()

				if !siteReportedOSIDs.Contains(ipxeOS.ID) {
					// An OS associated to this Site after the inventory was collected is absent
					// from it for that reason alone. A later inventory reads an already-deleted
					// OS as a user decision and will not restore it, so defer to the next run.
					if site.IsTimeWithinStaleInventoryThreshold(assocCreatedByOS[ipxeOS.ID]) {
						slogger.Info().Msg("Not soft-deleting iPXE OS yet because its Site association is newer than the inventory interval")

						continue
					}
					slogger.Info().Msg("Soft-deleting single-site iPXE OS absent from Site inventory")
					serr := osDAO.Delete(ctx, nil, ipxeOS.ID)
					if serr != nil {
						slogger.Error().Err(serr).Msg("Failed to soft-delete OS, DB error")
						continue
					}
				}
			}
		}
	}

	// Aggregate status for multi-site (REST source-of-truth) OSes from their per-site
	// core statuses. Rule: if all Site Associations have `Ready` status then the
	// Operating System is `Ready`. Otherwise, it is `Syncing`.
	if len(multiSiteOSIDs) > 0 {
		ossaDAO := cdbm.NewOperatingSystemSiteAssociationDAO(mos.dbSession)
		for osID := range multiSiteOSIDs {
			slogger := logger.With().Str("OperatingSystemID", osID.String()).Logger()

			ossas, _, serr := ossaDAO.GetAll(ctx, nil, cdbm.OperatingSystemSiteAssociationFilterInput{
				OperatingSystemIDs: []uuid.UUID{osID},
			}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)

			if serr != nil {
				slogger.Error().Err(serr).Msg("Failed to fetch Site Associations to determine Operating System status, DB error")
				continue
			}

			allReady := true
			for _, ossa := range ossas {
				if ossa.Status != cdbm.OperatingSystemSiteAssociationStatusSynced {
					allReady = false
					break
				}
			}

			aggregatedStatus := cdbm.OperatingSystemStatusSyncing
			if allReady && len(ossas) > 0 {
				aggregatedStatus = cdbm.OperatingSystemStatusReady
			}

			_, serr = osDAO.Update(ctx, nil, cdbm.OperatingSystemUpdateInput{
				OperatingSystemId: osID,
				Status:            &aggregatedStatus,
			})
			if serr != nil {
				slogger.Error().Err(serr).Msg("Failed to update aggregate OS status, DB error")
			}
		}
	}

	logger.Info().Msg("Completed activity")

	return nil
}

// NewManageOsImage returns a new ManageOsImage activity
func NewManageOsImage(dbSession *cdb.Session, siteClientPool *sc.ClientPool) ManageOsImage {
	return ManageOsImage{
		dbSession:      dbSession,
		siteClientPool: siteClientPool,
	}
}
