// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package activity

import (
	"context"
	"errors"
	"time"

	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"go.temporal.io/sdk/temporal"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/types/known/emptypb"
	"google.golang.org/protobuf/types/known/timestamppb"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	cclient "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
)

// ManageExpectedPowerShelfInventory is an activity wrapper for Expected Power Shelf inventory collection and publishing
type ManageExpectedPowerShelfInventory struct {
	config ManageInventoryConfig
}

// linkedExpectedPowerShelfInfo pairs an Expected Power Shelf with its linked record, so both are published on the same page
type linkedExpectedPowerShelfInfo struct {
	expectedPowerShelf       *corev1.ExpectedPowerShelf
	linkedExpectedPowerShelf *corev1.LinkedExpectedPowerShelf
}

// DiscoverExpectedPowerShelfInventory is an activity to collect Expected Power Shelf inventory and publish to Temporal queue
func (mepsi *ManageExpectedPowerShelfInventory) DiscoverExpectedPowerShelfInventory(ctx context.Context) error {
	logger := log.With().Str("Activity", "DiscoverExpectedPowerShelfInventory").Logger()
	logger.Info().Msg("Starting activity")

	inventoryImpl := manageInventoryImpl[string, linkedExpectedPowerShelfInfo, *corev1.ExpectedPowerShelfInventory]{
		itemType:               "ExpectedPowerShelf",
		config:                 mepsi.config,
		internalFindIDs:        expectedPowerShelfFindIDs,
		internalFindByIDs:      expectedPowerShelfFindByIDs,
		internalPagedInventory: expectedPowerShelfPagedInventory,
		internalFindFallback: func(ctx context.Context, grpcClient *cclient.CoreGrpcClient) ([]string, []linkedExpectedPowerShelfInfo, error) {
			return expectedPowerShelfFindFallback(ctx, &logger, grpcClient)
		},
	}
	return inventoryImpl.CollectAndPublishInventory(ctx, &logger)
}

// Core has no paged find API for Expected Power Shelves, so the ID-based collection path is
// unimplemented and collection goes through the fallback.
func expectedPowerShelfFindIDs(ctx context.Context, grpcClient *cclient.CoreGrpcClient) ([]string, error) {
	return nil, status.Error(codes.Unimplemented, "")
}

func expectedPowerShelfFindByIDs(ctx context.Context, grpcClient *cclient.CoreGrpcClient, ids []string) ([]linkedExpectedPowerShelfInfo, error) {
	return nil, status.Error(codes.Unimplemented, "")
}

// expectedPowerShelfFindFallback returns every Expected Power Shelf on the Site paired with its linked record.
// A record without an ID is left out of both results, so the two stay the same length.
func expectedPowerShelfFindFallback(ctx context.Context, logger *zerolog.Logger, grpcClient *cclient.CoreGrpcClient) ([]string, []linkedExpectedPowerShelfInfo, error) {
	grpcServiceClient := grpcClient.GrpcServiceClient()

	// Call GetAllExpectedPowerShelves to get full list of ExpectedPowerShelves on Site
	epsList, err := grpcServiceClient.GetAllExpectedPowerShelves(ctx, &emptypb.Empty{})
	if err != nil {
		logger.Warn().Err(err).Msg("Failed to retrieve ExpectedPowerShelves using Core gRPC API")
		return nil, nil, err
	}

	// Call GetAllExpectedPowerShelvesLinked to get linked Power Shelf IDs
	linkedList, err := grpcServiceClient.GetAllExpectedPowerShelvesLinked(ctx, &emptypb.Empty{})
	if err != nil {
		logger.Warn().Err(err).Msg("Failed to retrieve linked Power Shelf IDs using Core gRPC API")
		return nil, nil, err
	}

	// Linked records are paired with their Expected Power Shelf by BMC MAC address
	linkedPowerShelvesByKey := make(map[string]*corev1.LinkedExpectedPowerShelf)
	for _, linked := range linkedList.GetExpectedPowerShelves() {
		linkedPowerShelvesByKey[linked.BmcMacAddress] = linked
	}

	ids := []string{}
	items := []linkedExpectedPowerShelfInfo{}
	for _, eps := range epsList.GetExpectedPowerShelves() {
		// Discard records without ID
		if eps.ExpectedPowerShelfId == nil || eps.ExpectedPowerShelfId.Value == "" {
			logger.Warn().Str("MAC", eps.BmcMacAddress).Str("Serial", eps.ShelfSerialNumber).Msg("Discarding ExpectedPowerShelf without ID")
			continue
		}
		ids = append(ids, eps.ExpectedPowerShelfId.Value)
		items = append(items, linkedExpectedPowerShelfInfo{
			expectedPowerShelf:       eps,
			linkedExpectedPowerShelf: linkedPowerShelvesByKey[eps.BmcMacAddress],
		})
	}

	return ids, items, nil
}

func expectedPowerShelfPagedInventory(allItemIDs []string, pagedItems []linkedExpectedPowerShelfInfo, input *pagedInventoryInput) *corev1.ExpectedPowerShelfInventory {
	pagedExpectedPowerShelves := make([]*corev1.ExpectedPowerShelf, 0, len(pagedItems))
	pagedLinkedPowerShelves := make([]*corev1.LinkedExpectedPowerShelf, 0, len(pagedItems))
	for _, info := range pagedItems {
		pagedExpectedPowerShelves = append(pagedExpectedPowerShelves, info.expectedPowerShelf)
		// Only add LinkedExpectedPowerShelf if it exists (it may be nil if no match was found)
		if info.linkedExpectedPowerShelf != nil {
			pagedLinkedPowerShelves = append(pagedLinkedPowerShelves, info.linkedExpectedPowerShelf)
		}
	}

	// Create an inventory page with the subset of ExpectedPowerShelves and matching LinkedPowerShelves
	inventory := &corev1.ExpectedPowerShelfInventory{
		ExpectedPowerShelves: pagedExpectedPowerShelves,
		LinkedPowerShelves:   pagedLinkedPowerShelves,
		Timestamp: &timestamppb.Timestamp{
			Seconds: time.Now().Unix(),
		},
		InventoryStatus: input.status,
		StatusMsg:       input.statusMessage,
		InventoryPage:   input.buildPage(),
	}
	if inventory.InventoryPage != nil {
		inventory.InventoryPage.ItemIds = allItemIDs
	}
	return inventory
}

// NewManageExpectedPowerShelfInventory returns a ManageInventory implementation for Expected Power Shelf activity
func NewManageExpectedPowerShelfInventory(config ManageInventoryConfig) ManageExpectedPowerShelfInventory {
	return ManageExpectedPowerShelfInventory{
		config: config,
	}
}

// ManageExpectedPowerShelf is an activity wrapper for Expected Power Shelf management
type ManageExpectedPowerShelf struct {
	coreGrpcAtomicClient *cclient.CoreGrpcAtomicClient
}

// NewManageExpectedPowerShelf returns a new ManageExpectedPowerShelf client
func NewManageExpectedPowerShelf(coreGrpcAtomicClient *cclient.CoreGrpcAtomicClient) ManageExpectedPowerShelf {
	return ManageExpectedPowerShelf{
		coreGrpcAtomicClient: coreGrpcAtomicClient,
	}
}

// CreateExpectedPowerShelfOnSite creates Expected Power Shelf with NICo
func (meps *ManageExpectedPowerShelf) CreateExpectedPowerShelfOnSite(ctx context.Context, request *corev1.ExpectedPowerShelf) error {
	logger := log.With().Str("Activity", "CreateExpectedPowerShelfOnSite").Logger()

	logger.Info().Msg("Starting activity")

	var err error

	// Validate request
	if request == nil {
		err = errors.New("received empty create Expected Power Shelf request")
	} else if request.GetExpectedPowerShelfId().GetValue() == "" {
		err = errors.New("received create Expected Power Shelf request without required id field")
	} else if request.GetBmcMacAddress() == "" || request.GetShelfSerialNumber() == "" {
		err = errors.New("received create Expected Power Shelf request with missing MAC or serial")
	}

	if err != nil {
		return temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeInvalidRequest, err)
	}

	// Call Core gRPC API endpoint
	grpcClient := meps.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return cclient.ErrCoreGrpcClientNotConnected
	}
	grpcServiceClient := grpcClient.GrpcServiceClient()

	// Call Core gRPC endpoint
	start := time.Now()
	_, err = grpcServiceClient.AddExpectedPowerShelf(ctx, request)
	duration := time.Since(start)
	if err != nil {
		logger.Warn().Err(err).Dur("grpc_duration", duration).Msg("Failed to create Expected Power Shelf using Core gRPC API")
		return swe.WrapErr(err)
	}
	logger.Info().Dur("grpc_duration", duration).Msg("Completed activity")

	return nil
}

// UpdateExpectedPowerShelfOnSite updates Expected Power Shelf on NICo
func (meps *ManageExpectedPowerShelf) UpdateExpectedPowerShelfOnSite(ctx context.Context, request *corev1.ExpectedPowerShelf) error {
	logger := log.With().Str("Activity", "UpdateExpectedPowerShelfOnSite").Logger()

	logger.Info().Msg("Starting activity")

	var err error

	// Validate request
	if request == nil {
		err = errors.New("received empty update Expected Power Shelf request")
	} else if request.GetExpectedPowerShelfId().GetValue() == "" {
		err = errors.New("received update Expected Power Shelf request without required id field")
	} else if request.GetBmcMacAddress() == "" || request.GetShelfSerialNumber() == "" {
		err = errors.New("received update Expected Power Shelf request with missing MAC or serial")
	}

	if err != nil {
		return temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeInvalidRequest, err)
	}

	// Call Core gRPC API endpoint
	grpcClient := meps.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return cclient.ErrCoreGrpcClientNotConnected
	}
	grpcServiceClient := grpcClient.GrpcServiceClient()

	start := time.Now()
	_, err = grpcServiceClient.UpdateExpectedPowerShelf(ctx, request)
	duration := time.Since(start)
	if err != nil {
		logger.Warn().Err(err).Dur("grpc_duration", duration).Msg("Failed to update Expected Power Shelf using Core gRPC API")
		return swe.WrapErr(err)
	}
	logger.Info().Dur("grpc_duration", duration).Msg("Completed activity")

	return nil
}

// CreateExpectedPowerShelfOnFlow is retained as a no-op for compatibility with
// workflow histories recorded before direct Flow writes were removed.
// Remove it after the matching `GetVersion` branch is retired and those
// histories can no longer be replayed.
func (*ManageExpectedPowerShelf) CreateExpectedPowerShelfOnFlow(context.Context, *corev1.ExpectedPowerShelf) error {
	return nil
}

// DeleteExpectedPowerShelfOnSite deletes Expected Power Shelf on NICo
func (meps *ManageExpectedPowerShelf) DeleteExpectedPowerShelfOnSite(ctx context.Context, request *corev1.ExpectedPowerShelfRequest) error {
	logger := log.With().Str("Activity", "DeleteExpectedPowerShelfOnSite").Logger()

	logger.Info().Msg("Starting activity")

	var err error

	// Validate request
	if request == nil {
		err = errors.New("received empty delete Expected Power Shelf request")
	} else if request.GetExpectedPowerShelfId().GetValue() == "" {
		err = errors.New("received delete Expected Power Shelf request without required id field")
	}

	if err != nil {
		return temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeInvalidRequest, err)
	}

	// Call Core gRPC API endpoint
	grpcClient := meps.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return cclient.ErrCoreGrpcClientNotConnected
	}
	grpcServiceClient := grpcClient.GrpcServiceClient()

	start := time.Now()
	_, err = grpcServiceClient.DeleteExpectedPowerShelf(ctx, request)
	duration := time.Since(start)
	if err != nil {
		logger.Warn().Err(err).Dur("grpc_duration", duration).Msg("Failed to delete Expected Power Shelf using Core gRPC API")
		return swe.WrapErr(err)
	}
	logger.Info().Dur("grpc_duration", duration).Msg("Completed activity")

	return nil
}
