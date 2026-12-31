// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package instance

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"slices"
	"time"

	"github.com/google/uuid"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"

	"go.temporal.io/sdk/client"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"

	sc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/queue"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/internal/config"
	cwm "github.com/NVIDIA/infra-controller/rest-api/workflow/internal/metrics"

	"github.com/prometheus/client_golang/prometheus"

	cwutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
)

// ManageInstance is an activity wrapper for managing Instance lifecycle that allows
// injecting DB access
type ManageInstance struct {
	dbSession      *cdb.Session
	siteClientPool *sc.ClientPool
	tc             client.Client
	cfg            *config.Config
}

// resolvedVpcPrefixIDs preserves the REST cache contract: IPv4 is primary for
// dual-stack selections, while IPv6 is primary for IPv6-only selections.
func resolvedVpcPrefixIDs(prefixes *corev1.InstanceInterfaceResolvedVpcPrefixes) (primary, secondary *corev1.VpcPrefixId) {
	if prefixes == nil {
		return nil, nil
	}
	if prefixes.Ipv4VpcPrefixId != nil {
		return prefixes.Ipv4VpcPrefixId, prefixes.Ipv6VpcPrefixId
	}
	return prefixes.Ipv6VpcPrefixId, nil
}

// getInfiniBandInterfaceKey identifies an InfiniBand Interface by its Partition's Core ID, device,
// device instance and function type. Core does not report a virtual function ID, so it is left out.
func getInfiniBandInterfaceKey(controllerPartitionID string, device string, deviceInstance int, isPhysical bool) string {
	return fmt.Sprintf("%s-%s-%d-%t", controllerPartitionID, device, deviceInstance, isPhysical)
}

func getDevicelessInterfaceKey(networkResourceID string, isPhysical bool, virtualFunctionID *int) string {
	if isPhysical {
		return networkResourceID + "-physical"
	}
	if virtualFunctionID == nil {
		return networkResourceID + "-virtual"
	}
	return fmt.Sprintf("%s-virtual-%d", networkResourceID, *virtualFunctionID)
}

// siteInterfaceKey returns the key that matches a Site Interface config to its REST
// Interface during inventory reconciliation, or "" if the config selects no network.
func siteInterfaceKey(interfaceConfig *corev1.InstanceInterfaceConfig) string {
	var virtualFunctionID *int
	if interfaceConfig != nil && interfaceConfig.VirtualFunctionId != nil {
		virtualFunctionID = cwutil.GetPtr(int(*interfaceConfig.VirtualFunctionId))
	}
	return siteInterfaceKeyWithFunction(interfaceConfig, virtualFunctionID)
}

// siteInterfaceKeyWithFunction returns siteInterfaceKey with the given virtual function ID in
// place of the one the config reports.
func siteInterfaceKeyWithFunction(interfaceConfig *corev1.InstanceInterfaceConfig, virtualFunctionID *int) string {
	if interfaceConfig == nil {
		return ""
	}
	var vpcPrefixID, vpcID string
	switch networkDetails := interfaceConfig.NetworkDetails.(type) {
	case nil:
		return interfaceConfig.GetNetworkSegmentId().GetValue()
	case *corev1.InstanceInterfaceConfig_SegmentId:
		return networkDetails.SegmentId.GetValue()
	case *corev1.InstanceInterfaceConfig_VpcPrefixId:
		vpcPrefixID = networkDetails.VpcPrefixId.GetValue()
	case *corev1.InstanceInterfaceConfig_Vpc:
		vpcID = networkDetails.Vpc.GetVpcId().GetValue()
	default:
		return ""
	}

	isPhysical := interfaceConfig.FunctionType == corev1.InterfaceFunctionType_PHYSICAL_FUNCTION
	switch {
	case interfaceConfig.Device != nil:
		// Multi DPU interface. Core allocates a virtual function ID the config omits.
		return getDevicelessInterfaceKey(fmt.Sprintf("%s-%d", *interfaceConfig.Device, interfaceConfig.DeviceInstance), isPhysical, virtualFunctionID)
	case vpcPrefixID != "":
		// Device-less FNN interface
		return getDevicelessInterfaceKey(vpcPrefixID, isPhysical, virtualFunctionID)
	case vpcID != "":
		return "vpc-" + vpcID
	}
	return ""
}

// siteUnassignedFunctionKey returns the key a virtual function config would have without its
// virtual function ID, or "" if the config is not a virtual function with an ID on a device
// or VPC Prefix. REST stores a device-less virtual function without the ID Core allocates.
func siteUnassignedFunctionKey(interfaceConfig *corev1.InstanceInterfaceConfig) string {
	if interfaceConfig == nil || interfaceConfig.VirtualFunctionId == nil || interfaceConfig.FunctionType != corev1.InterfaceFunctionType_VIRTUAL_FUNCTION {
		return ""
	}
	key := siteInterfaceKeyWithFunction(interfaceConfig, nil)
	// A device-less VPC selection key does not include the virtual function.
	if key == siteInterfaceKey(interfaceConfig) {
		return ""
	}
	return key
}

func dpuExtensionServiceDeploymentStatusFromSite(status corev1.DpuExtensionServiceDeploymentStatus) (string, bool) {
	switch status {
	case corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_PENDING:
		return cdbm.DpuExtensionServiceDeploymentStatusPending, true
	case corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_RUNNING:
		return cdbm.DpuExtensionServiceDeploymentStatusRunning, true
	case corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_TERMINATING,
		corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_TERMINATED:
		return cdbm.DpuExtensionServiceDeploymentStatusTerminating, false
	case corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_ERROR:
		return cdbm.DpuExtensionServiceDeploymentStatusError, true
	case corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_FAILED:
		return cdbm.DpuExtensionServiceDeploymentStatusFailed, true
	default:
		return "", false
	}
}

// Activity functions

// UpdateInstancesInDB is a Temporal activity that takes a collection of Instance data pushed by Site Agent and updates the DB
func (mi ManageInstance) UpdateInstancesInDB(ctx context.Context, siteID uuid.UUID, instanceInventory *corev1.InstanceInventory) ([]cwm.InventoryObjectLifecycleEvent, error) {
	logger := log.With().Str("Activity", "UpdateInstancesInDB").Str("Site", siteID.String()).Logger()

	logger.Info().Msg("starting activity")

	// Initialize lifecycle events collector for metrics
	instanceLifecycleEvents := []cwm.InventoryObjectLifecycleEvent{}

	stDAO := cdbm.NewSiteDAO(mi.dbSession)

	site, err := stDAO.GetByID(ctx, nil, siteID, nil, false, false)
	if err != nil {
		if err == cdb.ErrDoesNotExist {
			logger.Warn().Err(err).Msg("received Machine inventory for unknown or deleted Site")
		} else {
			logger.Error().Err(err).Msg("failed to retrieve Site from DB")
		}
		return nil, err
	}

	if instanceInventory.InventoryStatus == corev1.InventoryStatus_INVENTORY_STATUS_FAILED {
		logger.Warn().Msg("received failed inventory status from Site Agent, skipping inventory processing")
		return nil, nil
	}

	instanceDAO := cdbm.NewInstanceDAO(mi.dbSession)

	// The deletion sweep only considers Instances that existed before this page is applied.
	// An Instance created later is absent from the Site's inventory without being missing.
	var siteInstanceIDs []uuid.UUID
	if util.ShouldReconcileDeletions(instanceInventory.GetInventoryPage()) {
		siteInstanceIDs, err = instanceDAO.GetAllIDs(ctx, nil, cdbm.InstanceFilterInput{SiteIDs: []uuid.UUID{site.ID}})
		if err != nil {
			logger.Error().Err(err).Msg("failed to get Instance IDs for Site from DB")
			return nil, err
		}
	}

	// Look up only the Instances this page reports. Pages run concurrently, so loading the whole
	// Site here would make each page's memory grow with the Site's Instance count.
	// A reported ID matches either the controller Instance ID or the Instance ID.
	pageInstanceIDs := []uuid.UUID{}
	for _, controllerInstance := range instanceInventory.Instances {
		id, serr := uuid.Parse(controllerInstance.GetId().GetValue())
		if serr == nil {
			pageInstanceIDs = append(pageInstanceIDs, id)
		}
	}

	existingInstances := []cdbm.Instance{}
	if len(pageInstanceIDs) > 0 {
		existingInstances, _, err = instanceDAO.GetAll(ctx, nil, cdbm.InstanceFilterInput{SiteIDs: []uuid.UUID{site.ID}, ControllerInstanceIDs: pageInstanceIDs}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
		if err != nil {
			logger.Error().Err(err).Msg("failed to get Instances for Site from DB")
			return nil, err
		}

		// REST sets the controller Instance ID to the Instance ID, so the Instance ID lookup is normally skipped
		matchedIDs := map[uuid.UUID]bool{}
		for _, instance := range existingInstances {
			matchedIDs[*instance.ControllerInstanceID] = true
		}
		unmatchedIDs := []uuid.UUID{}
		for _, id := range pageInstanceIDs {
			if !matchedIDs[id] {
				unmatchedIDs = append(unmatchedIDs, id)
			}
		}

		if len(unmatchedIDs) > 0 {
			instances, _, serr := instanceDAO.GetAll(ctx, nil, cdbm.InstanceFilterInput{SiteIDs: []uuid.UUID{site.ID}, InstanceIDs: unmatchedIDs}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
			if serr != nil {
				logger.Error().Err(serr).Msg("failed to get Instances for Site from DB")
				return nil, serr
			}
			existingInstances = append(existingInstances, instances...)
		}
	}

	// Construct a map of Controller Instance ID to Instance
	existingInstanceIDMap := make(map[string]*cdbm.Instance)
	existingInstanceCtrlIDMap := make(map[string]*cdbm.Instance)

	for _, instance := range existingInstances {
		curInstance := instance
		existingInstanceIDMap[instance.ID.String()] = &curInstance

		// Also check by Controller Instance ID
		if instance.ControllerInstanceID != nil {
			existingInstanceCtrlIDMap[instance.ControllerInstanceID.String()] = &curInstance
		}
	}

	reportedInstanceIDMap := map[uuid.UUID]bool{}

	if instanceInventory.InventoryPage != nil {
		logger.Info().Msgf("Received Instance inventory page: %d of %d, page size: %d, total count: %d",
			instanceInventory.InventoryPage.CurrentPage, instanceInventory.InventoryPage.TotalPages,
			instanceInventory.InventoryPage.PageSize, instanceInventory.InventoryPage.TotalItems)

		for _, strId := range instanceInventory.InventoryPage.ItemIds {
			id, serr := uuid.Parse(strId)
			if serr != nil {
				logger.Error().Err(serr).Str("ID", strId).Msg("failed to parse Instance ID from inventory page")
				continue
			}
			reportedInstanceIDMap[id] = true
		}
	}

	// Get temporal client for specified Site
	tc, err := mi.siteClientPool.GetClientByID(siteID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Temporal client for Site")
		return nil, err
	}

	// Prepare a map of ID -> propagation status
	// so we can quickly attach it to the object
	// when need to perform the update query.
	instancePropagationStatus := map[string]*cdbm.NetworkSecurityGroupPropagationDetails{}
	for _, propStatus := range instanceInventory.NetworkSecurityGroupPropagations {
		instancePropagationStatus[propStatus.Id] = &cdbm.NetworkSecurityGroupPropagationDetails{NetworkSecurityGroupPropagationObjectStatus: propStatus}
		logger.Debug().Str("Controller Instance ID", propStatus.Id).Msg("propagation details cached for Instance")
	}

	sdDAO := cdbm.NewStatusDetailDAO(mi.dbSession)
	nsgDAO := cdbm.NewNetworkSecurityGroupDAO(mi.dbSession)

	ethernetInterfacesToDelete := []*cdbm.Interface{}
	infiniBandInterfacesToDelete := []*cdbm.InfiniBandInterface{}
	spectrumXAttachmentsToDelete := []*cdbm.SpectrumXAttachment{}
	nvlifcDAO := cdbm.NewNVLinkInterfaceDAO(mi.dbSession)
	nvLinkInterfacesToDelete := []*cdbm.NVLinkInterface{}

	// Iterate through Instances in the inventory and update them in DB
	for _, controllerInstance := range instanceInventory.Instances {
		slogger := logger.With().Str("Controller Instance ID", controllerInstance.Id.Value).Logger()

		instance, ok := existingInstanceCtrlIDMap[controllerInstance.Id.Value]
		if !ok {
			// Check if the Instance is found by ID (controllerInstance.ID.Value == cloudInstance.ID)
			instance, ok = existingInstanceIDMap[controllerInstance.Id.Value]
			if ok {
				existingInstanceCtrlIDMap[controllerInstance.Id.Value] = instance
			}
		}

		createdOrRestoredFromSite := false
		if instance == nil {
			instance = mi.createOrUpdateInstanceFromSite(ctx, site, controllerInstance)
			if instance == nil {
				continue
			}

			// Keep in-memory maps in sync so later inventory entries see this Instance.
			existingInstanceIDMap[instance.ID.String()] = instance
			if instance.ControllerInstanceID != nil {
				existingInstanceCtrlIDMap[instance.ControllerInstanceID.String()] = instance
			}
			createdOrRestoredFromSite = true
			slogger.Info().Str("Instance ID", instance.ID.String()).Msg("created or undeleted Instance from Site inventory")
		}

		sitePropagationStatus := instancePropagationStatus[controllerInstance.Id.Value]
		logger.Debug().Str("Controller Instance ID", controllerInstance.Id.Value).Msgf("cached propagation status for Instance %+v", sitePropagationStatus)

		// NOTE: This will be used later to determine if we should delete
		//       an instance from nico-cloud.  If the instance is marked as Terminating
		//       in cloud-db an it isn't found in this map, it will be deleted.
		//       We should _always_ track this, even if the inventory might be stale.
		reportedInstanceIDMap[instance.ID] = true

		// If the instance was updated at all since this inventory was received, we
		// should probably consider the inventory details stale for this instance.
		// We'll add a 5 second buffer to account for a little clock skew/drift.
		// The only thing that might be safe to perform is propagation status clearing,
		// but only if we never allow multiple inventory processes to run concurrently.
		// A record recovered from this inventory is current by construction.
		if !createdOrRestoredFromSite && site.IsTimeWithinStaleInventoryThreshold(instance.Updated) {
			slogger.Warn().Msg("instance updated more recently than inventory received time, skipping processing")
			continue
		}

		if controllerInstance.Config == nil {
			slogger.Warn().Msg("instance config missing from Site inventory, skipping processing")
			continue
		}

		// Reset missing flag if necessary.
		// If we're here, then it means we saw the instance in the
		// inventory returned from the site.  If the instance in cloud-db
		// had been marked as missing on site up to now, that should be
		// reset because inventory is reporting it as on site now.
		var isMissingOnSite *bool
		if instance.IsMissingOnSite {
			isMissingOnSite = cwutil.GetPtr(false)
		}

		// Populate controller Instance ID if necessary
		var controllerInstanceID *uuid.UUID
		if instance.ControllerInstanceID == nil {
			ctrlID, serr := uuid.Parse(controllerInstance.Id.Value)
			if serr != nil {
				slogger.Error().Err(serr).Msg("failed to parse controller ID, not a valid UUID")
				continue
			}
			controllerInstanceID = &ctrlID
		}

		// Verify if Update Instance required with Reboot
		var isUpdatePending *bool
		if controllerInstance.Status != nil {
			if controllerInstance.Status.Update != nil {
				// If Status.Update is populated and user approval has not been received
				if !controllerInstance.Status.Update.UserApprovalReceived {
					isUpdatePending = cwutil.GetPtr(true)
				} else if instance.IsUpdatePending {
					// An update was pending, user triggered it, Site Controller has acknowledged
					isUpdatePending = cwutil.GetPtr(false)
				}
			} else if instance.IsUpdatePending {
				// update was triggered by user, Site Controller has finished execution, hence Status.Update is no longer populated
				isUpdatePending = cwutil.GetPtr(false)

				// Update Instance update status in DB
				err = mi.updateInstanceStatusInDB(ctx, nil, instance.ID, cwutil.GetPtr(instance.Status), cwutil.GetPtr("Instance updates have successfully been applied"), nil)
				if err != nil {
					// Log error and continue
					slogger.Error().Err(err).Msg("failed to update Instance status detail in DB")
				}
			}
		}

		var tpmEkCertificateUpdated *bool
		if controllerInstance.TpmEkCertificate != nil &&
			(instance.TpmEkCertificate == nil || *instance.TpmEkCertificate != *controllerInstance.TpmEkCertificate) {
			tpmEkCertificateUpdated = cwutil.GetPtr(true)
		}

		var reportedPowerProfile *string
		if controllerInstance.Config != nil {
			reportedPowerProfile = controllerInstance.Config.PowerProfile
		}

		// An Instance update sends the stored flag back to the Site, so a flag changed
		// on the Site must be stored here or the next update reverts it.
		var alwaysBootWithCustomIpxe *bool
		reportedAlwaysBootWithCustomIpxe := controllerInstance.Config.GetOs().GetRunProvisioningInstructionsOnEveryBoot()
		if instance.AlwaysBootWithCustomIpxe != reportedAlwaysBootWithCustomIpxe {
			alwaysBootWithCustomIpxe = &reportedAlwaysBootWithCustomIpxe
		}

		// Likewise, the next update would attach again a Network Security Group
		// that was detached on the Site.
		reportedNetworkSecurityGroupID := controllerInstance.Config.NetworkSecurityGroupId
		if reportedNetworkSecurityGroupID != nil && !util.PtrsEqual(instance.NetworkSecurityGroupID, reportedNetworkSecurityGroupID) {
			// `instance.network_security_group_id` references `network_security_group.id`. A
			// Network Security Group created directly on the Site has no record until Network
			// Security Group inventory creates it, so its ID is stored on a later run.
			_, serr := nsgDAO.GetByID(ctx, nil, *reportedNetworkSecurityGroupID, nil)
			if serr == cdb.ErrDoesNotExist {
				slogger.Warn().Str("Network Security Group ID", *reportedNetworkSecurityGroupID).Msg("Network Security Group does not have a record in DB yet, deferring its update for the Instance until Network Security Group inventory creates it")
				reportedNetworkSecurityGroupID = instance.NetworkSecurityGroupID
			} else if serr != nil {
				slogger.Error().Err(serr).Msg("failed to retrieve Network Security Group from DB")
				continue
			}
		}

		// NOTE:  When adding new properties, make sure to explicitly check for changes between
		// the DB instance and the site-reported instance here.
		//
		// TODO:  We probably could use a function here to do the comparison for us.
		needsUpdate := isMissingOnSite != nil ||
			controllerInstanceID != nil ||
			isUpdatePending != nil ||
			tpmEkCertificateUpdated != nil ||
			alwaysBootWithCustomIpxe != nil ||
			!util.PtrsEqual(instance.PowerProfile, reportedPowerProfile) ||
			!util.PtrsEqual(instance.NetworkSecurityGroupID, reportedNetworkSecurityGroupID) ||
			!instance.NetworkSecurityGroupPropagationDetails.Equal(sitePropagationStatus)

		if needsUpdate {
			if instance.PowerProfile != nil && reportedPowerProfile == nil {
				instance, err = instanceDAO.Clear(ctx, nil, cdbm.InstanceClearInput{
					InstanceID:   instance.ID,
					PowerProfile: true,
				})
				if err != nil {
					slogger.Error().Err(err).Msg("failed to clear PowerProfile for Instance in DB")
					continue
				}
			}

			if instance.NetworkSecurityGroupID != nil && reportedNetworkSecurityGroupID == nil {
				instance, err = instanceDAO.Clear(ctx, nil, cdbm.InstanceClearInput{
					InstanceID:             instance.ID,
					NetworkSecurityGroupID: true,
				})
				if err != nil {
					slogger.Error().Err(err).Msg("failed to clear NetworkSecurityGroupID for Instance in DB")
					continue
				}
			}

			// If the Instance in the DB has propagation details but the site reported no propagation details
			// then we should clear it in the DB.  Passing along the nil to the Update call would
			// just ignore the field.
			if instance.NetworkSecurityGroupPropagationDetails != nil && sitePropagationStatus == nil {
				instance, err = instanceDAO.Clear(ctx, nil, cdbm.InstanceClearInput{
					InstanceID:                             instance.ID,
					NetworkSecurityGroupPropagationDetails: true,
				})
				if err != nil {
					slogger.Error().Err(err).Msg("failed to clear NetworkSecurityGroupPropagationDetails for Instance in DB")
					continue
				}
			}

			// NOTE: InstanceType should NOT be updated.
			// The type for an instance can't change because it inherits the type
			// from its parent machine when an instance is allocated.

			_, serr := instanceDAO.Update(ctx, nil, cdbm.InstanceUpdateInput{
				InstanceID: instance.ID,
				InstanceUpdateCommonInput: cdbm.InstanceUpdateCommonInput{
					NetworkSecurityGroupID:                 reportedNetworkSecurityGroupID,
					NetworkSecurityGroupPropagationDetails: sitePropagationStatus,
					ControllerInstanceID:                   controllerInstanceID,
					AlwaysBootWithCustomIpxe:               alwaysBootWithCustomIpxe,
					IsUpdatePending:                        isUpdatePending,
					IsMissingOnSite:                        isMissingOnSite,
					TpmEkCertificate:                       controllerInstance.TpmEkCertificate,
					PowerProfile:                           reportedPowerProfile,
				},
			})
			if serr != nil {
				slogger.Error().Err(serr).Msg("failed to update missing on Site flag/controller Instance ID in DB")
				continue
			}
		}

		var updatedInstanceStatus *string

		if controllerInstance.Status != nil && controllerInstance.Status.Tenant != nil {
			status, statusMessage := getNICoInstanceStatus(controllerInstance.Status.Tenant.State)
			var powerStatus *string

			// Get the status from the controller instance
			updatedInstanceStatus = &status

			// Even if the Instance is in a Terminating state according to the cloud DB,
			// we should process the inventory returned from the site.

			// Check if most recent status detail is the same as the current status, otherwise create a new one
			updateStatusInDB := false
			if instance.Status != status {
				// Status is different, create a new status detail
				updateStatusInDB = true
			} else {
				// Check if the latest status detail message is different from the current status message
				// Leave orderBy nil since the result is sorted by create timestamp by default
				latestsd, _, serr := sdDAO.GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{instance.ID.String()}}, cdbp.PageInput{Limit: cwutil.GetPtr(1)})
				if serr != nil {
					slogger.Error().Err(serr).Msg("failed to retrieve latest Status Detail for Instance")
				} else if len(latestsd) == 0 || (latestsd[0].Message != nil && *latestsd[0].Message != statusMessage) {
					updateStatusInDB = true
				}
			}

			if updateStatusInDB {
				serr := mi.updateInstanceStatusInDB(ctx, nil, instance.ID, &status, &statusMessage, nil)
				if serr != nil {
					slogger.Error().Err(serr).Msg("failed to update status and/or create Status Detail in DB")
				} else {
					// When instance becomes Ready, record a creation lifecycle event; actual duration is computed from StatusDetails
					if status == cdbm.InstanceStatusReady {
						slogger.Info().Str("To Status", status).Msg("recording instance create lifecycle event")
						instanceLifecycleEvents = append(instanceLifecycleEvents, cwm.InventoryObjectLifecycleEvent{ObjectID: instance.ID, Created: cwutil.GetPtr(time.Now())})
					}
				}
			}

			// Update power status if appropriate
			if status == cdbm.InstanceStatusReady && (instance.PowerStatus == nil || *instance.PowerStatus != cdbm.InstancePowerStatusBootCompleted) {
				powerStatus = cwutil.GetPtr(cdbm.InstancePowerStatusBootCompleted)

				// Update Instance status in DB
				err = mi.updateInstanceStatusInDB(ctx, nil, instance.ID, nil, &statusMessage, powerStatus)
				if err != nil {
					// Log error and continue
					slogger.Error().Err(err).Msg("failed to update Instance power status and add Status Detail in DB")
				}
			}
		}

		// Process/update Ethernet Interfaces in DB
		// Process Interface types of VPC selection, VpcPrefix, and Subnet.
		if controllerInstance.Config.Network != nil && controllerInstance.Status.Network != nil {
			interfaceDAO := cdbm.NewInterfaceDAO(mi.dbSession)
			interfaces, _, serr := interfaceDAO.GetAll(
				ctx,
				nil,
				cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{instance.ID}},
				cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)},
				[]string{cdbm.SubnetRelationName, cdbm.VpcRelationName, cdbm.VpcPrefixRelationName},
			)
			if serr != nil {
				slogger.Error().Err(serr).Msg("failed to get Interfaces for Instance from DB")
				continue
			}

			siteInterfaceKeyCounts := map[string]int{}
			for _, interfaceConfig := range controllerInstance.Config.Network.Interfaces {
				siteInterfaceKeyCounts[siteInterfaceKey(interfaceConfig)]++
			}

			// Build a lookup map from persisted interface intent.
			interfaceMap := map[string]*cdbm.Interface{}
			// unassignedKeyCounts counts the virtual functions stored without an ID on each key.
			unassignedKeyCounts := map[string]int{}
			// registerFunctionKeys maps an Interface by its function on a device or VPC Prefix.
			// Core allocates a virtual function ID the config omits, so a stored ID also maps
			// the key without it, unless more than one Site config uses that key.
			registerFunctionKeys := func(networkResourceID string, ifc *cdbm.Interface) {
				interfaceMap[getDevicelessInterfaceKey(networkResourceID, ifc.IsPhysical, ifc.VirtualFunctionID)] = ifc
				if ifc.IsPhysical {
					return
				}
				if ifc.VirtualFunctionID == nil {
					unassignedKeyCounts[getDevicelessInterfaceKey(networkResourceID, false, nil)]++
					return
				}
				key := getDevicelessInterfaceKey(networkResourceID, false, nil)
				_, taken := interfaceMap[key]
				if !taken && siteInterfaceKeyCounts[key] == 1 {
					interfaceMap[key] = ifc
				}
			}
			for _, ifc := range interfaces {
				curIfc := ifc

				// If the Interface is in Deleting state, add it into list of interfaces to be deleted
				if ifc.Status == cdbm.InterfaceStatusDeleting {
					if updatedInstanceStatus != nil && *updatedInstanceStatus == cdbm.InstanceStatusReady {
						ethernetInterfacesToDelete = append(ethernetInterfacesToDelete, &curIfc)
						continue
					}
				} else {
					if ifc.VpcID != nil && ifc.Vpc != nil && ifc.Vpc.ControllerVpcID != nil {
						// TODO: Persist a request index to distinguish multiple device-less
						// Interfaces selecting the same VPC deterministically.
						interfaceMap["vpc-"+ifc.Vpc.ControllerVpcID.String()] = &curIfc
					}

					// Build multi DPU interface map where the same network selector can have multiple interfaces
					if (ifc.VpcID != nil || ifc.VpcPrefixID != nil) && ifc.Device != nil {
						// Multi DPU interface
						deviceInstance := 0
						if ifc.DeviceInstance != nil {
							deviceInstance = *ifc.DeviceInstance
						}
						registerFunctionKeys(fmt.Sprintf("%s-%d", *ifc.Device, deviceInstance), &curIfc)
					}
					// Status reports a device for a device-less FNN Interface too, so it stays
					// registered by its VPC Prefix. Such Interfaces may share a VPC Prefix, so
					// include the function identity in the reconciliation key.
					if ifc.VpcID == nil && ifc.VpcPrefixID != nil {
						registerFunctionKeys(ifc.VpcPrefixID.String(), &curIfc)
					}

					if ifc.SubnetID != nil && ifc.Status != cdbm.InterfaceStatusDeleting {
						if ifc.Subnet.ControllerNetworkSegmentID == nil {
							_, serr := interfaceDAO.Update(ctx, nil, cdbm.InterfaceUpdateInput{InterfaceID: ifc.ID, Status: cwutil.GetPtr(cdbm.InterfaceStatusError)})
							if serr != nil {
								slogger.Error().Err(serr).Str("Interface ID", ifc.ID.String()).Msg("failed to update Interface in DB")
							}
						} else {
							interfaceMap[ifc.Subnet.ControllerNetworkSegmentID.String()] = &curIfc
						}
					}
				}

			}

			// REST stores a device-less virtual function without the ID Core allocates. Count the
			// virtual function configs no Interface matches by ID on each device or VPC Prefix.
			siteUnmatchedFunctionCounts := map[string]int{}
			for _, interfaceConfig := range controllerInstance.Config.Network.Interfaces {
				unassignedKey := siteUnassignedFunctionKey(interfaceConfig)
				if _, ok := interfaceMap[siteInterfaceKey(interfaceConfig)]; !ok && unassignedKey != "" {
					siteUnmatchedFunctionCounts[unassignedKey]++
				}
			}

			// Update DB cache for each Interface based on the Interface Config and Status
			for idx, interfaceConfig := range controllerInstance.Config.Network.Interfaces {
				if interfaceConfig == nil {
					continue
				}
				_, usesVpcSelection := interfaceConfig.NetworkDetails.(*corev1.InstanceInterfaceConfig_Vpc)

				// Match the controller config to its persisted REST interface intent.
				key := siteInterfaceKey(interfaceConfig)
				ifc, ok := interfaceMap[key]
				// Match an Interface stored without a virtual function ID only when it and this
				// config are the only unmatched virtual functions on their device or VPC Prefix,
				// and leave an ambiguous pair for a later inventory.
				unassignedKey := siteUnassignedFunctionKey(interfaceConfig)
				if !ok && unassignedKeyCounts[unassignedKey] > 0 {
					if unassignedKeyCounts[unassignedKey] > 1 || siteUnmatchedFunctionCounts[unassignedKey] > 1 {
						continue
					}
					ifc, ok = interfaceMap[unassignedKey]
				}
				if !ok {
					// Recovery needs a key that identifies this Interface alone. Device-less
					// Interfaces selecting the same VPC share one.
					if key == "" || siteInterfaceKeyCounts[key] > 1 {
						continue
					}
					recovered, rerr := mi.createOrUpdateInterfaceFromSite(ctx, nil, site, instance, interfaceConfig)
					if rerr != nil {
						slogger.Error().Err(rerr).Int("Interface Index", idx).Msg("failed to recover Interface from Site inventory")
						continue
					}
					if recovered == nil {
						continue
					}
					ifc = recovered
					interfaceMap[key] = ifc
				}

				// Config and status interface indices are aligned by Core. A partial
				// inventory must not panic or shift status onto a different interface.
				if idx >= len(controllerInstance.Status.Network.Interfaces) {
					slogger.Warn().Int("Interface Index", idx).Msg("Site Controller Instance is missing matching Interface status")
					continue
				}
				interfaceStatus := controllerInstance.Status.Network.Interfaces[idx]
				if interfaceStatus != nil {
					// Update Instance Interface attributes and status in DB
					var vfID *int
					if interfaceStatus.VirtualFunctionId != nil {
						vfID = cwutil.GetPtr(int(*interfaceStatus.VirtualFunctionId))
					}
					macAddress := interfaceStatus.MacAddress
					ipAddresses := []string{}
					ipAddresses = append(ipAddresses, interfaceStatus.Addresses...)

					// Update device and device_instance  if specified in the inventory
					var device *string
					var deviceInstance *int

					if interfaceStatus.Device != nil {
						device = interfaceStatus.Device
						// if device is specified, consider default device instance even if it is not specified in the inventory
						deviceInstance = cwutil.GetPtr(int(interfaceStatus.DeviceInstance))
					}

					requestedIpAddress := interfaceConfig.IpAddress
					var inlineRoutingProfile *cdbm.InterfaceInlineRoutingProfile
					if interfaceConfig.RoutingProfile != nil {
						inlineRoutingProfile = &cdbm.InterfaceInlineRoutingProfile{}
						inlineRoutingProfile.FromProto(interfaceConfig.RoutingProfile)
					}

					// A VPC selector remains the desired intent; synchronize Core's
					// resolved prefix IDs from the aligned status.
					var vpcPrefixID *uuid.UUID
					var secondaryVpcPrefixID *uuid.UUID
					clearResolvedVpcPrefix := false
					clearSecondaryVpcPrefix := false
					if usesVpcSelection {
						resolvedPrefix, secondaryResolvedPrefix := resolvedVpcPrefixIDs(interfaceStatus.ResolvedVpcPrefixes)
						if resolvedPrefix == nil {
							if controllerInstance.Status.Network.ConfigsSynced == corev1.SyncState_SYNCED {
								clearResolvedVpcPrefix = ifc.VpcPrefixID != nil
								clearSecondaryVpcPrefix = ifc.SecondaryVpcPrefixID != nil
							}
						} else {
							resolvedPrefixID, prefixErr := uuid.Parse(resolvedPrefix.Value)
							if prefixErr != nil {
								slogger.Error().Err(prefixErr).Str("Interface ID", ifc.ID.String()).Msg("failed to parse resolved VPC Prefix ID")
							} else {
								vpcPrefixID = &resolvedPrefixID

								if secondaryResolvedPrefix == nil {
									clearSecondaryVpcPrefix = controllerInstance.Status.Network.ConfigsSynced == corev1.SyncState_SYNCED &&
										ifc.SecondaryVpcPrefixID != nil
								} else {
									resolvedPrefixID, prefixErr := uuid.Parse(secondaryResolvedPrefix.Value)
									if prefixErr != nil {
										slogger.Error().Err(prefixErr).Str("Interface ID", ifc.ID.String()).Msg("failed to parse secondary resolved VPC Prefix ID")
									} else {
										secondaryVpcPrefixID = &resolvedPrefixID
									}
								}
							}
						}
					}

					clearInput := cdbm.InterfaceClearInput{InterfaceID: ifc.ID}
					clearInput.VpcPrefixID = clearResolvedVpcPrefix
					clearInput.SecondaryVpcPrefixID = clearSecondaryVpcPrefix
					if ifc.RequestedIpAddress != nil && interfaceConfig.IpAddress == nil {
						clearInput.RequestedIpAddress = true
					}
					if ifc.InlineRoutingProfile != nil && interfaceConfig.RoutingProfile == nil {
						clearInput.InlineRoutingProfile = true
					}
					if clearInput.VpcPrefixID || clearInput.SecondaryVpcPrefixID || clearInput.RequestedIpAddress || clearInput.InlineRoutingProfile {
						_, serr := interfaceDAO.Clear(ctx, nil, clearInput)
						if serr != nil {
							slogger.Error().Err(serr).Str("Interface ID", ifc.ID.String()).Msg("failed to update Interface in DB")
							continue
						}
					}

					var status *string
					if controllerInstance.Status.Network.ConfigsSynced == corev1.SyncState_SYNCED {
						status = cwutil.GetPtr(cdbm.InterfaceStatusReady)
					}

					// A present report with no prefixes must clear stored values;
					// a nil `IPPrefixes` input would preserve them.
					_, updateErr := interfaceDAO.Update(ctx, nil, cdbm.InterfaceUpdateInput{
						InterfaceID:          ifc.ID,
						VpcPrefixID:          vpcPrefixID,
						SecondaryVpcPrefixID: secondaryVpcPrefixID,
						Device:               device,
						DeviceInstance:       deviceInstance,
						VirtualFunctionID:    vfID,
						RequestedIpAddress:   requestedIpAddress,
						InlineRoutingProfile: inlineRoutingProfile,
						MacAddress:           macAddress,
						IpAddresses:          ipAddresses,
						IPPrefixes:           append([]string{}, interfaceStatus.Prefixes...),
						Status:               status,
					})
					if updateErr != nil {
						slogger.Error().Err(updateErr).Str("Interface ID", ifc.ID.String()).Msg("failed to update Interface in DB")
					}
				}
			}
		} else {
			slogger.Error().Err(err).Msg("Site Controller Instance is missing Network Config and/or Status")
		}

		// Populate a map of existing InfiniBand Interfaces by key
		ibiDAO := cdbm.NewInfiniBandInterfaceDAO(mi.dbSession)
		infiniBandInterfaces, _, serr := ibiDAO.GetAll(
			ctx,
			nil,
			cdbm.InfiniBandInterfaceFilterInput{
				InstanceIDs: []uuid.UUID{instance.ID},
			},
			cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)},
			[]string{cdbm.InfiniBandPartitionRelationName},
		)
		if serr != nil {
			slogger.Error().Err(serr).Msg("Failed to get InfiniBand Interfaces for Instance, DB error")
			continue
		}

		infiniBandInterfaceMap := map[string]*cdbm.InfiniBandInterface{}
		deletingInfiniBandInterfaces := []*cdbm.InfiniBandInterface{}
		for _, ibifc := range infiniBandInterfaces {
			curIbIfc := ibifc
			// Add the InfiniBand Interface to the list of InfiniBand Interfaces to be deleted if it is in Deleting state
			if ibifc.Status == cdbm.InfiniBandInterfaceStatusDeleting {
				deletingInfiniBandInterfaces = append(deletingInfiniBandInterfaces, &curIbIfc)
				continue
			}

			if ibifc.InfiniBandPartition.ControllerIBPartitionID == nil {
				_, serr := ibiDAO.Update(
					ctx,
					nil,
					cdbm.InfiniBandInterfaceUpdateInput{
						InfiniBandInterfaceID: ibifc.ID,
						Status:                cwutil.GetPtr(cdbm.InfiniBandInterfaceStatusError),
					},
				)
				if serr != nil {
					slogger.Error().Err(serr).Str("InfiniBand Interface ID", curIbIfc.ID.String()).Msg("Failed to update InfiniBand Interface, DB error")
				}
			} else {
				// Construct a map of InfiniBand Interface ID to InfiniBand Interface
				// using the InfiniBand Partition ID, device, device Instance and
				// function type as the key
				ibifcKey := getInfiniBandInterfaceKey(ibifc.InfiniBandPartition.ControllerIBPartitionID.String(), ibifc.Device, ibifc.DeviceInstance, ibifc.IsPhysical)
				infiniBandInterfaceMap[ibifcKey] = &curIbIfc
			}
		}

		isInfiniBandConfigStatusEmpty := true
		isInfiniBandConfigSynced := false
		// Keys the Site reports that no live row represents. A Deleting row with one of these keys
		// is kept, since the Site has not dropped that InfiniBand Interface yet.
		ibReportedWithoutLiveRow := map[string]bool{}
		// Status can be absent when the Instance reports only InfiniBand config.
		if controllerInstance.Config.Infiniband != nil && controllerInstance.GetStatus().GetInfiniband() != nil {
			// Set once for the whole config. Deriving it per Interface would leave it false when every
			// reported Interface is skipped, so a Deleting row would never retire.
			isInfiniBandConfigSynced = controllerInstance.Status.Infiniband.ConfigsSynced == corev1.SyncState_SYNCED

			for idx, interfaceConfig := range controllerInstance.Config.Infiniband.IbInterfaces {

				// If the InfiniBand Config as well as Status is not empty, set the flag to false
				isInfiniBandConfigStatusEmpty = false

				// Skip if the InfiniBand Interface Config is nil
				if interfaceConfig == nil {
					logger.Warn().Int("Index", idx).Msg("InfiniBand Interface Config is nil, skipping update")
					continue
				}

				// Get the InfiniBand Interface from the map
				// A missing Partition ID reaches the recovery validation below instead of panicking.
				ibifcKey := getInfiniBandInterfaceKey(interfaceConfig.GetIbPartitionId().GetValue(), interfaceConfig.GetDevice(), int(interfaceConfig.GetDeviceInstance()),
					interfaceConfig.GetFunctionType() == corev1.InterfaceFunctionType_PHYSICAL_FUNCTION)
				ibifc, ok := infiniBandInterfaceMap[ibifcKey]
				if !ok {
					recovered, rerr := mi.createOrUpdateInfiniBandInterfaceFromSite(ctx, nil, site, instance, interfaceConfig)
					if rerr != nil {
						slogger.Error().Err(rerr).Int("InfiniBand Interface Index", idx).Msg("failed to recover InfiniBand Interface from Site inventory")
					}
					if recovered == nil {
						ibReportedWithoutLiveRow[ibifcKey] = true
						continue
					}
					ibifc = recovered
					infiniBandInterfaceMap[ibifcKey] = ibifc
				}

				if idx >= len(controllerInstance.Status.Infiniband.IbInterfaces) {
					slogger.Warn().Int("InfiniBand Interface Index", idx).Msg("Site Controller Instance is missing matching InfiniBand Interface status")
					continue
				}
				interfaceStatus := controllerInstance.Status.Infiniband.IbInterfaces[idx]
				if interfaceStatus != nil {

					var physicalGUID *string
					if interfaceStatus.PfGuid != nil && (ibifc.PhysicalGUID == nil || *ibifc.PhysicalGUID != *interfaceStatus.PfGuid) {
						physicalGUID = interfaceStatus.PfGuid
					}

					var guid *string
					if interfaceStatus.Guid != nil && (ibifc.GUID == nil || *ibifc.GUID != *interfaceStatus.Guid) {
						guid = interfaceStatus.Guid
					}

					var status *string
					if isInfiniBandConfigSynced && ibifc.Status != cdbm.InfiniBandInterfaceStatusReady {
						// If the InfiniBand Interface is not in Ready state, set the status to Ready
						status = cwutil.GetPtr(cdbm.InfiniBandInterfaceStatusReady)
					}

					if physicalGUID == nil && guid == nil && status == nil {
						continue
					}

					_, serr := ibiDAO.Update(
						ctx,
						nil,
						cdbm.InfiniBandInterfaceUpdateInput{
							InfiniBandInterfaceID: ibifc.ID,
							PhysicalGUID:          physicalGUID,
							GUID:                  guid,
							Status:                status,
						},
					)
					if serr != nil {
						slogger.Error().Err(serr).Str("InfiniBand Interface ID", ibifc.ID.String()).Msg("failed to update InfiniBand Interface in DB")
					}
				}
			}
		}

		// Determine which InfiniBand Interfaces in Deleting state can be deleted
		if isInfiniBandConfigStatusEmpty || isInfiniBandConfigSynced {
			for _, ibifc := range deletingInfiniBandInterfaces {
				if site.IsTimeWithinStaleInventoryThreshold(ibifc.Updated) {
					// If the InfiniBand Interface was modified within stale inventory threshold, defer to next inventory update
					continue
				}
				if ibifc.InfiniBandPartition != nil && ibifc.InfiniBandPartition.ControllerIBPartitionID != nil &&
					ibReportedWithoutLiveRow[getInfiniBandInterfaceKey(ibifc.InfiniBandPartition.ControllerIBPartitionID.String(), ibifc.Device, ibifc.DeviceInstance, ibifc.IsPhysical)] {
					continue
				}
				// Continue with deletion
				infiniBandInterfacesToDelete = append(infiniBandInterfacesToDelete, ibifc)
			}
		}

		// Populate a map of existing SpectrumX Attachments by key
		sxaDAO := cdbm.NewSpectrumXAttachmentDAO(mi.dbSession)
		spectrumXAttachments, _, serr := sxaDAO.GetAll(
			ctx,
			nil,
			cdbm.SpectrumXAttachmentFilterInput{
				InstanceIDs: []uuid.UUID{instance.ID},
			},
			cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		if serr != nil {
			slogger.Error().Err(serr).Msg("Failed to get SpectrumX Attachments for Instance, DB error")
			continue
		}

		spectrumXAttachmentMap := map[string]*cdbm.SpectrumXAttachment{}
		deletingSpectrumXAttachments := []*cdbm.SpectrumXAttachment{}
		for _, sxa := range spectrumXAttachments {
			curSxA := sxa
			// Add the SpectrumX Attachment to the list to be deleted if it is in Deleting state
			if sxa.Status == cdbm.SpectrumXAttachmentStatusDeleting {
				deletingSpectrumXAttachments = append(deletingSpectrumXAttachments, &curSxA)
				continue
			}

			// An attachment whose Partition the Site has not created yet simply matches
			// nothing and stays Pending.
			spectrumXAttachmentMap[curSxA.Key()] = &curSxA
		}

		isSpectrumXConfigStatusEmpty := true
		isSpectrumXConfigSynced := false
		reportedSxaKeys := map[string]bool{}
		if controllerInstance.Config.Spxconfig != nil && controllerInstance.Status.SpxStatus != nil {
			// Set once for the whole config. Deriving it per attachment would leave it false when
			// every reported attachment is skipped, so a Deleting row would never retire.
			isSpectrumXConfigSynced = controllerInstance.Status.SpxStatus.ConfigsSynced == corev1.SyncState_SYNCED
			for idx, attachmentConfig := range controllerInstance.Config.Spxconfig.SpxAttachments {
				// If the SpectrumX Config as well as Status is not empty, set the flag to false
				isSpectrumXConfigStatusEmpty = false

				if attachmentConfig == nil {
					slogger.Warn().Int("Index", idx).Msg("SpectrumX Attachment Config is nil, skipping update")
					continue
				}

				// Normalized onto the fields a persisted row carries, so the reported
				// attachment and its row produce the same key.
				reportedSxA := &cdbm.SpectrumXAttachment{}
				reportedSxA.FromProto(attachmentConfig)
				sxaKey := reportedSxA.Key()

				// Every reported attachment is recorded, matched or not, so the retirement
				// sweep below can tell whether the Site has actually dropped one.
				reportedSxaKeys[sxaKey] = true

				sxa, ok := spectrumXAttachmentMap[sxaKey]
				if !ok {
					recovered, rerr := mi.createOrUpdateSpectrumXAttachmentFromSite(ctx, nil, site, instance, attachmentConfig)
					if rerr != nil {
						slogger.Error().Err(rerr).Int("SpectrumX Attachment Index", idx).Msg("failed to recover SpectrumX Attachment from Site inventory")
					}
					if recovered == nil {
						continue
					}
					sxa = recovered
					spectrumXAttachmentMap[sxaKey] = sxa
				}

				// Config and status attachment indices are aligned by Core. A partial
				// inventory must not shift status onto a different attachment.
				if idx >= len(controllerInstance.Status.SpxStatus.AttachmentStatuses) {
					slogger.Warn().Int("SpectrumX Attachment Index", idx).Msg("Site Controller Instance is missing matching SpectrumX Attachment status")
					continue
				}

				attachmentStatus := controllerInstance.Status.SpxStatus.AttachmentStatuses[idx]
				if attachmentStatus == nil {
					continue
				}

				var macAddress *string
				if attachmentStatus.MacAddr != nil && (sxa.MacAddress == nil || *sxa.MacAddress != *attachmentStatus.MacAddr) {
					macAddress = attachmentStatus.MacAddr
				}

				var ipAddress *string
				if attachmentStatus.IpAddress != nil && (sxa.IPAddress == nil || *sxa.IPAddress != *attachmentStatus.IpAddress) {
					ipAddress = attachmentStatus.IpAddress
				}

				// VirtualFunctionId is not optional on the wire, so 0 cannot be told apart
				// from unset. Only a non-zero value is taken, which keeps a persisted VF
				// from being clobbered by a Site that reports nothing for it.
				var virtualFunctionID *int
				if attachmentStatus.VirtualFunctionId != 0 {
					reported := int(attachmentStatus.VirtualFunctionId)
					if sxa.VirtualFunctionID == nil || *sxa.VirtualFunctionID != reported {
						virtualFunctionID = &reported
					}
				}

				// OVS metadata is client-owned config, so the Site status carries none of it;
				// the reconciled value comes from the reported attachment config instead. Only
				// a changed value is written, and only for an OVS attachment (attachment_ovs is
				// nil otherwise), matching how the MAC, IP and VF fields are reconciled above.
				var bridgeName *string
				var ovnNetworkName *string
				clearOvnNetworkName := false
				if ovs := attachmentConfig.GetAttachmentOvs(); ovs != nil {
					reportedBridgeName := ovs.GetBridgeName()
					if sxa.BridgeName == nil || *sxa.BridgeName != reportedBridgeName {
						bridgeName = &reportedBridgeName
					}

					// attachment_ovs is the client-owned config echoed back whole, so it is
					// authoritative for ovn_network_name: a reported value is taken, and an
					// omitted one means the mapping was removed and the persisted value must
					// be cleared. Leaving it would report stale metadata and re-send the old
					// mapping to Core on a later unrelated PATCH.
					if ovs.OvnNetworkName != nil {
						reportedOvnNetworkName := ovs.GetOvnNetworkName()
						if sxa.OvnNetworkName == nil || *sxa.OvnNetworkName != reportedOvnNetworkName {
							ovnNetworkName = &reportedOvnNetworkName
						}
					} else if sxa.OvnNetworkName != nil {
						clearOvnNetworkName = true
					}
				}

				var status *string
				if isSpectrumXConfigSynced && sxa.Status != cdbm.SpectrumXAttachmentStatusReady {
					status = cwutil.GetPtr(cdbm.SpectrumXAttachmentStatusReady)
				}

				if macAddress == nil && ipAddress == nil && virtualFunctionID == nil && bridgeName == nil && ovnNetworkName == nil && status == nil && !clearOvnNetworkName {
					continue
				}

				if macAddress != nil || ipAddress != nil || virtualFunctionID != nil || bridgeName != nil || ovnNetworkName != nil || status != nil {
					_, serr := sxaDAO.Update(
						ctx,
						nil,
						cdbm.SpectrumXAttachmentUpdateInput{
							SpectrumXAttachmentID: sxa.ID,
							MacAddress:            macAddress,
							IPAddress:             ipAddress,
							VirtualFunctionID:     virtualFunctionID,
							BridgeName:            bridgeName,
							OvnNetworkName:        ovnNetworkName,
							Status:                status,
						},
					)
					if serr != nil {
						slogger.Error().Err(serr).Str("SpectrumX Attachment ID", sxa.ID.String()).Msg("failed to update SpectrumX Attachment in DB")
					}
				}

				// Update only writes provided values, so a removed ovn_network_name is
				// cleared explicitly to drop the stale mapping.
				if clearOvnNetworkName {
					_, cerr := sxaDAO.Clear(
						ctx,
						nil,
						cdbm.SpectrumXAttachmentClearInput{
							SpectrumXAttachmentID: sxa.ID,
							OvnNetworkName:        true,
						},
					)
					if cerr != nil {
						slogger.Error().Err(cerr).Str("SpectrumX Attachment ID", sxa.ID.String()).Msg("failed to clear SpectrumX Attachment OVN network name in DB")
					}
				}
			}
		}

		// Determine which SpectrumX Attachments in Deleting state can be deleted
		if isSpectrumXConfigStatusEmpty || isSpectrumXConfigSynced {
			for _, sxa := range deletingSpectrumXAttachments {
				if site.IsTimeWithinStaleInventoryThreshold(sxa.Updated) {
					// If the SpectrumX Attachment was modified within stale inventory threshold, defer to next inventory update
					continue
				}

				// A reported identity keeps its lone Deleting row because the Site may still
				// be retiring it. When an active row has the same identity, that row owns the
				// report and the older Deleting duplicate is safe to remove.
				if reportedSxaKeys[sxa.Key()] && spectrumXAttachmentMap[sxa.Key()] == nil {
					continue
				}

				// Continue with deletion
				spectrumXAttachmentsToDelete = append(spectrumXAttachmentsToDelete, sxa)
			}
		}

		// Process/update DPU Extension Service Deployments in DB
		desdDAO := cdbm.NewDpuExtensionServiceDeploymentDAO(mi.dbSession)
		desds, _, serr := desdDAO.GetAll(ctx, nil, cdbm.DpuExtensionServiceDeploymentFilterInput{
			InstanceIDs: []uuid.UUID{instance.ID},
		}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
		if serr != nil {
			slogger.Error().Err(serr).Msg("failed to get DPU Extension Service Deployments for Instance from DB")
			continue
		}

		desdMap := map[string]*cdbm.DpuExtensionServiceDeployment{}
		controllerDesdMap := map[string]*cdbm.DpuExtensionServiceDeployment{}

		for _, desd := range desds {
			curDesd := desd
			desvID := fmt.Sprintf("%s-%s", curDesd.DpuExtensionServiceID, curDesd.Version)
			desdMap[desvID] = &curDesd
		}

		// Core omits active service config while terminating deployments still report status.
		if controllerInstance.Status.DpuExtensionServices != nil {
			configuredDeployments := map[string]*corev1.InstanceDpuExtensionServiceConfig{}
			for _, serviceConfig := range controllerInstance.GetConfig().GetDpuExtensionServices().GetServiceConfigs() {
				if serviceConfig == nil {
					continue
				}
				key := fmt.Sprintf("%s-%s", serviceConfig.ServiceId, serviceConfig.Version)
				configuredDeployments[key] = serviceConfig
			}

			for _, desdStatus := range controllerInstance.Status.DpuExtensionServices.DpuExtensionServices {
				if desdStatus == nil {
					slogger.Warn().Msg("DPU Extension Service Deployment status is nil, skipping")
					continue
				}
				desvID := fmt.Sprintf("%s-%s", desdStatus.ServiceId, desdStatus.Version)
				desd, exists := desdMap[desvID]
				if exists {
					// A reported deployment remains present even if a newer Core version
					// introduces a status REST does not understand yet.
					controllerDesdMap[desvID] = desd

					// Preserve recent deployment writes until a later inventory cycle.
					if site.IsTimeWithinStaleInventoryThreshold(desd.Updated) {
						continue
					}
				}

				reportedStatus, recoverable := dpuExtensionServiceDeploymentStatusFromSite(desdStatus.DeploymentStatus)
				if reportedStatus == "" {
					slogger.Warn().Str("DPU Extension Service Deployment ID", desvID).
						Str("Site Status", desdStatus.DeploymentStatus.String()).
						Msg("DPU Extension Service Deployment has unsupported status, skipping")
					continue
				}

				serviceConfig := configuredDeployments[desvID]
				var serviceVpcIDs cdbm.DpuExtensionServiceVpcIDs
				if serviceConfig != nil {
					serviceVpcIDs.FromProto(serviceConfig.ServiceVpcIds)
				} else if exists {
					// Keep the selection until cleanup removes the terminating deployment's status.
					serviceVpcIDs = desd.ServiceVpcIDs
				}

				if !exists {
					if serviceConfig == nil {
						slogger.Warn().Str("DPU Extension Service Deployment ID", desvID).
							Msg("DPU Extension Service Deployment is absent from desired Instance configuration, skipping recovery")
						continue
					}
					if !recoverable || desdStatus.GetRemoved() != "" {
						slogger.Info().Str("DPU Extension Service Deployment ID", desvID).
							Msg("not recovering terminal DPU Extension Service Deployment")
						continue
					}

					desd, serr = mi.createOrUpdateDpuExtensionServiceDeploymentFromSite(ctx, nil, site, instance, desdStatus, reportedStatus, serviceVpcIDs)
					if serr != nil {
						slogger.Error().Err(serr).Str("DPU Extension Service Deployment ID", desvID).
							Msg("failed to recover DPU Extension Service Deployment from Site inventory")
						continue
					}
					if desd == nil {
						continue
					}
					desdMap[desvID] = desd
					slogger.Info().Str("DPU Extension Service Deployment ID", desd.ID.String()).
						Msg("created or undeleted DPU Extension Service Deployment from Site inventory")
				}

				controllerDesdMap[desvID] = desd

				if reportedStatus == desd.Status && slices.Equal(serviceVpcIDs, desd.ServiceVpcIDs) {
					continue
				}

				_, serr := desdDAO.Update(ctx, nil, cdbm.DpuExtensionServiceDeploymentUpdateInput{
					DpuExtensionServiceDeploymentID: desd.ID,
					Status:                          &reportedStatus,
					ServiceVpcIDs:                   &serviceVpcIDs,
				})
				if serr != nil {
					logger.Error().Err(serr).Str("DPU Extension Service Deployment ID", desd.ID.String()).Msg("failed to update DPU Extension Service Deployment in DB")
				}
			}
		}

		// Delete DPU Extension Service Deployments that are not present in the controller Instance
		for desvID, desd := range desdMap {
			_, exists := controllerDesdMap[desvID]

			if !exists {
				// If the DPU Extension Service Deployment was modified within stale inventory threshold, defer to next inventory update
				if site.IsTimeWithinStaleInventoryThreshold(desd.Updated) {
					continue
				}

				serr := desdDAO.Delete(ctx, nil, desd.ID)
				if serr != nil {
					logger.Error().Err(serr).Str("DPU Extension Service Deployment ID", desd.ID.String()).Msg("failed to delete DPU Extension Service Deployment from DB")
				}
			}
		}

		existingNvlIfcs, _, err := nvlifcDAO.GetAll(ctx, nil, cdbm.NVLinkInterfaceFilterInput{InstanceIDs: []uuid.UUID{instance.ID}}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
		if err != nil {
			slogger.Error().Err(err).Msg("failed to get NVLink Interfaces for Instance from DB")
			continue
		}

		// Process/update NVLink Interfaces in DB
		type nvLinkBinding struct {
			partitionID    string
			deviceInstance int
		}
		// Match Site observations to live bindings only. A replacement has its own row ID.
		nvLinkInterfaceMap := map[nvLinkBinding]*cdbm.NVLinkInterface{}
		deletingNVLinkInterfaces := []*cdbm.NVLinkInterface{}
		for _, nvlifc := range existingNvlIfcs {
			if nvlifc.Status == cdbm.NVLinkInterfaceStatusDeleting {
				deletingNVLinkInterfaces = append(deletingNVLinkInterfaces, &nvlifc)
				continue
			}
			nvlifcKey := nvLinkBinding{nvlifc.NVLinkLogicalPartitionID.String(), nvlifc.DeviceInstance}
			nvLinkInterfaceMap[nvlifcKey] = &nvlifc
		}

		isNVLinkConfigStatusEmpty := true
		isNVLinkConfigSynced := false
		reportedWithoutLiveRow := map[nvLinkBinding]bool{}
		if controllerInstance.Config.Nvlink != nil {
			// Status can be absent when the Instance reports only NVLink config.
			nvLinkStatus := controllerInstance.GetStatus().GetNvlink()
			// Set once for the whole config. Deriving it per GPU would leave it false when every
			// reported GPU is skipped, so a Deleting row would never retire. SYNCED is the enum's
			// zero value, so a missing status must not count as the Site confirming the config.
			isNVLinkConfigSynced = nvLinkStatus != nil && nvLinkStatus.GetConfigsSynced() == corev1.SyncState_SYNCED

			// Check an update DB cache for each NVLink Interface based on the GPU Config and Status
			configStatusMismatch := false
			for idx, nvLinkGpuConfig := range controllerInstance.Config.Nvlink.GpuConfigs {

				isNVLinkConfigStatusEmpty = false

				if nvLinkGpuConfig == nil {
					logger.Warn().Int("Index", idx).Msg("NVLink GPU Config is nil, skipping update")
					continue
				}

				nvlifcKey := nvLinkBinding{nvLinkGpuConfig.LogicalPartitionId.GetValue(), int(nvLinkGpuConfig.DeviceInstance)}
				nvlifc, ok := nvLinkInterfaceMap[nvlifcKey]
				if !ok {
					recovered, rerr := mi.createOrUpdateNVLinkInterfaceFromSite(ctx, nil, site, instance, nvLinkGpuConfig)
					if rerr != nil {
						slogger.Error().Err(rerr).Int("Index", idx).Msg("failed to recover NVLink Interface from Site inventory")
					}
					if recovered == nil {
						reportedWithoutLiveRow[nvlifcKey] = true
						continue
					}
					nvlifc = recovered
					nvLinkInterfaceMap[nvlifcKey] = nvlifc
				}

				if configStatusMismatch {
					// We've already logged the warning
					continue
				}

				if len(nvLinkStatus.GetGpuStatuses()) == 0 || len(controllerInstance.Config.Nvlink.GpuConfigs) != len(nvLinkStatus.GetGpuStatuses()) {
					configStatusMismatch = true
					// We cannot reliably determine which NVLink Interface to update based on the index, so we skip updating
					logger.Warn().Msgf("NVLink GPU Status entry count: %d, does not match GPU Config entry count: %d", len(nvLinkStatus.GetGpuStatuses()), len(controllerInstance.Config.Nvlink.GpuConfigs))
					continue
				}

				nvLinkGpuStatus := nvLinkStatus.GpuStatuses[idx]

				if nvLinkGpuStatus == nil {
					logger.Warn().Int("Index", idx).Msg("NVLink GPU Status is nil, skipping update")
					continue
				}

				if nvLinkGpuConfig.LogicalPartitionId.GetValue() != nvLinkGpuStatus.LogicalPartitionId.GetValue() {
					logger.Warn().Int("Index", idx).Msgf("NVLink Logical Partition ID mismatch. Config: %s, Status: %s", nvLinkGpuConfig.LogicalPartitionId.GetValue(), nvLinkGpuStatus.LogicalPartitionId.GetValue())
					// Core sends an aligned status with no partition when this GPU is missing.
					// Keep the binding and its last known GPU identity while it resyncs.
					if nvlifc.Status == cdbm.NVLinkInterfaceStatusReady {
						_, updateErr := nvlifcDAO.Update(ctx, nil, cdbm.NVLinkInterfaceUpdateInput{
							NVLinkInterfaceID: nvlifc.ID,
							Status:            cwutil.GetPtr(cdbm.NVLinkInterfaceStatusError),
							ExpectedStatus:    cwutil.GetPtr(cdbm.NVLinkInterfaceStatusReady),
						})
						if updateErr != nil && updateErr != cdb.ErrDoesNotExist {
							slogger.Error().Err(updateErr).Str("NVLink Interface ID", nvlifc.ID.String()).Msg("Failed to update NVLink Interface status")
						}
					}
					continue
				}

				needsUpdate := false
				var gpuGuid *string
				if nvLinkGpuStatus.GpuGuid != nil && (nvlifc.GpuGUID == nil || *nvlifc.GpuGUID != *nvLinkGpuStatus.GpuGuid) {
					gpuGuid = nvLinkGpuStatus.GpuGuid
					needsUpdate = true
				}

				var nvLinkDomainID *uuid.UUID
				if nvLinkGpuStatus.DomainId != nil {
					domainID, serr := uuid.Parse(nvLinkGpuStatus.DomainId.Value)
					if serr != nil {
						slogger.Warn().Int("Index", idx).Err(serr).Msg("Failed to parse NVLink Domain ID from GPU Status, invalid UUID")
					} else if nvlifc.NVLinkDomainID == nil || *nvlifc.NVLinkDomainID != domainID {
						nvLinkDomainID = &domainID
						needsUpdate = true
					}
				}

				var status *string
				// If the NVLink Interface is not in Ready state, set the status to Ready
				if isNVLinkConfigSynced && nvlifc.Status != cdbm.NVLinkInterfaceStatusReady {
					status = cwutil.GetPtr(cdbm.NVLinkInterfaceStatusReady)
					needsUpdate = true
				}

				if !needsUpdate {
					continue
				}

				update := cdbm.NVLinkInterfaceUpdateInput{
					NVLinkInterfaceID: nvlifc.ID,
					GpuGUID:           gpuGuid,
					NVLinkDomainID:    nvLinkDomainID,
					Status:            status,
				}
				recoveringError := status != nil && nvlifc.Status == cdbm.NVLinkInterfaceStatusError
				if recoveringError {
					update.ExpectedStatus = &nvlifc.Status
				}
				_, serr = nvlifcDAO.Update(ctx, nil, update)
				if serr != nil && (!recoveringError || serr != cdb.ErrDoesNotExist) {
					slogger.Error().Err(serr).Str("NVLink Interface ID", nvlifc.ID.String()).Msg("Failed to update NVLink Interface, DB error")
				}
			}
		}

		// With an empty or synced NVLink config, queue a Deleting row after the stale-inventory
		// window if Site no longer lists its GPU and partition or a live row already represents that pair.
		if isNVLinkConfigStatusEmpty || isNVLinkConfigSynced {
			for _, nvlifc := range deletingNVLinkInterfaces {
				if site.IsTimeWithinStaleInventoryThreshold(nvlifc.Updated) {
					continue
				}

				if reportedWithoutLiveRow[nvLinkBinding{nvlifc.NVLinkLogicalPartitionID.String(), nvlifc.DeviceInstance}] {
					continue
				}
				nvLinkInterfacesToDelete = append(nvLinkInterfacesToDelete, nvlifc)
			}
		}

		// Verify if Instance's metadata update required, if yes trigger `UpdateInstance` workflow
		if controllerInstance.Metadata != nil {
			triggerInstanceMetadataUpdate := false

			if instance.Name != controllerInstance.Metadata.Name {
				triggerInstanceMetadataUpdate = true
			}

			if instance.Description != nil && *instance.Description != controllerInstance.Metadata.Description {
				triggerInstanceMetadataUpdate = true
			}

			if controllerInstance.Metadata.Labels != nil && instance.Labels != nil {
				if len(instance.Labels) != len(controllerInstance.Metadata.Labels) {
					triggerInstanceMetadataUpdate = true
				} else {
					// Verify if each label matches with Instance in cloud
					for _, label := range controllerInstance.Metadata.Labels {
						if label != nil {
							// case1: Key not found
							_, ok := instance.Labels[label.Key]
							if !ok {
								triggerInstanceMetadataUpdate = true
								break
							}

							// case2: Value isn't matching
							if label.Value != nil {
								if instance.Labels[label.Key] != *label.Value {
									triggerInstanceMetadataUpdate = true
									break
								}
							}
						}
					}
				}
			}

			// Trigger update instance metadata workflow
			if triggerInstanceMetadataUpdate {
				_ = mi.UpdateInstanceMetadata(ctx, siteID, tc, instance.ID, controllerInstance)
			}
		}
	}

	// Process Instances that were not found
	instancesToTerminate := []*cdbm.Instance{}

	// If inventory paging is enabled, we only need to do this once and we do it on the last page
	if util.ShouldReconcileDeletions(instanceInventory.GetInventoryPage()) {
		// REST sets the controller Instance ID to the Instance ID, so unreported IDs are normally
		// the missing Instances. Only these are loaded in full, then checked by controller Instance ID.
		unreportedInstanceIDs := []uuid.UUID{}
		for _, instanceID := range siteInstanceIDs {
			if !reportedInstanceIDMap[instanceID] {
				unreportedInstanceIDs = append(unreportedInstanceIDs, instanceID)
			}
		}

		if len(unreportedInstanceIDs) > 0 {
			unreportedInstances, _, serr := instanceDAO.GetAll(ctx, nil, cdbm.InstanceFilterInput{InstanceIDs: unreportedInstanceIDs}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
			if serr != nil {
				logger.Error().Err(serr).Msg("failed to get unreported Instances from DB")
				return nil, serr
			}

			for i := range unreportedInstances {
				instance := &unreportedInstances[i]
				// Additional check if controller Instance ID != Instance ID
				if instance.ControllerInstanceID != nil && reportedInstanceIDMap[*instance.ControllerInstanceID] {
					continue
				}

				// The Instance was not found in the Instance Inventory, so add it to list of Instances to potentially terminate
				instancesToTerminate = append(instancesToTerminate, instance)
			}
		}
	}

	// Loop through and remove controller Instance ID from Instances that were not found
	// Ignore errors as next Inventory update will process them
	for _, instance := range instancesToTerminate {
		slogger := logger.With().Str("Instance ID", instance.ID.String()).Logger()

		// An Instance created within the inventory interval can be absent from an inventory the Site
		// collected before it existed. Created, unlike Updated, is not refreshed by repeated requests.
		if site.IsTimeWithinStaleInventoryThreshold(instance.Created) {
			continue
		}

		// If the Instance was terminating, we can proceed with removing it from the DB
		if instance.Status == cdbm.InstanceStatusTerminating {
			tx, err := cdb.BeginTx(ctx, mi.dbSession, &sql.TxOptions{})
			if err != nil {
				slogger.Error().Err(err).Msg("failed to start transaction")
				return nil, err
			}

			serr := mi.deleteInstanceFromDB(ctx, tx, instance, logger)
			if serr != nil {
				slogger.Error().Err(serr).Msg("failed to delete Instance from DB")
				terr := tx.Rollback()
				if terr != nil {
					slogger.Error().Err(terr).Msg("failed to rollback transaction")
				}
			} else {
				err = tx.Commit()
				if err != nil {
					slogger.Error().Err(err).Msg("error committing Instance delete transaction to DB")
				} else {
					// Add delete lifecycle event for metrics
					slogger.Info().Msg("recording instance delete lifecycle event")
					instanceLifecycleEvents = append(instanceLifecycleEvents, cwm.InventoryObjectLifecycleEvent{ObjectID: instance.ID, Deleted: cwutil.GetPtr(time.Now())})
				}
			}
		} else if instance.ControllerInstanceID != nil {
			status := cdbm.InstanceStatusError
			statusMessage := "Instance is missing on Site"

			// Leave orderBy as nil as the result is sorted by created timestamp by default
			if status == instance.Status {
				latestsd, _, serr := sdDAO.GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{instance.ID.String()}}, cdbp.PageInput{Limit: cwutil.GetPtr(1)})
				if serr != nil {
					slogger.Error().Err(serr).Msg("failed to retrieve latest Status Detail for Instance")
					continue
				}

				if len(latestsd) > 0 && latestsd[0].Message != nil && *latestsd[0].Message == statusMessage {
					continue
				}
			}

			// Set isMissingOnSite flag to true and update status/create status detail, user can decide on deletion
			_, serr := instanceDAO.Update(ctx, nil, cdbm.InstanceUpdateInput{InstanceID: instance.ID, InstanceUpdateCommonInput: cdbm.InstanceUpdateCommonInput{IsMissingOnSite: cwutil.GetPtr(true)}})
			if serr != nil {
				// Log error and continue
				slogger.Error().Err(serr).Msg("failed to set missing on Site flag in DB")
			}

			// Only raise error Instance was created on Site and was created more than 5 minutes ago
			serr = mi.updateInstanceStatusInDB(ctx, nil, instance.ID, &status, &statusMessage, nil)
			if serr != nil {
				// Log error and continue
				slogger.Error().Err(serr).Msg("failed to update status and/or create Status Detail in DB")
			}
		}
	}

	// Delete eligible Interfaces which are in Deleting state
	if len(ethernetInterfacesToDelete) > 0 {
		interfaceDAO := cdbm.NewInterfaceDAO(mi.dbSession)
		for _, ifc := range ethernetInterfacesToDelete {
			serr := interfaceDAO.Delete(ctx, nil, ifc.ID)
			if serr != nil {
				logger.Error().Err(serr).Str("Interface ID", ifc.ID.String()).Msg("Failed to delete Interface, DB error")
			}
		}
	}

	// Delete eligible InfiniBand Interfaces which are in Deleting state
	if len(infiniBandInterfacesToDelete) > 0 {
		ibifcDAO := cdbm.NewInfiniBandInterfaceDAO(mi.dbSession)
		for _, ibfc := range infiniBandInterfacesToDelete {
			serr := ibifcDAO.Delete(ctx, nil, ibfc.ID)
			if serr != nil {
				logger.Error().Err(serr).Str("InfiniBand Interface ID", ibfc.ID.String()).Msg("Failed to delete InfiniBand Interface, DB error")
			}
		}
	}

	// Delete eligible SpectrumX Attachments which are in Deleting state
	if len(spectrumXAttachmentsToDelete) > 0 {
		sxaDeleteDAO := cdbm.NewSpectrumXAttachmentDAO(mi.dbSession)
		for _, sxa := range spectrumXAttachmentsToDelete {
			serr := sxaDeleteDAO.Delete(ctx, nil, sxa.ID)
			if serr != nil {
				logger.Error().Err(serr).Str("SpectrumX Attachment ID", sxa.ID.String()).Msg("Failed to delete SpectrumX Attachment, DB error")
			}
		}
	}

	// Delete eligible NVLink Interfaces which are in Deleting state
	if len(nvLinkInterfacesToDelete) > 0 {
		for _, nvlifc := range nvLinkInterfacesToDelete {
			serr := nvlifcDAO.Delete(ctx, nil, nvlifc.ID)
			if serr != nil {
				logger.Error().Err(serr).Str("NVLink Interface ID", nvlifc.ID.String()).Msg("Failed to delete NVLink Interface, DB error")
			}
		}
	}

	return instanceLifecycleEvents, nil
}

// createOrUpdateDpuExtensionServiceDeploymentFromSite recovers a deployment reported
// for an existing Instance. Site inventory owns deployment status, but the referenced
// service, version, Site, and Tenant must already agree with REST state. A non-nil tx
// runs the recovery in the caller's transaction.
func (mi ManageInstance) createOrUpdateDpuExtensionServiceDeploymentFromSite(
	ctx context.Context,
	tx *cdb.Tx,
	site *cdbm.Site,
	instance *cdbm.Instance,
	reported *corev1.InstanceDpuExtensionServiceStatus,
	status string,
	serviceVpcIDs cdbm.DpuExtensionServiceVpcIDs,
) (*cdbm.DpuExtensionServiceDeployment, error) {
	logger := log.With().
		Str("Activity", "UpdateInstancesInDB").
		Str("Site ID", site.ID.String()).
		Str("Instance ID", instance.ID.String()).
		Logger()

	serviceID, err := uuid.Parse(reported.GetServiceId())
	if err != nil {
		logger.Warn().Msgf("unable to recover DPU Extension Service Deployment: failed to parse service ID, not a valid UUID %s", reported.GetServiceId())
		return nil, nil
	}
	version := reported.GetVersion()
	if version == "" {
		logger.Warn().Str("DPU Extension Service ID", serviceID.String()).
			Msg("unable to recover DPU Extension Service Deployment: reported version is empty")
		return nil, nil
	}

	logger = logger.With().
		Str("DPU Extension Service ID", serviceID.String()).
		Str("Version", version).
		Logger()

	recoverInTx := func(tx *cdb.Tx) (*cdbm.DpuExtensionServiceDeployment, error) {
		// Instance updates write the Instance before reconciling deployments. Taking
		// the same row lock prevents inventory recovery from racing an API update,
		// and serializes recoveries for this Instance.
		lockedInstance, lockErr := cdbm.NewInstanceDAO(mi.dbSession).GetByID(ctx, tx, instance.ID, nil, true)
		if lockErr != nil {
			if lockErr == cdb.ErrDoesNotExist {
				logger.Warn().Msg("unable to recover DPU Extension Service Deployment: Instance was not found")
				return nil, nil
			}
			return nil, fmt.Errorf("unable to recover DPU Extension Service Deployment: failed to lock Instance, DB error: %w", lockErr)
		}
		if lockedInstance.SiteID != site.ID {
			logger.Warn().Msg("unable to recover DPU Extension Service Deployment: Instance belongs to a different Site")
			return nil, nil
		}

		service, serviceErr := cdbm.NewDpuExtensionServiceDAO(mi.dbSession).GetByID(ctx, tx, serviceID, nil)
		if serviceErr != nil {
			if serviceErr == cdb.ErrDoesNotExist {
				logger.Warn().Msg("unable to recover DPU Extension Service Deployment: service was not found")
				return nil, nil
			}
			return nil, fmt.Errorf("unable to recover DPU Extension Service Deployment: failed to retrieve service, DB error: %w", serviceErr)
		}
		if service.SiteID != site.ID || service.TenantID != lockedInstance.TenantID {
			logger.Warn().Msg("unable to recover DPU Extension Service Deployment: service ownership or Site differs from Instance")
			return nil, nil
		}
		if !slices.Contains(service.ActiveVersions, version) {
			logger.Warn().Msg("unable to recover DPU Extension Service Deployment: reported version is not active")
			return nil, nil
		}

		deploymentDAO := cdbm.NewDpuExtensionServiceDeploymentDAO(mi.dbSession)
		matches, _, queryErr := deploymentDAO.GetAll(
			ctx,
			tx,
			cdbm.DpuExtensionServiceDeploymentFilterInput{
				InstanceIDs:            []uuid.UUID{instance.ID},
				SiteIDs:                []uuid.UUID{site.ID},
				TenantIDs:              []uuid.UUID{lockedInstance.TenantID},
				DpuExtensionServiceIDs: []uuid.UUID{serviceID},
				Versions:               []string{version},
				IncludeDeleted:         true,
			},
			cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		if queryErr != nil {
			return nil, fmt.Errorf("unable to recover DPU Extension Service Deployment: failed to retrieve deployment, DB error: %w", queryErr)
		}

		var active *cdbm.DpuExtensionServiceDeployment
		var deleted *cdbm.DpuExtensionServiceDeployment
		for i := range matches {
			deployment := &matches[i]
			if deployment.Deleted == nil {
				active = deployment
				break
			}
			if deleted == nil || deployment.Deleted.After(*deleted.Deleted) {
				deleted = deployment
			}
		}
		if active != nil {
			return active, nil
		}
		if deleted != nil {
			if site.IsTimeWithinStaleInventoryThreshold(*deleted.Deleted) {
				logger.Info().Msg("not undeleting DPU Extension Service Deployment yet because it was deleted within the inventory staleness window")
				return nil, nil
			}
			restored, clearErr := deploymentDAO.Clear(ctx, tx, cdbm.DpuExtensionServiceDeploymentClearInput{
				DpuExtensionServiceDeploymentID: deleted.ID,
				Deleted:                         true,
			})
			if clearErr != nil {
				return nil, fmt.Errorf("unable to recover DPU Extension Service Deployment: failed to undelete deployment, DB error: %w", clearErr)
			}
			if restored.Status == status && slices.Equal(restored.ServiceVpcIDs, serviceVpcIDs) {
				return restored, nil
			}
			updated, updateErr := deploymentDAO.Update(ctx, tx, cdbm.DpuExtensionServiceDeploymentUpdateInput{
				DpuExtensionServiceDeploymentID: restored.ID,
				Status:                          &status,
				ServiceVpcIDs:                   &serviceVpcIDs,
			})
			if updateErr != nil {
				return nil, fmt.Errorf("unable to recover DPU Extension Service Deployment: failed to refresh deployment status, DB error: %w", updateErr)
			}
			return updated, nil
		}

		created, createErr := deploymentDAO.Create(ctx, tx, cdbm.DpuExtensionServiceDeploymentCreateInput{
			SiteID:                site.ID,
			TenantID:              lockedInstance.TenantID,
			InstanceID:            instance.ID,
			DpuExtensionServiceID: serviceID,
			Version:               version,
			ServiceVpcIDs:         serviceVpcIDs,
			Status:                status,
			CreatedBy:             lockedInstance.CreatedBy,
		})
		if createErr != nil {
			return nil, fmt.Errorf("unable to recover DPU Extension Service Deployment: failed to create deployment, DB error: %w", createErr)
		}
		return created, nil
	}
	if tx != nil {
		return recoverInTx(tx)
	}
	return cdb.WithTxResult(ctx, mi.dbSession, recoverInTx)
}

// createOrUpdateInfiniBandInterfaceFromSite recovers an InfiniBand Interface the Site reports
// for an existing Instance. Its InfiniBand Partition must exist on the Instance's Site and belong
// to its Tenant, in any status, since the Site can report an Interface before Partition inventory
// promotes a Pending Partition. Returns nil when skipped. A non-nil tx runs the
// recovery in the caller's transaction.
func (mi ManageInstance) createOrUpdateInfiniBandInterfaceFromSite(
	ctx context.Context,
	tx *cdb.Tx,
	site *cdbm.Site,
	instance *cdbm.Instance,
	interfaceConfig *corev1.InstanceIBInterfaceConfig,
) (*cdbm.InfiniBandInterface, error) {
	logger := log.With().
		Str("Activity", "UpdateInstancesInDB").
		Str("Site ID", site.ID.String()).
		Str("Instance ID", instance.ID.String()).
		Logger()

	// The Site names Partitions by Controller IB Partition ID, which is resolved below.
	controllerPartitionID, err := uuid.Parse(interfaceConfig.GetIbPartitionId().GetValue())
	if err != nil {
		logger.Warn().Msgf("unable to recover InfiniBand Interface: failed to parse InfiniBand Partition ID, not a valid UUID %s", interfaceConfig.GetIbPartitionId().GetValue())
		return nil, nil
	}

	input := cdbm.InfiniBandInterfaceCreateInput{
		InstanceID:     instance.ID,
		SiteID:         site.ID,
		Device:         interfaceConfig.GetDevice(),
		Vendor:         interfaceConfig.Vendor,
		DeviceInstance: int(interfaceConfig.GetDeviceInstance()),
		IsPhysical:     interfaceConfig.GetFunctionType() == corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
		Status:         cdbm.InfiniBandInterfaceStatusPending,
	}
	if !input.IsPhysical && interfaceConfig.VirtualFunctionId != nil {
		input.VirtualFunctionID = cwutil.GetPtr(int(interfaceConfig.GetVirtualFunctionId()))
	}

	logger = logger.With().
		Str("Controller IB Partition ID", controllerPartitionID.String()).
		Str("Device", input.Device).
		Int("Device Instance", input.DeviceInstance).
		Logger()

	recoverInTx := func(tx *cdb.Tx) (*cdbm.InfiniBandInterface, error) {
		// Instance updates write the Instance before changing its InfiniBand Interfaces. Taking
		// the same row lock keeps recovery from racing an update and serializes recoveries.
		lockedInstance, lockErr := cdbm.NewInstanceDAO(mi.dbSession).GetByID(ctx, tx, instance.ID, nil, true)
		if lockErr != nil {
			if lockErr == cdb.ErrDoesNotExist {
				logger.Warn().Msg("unable to recover InfiniBand Interface: Instance was not found")
				return nil, nil
			}
			return nil, fmt.Errorf("unable to recover InfiniBand Interface: failed to lock Instance, DB error: %w", lockErr)
		}
		if lockedInstance.SiteID != site.ID {
			logger.Warn().Msg("unable to recover InfiniBand Interface: Instance belongs to a different Site")
			return nil, nil
		}

		partitions, _, perr := cdbm.NewInfiniBandPartitionDAO(mi.dbSession).GetAll(ctx, tx, cdbm.InfiniBandPartitionFilterInput{
			ControllerIBPartitionIDs: []uuid.UUID{controllerPartitionID},
			SiteIDs:                  []uuid.UUID{site.ID},
		}, cdbp.PageInput{Limit: cwutil.GetPtr(1)}, nil)
		if perr != nil {
			return nil, fmt.Errorf("unable to recover InfiniBand Interface: failed to retrieve InfiniBand Partition, DB error: %w", perr)
		}
		if len(partitions) == 0 {
			// The InfiniBand Partition inventory activity creates a missing Partition, so retry next inventory.
			logger.Warn().Msg("unable to recover InfiniBand Interface: no InfiniBand Partition was found for Controller IB Partition ID")
			return nil, nil
		}
		partition := &partitions[0]
		if partition.TenantID != lockedInstance.TenantID {
			logger.Warn().Msg("unable to recover InfiniBand Interface: InfiniBand Partition belongs to a different Tenant")
			return nil, nil
		}
		input.InfiniBandPartitionID = partition.ID

		ibifcDAO := cdbm.NewInfiniBandInterfaceDAO(mi.dbSession)
		ibifcs, _, serr := ibifcDAO.GetAll(ctx, tx, cdbm.InfiniBandInterfaceFilterInput{
			InstanceIDs:            []uuid.UUID{instance.ID},
			InfiniBandPartitionIDs: []uuid.UUID{input.InfiniBandPartitionID},
			Devices:                []string{input.Device},
			IsPhysical:             &input.IsPhysical,
			IncludeDeleted:         true,
		}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
		if serr != nil {
			return nil, fmt.Errorf("unable to recover InfiniBand Interface: failed to retrieve InfiniBand Interfaces, DB error: %w", serr)
		}

		// A non-Deleting active row takes precedence over a Deleting duplicate of the same identity.
		var active, deleted *cdbm.InfiniBandInterface
		for i := range ibifcs {
			ibifc := &ibifcs[i]
			// The filter has no device instance, so compare it here.
			if ibifc.DeviceInstance != input.DeviceInstance {
				continue
			}
			// Core reports no virtual function ID, while REST-created virtual Interfaces store one,
			// so compare it only when the Site reports it.
			if input.VirtualFunctionID != nil && !util.PtrsEqual(ibifc.VirtualFunctionID, input.VirtualFunctionID) {
				continue
			}
			if ibifc.Deleted == nil {
				if active == nil || active.Status == cdbm.InfiniBandInterfaceStatusDeleting {
					active = ibifc
				}
				continue
			}
			if deleted == nil || ibifc.Deleted.After(*deleted.Deleted) {
				deleted = ibifc
			}
		}
		// Until the Site applies an update, its config still lists the InfiniBand Interface the
		// update is removing. Returning that row would let the caller flip it back to Ready.
		// Interfaces with another identity on the same Instance do not block recovery.
		if active != nil && active.Status == cdbm.InfiniBandInterfaceStatusDeleting {
			logger.Info().Msg("not recovering InfiniBand Interface because an Instance update is removing it")
			return nil, nil
		}
		if active != nil {
			return active, nil
		}
		if deleted != nil {
			if site.IsTimeWithinStaleInventoryThreshold(*deleted.Deleted) {
				logger.Info().Msg("not undeleting InfiniBand Interface yet because it was deleted within the inventory staleness window")
				return nil, nil
			}
			// Inventory refills the GUIDs from the Site's current status. Vendor is not part of the
			// identity, so it takes the reported value or is cleared when the Site omits it.
			_, clearErr := ibifcDAO.Clear(ctx, tx, cdbm.InfiniBandInterfaceClearInput{
				InfiniBandInterfaceID: deleted.ID,
				Vendor:                input.Vendor == nil,
				PhysicalGUID:          true,
				GUID:                  true,
				Deleted:               true,
			})
			if clearErr != nil {
				return nil, fmt.Errorf("unable to recover InfiniBand Interface: failed to undelete InfiniBand Interface, DB error: %w", clearErr)
			}
			// Inventory deletes InfiniBand Interfaces from Deleting, which would queue the row for deletion again.
			restored, updateErr := ibifcDAO.Update(ctx, tx, cdbm.InfiniBandInterfaceUpdateInput{
				InfiniBandInterfaceID: deleted.ID,
				Vendor:                input.Vendor,
				Status:                cwutil.GetPtr(cdbm.InfiniBandInterfaceStatusPending),
			})
			if updateErr != nil {
				return nil, fmt.Errorf("unable to recover InfiniBand Interface: failed to reset InfiniBand Interface status, DB error: %w", updateErr)
			}
			logger.Info().Str("InfiniBand Interface ID", restored.ID.String()).Msg("undeleted InfiniBand Interface from Site inventory")
			return restored, nil
		}

		input.CreatedBy = lockedInstance.CreatedBy
		created, createErr := ibifcDAO.Create(ctx, tx, input)
		if createErr != nil {
			return nil, fmt.Errorf("unable to recover InfiniBand Interface: failed to create InfiniBand Interface, DB error: %w", createErr)
		}
		logger.Info().Str("InfiniBand Interface ID", created.ID.String()).Msg("created InfiniBand Interface from Site inventory")
		return created, nil
	}
	if tx != nil {
		return recoverInTx(tx)
	}
	return cdb.WithTxResult(ctx, mi.dbSession, recoverInTx)
}

// createOrUpdateInterfaceFromSite recovers an Interface the Site reports for an existing
// Instance. The Interface's Subnet, VPC Prefix, or VPC must belong to the Instance's Site.
// A Subnet must also belong to the Instance's Tenant and VPC, while a VPC Prefix or VPC may
// belong to another Tenant, as REST allows for cross-Tenant Interfaces. Returns nil when skipped.
// A non-nil tx runs the recovery in the caller's transaction.
func (mi ManageInstance) createOrUpdateInterfaceFromSite(
	ctx context.Context,
	tx *cdb.Tx,
	site *cdbm.Site,
	instance *cdbm.Instance,
	interfaceConfig *corev1.InstanceInterfaceConfig,
) (*cdbm.Interface, error) {
	logger := log.With().
		Str("Activity", "UpdateInstancesInDB").
		Str("Site ID", site.ID.String()).
		Str("Instance ID", instance.ID.String()).
		Logger()

	ifc, err := siteInterfaceFromProto(interfaceConfig)
	if err != nil {
		logger.Warn().Msgf("unable to recover Interface: %s", err)
		return nil, nil
	}
	input := &ifc.input
	input.InstanceID = instance.ID

	recoverInTx := func(tx *cdb.Tx) (*cdbm.Interface, error) {
		// Instance updates write the Instance before changing its Interfaces. Taking the same
		// row lock keeps recovery from racing an update and serializes recoveries.
		lockedInstance, lockErr := cdbm.NewInstanceDAO(mi.dbSession).GetByID(ctx, tx, instance.ID, nil, true)
		if lockErr != nil {
			if lockErr == cdb.ErrDoesNotExist {
				logger.Warn().Msg("unable to recover Interface: Instance was not found")
				return nil, nil
			}
			return nil, fmt.Errorf("unable to recover Interface: failed to lock Instance, DB error: %w", lockErr)
		}
		if lockedInstance.SiteID != site.ID {
			logger.Warn().Msg("unable to recover Interface: Instance belongs to a different Site")
			return nil, nil
		}
		if lockedInstance.AutoNetwork {
			logger.Warn().Msg("unable to recover Interface: Instance uses an automatic network, which REST stores without Interfaces")
			return nil, nil
		}

		vpcID, reason, rerr := mi.resolveSiteInterfaceNetwork(ctx, tx, site.ID, lockedInstance.TenantID, ifc)
		if rerr != nil {
			return nil, fmt.Errorf("unable to recover Interface: %w", rerr)
		}
		if vpcID == nil {
			logger.Warn().Msgf("unable to recover Interface: %s", reason)
			return nil, nil
		}
		// REST requires Subnet Interfaces to use the Instance VPC.
		if input.SubnetID != nil && *vpcID != lockedInstance.VpcID {
			logger.Warn().Msgf("unable to recover Interface: Subnet for Segment %s belongs to a different VPC than the Instance", ifc.segmentID)
			return nil, nil
		}

		// Subnet Interfaces match by Subnet alone, so only those rows are loaded for them.
		interfaceDAO := cdbm.NewInterfaceDAO(mi.dbSession)
		interfaces, _, serr := interfaceDAO.GetAll(ctx, tx, cdbm.InterfaceFilterInput{
			InstanceIDs:    []uuid.UUID{instance.ID},
			SubnetID:       input.SubnetID,
			IncludeDeleted: true,
		}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
		if serr != nil {
			return nil, fmt.Errorf("unable to recover Interface: failed to retrieve Interfaces, DB error: %w", serr)
		}

		// Like siteInterfaceKey, identify Subnet and device-less VPC selection Interfaces by their
		// network alone. Inventory also stores the device and virtual function ID the Site reports,
		// so compare those only when the Site config sets them.
		var active, deleted *cdbm.Interface
		// REST stores a device-less virtual function without the ID Core allocates.
		var unassigned []*cdbm.Interface
		for i := range interfaces {
			ifc := &interfaces[i]
			if !util.PtrsEqual(ifc.SubnetID, input.SubnetID) || !util.PtrsEqual(ifc.VpcID, input.VpcID) {
				continue
			}
			// A VPC selection also stores its resolved VPC Prefix, so only a VPC Prefix Interface
			// is identified by it.
			if input.VpcPrefixID != nil && !util.PtrsEqual(ifc.VpcPrefixID, input.VpcPrefixID) {
				continue
			}
			if input.SubnetID == nil && (input.VpcID == nil || input.Device != nil) {
				if input.Device != nil && (!util.PtrsEqual(ifc.Device, input.Device) || !util.PtrsEqual(ifc.DeviceInstance, input.DeviceInstance)) {
					continue
				}
				if ifc.IsPhysical != input.IsPhysical {
					continue
				}
				if input.VirtualFunctionID != nil && !util.PtrsEqual(ifc.VirtualFunctionID, input.VirtualFunctionID) {
					if ifc.VirtualFunctionID == nil && ifc.Deleted == nil {
						unassigned = append(unassigned, ifc)
					}
					continue
				}
			}
			if ifc.Deleted == nil {
				// Prefer an active entry an Instance update is not removing.
				if active == nil || active.Status == cdbm.InterfaceStatusDeleting {
					active = ifc
				}
				continue
			}
			if deleted == nil || ifc.Deleted.After(*deleted.Deleted) {
				deleted = ifc
			}
		}
		if active != nil {
			// Until the Site applies an update, its config still lists the Interface the update
			// is removing. Reconciling it would move the entry back to Ready.
			if active.Status == cdbm.InterfaceStatusDeleting {
				logger.Info().Str("Interface ID", active.ID.String()).Msg("not recovering Interface because an Instance update is removing it")
				return nil, nil
			}
			return active, nil
		}
		reusable := slices.DeleteFunc(slices.Clone(unassigned), func(ifc *cdbm.Interface) bool {
			return ifc.Status == cdbm.InterfaceStatusDeleting
		})
		switch {
		case len(reusable) > 1:
			logger.Warn().Msg("unable to recover Interface: more than one Interface without a virtual function ID could be this one")
			return nil, nil
		case len(reusable) == 1:
			updated, updateErr := interfaceDAO.Update(ctx, tx, cdbm.InterfaceUpdateInput{
				InterfaceID:       reusable[0].ID,
				VirtualFunctionID: input.VirtualFunctionID,
			})
			if updateErr != nil {
				return nil, fmt.Errorf("unable to recover Interface: failed to set virtual function ID, DB error: %w", updateErr)
			}
			return updated, nil
		case len(unassigned) > 0:
			logger.Info().Str("Interface ID", unassigned[0].ID.String()).Msg("not recovering Interface because an Instance update is removing it")
			return nil, nil
		}
		if deleted != nil {
			if site.IsTimeWithinStaleInventoryThreshold(*deleted.Deleted) {
				logger.Info().Msg("not undeleting Interface yet because it was deleted within the inventory staleness window")
				return nil, nil
			}
			// Reset what the deleted entry last observed or was configured with, so it does not
			// outlive the undelete when this pass does not reconcile the Interface's status. A VPC
			// selection resolves its VPC Prefix again, while a VPC Prefix Interface is matched by it.
			_, clearErr := interfaceDAO.Clear(ctx, tx, cdbm.InterfaceClearInput{
				InterfaceID:          deleted.ID,
				Deleted:              true,
				VpcPrefixID:          input.VpcID != nil,
				SecondaryVpcPrefixID: true,
				MacAddress:           true,
				Device:               input.Device == nil,
				DeviceInstance:       input.DeviceInstance == nil,
				VirtualFunctionID:    input.VirtualFunctionID == nil,
				RequestedIpAddress:   input.RequestedIpAddress == nil,
				InlineRoutingProfile: input.InlineRoutingProfile == nil,
			})
			if clearErr != nil {
				return nil, fmt.Errorf("unable to recover Interface: failed to undelete Interface, DB error: %w", clearErr)
			}
			// Inventory deletes Interfaces from Deleting, which would queue the row for deletion again.
			// Subnet and device-less VPC selection matches ignore the function type, so write the
			// reported one.
			restored, updateErr := interfaceDAO.Update(ctx, tx, cdbm.InterfaceUpdateInput{
				InterfaceID:          deleted.ID,
				Status:               cwutil.GetPtr(cdbm.InterfaceStatusPending),
				VpcIPFamilyMode:      input.VpcIPFamilyMode,
				Device:               input.Device,
				DeviceInstance:       input.DeviceInstance,
				IsPhysical:           &input.IsPhysical,
				VirtualFunctionID:    input.VirtualFunctionID,
				RequestedIpAddress:   input.RequestedIpAddress,
				InlineRoutingProfile: input.InlineRoutingProfile,
				IpAddresses:          []string{},
				IPPrefixes:           []string{},
			})
			if updateErr != nil {
				return nil, fmt.Errorf("unable to recover Interface: failed to reset Interface status, DB error: %w", updateErr)
			}
			logger.Info().Str("Interface ID", restored.ID.String()).Msg("undeleted Interface from Site inventory")
			return restored, nil
		}

		input.CreatedBy = lockedInstance.CreatedBy
		created, createErr := interfaceDAO.Create(ctx, tx, *input)
		if createErr != nil {
			return nil, fmt.Errorf("unable to recover Interface: failed to create Interface, DB error: %w", createErr)
		}
		logger.Info().Str("Interface ID", created.ID.String()).Msg("created Interface from Site inventory")
		return created, nil
	}
	if tx != nil {
		return recoverInTx(tx)
	}
	return cdb.WithTxResult(ctx, mi.dbSession, recoverInTx)
}

// createOrUpdateSpectrumXAttachmentFromSite recovers a SpectrumX Attachment the Site reports
// for an existing Instance. Its SpectrumX Partition must exist on the Instance's Site and belong
// to its Tenant, in any status, since the Site can report an attachment before Partition
// inventory promotes a Pending Partition. Returns nil when skipped. A non-nil tx runs the
// recovery in the caller's transaction.
func (mi ManageInstance) createOrUpdateSpectrumXAttachmentFromSite(
	ctx context.Context,
	tx *cdb.Tx,
	site *cdbm.Site,
	instance *cdbm.Instance,
	attachmentConfig *corev1.InstanceSpxAttachment,
) (*cdbm.SpectrumXAttachment, error) {
	logger := log.With().
		Str("Activity", "UpdateInstancesInDB").
		Str("Site ID", site.ID.String()).
		Str("Instance ID", instance.ID.String()).
		Logger()

	// SpectrumX Partition IDs are shared with the Site.
	_, err := uuid.Parse(attachmentConfig.GetSpxPartitionId().GetValue())
	if err != nil {
		logger.Warn().Msgf("unable to recover SpectrumX Attachment: failed to parse SpectrumX Partition ID, not a valid UUID %s", attachmentConfig.GetSpxPartitionId().GetValue())
		return nil, nil
	}
	reported := cdbm.SpectrumXAttachment{}
	reported.FromProto(attachmentConfig)
	if reported.AttachmentType == "" {
		logger.Warn().Msgf("unable to recover SpectrumX Attachment: unsupported attachment type %s", attachmentConfig.GetAttachmentType())
		return nil, nil
	}

	logger = logger.With().
		Str("SpectrumX Partition ID", reported.SpectrumXPartitionID.String()).
		Str("Device", reported.Device).
		Int("Device Instance", reported.DeviceInstance).
		Str("Attachment Type", string(reported.AttachmentType)).
		Logger()

	recoverInTx := func(tx *cdb.Tx) (*cdbm.SpectrumXAttachment, error) {
		// Instance updates write the Instance before changing its SpectrumX Attachments. Taking
		// the same row lock keeps recovery from racing an update and serializes recoveries.
		lockedInstance, lockErr := cdbm.NewInstanceDAO(mi.dbSession).GetByID(ctx, tx, instance.ID, nil, true)
		if lockErr != nil {
			if lockErr == cdb.ErrDoesNotExist {
				logger.Warn().Msg("unable to recover SpectrumX Attachment: Instance was not found")
				return nil, nil
			}
			return nil, fmt.Errorf("unable to recover SpectrumX Attachment: failed to lock Instance, DB error: %w", lockErr)
		}
		if lockedInstance.SiteID != site.ID {
			logger.Warn().Msg("unable to recover SpectrumX Attachment: Instance belongs to a different Site")
			return nil, nil
		}

		partition, perr := cdbm.NewSpectrumXPartitionDAO(mi.dbSession).Get(ctx, tx, reported.SpectrumXPartitionID, nil)
		if perr != nil {
			if perr == cdb.ErrDoesNotExist {
				logger.Warn().Msg("unable to recover SpectrumX Attachment: SpectrumX Partition was not found")
				return nil, nil
			}
			return nil, fmt.Errorf("unable to recover SpectrumX Attachment: failed to retrieve SpectrumX Partition, DB error: %w", perr)
		}
		if partition.SiteID != site.ID || partition.TenantID != lockedInstance.TenantID {
			logger.Warn().Msg("unable to recover SpectrumX Attachment: SpectrumX Partition ownership or Site differs from Instance")
			return nil, nil
		}

		sxaDAO := cdbm.NewSpectrumXAttachmentDAO(mi.dbSession)
		sxas, _, serr := sxaDAO.GetAll(ctx, tx, cdbm.SpectrumXAttachmentFilterInput{
			InstanceIDs:           []uuid.UUID{instance.ID},
			SpectrumXPartitionIDs: []uuid.UUID{partition.ID},
			Devices:               []string{reported.Device},
			AttachmentTypes:       []string{string(reported.AttachmentType)},
			IncludeDeleted:        true,
		}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
		if serr != nil {
			return nil, fmt.Errorf("unable to recover SpectrumX Attachment: failed to retrieve SpectrumX Attachments, DB error: %w", serr)
		}
		// A non-Deleting active row takes precedence over a Deleting duplicate of the same identity.
		var active, deleted *cdbm.SpectrumXAttachment
		for i := range sxas {
			sxa := &sxas[i]
			// The filter has no device instance, so compare it here.
			if sxa.DeviceInstance != reported.DeviceInstance {
				continue
			}
			if sxa.Deleted == nil {
				if active == nil || active.Status == cdbm.SpectrumXAttachmentStatusDeleting {
					active = sxa
				}
				continue
			}
			if deleted == nil || sxa.Deleted.After(*deleted.Deleted) {
				deleted = sxa
			}
		}
		// Until the Site applies an update, its config still lists the SpectrumX Attachment the
		// update is removing. Returning that row would let the caller flip it back to Ready.
		// Attachments with another identity on the same Instance do not block recovery.
		if active != nil && active.Status == cdbm.SpectrumXAttachmentStatusDeleting {
			logger.Info().Msg("not recovering SpectrumX Attachment because an Instance update is removing it")
			return nil, nil
		}
		if active != nil {
			return active, nil
		}
		if deleted != nil {
			if site.IsTimeWithinStaleInventoryThreshold(*deleted.Deleted) {
				logger.Info().Msg("not undeleting SpectrumX Attachment yet because it was deleted within the inventory staleness window")
				return nil, nil
			}
			// Inventory refills the Site-allocated MAC and IP addresses from the Site's status.
			// The VF and OVS metadata are not part of the identity, so the old row can hold values
			// the current config no longer has. They are taken from the reported config here,
			// since the caller only reconciles them when a matching status entry exists, and a
			// later Instance PATCH would otherwise send the stale values back to the Site.
			_, clearErr := sxaDAO.Clear(ctx, tx, cdbm.SpectrumXAttachmentClearInput{
				SpectrumXAttachmentID: deleted.ID,
				VirtualFunctionID:     reported.VirtualFunctionID == nil,
				MacAddress:            true,
				IPAddress:             true,
				OvnNetworkName:        reported.OvnNetworkName == nil,
				Deleted:               true,
			})
			if clearErr != nil {
				return nil, fmt.Errorf("unable to recover SpectrumX Attachment: failed to undelete SpectrumX Attachment, DB error: %w", clearErr)
			}
			// Inventory deletes SpectrumX Attachments from Deleting, which would queue the row for deletion again.
			restored, updateErr := sxaDAO.Update(ctx, tx, cdbm.SpectrumXAttachmentUpdateInput{
				SpectrumXAttachmentID: deleted.ID,
				VirtualFunctionID:     reported.VirtualFunctionID,
				BridgeName:            reported.BridgeName,
				OvnNetworkName:        reported.OvnNetworkName,
				Status:                cwutil.GetPtr(cdbm.SpectrumXAttachmentStatusPending),
			})
			if updateErr != nil {
				return nil, fmt.Errorf("unable to recover SpectrumX Attachment: failed to reset SpectrumX Attachment status, DB error: %w", updateErr)
			}
			logger.Info().Str("SpectrumX Attachment ID", restored.ID.String()).Msg("undeleted SpectrumX Attachment from Site inventory")
			return restored, nil
		}

		created, createErr := sxaDAO.Create(ctx, tx, cdbm.SpectrumXAttachmentCreateInput{
			InstanceID:           instance.ID,
			SiteID:               site.ID,
			SpectrumXPartitionID: reported.SpectrumXPartitionID,
			Device:               reported.Device,
			DeviceInstance:       reported.DeviceInstance,
			AttachmentType:       reported.AttachmentType,
			VirtualFunctionID:    reported.VirtualFunctionID,
			BridgeName:           reported.BridgeName,
			OvnNetworkName:       reported.OvnNetworkName,
			Status:               cdbm.SpectrumXAttachmentStatusPending,
			CreatedBy:            lockedInstance.CreatedBy,
		})
		if createErr != nil {
			return nil, fmt.Errorf("unable to recover SpectrumX Attachment: failed to create SpectrumX Attachment, DB error: %w", createErr)
		}
		logger.Info().Str("SpectrumX Attachment ID", created.ID.String()).Msg("created SpectrumX Attachment from Site inventory")
		return created, nil
	}
	if tx != nil {
		return recoverInTx(tx)
	}
	return cdb.WithTxResult(ctx, mi.dbSession, recoverInTx)
}

// createOrUpdateNVLinkInterfaceFromSite recovers an NVLink Interface the Site reports for an
// existing Instance. Its NVLink Logical Partition must exist on the Instance's Site and belong
// to its Tenant, in any status, since the Site can report a GPU before Partition inventory
// promotes a Pending Partition. Returns nil when skipped. A non-nil tx runs the
// recovery in the caller's transaction.
func (mi ManageInstance) createOrUpdateNVLinkInterfaceFromSite(
	ctx context.Context,
	tx *cdb.Tx,
	site *cdbm.Site,
	instance *cdbm.Instance,
	gpuConfig *corev1.InstanceNVLinkGpuConfig,
) (*cdbm.NVLinkInterface, error) {
	logger := log.With().
		Str("Activity", "UpdateInstancesInDB").
		Str("Site ID", site.ID.String()).
		Str("Instance ID", instance.ID.String()).
		Logger()

	// NVLink Logical Partition IDs are shared with the Site.
	partitionID, err := uuid.Parse(gpuConfig.GetLogicalPartitionId().GetValue())
	if err != nil {
		logger.Warn().Msgf("unable to recover NVLink Interface: failed to parse NVLink Logical Partition ID, not a valid UUID %s", gpuConfig.GetLogicalPartitionId().GetValue())
		return nil, nil
	}
	deviceInstance := int(gpuConfig.GetDeviceInstance())

	logger = logger.With().
		Str("NVLink Logical Partition ID", partitionID.String()).
		Int("Device Instance", deviceInstance).
		Logger()

	recoverInTx := func(tx *cdb.Tx) (*cdbm.NVLinkInterface, error) {
		// Instance updates write the Instance before changing its NVLink Interfaces. Taking the
		// same row lock keeps recovery from racing an update and serializes recoveries.
		lockedInstance, lockErr := cdbm.NewInstanceDAO(mi.dbSession).GetByID(ctx, tx, instance.ID, nil, true)
		if lockErr != nil {
			if lockErr == cdb.ErrDoesNotExist {
				logger.Warn().Msg("unable to recover NVLink Interface: Instance was not found")
				return nil, nil
			}
			return nil, fmt.Errorf("unable to recover NVLink Interface: failed to lock Instance, DB error: %w", lockErr)
		}
		if lockedInstance.SiteID != site.ID {
			logger.Warn().Msg("unable to recover NVLink Interface: Instance belongs to a different Site")
			return nil, nil
		}

		partition, perr := cdbm.NewNVLinkLogicalPartitionDAO(mi.dbSession).GetByID(ctx, tx, partitionID, nil)
		if perr != nil {
			if perr == cdb.ErrDoesNotExist {
				logger.Warn().Msg("unable to recover NVLink Interface: NVLink Logical Partition was not found")
				return nil, nil
			}
			return nil, fmt.Errorf("unable to recover NVLink Interface: failed to retrieve NVLink Logical Partition, DB error: %w", perr)
		}
		if partition.SiteID != site.ID || partition.TenantID != lockedInstance.TenantID {
			logger.Warn().Msg("unable to recover NVLink Interface: NVLink Logical Partition ownership or Site differs from Instance")
			return nil, nil
		}

		nvlifcDAO := cdbm.NewNVLinkInterfaceDAO(mi.dbSession)
		nvlifcs, _, serr := nvlifcDAO.GetAll(ctx, tx, cdbm.NVLinkInterfaceFilterInput{
			InstanceIDs:               []uuid.UUID{instance.ID},
			NVLinkLogicalPartitionIDs: []uuid.UUID{partitionID},
			DeviceInstances:           []int{deviceInstance},
			IncludeDeleted:            true,
		}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
		if serr != nil {
			return nil, fmt.Errorf("unable to recover NVLink Interface: failed to retrieve NVLink Interfaces, DB error: %w", serr)
		}
		// A non-Deleting active row takes precedence over a Deleting duplicate of the same binding.
		var active, deleted *cdbm.NVLinkInterface
		for i := range nvlifcs {
			nvlifc := &nvlifcs[i]
			if nvlifc.Deleted == nil {
				if active == nil || active.Status == cdbm.NVLinkInterfaceStatusDeleting {
					active = nvlifc
				}
				continue
			}
			if deleted == nil || nvlifc.Deleted.After(*deleted.Deleted) {
				deleted = nvlifc
			}
		}
		// Until the Site applies an update, its config still lists the NVLink Interface the update
		// is removing. Returning that row would let the caller flip it back to Ready. Interfaces
		// with another binding on the same Instance do not block recovery.
		if active != nil && active.Status == cdbm.NVLinkInterfaceStatusDeleting {
			logger.Info().Msg("not recovering NVLink Interface because an Instance update is removing it")
			return nil, nil
		}
		if active != nil {
			return active, nil
		}
		if deleted != nil {
			if site.IsTimeWithinStaleInventoryThreshold(*deleted.Deleted) {
				logger.Info().Msg("not undeleting NVLink Interface yet because it was deleted within the inventory staleness window")
				return nil, nil
			}
			// Inventory refills the GPU GUID and NVLink Domain from the Site's current status.
			_, clearErr := nvlifcDAO.Clear(ctx, tx, cdbm.NVLinkInterfaceClearInput{
				NVLinkInterfaceID: deleted.ID,
				NVLinkDomainID:    true,
				GpuGUID:           true,
				Deleted:           true,
			})
			if clearErr != nil {
				return nil, fmt.Errorf("unable to recover NVLink Interface: failed to undelete NVLink Interface, DB error: %w", clearErr)
			}
			// Inventory deletes NVLink Interfaces from Deleting, which would queue the row for deletion again.
			restored, updateErr := nvlifcDAO.Update(ctx, tx, cdbm.NVLinkInterfaceUpdateInput{
				NVLinkInterfaceID: deleted.ID,
				Status:            cwutil.GetPtr(cdbm.NVLinkInterfaceStatusPending),
			})
			if updateErr != nil {
				return nil, fmt.Errorf("unable to recover NVLink Interface: failed to reset NVLink Interface status, DB error: %w", updateErr)
			}
			logger.Info().Str("NVLink Interface ID", restored.ID.String()).Msg("undeleted NVLink Interface from Site inventory")
			return restored, nil
		}

		created, createErr := nvlifcDAO.Create(ctx, tx, cdbm.NVLinkInterfaceCreateInput{
			InstanceID:               instance.ID,
			SiteID:                   site.ID,
			NVLinkLogicalPartitionID: partitionID,
			DeviceInstance:           deviceInstance,
			Status:                   cdbm.NVLinkInterfaceStatusPending,
			CreatedBy:                lockedInstance.CreatedBy,
		})
		if createErr != nil {
			return nil, fmt.Errorf("unable to recover NVLink Interface: failed to create NVLink Interface, DB error: %w", createErr)
		}
		logger.Info().Str("NVLink Interface ID", created.ID.String()).Msg("created NVLink Interface from Site inventory")
		return created, nil
	}
	if tx != nil {
		return recoverInTx(tx)
	}
	return cdb.WithTxResult(ctx, mi.dbSession, recoverInTx)
}

// siteInterface is an Interface create input parsed from a Site Interface config. The Site
// names Subnets by Network Segment ID and VPCs by Controller VPC ID, which
// resolveSiteInterfaceNetwork translates into REST IDs on input. VPC Prefix IDs are shared
// with the Site, so input carries them directly.
type siteInterface struct {
	input           cdbm.InterfaceCreateInput
	segmentID       *uuid.UUID
	controllerVpcID *uuid.UUID
}

// siteInterfaceFromProto parses a Site Interface config. It rejects configs that REST
// Interface creation cannot produce.
func siteInterfaceFromProto(interfaceConfig *corev1.InstanceInterfaceConfig) (*siteInterface, error) {
	// REST never sends an IPv6 interface configuration, so it cannot persist one.
	if interfaceConfig.GetIpv6InterfaceConfig() != nil {
		return nil, errors.New("IPv6 interface configuration is not supported")
	}

	ifc := &siteInterface{input: cdbm.InterfaceCreateInput{
		IsPhysical:         interfaceConfig.GetFunctionType() == corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
		RequestedIpAddress: interfaceConfig.IpAddress,
		Status:             cdbm.InterfaceStatusPending,
	}}
	input := &ifc.input
	if interfaceConfig.Device != nil {
		input.Device = interfaceConfig.Device
		input.DeviceInstance = cwutil.GetPtr(int(interfaceConfig.GetDeviceInstance()))
	}
	if !input.IsPhysical && interfaceConfig.VirtualFunctionId != nil {
		input.VirtualFunctionID = cwutil.GetPtr(int(interfaceConfig.GetVirtualFunctionId()))
	}
	if interfaceConfig.GetRoutingProfile() != nil {
		input.InlineRoutingProfile = &cdbm.InterfaceInlineRoutingProfile{}
		input.InlineRoutingProfile.FromProto(interfaceConfig.GetRoutingProfile())
	}

	parseID := func(name, value string) (*uuid.UUID, error) {
		id, err := uuid.Parse(value)
		if err != nil {
			return nil, fmt.Errorf("failed to parse %s, not a valid UUID %s", name, value)
		}
		return &id, nil
	}
	var err error
	switch networkDetails := interfaceConfig.GetNetworkDetails().(type) {
	case *corev1.InstanceInterfaceConfig_SegmentId:
		ifc.segmentID, err = parseID("Segment ID", networkDetails.SegmentId.GetValue())
	case *corev1.InstanceInterfaceConfig_VpcPrefixId:
		input.VpcPrefixID, err = parseID("VPC Prefix ID", networkDetails.VpcPrefixId.GetValue())
	case *corev1.InstanceInterfaceConfig_Vpc:
		ifc.controllerVpcID, err = parseID("VPC ID", networkDetails.Vpc.GetVpcId().GetValue())
		var familyMode cdbm.InterfaceVpcIPFamilyMode
		switch networkDetails.Vpc.GetFamilyMode() {
		case corev1.InstanceInterfaceIpFamilyMode_INSTANCE_INTERFACE_IP_FAMILY_MODE_IPV4_ONLY:
			familyMode = cdbm.InterfaceVpcIPFamilyModeIPv4Only
		case corev1.InstanceInterfaceIpFamilyMode_INSTANCE_INTERFACE_IP_FAMILY_MODE_IPV6_ONLY:
			familyMode = cdbm.InterfaceVpcIPFamilyModeIPv6Only
		case corev1.InstanceInterfaceIpFamilyMode_INSTANCE_INTERFACE_IP_FAMILY_MODE_DUAL_STACK:
			familyMode = cdbm.InterfaceVpcIPFamilyModeDualStack
		default:
			return nil, fmt.Errorf("unsupported VPC IP family mode %s", networkDetails.Vpc.GetFamilyMode())
		}
		input.VpcIPFamilyMode = &familyMode
	case nil:
		// Older Site Controllers report Subnet Interfaces only through the legacy field.
		ifc.segmentID, err = parseID("Network Segment ID", interfaceConfig.GetNetworkSegmentId().GetValue())
	default:
		return nil, errors.New("unsupported network details")
	}
	if err != nil {
		return nil, err
	}
	return ifc, nil
}

// resolveSiteInterfaceNetwork translates the Subnet or VPC a Site Interface names into REST IDs
// on its input, and returns the VPC the Interface uses. The Subnet, VPC Prefix, or VPC must be
// on the Site, and a Subnet must also belong to the Tenant. A VPC Prefix or VPC may belong to
// another Tenant, as REST allows for cross-Tenant Interfaces. When the network is not in REST,
// it returns a nil VPC ID and the reason. The inventory activities for those objects create
// them, so callers retry on a later inventory.
func (mi ManageInstance) resolveSiteInterfaceNetwork(
	ctx context.Context,
	tx *cdb.Tx,
	siteID uuid.UUID,
	tenantID uuid.UUID,
	ifc *siteInterface,
) (*uuid.UUID, string, error) {
	switch {
	case ifc.segmentID != nil:
		subnets, _, err := cdbm.NewSubnetDAO(mi.dbSession).GetAll(ctx, tx, cdbm.SubnetFilterInput{
			ControllerNetworkSegmentIDs: []uuid.UUID{*ifc.segmentID}, SiteIDs: []uuid.UUID{siteID},
		}, cdbp.PageInput{Limit: cwutil.GetPtr(1)}, nil)
		if err != nil {
			return nil, "", fmt.Errorf("failed to retrieve Subnet, DB error: %w", err)
		}
		if len(subnets) == 0 {
			return nil, fmt.Sprintf("no Subnet was found for Segment ID: %s", ifc.segmentID), nil
		}
		if subnets[0].TenantID != tenantID {
			return nil, fmt.Sprintf("Subnet for Segment %s belongs to a different Tenant", ifc.segmentID), nil
		}
		ifc.input.SubnetID = &subnets[0].ID
		return &subnets[0].VpcID, "", nil
	case ifc.input.VpcPrefixID != nil:
		vpcPrefix, err := cdbm.NewVpcPrefixDAO(mi.dbSession).GetByID(ctx, tx, *ifc.input.VpcPrefixID, nil)
		if err != nil {
			if errors.Is(err, cdb.ErrDoesNotExist) {
				return nil, fmt.Sprintf("no VPC Prefix was found for ID: %s", ifc.input.VpcPrefixID), nil
			}
			return nil, "", fmt.Errorf("failed to retrieve VPC Prefix, DB error: %w", err)
		}
		if vpcPrefix.SiteID != siteID {
			return nil, fmt.Sprintf("VPC Prefix %s belongs to a different Site", ifc.input.VpcPrefixID), nil
		}
		return &vpcPrefix.VpcID, "", nil
	default:
		vpcs, _, err := cdbm.NewVpcDAO(mi.dbSession).GetAll(ctx, tx, cdbm.VpcFilterInput{
			ControllerVpcIDs: []uuid.UUID{*ifc.controllerVpcID}, SiteIDs: []uuid.UUID{siteID},
		}, cdbp.PageInput{Limit: cwutil.GetPtr(1)}, nil)
		if err != nil {
			return nil, "", fmt.Errorf("failed to retrieve VPC, DB error: %w", err)
		}
		if len(vpcs) == 0 {
			return nil, fmt.Sprintf("no VPC was found for Controller ID: %s", ifc.controllerVpcID), nil
		}
		ifc.input.VpcID = &vpcs[0].ID
		return &vpcs[0].ID, "", nil
	}
}

// maxInstanceNameLength is the longest Instance name REST and Core accept.
const maxInstanceNameLength = 256

// recoveredInstanceName suffixes a recovered Instance name that conflicts with an active
// Instance. The prefix is trimmed so the result stays within maxInstanceNameLength, otherwise
// the metadata sync would send Core a name it rejects. Core only stores ASCII names, so
// trimming bytes cannot split a character.
func recoveredInstanceName(name string, instanceID uuid.UUID) string {
	suffix := "-recovered-" + instanceID.String()[:8]
	if len(name)+len(suffix) > maxInstanceNameLength {
		name = name[:maxInstanceNameLength-len(suffix)]
	}
	return name + suffix
}

// siteInstanceNetwork is the Site network config that decides a recovered Instance's VPC.
type siteInstanceNetwork struct {
	autoNetwork         bool
	autoControllerVpcID *uuid.UUID
	// primary is the Interface that must use the Instance VPC.
	primary *siteInterface
}

// siteInstanceNetworkFromProto finds what decides the Instance VPC in a Site network config.
// Like REST Instance creation, the primary Interface is the last physical Interface on device
// instance 0, else the first physical Interface. Other Interfaces can use secondary or
// cross-Tenant VPCs, so they are not checked here.
func siteInstanceNetworkFromProto(network *corev1.InstanceNetworkConfig) (*siteInstanceNetwork, error) {
	if network == nil {
		return nil, errors.New("site is reporting no network configuration")
	}

	if network.GetAutoConfig() != nil {
		if len(network.GetInterfaces()) > 0 {
			return nil, errors.New("site is reporting both automatic and explicit network interfaces")
		}
		vpcID, err := uuid.Parse(network.GetAutoConfig().GetVpcId().GetValue())
		if err != nil {
			return nil, fmt.Errorf("failed to parse automatic network VPC ID, not a valid UUID %s", network.GetAutoConfig().GetVpcId().GetValue())
		}
		return &siteInstanceNetwork{autoNetwork: true, autoControllerVpcID: &vpcID}, nil
	}

	if len(network.GetInterfaces()) == 0 {
		return nil, errors.New("site is reporting no network interfaces")
	}

	var primary *corev1.InstanceInterfaceConfig
	for idx, interfaceConfig := range network.GetInterfaces() {
		if interfaceConfig == nil {
			return nil, fmt.Errorf("interface %d config is nil", idx)
		}
		if interfaceConfig.GetFunctionType() != corev1.InterfaceFunctionType_PHYSICAL_FUNCTION {
			continue
		}
		// REST creation replaces its pick for each device instance 0 PF, so the last one wins.
		if interfaceConfig.Device != nil && interfaceConfig.GetDeviceInstance() == 0 {
			primary = interfaceConfig
			continue
		}
		if primary == nil {
			primary = interfaceConfig
		}
	}
	// REST requires a physical Interface only for VPC Prefix and VPC selection Interfaces.
	if primary == nil {
		primary = network.GetInterfaces()[0]
	}

	ifc, err := siteInterfaceFromProto(primary)
	if err != nil {
		return nil, fmt.Errorf("primary Interface: %w", err)
	}
	return &siteInstanceNetwork{primary: ifc}, nil
}

// errInstanceRecoveryDeferred rolls back an Instance recovery that a later inventory retries.
var errInstanceRecoveryDeferred = errors.New("not recovering Instance yet")

// createOrUpdateInstanceFromSite creates a REST Instance from Site inventory, or undeletes
// a matching soft-deleted row, and assigns its Machine. SSH Key Group associations are
// recreated from the Site config. The Ethernet, InfiniBand, SpectrumX, NVLink, and DPU
// Extension Service children the Site reports are recovered in the same transaction, so
// the Instance is skipped until REST has every child's dependencies. Returns nil when
// skipped or on failure.
func (mi ManageInstance) createOrUpdateInstanceFromSite(
	ctx context.Context,
	site *cdbm.Site,
	controllerInstance *corev1.Instance,
) *cdbm.Instance {
	logger := log.With().
		Str("Activity", "UpdateInstancesInDB").
		Str("Site ID", site.ID.String()).
		Str("Controller Instance ID", controllerInstance.GetId().GetValue()).
		Logger()

	instanceID, err := uuid.Parse(controllerInstance.GetId().GetValue())
	if err != nil {
		logger.Warn().Msgf("unable to create Instance found on Site: failed to parse Controller Instance ID, not a valid UUID %s", controllerInstance.GetId().GetValue())
		return nil
	}

	config := controllerInstance.GetConfig()
	tenantOrg := config.GetTenant().GetTenantOrganizationId()
	if tenantOrg == "" {
		logger.Warn().Msg("unable to create Instance found on Site: Instance on Site is reporting empty Tenant organization ID")
		return nil
	}

	machineID := controllerInstance.GetMachineId().GetId()
	if machineID == "" {
		logger.Warn().Msg("unable to create Instance found on Site: Instance on Site is reporting empty Machine ID")
		return nil
	}

	if controllerInstance.GetStatus().GetTenant() == nil {
		logger.Warn().Msg("unable to create Instance found on Site: Instance on Site is reporting no Tenant status")
		return nil
	}
	status, _ := getNICoInstanceStatus(controllerInstance.GetStatus().GetTenant().GetState())
	if status == cdbm.InstanceStatusTerminating || status == cdbm.InstanceStatusTerminated {
		logger.Info().Msgf("skipping create or undelete of Instance from Site inventory: Site reports status %s", status)
		return nil
	}

	network, err := siteInstanceNetworkFromProto(config.GetNetwork())
	if err != nil {
		logger.Warn().Msgf("unable to create Instance found on Site: %s", err)
		return nil
	}
	// Core stages an Interface update and reports the old Interfaces until it promotes them.
	// Inventory does not delete an active Interface the Site stops reporting, so recovering
	// from that config would keep the replaced Interfaces. SYNCED is the zero value, so a
	// missing status is unsynced too.
	networkStatus := controllerInstance.GetStatus().GetNetwork()
	if networkStatus == nil || networkStatus.GetConfigsSynced() != corev1.SyncState_SYNCED {
		logger.Info().Msg("not recovering Instance yet because its network configuration is unsynced")
		return nil
	}
	// Interface recovery matches each config by its key and skips a shared key, such as two
	// device-less Interfaces selecting one VPC. Recovering the parent then would leave it
	// without Interfaces the Site reports.
	siteInterfaceKeys := map[string]bool{}
	for _, interfaceConfig := range config.GetNetwork().GetInterfaces() {
		key := siteInterfaceKey(interfaceConfig)
		if key == "" || siteInterfaceKeys[key] {
			logger.Warn().Msg("unable to create Instance found on Site: an Interface does not have a key of its own to recover by")
			return nil
		}
		siteInterfaceKeys[key] = true
	}

	var instanceTypeID *uuid.UUID
	if controllerInstance.InstanceTypeId != nil {
		id, perr := uuid.Parse(controllerInstance.GetInstanceTypeId())
		if perr != nil {
			logger.Warn().Msgf("unable to create Instance found on Site: failed to parse Instance Type ID, not a valid UUID %s", controllerInstance.GetInstanceTypeId())
			return nil
		}
		instanceTypeID = &id
	}

	var nsgID *string
	if config.GetNetworkSecurityGroupId() != "" {
		nsgID = config.NetworkSecurityGroupId
	}

	osConfig := config.GetOs()
	var osID *uuid.UUID
	// osType is the Operating System type REST sends as this variant.
	var osType string
	var dhcpOptionSetID *uuid.UUID
	var ipxeScript *string
	var userData *string
	if osConfig != nil {
		userData = osConfig.UserData
	}
	switch variant := osConfig.GetVariant().(type) {
	case *corev1.InstanceOperatingSystemConfig_Ipxe:
		// REST sends raw iPXE Operating Systems inline, so their ID is not recoverable.
		ipxeScript = cwutil.GetPtr(variant.Ipxe.GetIpxeScript())
	case *corev1.InstanceOperatingSystemConfig_OperatingSystemId:
		id, perr := uuid.Parse(variant.OperatingSystemId.GetValue())
		if perr != nil {
			logger.Warn().Msgf("unable to create Instance found on Site: failed to parse Operating System ID, not a valid UUID %s", variant.OperatingSystemId.GetValue())
			return nil
		}
		osID = &id
		osType = cdbm.OperatingSystemTypeTemplatedIPXE
	case *corev1.InstanceOperatingSystemConfig_OsImageId:
		id, perr := uuid.Parse(variant.OsImageId.GetValue())
		if perr != nil {
			logger.Warn().Msgf("unable to create Instance found on Site: failed to parse Operating System image ID, not a valid UUID %s", variant.OsImageId.GetValue())
			return nil
		}
		osID = &id
		osType = cdbm.OperatingSystemTypeImage
	case *corev1.InstanceOperatingSystemConfig_External:
		id, perr := uuid.Parse(variant.External.GetDhcpOptionSetId().GetValue())
		if perr != nil {
			logger.Warn().Msgf("unable to create Instance found on Site: failed to parse DHCP Option Set ID, not a valid UUID %s", variant.External.GetDhcpOptionSetId().GetValue())
			return nil
		}
		dhcpOptionSetID = &id
	}

	sshKeyGroupIDs := []uuid.UUID{}
	for _, keysetID := range config.GetTenant().GetTenantKeysetIds() {
		id, perr := uuid.Parse(keysetID)
		if perr != nil {
			logger.Warn().Msgf("unable to create Instance found on Site: failed to parse SSH Key Group ID, not a valid UUID %s", keysetID)
			return nil
		}
		if !slices.Contains(sshKeyGroupIDs, id) {
			sshKeyGroupIDs = append(sshKeyGroupIDs, id)
		}
	}

	metadata := controllerInstance.GetMetadata()
	name := metadata.GetName()
	if name == "" {
		name = fmt.Sprintf("recovered-%s", instanceID.String()[:8])
	}
	var description *string
	if metadata.GetDescription() != "" {
		description = cwutil.GetPtr(metadata.GetDescription())
	}
	labels := cdbm.Labels{}
	labels.FromProto(metadata.GetLabels())
	// FromProto leaves nil for a Site without labels. An undelete writes labels only when
	// non-nil, so nil would keep the deleted row's labels and the metadata sync would push
	// them back to the Site.
	if labels == nil {
		labels = cdbm.Labels{}
	}

	// Recovered records have no REST user, so the Site is recorded as creator.
	createdBy := site.ID

	instance, err := cdb.WithTxResult(ctx, mi.dbSession, func(tx *cdb.Tx) (*cdbm.Instance, error) {
		// REST Instance creation holds this lock while its transaction creates the Instance on
		// Site, so a busy lock means the Instance is not an orphan yet. Waiting would stall the
		// whole inventory page behind that create; a later inventory recovers a real orphan.
		lockErr := tx.TryAcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(machineID), &cdb.LockRetryOptions{Retries: cwutil.GetPtr(1)})
		if errors.Is(lockErr, cdb.ErrXactAdvisoryLockFailed) {
			logger.Info().Msg("not recovering Instance yet because its Machine is locked by another Instance operation")
			return nil, nil
		}
		if lockErr != nil {
			return nil, fmt.Errorf("unable to create Instance found on Site: failed to acquire advisory lock on Machine, DB error: %w", lockErr)
		}

		// Site deletion may follow the inventory's Site lookup. Recheck under the Site row lock,
		// which Site deletion waits on, so teardown cannot miss a recovered Instance.
		_, serr := cdbm.NewSiteDAO(mi.dbSession).GetByID(ctx, tx, site.ID, nil, false, true)
		if errors.Is(serr, cdb.ErrDoesNotExist) {
			logger.Info().Msg("not recovering Instance because its Site was deleted")
			return nil, nil
		}
		if serr != nil {
			return nil, fmt.Errorf("unable to create Instance found on Site: failed to lock Site, DB error: %w", serr)
		}

		instanceDAO := cdbm.NewInstanceDAO(mi.dbSession)

		// Lookup by primary key globally (not scoped to site.ID). A same-UUID row under
		// another Site would otherwise be invisible here and Create would fail every cycle.
		matches, _, serr := instanceDAO.GetAll(ctx, tx, cdbm.InstanceFilterInput{
			InstanceIDs:    []uuid.UUID{instanceID},
			IncludeDeleted: true,
		}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
		if serr != nil {
			return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve Instance by ID, DB error: %w", serr)
		}

		// Non-nil from here on means this inventory entry is an undelete, not a create.
		var existingInstance *cdbm.Instance
		if len(matches) > 0 {
			existingInstance = &matches[0]
			if existingInstance.SiteID != site.ID {
				logger.Warn().Msg("unable to create Instance found on Site: Instance ID already exists under a different Site")
				return nil, nil
			}
			if existingInstance.Deleted == nil {
				// REST created this row after the inventory lookup. It is not a recovery, so the
				// next inventory processes it through the stale check like any other Instance.
				logger.Info().Msg("Instance was created in REST after inventory lookup, skipping recovery")
				return nil, nil
			}
			// Deleted records when the delete happened, so a delete newer than the interval can
			// postdate this inventory. A later inventory undeletes it if the Site still reports it.
			if site.IsTimeWithinStaleInventoryThreshold(*existingInstance.Deleted) {
				logger.Info().Msg("not undeleting Instance yet because it was deleted more recently than the inventory interval")
				return nil, nil
			}
		}

		tenants, _, serr := cdbm.NewTenantDAO(mi.dbSession).GetAll(ctx, tx, cdbm.TenantFilterInput{Orgs: []string{tenantOrg}}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
		if serr != nil {
			return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve Tenant by organization, DB error: %w", serr)
		}
		if len(tenants) == 0 {
			logger.Warn().Msgf("unable to create Instance found on Site: no Tenants were found for org: %s", tenantOrg)
			return nil, nil
		}
		tenant := &tenants[0]
		if existingInstance != nil && existingInstance.TenantID != tenant.ID {
			logger.Warn().Msg("unable to create Instance found on Site: Tenant differs in REST cache and Site record")
			return nil, nil
		}

		machineDAO := cdbm.NewMachineDAO(mi.dbSession)
		machine, serr := machineDAO.GetByID(ctx, tx, machineID, nil, true)
		if serr != nil {
			if errors.Is(serr, cdb.ErrDoesNotExist) {
				// The Machine inventory activity creates or restores the Machine, so retry next inventory.
				logger.Warn().Msgf("unable to create Instance found on Site: no Machine was found for ID: %s", machineID)
				return nil, nil
			}
			return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve Machine, DB error: %w", serr)
		}
		if machine.SiteID != site.ID {
			logger.Warn().Msg("unable to create Instance found on Site: Machine belongs to a different Site")
			return nil, nil
		}
		if existingInstance != nil && (existingInstance.MachineID == nil || *existingInstance.MachineID != machine.ID) {
			logger.Warn().Msg("unable to create Instance found on Site: Machine differs in REST cache and Site record")
			return nil, nil
		}
		// REST and Core keep the Instance Type from creation, and the undelete does not change it.
		if existingInstance != nil && !util.PtrsEqual(existingInstance.InstanceTypeID, instanceTypeID) {
			logger.Warn().Msg("unable to create Instance found on Site: Instance Type differs in REST cache and Site record")
			return nil, nil
		}

		machineInstances, _, serr := instanceDAO.GetAll(ctx, tx, cdbm.InstanceFilterInput{MachineIDs: []string{machine.ID}}, cdbp.PageInput{Limit: cwutil.GetPtr(1)}, nil)
		if serr != nil {
			return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve Instances for Machine, DB error: %w", serr)
		}
		if len(machineInstances) > 0 {
			logger.Warn().Str("Instance ID", machineInstances[0].ID.String()).Msg("unable to create Instance found on Site: Machine is already used by another Instance in REST")
			return nil, nil
		}

		// REST stores and sends an Instance Type only when the create request named one, and
		// counts Instance Type allocations by it. An Instance created by Machine ID stays without one.
		// Recovery does not check the allocation limit: the Site already runs the Instance, and
		// skipping it would leave its Machine looking free.
		if instanceTypeID != nil {
			instanceType, ierr := cdbm.NewInstanceTypeDAO(mi.dbSession).GetByID(ctx, tx, *instanceTypeID, nil)
			if ierr != nil {
				if errors.Is(ierr, cdb.ErrDoesNotExist) {
					logger.Warn().Msgf("unable to create Instance found on Site: no Instance Type was found for ID: %s", instanceTypeID)
					return nil, nil
				}
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve Instance Type, DB error: %w", ierr)
			}
			if instanceType.SiteID == nil || *instanceType.SiteID != site.ID {
				logger.Warn().Msg("unable to create Instance found on Site: Instance Type belongs to a different Site")
				return nil, nil
			}
			if machine.InstanceTypeID != nil && *machine.InstanceTypeID != instanceType.ID {
				logger.Warn().Msg("unable to create Instance found on Site: Instance Type differs from the Machine's Instance Type")
				return nil, nil
			}
		}

		// The automatic network or the primary Interface decides the Instance VPC.
		vpcDAO := cdbm.NewVpcDAO(mi.dbSession)
		var vpc *cdbm.Vpc
		if network.autoControllerVpcID != nil {
			vpcs, _, verr := vpcDAO.GetAll(ctx, tx, cdbm.VpcFilterInput{
				ControllerVpcIDs: []uuid.UUID{*network.autoControllerVpcID}, SiteIDs: []uuid.UUID{site.ID},
			}, cdbp.PageInput{Limit: cwutil.GetPtr(1)}, nil)
			if verr != nil {
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve VPC, DB error: %w", verr)
			}
			if len(vpcs) == 0 {
				// The VPC inventory activity will create a missing VPC, so retry next inventory.
				logger.Warn().Msgf("unable to create Instance found on Site: no VPC was found for Controller ID: %s", network.autoControllerVpcID)
				return nil, nil
			}
			vpc = &vpcs[0]
		} else {
			vpcID, reason, rerr := mi.resolveSiteInterfaceNetwork(ctx, tx, site.ID, tenant.ID, network.primary)
			if rerr != nil {
				return nil, fmt.Errorf("unable to create Instance found on Site: primary Interface: %w", rerr)
			}
			if vpcID == nil {
				logger.Warn().Msgf("unable to create Instance found on Site: primary Interface: %s", reason)
				return nil, nil
			}
			vpc, serr = vpcDAO.GetByID(ctx, tx, *vpcID, nil)
			if serr != nil {
				if errors.Is(serr, cdb.ErrDoesNotExist) {
					logger.Warn().Msgf("unable to create Instance found on Site: no VPC was found for ID: %s", vpcID)
					return nil, nil
				}
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve VPC, DB error: %w", serr)
			}
		}

		if vpc.SiteID != site.ID || vpc.TenantID != tenant.ID {
			logger.Warn().Msg("unable to create Instance found on Site: VPC differs in REST cache and Site record")
			return nil, nil
		}
		if existingInstance != nil && existingInstance.VpcID != vpc.ID {
			logger.Warn().Msg("unable to create Instance found on Site: VPC differs in REST cache and Site record")
			return nil, nil
		}
		// REST Instance creation adds the Machine to the VPC's DPS power resource group, and removes
		// it again when the REST transaction fails. Only the API server reaches DPS, so recovery
		// cannot restore that membership and would record a power profile DPS does not enforce.
		if vpc.PowerResourceGroup != nil {
			logger.Warn().Msg("unable to create Instance found on Site: recovery cannot provision the Machine in the VPC's DPS power resource group")
			return nil, nil
		}

		if nsgID != nil {
			nsg, nerr := cdbm.NewNetworkSecurityGroupDAO(mi.dbSession).GetByID(ctx, tx, *nsgID, nil)
			if nerr != nil {
				if errors.Is(nerr, cdb.ErrDoesNotExist) {
					logger.Warn().Msgf("unable to create Instance found on Site: no Network Security Group was found for ID: %s", *nsgID)
					return nil, nil
				}
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve Network Security Group, DB error: %w", nerr)
			}
			if nsg.SiteID != site.ID || nsg.TenantID != tenant.ID {
				logger.Warn().Msg("unable to create Instance found on Site: Network Security Group differs in REST cache and Site record")
				return nil, nil
			}
		}

		if osID != nil {
			operatingSystem, oerr := cdbm.NewOperatingSystemDAO(mi.dbSession).GetByID(ctx, tx, *osID, nil)
			if oerr != nil {
				if errors.Is(oerr, cdb.ErrDoesNotExist) {
					logger.Warn().Msgf("unable to create Instance found on Site: no Operating System was found for ID: %s", osID)
					return nil, nil
				}
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve Operating System, DB error: %w", oerr)
			}
			if !operatingSystem.IsTenantUsable(tenant.ID.String()) {
				logger.Warn().Msg("unable to create Instance found on Site: Operating System is not usable by the Tenant")
				return nil, nil
			}
			if operatingSystem.Type != osType {
				logger.Warn().Msgf("unable to create Instance found on Site: Operating System type %s does not match the Site's boot config", operatingSystem.Type)
				return nil, nil
			}
			// An Instance PATCH requires the Operating System's Site association, which the
			// Operating System inventory creates, so a later inventory retries. Any status counts,
			// since a Templated iPXE Operating System re-enters Syncing during an artifact update.
			_, ossaCount, aerr := cdbm.NewOperatingSystemSiteAssociationDAO(mi.dbSession).GetAll(ctx, tx, cdbm.OperatingSystemSiteAssociationFilterInput{
				OperatingSystemIDs: []uuid.UUID{*osID},
				SiteIDs:            []uuid.UUID{site.ID},
			}, cdbp.PageInput{Limit: cwutil.GetPtr(1)}, nil)
			if aerr != nil {
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve Operating System Site association, DB error: %w", aerr)
			}
			if ossaCount == 0 {
				logger.Warn().Msg("unable to create Instance found on Site: Operating System is not associated with the Site")
				return nil, nil
			}
		}

		if len(sshKeyGroupIDs) > 0 {
			sshKeyGroups, _, kerr := cdbm.NewSSHKeyGroupDAO(mi.dbSession).GetAll(ctx, tx, cdbm.SSHKeyGroupFilterInput{
				SSHKeyGroupIDs: sshKeyGroupIDs,
				TenantIDs:      []uuid.UUID{tenant.ID},
			}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
			if kerr != nil {
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve SSH Key Groups, DB error: %w", kerr)
			}
			if len(sshKeyGroups) != len(sshKeyGroupIDs) {
				logger.Warn().Msg("unable to create Instance found on Site: one or more SSH Key Groups were not found for the Tenant")
				return nil, nil
			}
			// REST Instance creation requires each group's Site association. The SSH Key Group
			// inventory recovers a missing association, so a later inventory retries.
			siteAssociations, _, aerr := cdbm.NewSSHKeyGroupSiteAssociationDAO(mi.dbSession).GetAll(ctx, tx, cdbm.SSHKeyGroupSiteAssociationFilterInput{
				SSHKeyGroupIDs: sshKeyGroupIDs,
				SiteID:         &site.ID,
			}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
			if aerr != nil {
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve SSH Key Group Site associations, DB error: %w", aerr)
			}
			associatedGroupIDs := map[uuid.UUID]bool{}
			for _, association := range siteAssociations {
				associatedGroupIDs[association.SSHKeyGroupID] = true
			}
			if len(associatedGroupIDs) != len(sshKeyGroupIDs) {
				logger.Warn().Msg("unable to create Instance found on Site: one or more SSH Key Groups are not associated with the Site")
				return nil, nil
			}
		}

		// The recovered row references the DHCP Option Set, so it must already be in REST for this
		// Tenant and Site. The DHCP Option Set inventory creates a missing set, so a later
		// inventory retries.
		if dhcpOptionSetID != nil {
			dhcpOptionSet, derr := cdbm.NewDhcpOptionSetDAO(mi.dbSession).GetByID(ctx, tx, *dhcpOptionSetID, nil)
			if derr != nil {
				if errors.Is(derr, cdb.ErrDoesNotExist) {
					logger.Warn().Msgf("unable to create Instance found on Site: no DHCP Option Set was found for ID: %s", dhcpOptionSetID)
					return nil, nil
				}
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve DHCP Option Set, DB error: %w", derr)
			}
			if dhcpOptionSet.SiteID != site.ID || dhcpOptionSet.TenantID != tenant.ID {
				logger.Warn().Msg("unable to create Instance found on Site: DHCP Option Set belongs to a different Site or Tenant")
				return nil, nil
			}
		}

		// The Site kept the Instance after the REST delete, so its metadata can be newer than the
		// stored row. An undelete takes the metadata from the Site like the rest of the config, and
		// keeps the stored name only when the Site reports none. If an active Instance already uses
		// the name for the Tenant/Site, append a recovered suffix.
		if existingInstance != nil && metadata.GetName() == "" {
			name = existingInstance.Name
		}
		nameConflicts, _, serr := instanceDAO.GetAll(ctx, tx, cdbm.InstanceFilterInput{
			Names: []string{name}, TenantIDs: []uuid.UUID{tenant.ID}, SiteIDs: []uuid.UUID{site.ID},
		}, cdbp.PageInput{Limit: cwutil.GetPtr(1)}, nil)
		if serr != nil {
			return nil, fmt.Errorf("unable to create Instance found on Site: failed to retrieve Instance by name, DB error: %w", serr)
		}
		if len(nameConflicts) > 0 {
			name = recoveredInstanceName(name, instanceID)
		}

		var instance *cdbm.Instance
		if existingInstance != nil {
			// An Instance PATCH sends the stored boot source, Network Security Group, and power
			// profile back to the Site. So the undelete takes them from the Site config, and clears
			// the ones the Site no longer reports.
			_, serr = instanceDAO.Clear(ctx, tx, cdbm.InstanceClearInput{
				InstanceID:             existingInstance.ID,
				Description:            description == nil,
				NetworkSecurityGroupID: nsgID == nil,
				OperatingSystemID:      osID == nil,
				IpxeScript:             ipxeScript == nil,
				DhcpOptionSetID:        dhcpOptionSetID == nil,
				UserData:               userData == nil,
				PowerProfile:           config.PowerProfile == nil,
				Deleted:                true,
			})
			if serr != nil {
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to clear soft-delete timestamp for Instance, DB error: %w", serr)
			}
			updateInput := cdbm.InstanceUpdateCommonInput{
				Description:              description,
				Labels:                   labels,
				NetworkSecurityGroupID:   nsgID,
				OperatingSystemID:        osID,
				IpxeScript:               ipxeScript,
				DhcpOptionSetID:          dhcpOptionSetID,
				AlwaysBootWithCustomIpxe: cwutil.GetPtr(osConfig.GetRunProvisioningInstructionsOnEveryBoot()),
				PhoneHomeEnabled:         cwutil.GetPtr(osConfig.GetPhoneHomeEnabled()),
				UserData:                 userData,
				PowerProfile:             config.PowerProfile,
				// An Instance update can switch the Site's network mode, and child Interface
				// recovery reads the stored one.
				AutoNetwork: &network.autoNetwork,
				Status:      &status,
				// A pending update from before the delete would otherwise make the next
				// inventory record that the update was applied.
				IsUpdatePending: cwutil.GetPtr(false),
			}
			if name != existingInstance.Name {
				updateInput.Name = &name
			}
			instance, serr = instanceDAO.Update(ctx, tx, cdbm.InstanceUpdateInput{
				InstanceID:                existingInstance.ID,
				InstanceUpdateCommonInput: updateInput,
			})
			if serr != nil {
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to update Instance status after undelete, DB error: %w", serr)
			}
		} else {
			instance, serr = instanceDAO.Create(ctx, tx, cdbm.InstanceCreateInput{
				InstanceID:               &instanceID,
				Name:                     name,
				Description:              description,
				TenantID:                 tenant.ID,
				InfrastructureProviderID: machine.InfrastructureProviderID,
				SiteID:                   site.ID,
				InstanceTypeID:           instanceTypeID,
				NetworkSecurityGroupID:   nsgID,
				VpcID:                    vpc.ID,
				MachineID:                &machine.ID,
				ControllerInstanceID:     &instanceID,
				Hostname:                 config.GetTenant().Hostname,
				OperatingSystemID:        osID,
				DhcpOptionSetID:          dhcpOptionSetID,
				IpxeScript:               ipxeScript,
				AlwaysBootWithCustomIpxe: osConfig.GetRunProvisioningInstructionsOnEveryBoot(),
				PhoneHomeEnabled:         osConfig.GetPhoneHomeEnabled(),
				UserData:                 userData,
				AutoNetwork:              network.autoNetwork,
				Labels:                   labels,
				TpmEkCertificate:         controllerInstance.TpmEkCertificate,
				Status:                   status,
				PowerProfile:             config.PowerProfile,
				CreatedBy:                createdBy,
			})
			if serr != nil {
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to create Instance, DB error: %w", serr)
			}
		}

		sdDAO := cdbm.NewStatusDetailDAO(mi.dbSession)
		_, serr = sdDAO.Create(ctx, tx, cdbm.StatusDetailCreateInput{
			EntityID: instance.ID.String(), Status: status, Message: cwutil.GetPtr("Instance was found on Site"),
		})
		if serr != nil {
			return nil, fmt.Errorf("unable to create Instance found on Site: failed to create Status Detail, DB error: %w", serr)
		}

		assignedStatus := machine.StatusForAssignment(true)
		if !machine.IsAssigned || machine.Status != assignedStatus {
			_, serr = machineDAO.Update(ctx, tx, cdbm.MachineUpdateInput{
				MachineID:  machine.ID,
				IsAssigned: cwutil.GetPtr(true),
				Status:     &assignedStatus,
			})
			if serr != nil {
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to assign Machine, DB error: %w", serr)
			}
			if machine.Status != assignedStatus {
				_, serr = sdDAO.Create(ctx, tx, cdbm.StatusDetailCreateInput{
					EntityID: machine.ID, Status: assignedStatus, Message: cwutil.GetPtr(cdbm.MachineStatusInUseMessage),
				})
				if serr != nil {
					return nil, fmt.Errorf("unable to create Instance found on Site: failed to create Machine Status Detail, DB error: %w", serr)
				}
			}
		}

		// Deletion soft-deleted the previous associations, so both paths recreate them from the Site config.
		skgiaDAO := cdbm.NewSSHKeyGroupInstanceAssociationDAO(mi.dbSession)
		for _, sshKeyGroupID := range sshKeyGroupIDs {
			_, serr = skgiaDAO.Create(ctx, tx, cdbm.SSHKeyGroupInstanceAssociationCreateInput{
				SSHKeyGroupID: sshKeyGroupID,
				SiteID:        site.ID,
				InstanceID:    instance.ID,
				CreatedBy:     createdBy,
			})
			if serr != nil {
				return nil, fmt.Errorf("unable to create Instance found on Site: failed to create SSH Key Group Instance association, DB error: %w", serr)
			}
		}

		// An Instance PATCH sends the children REST stores as the full config, so it would remove
		// from the Site any child REST does not have yet. Each child is recovered with the
		// Instance, or the Instance is not recovered.
		if !network.autoNetwork {
			for _, interfaceConfig := range config.GetNetwork().GetInterfaces() {
				recovered, cerr := mi.createOrUpdateInterfaceFromSite(ctx, tx, site, instance, interfaceConfig)
				if cerr != nil {
					return nil, cerr
				}
				if recovered == nil {
					return nil, fmt.Errorf("%w: could not recover Site-reported Ethernet Interface", errInstanceRecoveryDeferred)
				}
			}
		}
		for _, interfaceConfig := range config.GetInfiniband().GetIbInterfaces() {
			if interfaceConfig == nil {
				continue
			}
			recovered, cerr := mi.createOrUpdateInfiniBandInterfaceFromSite(ctx, tx, site, instance, interfaceConfig)
			if cerr != nil {
				return nil, cerr
			}
			if recovered == nil {
				return nil, fmt.Errorf("%w: could not recover Site-reported InfiniBand Interface", errInstanceRecoveryDeferred)
			}
		}
		for _, attachmentConfig := range config.GetSpxconfig().GetSpxAttachments() {
			if attachmentConfig == nil {
				continue
			}
			recovered, cerr := mi.createOrUpdateSpectrumXAttachmentFromSite(ctx, tx, site, instance, attachmentConfig)
			if cerr != nil {
				return nil, cerr
			}
			if recovered == nil {
				return nil, fmt.Errorf("%w: could not recover Site-reported SpectrumX Attachment", errInstanceRecoveryDeferred)
			}
		}
		for _, gpuConfig := range config.GetNvlink().GetGpuConfigs() {
			if gpuConfig == nil {
				continue
			}
			recovered, cerr := mi.createOrUpdateNVLinkInterfaceFromSite(ctx, tx, site, instance, gpuConfig)
			if cerr != nil {
				return nil, cerr
			}
			if recovered == nil {
				return nil, fmt.Errorf("%w: could not recover Site-reported NVLink Interface", errInstanceRecoveryDeferred)
			}
		}
		configuredDeployments := map[string]*corev1.InstanceDpuExtensionServiceConfig{}
		for _, serviceConfig := range config.GetDpuExtensionServices().GetServiceConfigs() {
			configuredDeployments[fmt.Sprintf("%s-%s", serviceConfig.GetServiceId(), serviceConfig.GetVersion())] = serviceConfig
		}
		for _, desdStatus := range controllerInstance.GetStatus().GetDpuExtensionServices().GetDpuExtensionServices() {
			if desdStatus == nil {
				continue
			}
			// Like inventory, recover only configured deployments that are not terminal.
			serviceConfig := configuredDeployments[fmt.Sprintf("%s-%s", desdStatus.GetServiceId(), desdStatus.GetVersion())]
			reportedStatus, recoverable := dpuExtensionServiceDeploymentStatusFromSite(desdStatus.GetDeploymentStatus())
			// Core reports a configured service as Unknown until its DPUs observe the config. An
			// Instance PATCH would remove a service REST does not store, so recover it as Pending,
			// the status REST creates a deployment with.
			if desdStatus.GetDeploymentStatus() == corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_UNKNOWN {
				reportedStatus, recoverable = cdbm.DpuExtensionServiceDeploymentStatusPending, true
			}
			if serviceConfig == nil || !recoverable || desdStatus.GetRemoved() != "" {
				continue
			}
			var serviceVpcIDs cdbm.DpuExtensionServiceVpcIDs
			serviceVpcIDs.FromProto(serviceConfig.ServiceVpcIds)
			recovered, cerr := mi.createOrUpdateDpuExtensionServiceDeploymentFromSite(ctx, tx, site, instance, desdStatus, reportedStatus, serviceVpcIDs)
			if cerr != nil {
				return nil, cerr
			}
			if recovered == nil {
				return nil, fmt.Errorf("%w: could not recover Site-reported DPU Extension Service Deployment", errInstanceRecoveryDeferred)
			}
		}

		return instance, nil
	})
	if errors.Is(err, errInstanceRecoveryDeferred) {
		logger.Info().Msg(err.Error())
		return nil
	}
	if err != nil {
		logger.Error().Err(err).Msg("failed to recover Instance from Site inventory")
		return nil
	}
	return instance
}

// deleteInstanceFromDB deletes an instance from the DB
func (mi ManageInstance) deleteInstanceFromDB(ctx context.Context, tx *cdb.Tx, instance *cdbm.Instance, logger zerolog.Logger) error {
	instanceDAO := cdbm.NewInstanceDAO(mi.dbSession)

	// Soft-delete instance
	err := instanceDAO.Delete(ctx, tx, instance.ID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to delete Instance from DB")
		terr := tx.Rollback()
		if terr != nil {
			logger.Error().Err(terr).Msg("failed to rollback transaction")
		}
		return err
	}

	// Delete interface(s) corresponding to instance
	isDAO := cdbm.NewInterfaceDAO(mi.dbSession)

	iss, _, err := isDAO.GetAll(ctx, tx, cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{instance.ID}}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve interfaces from DB")
		terr := tx.Rollback()
		if terr != nil {
			logger.Error().Err(terr).Msg("failed to rollback transaction")
		}
		return err
	}
	for _, is := range iss {
		serr := isDAO.Delete(ctx, tx, is.ID)
		if serr != nil {
			logger.Error().Err(serr).Msg("failed to delete instance subnet for instance from DB")
			terr := tx.Rollback()
			if terr != nil {
				logger.Error().Err(terr).Msg("failed to rollback transaction")
			}
			return serr
		}
	}

	// Delete InfiniBand interface(s) corresponding to instance
	ibiDAO := cdbm.NewInfiniBandInterfaceDAO(mi.dbSession)
	ibis, _, err := ibiDAO.GetAll(ctx, tx, cdbm.InfiniBandInterfaceFilterInput{InstanceIDs: []uuid.UUID{instance.ID}}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve InfiniBand interfaces from DB")
		terr := tx.Rollback()
		if terr != nil {
			logger.Error().Err(terr).Msg("failed to rollback transaction")
		}
		return err
	}
	for _, ibi := range ibis {
		serr := ibiDAO.Delete(ctx, tx, ibi.ID)
		if serr != nil {
			logger.Error().Err(serr).Msg("failed to delete InfiniBand interface for instance from DB")
			terr := tx.Rollback()
			if terr != nil {
				logger.Error().Err(terr).Msg("failed to rollback transaction")
			}
			return serr
		}
	}

	// Delete SpectrumX attachment(s) corresponding to instance
	sxaDAO := cdbm.NewSpectrumXAttachmentDAO(mi.dbSession)
	sxas, _, err := sxaDAO.GetAll(ctx, tx, cdbm.SpectrumXAttachmentFilterInput{InstanceIDs: []uuid.UUID{instance.ID}}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve SpectrumX attachments from DB")
		terr := tx.Rollback()
		if terr != nil {
			logger.Error().Err(terr).Msg("failed to rollback transaction")
		}
		return err
	}
	for _, sxa := range sxas {
		serr := sxaDAO.Delete(ctx, tx, sxa.ID)
		if serr != nil {
			logger.Error().Err(serr).Msg("failed to delete SpectrumX attachment for instance from DB")
			terr := tx.Rollback()
			if terr != nil {
				logger.Error().Err(terr).Msg("failed to rollback transaction")
			}
			return serr
		}
	}

	// Delete NVLink interface(s) corresponding to instance
	nvliDAO := cdbm.NewNVLinkInterfaceDAO(mi.dbSession)
	nvlis, _, err := nvliDAO.GetAll(ctx, tx, cdbm.NVLinkInterfaceFilterInput{InstanceIDs: []uuid.UUID{instance.ID}}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve NVLink interfaces from DB")
		terr := tx.Rollback()
		if terr != nil {
			logger.Error().Err(terr).Msg("failed to rollback transaction")
		}
		return err
	}
	for _, nvli := range nvlis {
		serr := nvliDAO.Delete(ctx, tx, nvli.ID)
		if serr != nil {
			logger.Error().Err(serr).Msg("failed to delete NVLink interface for instance from DB")
			terr := tx.Rollback()
			if terr != nil {
				logger.Error().Err(terr).Msg("failed to rollback transaction")
			}
			return serr
		}
	}

	// Delete SSH Key Group Instance associations
	skgiaDAO := cdbm.NewSSHKeyGroupInstanceAssociationDAO(mi.dbSession)
	skgias, _, err := skgiaDAO.GetAll(ctx, tx, cdbm.SSHKeyGroupInstanceAssociationFilterInput{
		InstanceIDs: []uuid.UUID{instance.ID},
	}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve SSH Key Group Instance associations from DB")
		terr := tx.Rollback()
		if terr != nil {
			logger.Error().Err(terr).Msg("failed to rollback transaction")
		}
		return err
	}
	for _, skgia := range skgias {
		serr := skgiaDAO.Delete(ctx, tx, skgia.ID)
		if serr != nil {
			logger.Error().Err(serr).Msg("failed to delete SSH Key Group Instance association from DB")
			terr := tx.Rollback()
			if terr != nil {
				logger.Error().Err(terr).Msg("failed to rollback transaction")
			}
			return serr
		}
	}

	// Delete DPU Extension Service Deployments of the Instance
	desdDAO := cdbm.NewDpuExtensionServiceDeploymentDAO(mi.dbSession)
	desds, _, err := desdDAO.GetAll(ctx, tx, cdbm.DpuExtensionServiceDeploymentFilterInput{
		InstanceIDs: []uuid.UUID{instance.ID},
	}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve DPU Extension Service Deployments from DB")
		return err
	}
	for _, desd := range desds {
		serr := desdDAO.Delete(ctx, tx, desd.ID)
		if serr != nil {
			logger.Error().Err(serr).Msg("failed to delete DPU Extension Service Deployment from DB")
			return serr
		}
	}

	// Clear isAssigned on the machine
	if instance.MachineID != nil {
		serr := mi.clearMachineIsAssigned(ctx, tx, logger, *instance.MachineID)
		if serr != nil {
			logger.Error().Err(serr).Msg("failed to clear isAssigned field in machine in DB")
			terr := tx.Rollback()
			if terr != nil {
				logger.Error().Err(terr).Msg("failed to rollback transaction")
			}
			return serr
		}
	}

	return nil
}

// clearMachineIsAssigned is a utility function to set the isAssigned state in the machine to false
// tx must be non-nil when calling this function
func (mi ManageInstance) clearMachineIsAssigned(ctx context.Context, tx *cdb.Tx, logger zerolog.Logger, machineID string) error {
	// Serialize with allocation before reading the status that will be restored.
	err := tx.AcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(machineID), false)
	if err != nil {
		logger.Error().Err(err).Msg("failed to take advisory lock on machine for update")
		return err
	}
	mDAO := cdbm.NewMachineDAO(mi.dbSession)
	machine, err := mDAO.GetByID(ctx, tx, machineID, nil, true)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve machine for instance from DB")
		return err
	}
	if !machine.IsAssigned {
		return nil
	}
	updateInput := cdbm.MachineUpdateInput{
		MachineID:  machine.ID,
		IsAssigned: cwutil.GetPtr(false),
		Status:     cwutil.GetPtr(machine.StatusForAssignment(false)),
	}
	_, err = mDAO.Update(ctx, tx, updateInput)
	if err != nil {
		logger.Error().Err(err).Msg("failed to update machine isassigned in DB")
		return err
	}
	if machine.Status != *updateInput.Status {
		_, err = cdbm.NewStatusDetailDAO(mi.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{
			EntityID: machine.ID,
			Status:   *updateInput.Status,
			Message:  cwutil.GetPtr(cdbm.MachineStatusReadyMessage),
		})
		if err != nil {
			logger.Error().Err(err).Msg("failed to create Machine status detail on release")
			return err
		}
	}
	return nil
}

// updateInstanceStatusInDB is helper function to write Instance status updates to DB
func (mi ManageInstance) updateInstanceStatusInDB(ctx context.Context, tx *cdb.Tx, instanceID uuid.UUID, status *string, statusMessage *string, powerStatus *string) error {
	if status == nil && powerStatus == nil {
		return nil
	}
	instanceDAO := cdbm.NewInstanceDAO(mi.dbSession)
	_, err := instanceDAO.Update(ctx, tx, cdbm.InstanceUpdateInput{InstanceID: instanceID, InstanceUpdateCommonInput: cdbm.InstanceUpdateCommonInput{Status: status, PowerStatus: powerStatus}})
	if err != nil {
		return err
	}

	statusDetailDAO := cdbm.NewStatusDetailDAO(mi.dbSession)
	if powerStatus != nil {
		_, err = statusDetailDAO.Create(ctx, tx, cdbm.StatusDetailCreateInput{EntityID: instanceID.String(), Status: *powerStatus, Message: statusMessage})
	} else {
		_, err = statusDetailDAO.Create(ctx, tx, cdbm.StatusDetailCreateInput{EntityID: instanceID.String(), Status: *status, Message: statusMessage})
	}

	if err != nil {
		return err
	}

	return nil
}

// Utility function to get NICo Instance status from Controller Instance state
func getNICoInstanceStatus(controllerInstanceTenantState corev1.TenantState) (string, string) {
	switch controllerInstanceTenantState {
	case corev1.TenantState_PROVISIONING:
		return cdbm.InstanceStatusProvisioning, "Instance is being provisioned on Site"
	case corev1.TenantState_READY:
		return cdbm.InstanceStatusReady, "Instance is ready for use"
	case corev1.TenantState_CONFIGURING:
		return cdbm.InstanceStatusConfiguring, "Instance is being configured on Site"
	case corev1.TenantState_REPAIRING:
		return cdbm.InstanceStatusRepairing, "Instance is undergoing online-repair"
	case corev1.TenantState_TERMINATING:
		return cdbm.InstanceStatusTerminating, "Instance is terminating on Site"
	case corev1.TenantState_TERMINATED:
		return cdbm.InstanceStatusTerminated, "Instance has been terminated on Site"
	case corev1.TenantState_FAILED:
		return cdbm.InstanceStatusError, "Instance is in error state"
	// Deprecated in favor of TenantState_UPDATING
	case corev1.TenantState_DPU_REPROVISIONING:
		return cdbm.InstanceStatusUpdating, "Instance is receiving system firmware updates"
	// Deprecated in favor of TenantState_UPDATING
	case corev1.TenantState_HOST_REPROVISIONING:
		return cdbm.InstanceStatusUpdating, "Instance is receiving system firmware updates"
	case corev1.TenantState_UPDATING:
		return cdbm.InstanceStatusUpdating, "Instance is receiving system firmware updates"
	default:
		return cdbm.InstanceStatusError, "Instance status is unknown"
	}
}

// UpdateInstanceMetadata is a Temporal activity that will trigger an update of an instance's metadata
// if they are found out of sync with the cloud.
func (mi ManageInstance) UpdateInstanceMetadata(ctx context.Context, siteID uuid.UUID, tc client.Client, instanceID uuid.UUID, controllerInstance *corev1.Instance) error {
	logger := log.With().Str("Activity", "UpdateInstanceMetadata").Str("Site ID", siteID.String()).Str("Instance ID", instanceID.String()).Logger()

	logger.Info().Msg("starting activity")

	// Core stages Ethernet Interface updates in update_network_config_request while
	// advancing ConfigVersion, so Config.Network still reports the old Interfaces until
	// the state machine promotes them and advances NetworkConfigVersion without changing
	// ConfigVersion. Defer metadata sync until Status.Network reports SYNCED so a delayed
	// snapshot cannot pass IfVersionMatch and roll back the promoted Interfaces.
	networkStatus := controllerInstance.GetStatus().GetNetwork()
	if (networkStatus != nil && networkStatus.GetConfigsSynced() != corev1.SyncState_SYNCED) ||
		(controllerInstance.GetConfig().GetNetwork() != nil && networkStatus == nil) {
		logger.Info().Msg("deferring Instance metadata update while network configuration is unsynced")
		return nil
	}

	instanceDAO := cdbm.NewInstanceDAO(mi.dbSession)
	instance, err := instanceDAO.GetByID(ctx, nil, instanceID, nil, false)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Instance from DB by ID")
		return err
	}

	logger.Info().Msg("retrieved Instance from DB")

	description := ""
	if instance.Description != nil {
		description = *instance.Description
	}

	// Prepare the labels for the metadata of the nico call.
	labels := []*corev1.Label{}
	for k, v := range instance.Labels {
		labels = append(labels, &corev1.Label{
			Key:   k,
			Value: &v,
		})
	}

	// Build an update request for instance that needs a sync metadata and call UpdateInstance.
	workflowOptions := client.StartWorkflowOptions{
		ID:        "site-instance-update-metadata-" + instanceID.String(),
		TaskQueue: queue.SiteTaskQueue,
	}

	config := controllerInstance.GetConfig()
	if config == nil {
		config = &corev1.InstanceConfig{}
	}

	var ifVersionMatch *string
	if controllerInstance.GetConfigVersion() != "" {
		ifVersionMatch = cwutil.GetPtr(controllerInstance.GetConfigVersion())
	}

	// Core replaces the entire InstanceConfig on UpdateInstanceConfig, so carry
	// the reported config forward intact. IfVersionMatch prevents a delayed
	// inventory snapshot from overwriting a newer config update.
	updateInstanceRequest := &corev1.InstanceConfigUpdateRequest{
		InstanceId:     controllerInstance.GetId(),
		IfVersionMatch: ifVersionMatch,
		Metadata: &corev1.Metadata{
			Name:        instance.Name,
			Description: description,
			Labels:      labels,
		},
		Config: config,
	}

	// The error is only logged because it'll be retried on next inventory update
	we, err := tc.ExecuteWorkflow(ctx, workflowOptions, "UpdateInstance", updateInstanceRequest)
	if err != nil {
		logger.Error().Err(err).Str("Controller Instance ID", controllerInstance.GetId().String()).Msg("failed to trigger workflow to update Instance Metadata")
	} else {
		logger.Info().Str("Workflow ID", we.GetID()).Msg("triggered workflow to update Instance Metadata")
	}

	logger.Info().Msg("completed activity")

	return nil
}

// NewManageInstance returns a new ManageInstance activity
func NewManageInstance(dbSession *cdb.Session, siteClientPool *sc.ClientPool, tc client.Client, cfg *config.Config) ManageInstance {
	return ManageInstance{
		dbSession:      dbSession,
		siteClientPool: siteClientPool,
		tc:             tc,
		cfg:            cfg,
	}
}

// ManageInstanceLifecycleMetrics is an activity wrapper for managing Instance lifecycle metrics
type ManageInstanceLifecycleMetrics struct {
	dbSession            *cdb.Session
	statusTransitionTime *prometheus.GaugeVec
	siteNames            *cwm.SiteNameCache
}

// RecordInstanceStatusTransitionMetrics is a Temporal activity that records duration of important status transitions for Instances
func (milm ManageInstanceLifecycleMetrics) RecordInstanceStatusTransitionMetrics(ctx context.Context, siteID uuid.UUID, instanceLifecycleEvents []cwm.InventoryObjectLifecycleEvent) error {
	logger := log.With().Str("Activity", "RecordInstanceStatusTransitionMetrics").Str("Site ID", siteID.String()).Logger()

	logger.Info().Msg("starting activity")

	siteName, err := milm.siteNames.Get(ctx, milm.dbSession, siteID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Site from DB")
		return err
	}

	logger.Info().Int("EventCount", len(instanceLifecycleEvents)).Str("Site Name", siteName).Msg("processing instance lifecycle events")

	sdDAO := cdbm.NewStatusDetailDAO(milm.dbSession)
	metricsRecorded := 0

	for _, event := range instanceLifecycleEvents {
		statusDetails, _, err := sdDAO.GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{event.ObjectID.String()}}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)})
		if err != nil {
			logger.Error().Err(err).Str("Instance ID", event.ObjectID.String()).Msg("failed to retrieve Status Details for Instance")
			return err
		}

		if event.Created != nil {
			// CREATE event: Measure time from earliest Pending to Ready
			// Requirements:
			// 1. Must have exactly one Ready status (ensures clean transition)
			// 2. Find the earliest Pending status to calculate duration from
			var readySD *cdbm.StatusDetail
			var pendingSD *cdbm.StatusDetail
			readyStatusCount := 0

			for i := range statusDetails {
				if statusDetails[i].Status == cdbm.InstanceStatusReady {
					readyStatusCount++
					// Early exit if multiple Ready statuses found - indicates abnormal state
					if readyStatusCount > 1 {
						break
					}
					readySD = &statusDetails[i]
				} else if statusDetails[i].Status == cdbm.InstanceStatusPending {
					// Find the earliest Pending status (statusDetails sorted by Created DESC)
					pendingSD = &statusDetails[i]
				}
			}

			// Only emit metric if we have exactly 1 Ready and at least 1 Pending
			if readySD != nil && pendingSD != nil && readyStatusCount == 1 {
				dur := readySD.Created.Sub(pendingSD.Created)
				milm.statusTransitionTime.WithLabelValues(siteName, siteID.String(), cwm.InventoryOperationTypeCreate, cdbm.InstanceStatusPending, cdbm.InstanceStatusReady).Set(dur.Seconds())
				metricsRecorded++
				logger.Info().
					Str("Instance ID", event.ObjectID.String()).
					Str("Operation", "CREATE").
					Float64("Duration Seconds", dur.Seconds()).
					Msg("recorded instance lifecycle metric")
			} else {
				logger.Debug().
					Str("Instance ID", event.ObjectID.String()).
					Msg("skipped instance CREATE metric")
			}
		} else if event.Deleted != nil {
			// DELETE event: Measure time from Terminating to actual deletion
			// Find the earliest Terminating status (iterate backwards since sorted DESC)
			var terminatingSD *cdbm.StatusDetail
			for i := range slices.Backward(statusDetails) {
				if statusDetails[i].Status == cdbm.InstanceStatusTerminating {
					terminatingSD = &statusDetails[i]
					break
				}
			}

			if terminatingSD != nil {
				// Calculate duration from Terminating status to deletion time
				dur := event.Deleted.Sub(terminatingSD.Created)
				milm.statusTransitionTime.WithLabelValues(siteName, siteID.String(), cwm.InventoryOperationTypeDelete, cdbm.InstanceStatusTerminating, cdbm.InstanceStatusTerminated).Set(dur.Seconds())
				metricsRecorded++
				logger.Info().
					Str("Instance ID", event.ObjectID.String()).
					Str("Operation", "DELETE").
					Float64("Duration Seconds", dur.Seconds()).
					Msg("recorded instance lifecycle metric")
			} else {
				logger.Debug().
					Str("Instance ID", event.ObjectID.String()).
					Msg("skipped instance DELETE metric")
			}
		}
	}

	logger.Info().Int("MetricsRecorded", metricsRecorded).Msg("completed activity")
	return nil
}

// NewManageInstanceLifecycleMetrics returns a new ManageInstanceLifecycleMetrics activity
func NewManageInstanceLifecycleMetrics(reg prometheus.Registerer, dbSession *cdb.Session, namespace string) ManageInstanceLifecycleMetrics {
	inventoryMetrics := ManageInstanceLifecycleMetrics{
		dbSession: dbSession,
		statusTransitionTime: prometheus.NewGaugeVec(
			prometheus.GaugeOpts{
				Namespace: namespace,
				Name:      "instance_operation_latency_seconds",
				Help:      "Latency in seconds of the most recently recorded completed instance operation for each label set on this worker replica",
			},
			[]string{"site", "site_id", "operation_type", "from_status", "to_status"}),
		siteNames: cwm.NewSiteNameCache(),
	}
	reg.MustRegister(inventoryMetrics.statusTransitionTime)
	return inventoryMetrics
}
