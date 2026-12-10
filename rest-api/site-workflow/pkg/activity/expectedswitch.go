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

// ManageExpectedSwitchInventory is an activity wrapper for Expected Switch inventory collection and publishing
type ManageExpectedSwitchInventory struct {
	config ManageInventoryConfig
}

// linkedExpectedSwitchInfo pairs an Expected Switch with its linked record, so both are published on the same page
type linkedExpectedSwitchInfo struct {
	expectedSwitch       *corev1.ExpectedSwitch
	linkedExpectedSwitch *corev1.LinkedExpectedSwitch
}

// DiscoverExpectedSwitchInventory is an activity to collect Expected Switch inventory and publish to Temporal queue
func (mesi *ManageExpectedSwitchInventory) DiscoverExpectedSwitchInventory(ctx context.Context) error {
	logger := log.With().Str("Activity", "DiscoverExpectedSwitchInventory").Logger()
	logger.Info().Msg("Starting activity")

	inventoryImpl := manageInventoryImpl[string, linkedExpectedSwitchInfo, *corev1.ExpectedSwitchInventory]{
		itemType:               "ExpectedSwitch",
		config:                 mesi.config,
		internalFindIDs:        expectedSwitchFindIDs,
		internalFindByIDs:      expectedSwitchFindByIDs,
		internalPagedInventory: expectedSwitchPagedInventory,
		internalFindFallback: func(ctx context.Context, grpcClient *cclient.CoreGrpcClient) ([]string, []linkedExpectedSwitchInfo, error) {
			return expectedSwitchFindFallback(ctx, &logger, grpcClient)
		},
	}
	return inventoryImpl.CollectAndPublishInventory(ctx, &logger)
}

// Core has no paged find API for Expected Switches, so the ID-based collection path is
// unimplemented and collection goes through the fallback.
func expectedSwitchFindIDs(ctx context.Context, grpcClient *cclient.CoreGrpcClient) ([]string, error) {
	return nil, status.Error(codes.Unimplemented, "")
}

func expectedSwitchFindByIDs(ctx context.Context, grpcClient *cclient.CoreGrpcClient, ids []string) ([]linkedExpectedSwitchInfo, error) {
	return nil, status.Error(codes.Unimplemented, "")
}

// expectedSwitchFindFallback returns every Expected Switch on the Site paired with its linked record.
// A record without an ID is left out of both results, so the two stay the same length.
func expectedSwitchFindFallback(ctx context.Context, logger *zerolog.Logger, grpcClient *cclient.CoreGrpcClient) ([]string, []linkedExpectedSwitchInfo, error) {
	grpcServiceClient := grpcClient.GrpcServiceClient()

	// Call GetAllExpectedSwitches to get full list of ExpectedSwitches on Site
	esList, err := grpcServiceClient.GetAllExpectedSwitches(ctx, &emptypb.Empty{})
	if err != nil {
		logger.Warn().Err(err).Msg("Failed to retrieve ExpectedSwitches using Core gRPC API")
		return nil, nil, err
	}

	// Call GetAllExpectedSwitchesLinked to get linked Switch IDs
	linkedList, err := grpcServiceClient.GetAllExpectedSwitchesLinked(ctx, &emptypb.Empty{})
	if err != nil {
		logger.Warn().Err(err).Msg("Failed to retrieve linked Switch IDs using Core gRPC API")
		return nil, nil, err
	}

	// Linked records are paired with their Expected Switch by BMC MAC address
	linkedSwitchesByKey := make(map[string]*corev1.LinkedExpectedSwitch)
	for _, linked := range linkedList.GetExpectedSwitches() {
		linkedSwitchesByKey[linked.BmcMacAddress] = linked
	}

	ids := []string{}
	items := []linkedExpectedSwitchInfo{}
	for _, es := range esList.GetExpectedSwitches() {
		// Discard records without ID
		if es.ExpectedSwitchId == nil || es.ExpectedSwitchId.Value == "" {
			logger.Warn().Str("MAC", es.BmcMacAddress).Str("Serial", es.SwitchSerialNumber).Msg("Discarding ExpectedSwitch without ID")
			continue
		}
		ids = append(ids, es.ExpectedSwitchId.Value)
		items = append(items, linkedExpectedSwitchInfo{
			expectedSwitch:       es,
			linkedExpectedSwitch: linkedSwitchesByKey[es.BmcMacAddress],
		})
	}

	return ids, items, nil
}

func expectedSwitchPagedInventory(allItemIDs []string, pagedItems []linkedExpectedSwitchInfo, input *pagedInventoryInput) *corev1.ExpectedSwitchInventory {
	pagedExpectedSwitches := make([]*corev1.ExpectedSwitch, 0, len(pagedItems))
	pagedLinkedSwitches := make([]*corev1.LinkedExpectedSwitch, 0, len(pagedItems))
	for _, info := range pagedItems {
		pagedExpectedSwitches = append(pagedExpectedSwitches, info.expectedSwitch)
		// Only add LinkedExpectedSwitch if it exists (it may be nil if no match was found)
		if info.linkedExpectedSwitch != nil {
			pagedLinkedSwitches = append(pagedLinkedSwitches, info.linkedExpectedSwitch)
		}
	}

	// Create an inventory page with the subset of ExpectedSwitches and matching LinkedSwitches
	inventory := &corev1.ExpectedSwitchInventory{
		ExpectedSwitches: pagedExpectedSwitches,
		LinkedSwitches:   pagedLinkedSwitches,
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

// NewManageExpectedSwitchInventory returns a ManageInventory implementation for Expected Switch activity
func NewManageExpectedSwitchInventory(config ManageInventoryConfig) ManageExpectedSwitchInventory {
	return ManageExpectedSwitchInventory{
		config: config,
	}
}

// ManageExpectedSwitch is an activity wrapper for Expected Switch management
type ManageExpectedSwitch struct {
	coreGrpcAtomicClient *cclient.CoreGrpcAtomicClient
}

// NewManageExpectedSwitch returns a new ManageExpectedSwitch client
func NewManageExpectedSwitch(coreGrpcAtomicClient *cclient.CoreGrpcAtomicClient) ManageExpectedSwitch {
	return ManageExpectedSwitch{
		coreGrpcAtomicClient: coreGrpcAtomicClient,
	}
}

// CreateExpectedSwitchOnSite creates Expected Switch with NICo
func (mes *ManageExpectedSwitch) CreateExpectedSwitchOnSite(ctx context.Context, request *corev1.ExpectedSwitch) error {
	logger := log.With().Str("Activity", "CreateExpectedSwitchOnSite").Logger()

	logger.Info().Msg("Starting activity")

	var err error

	// Validate request
	if request == nil {
		err = errors.New("received empty create Expected Switch request")
	} else if request.GetExpectedSwitchId().GetValue() == "" {
		err = errors.New("received create Expected Switch request without required id field")
	} else if request.GetBmcMacAddress() == "" || request.GetSwitchSerialNumber() == "" {
		err = errors.New("received create Expected Switch request with missing MAC or serial")
	}

	if err != nil {
		return temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeInvalidRequest, err)
	}

	// Call Core gRPC API endpoint
	grpcClient := mes.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return cclient.ErrCoreGrpcClientNotConnected
	}
	grpcServiceClient := grpcClient.GrpcServiceClient()

	// Call Core gRPC endpoint
	start := time.Now()
	_, err = grpcServiceClient.AddExpectedSwitch(ctx, request)
	duration := time.Since(start)
	if err != nil {
		logger.Warn().Err(err).Dur("grpc_duration", duration).Msg("Failed to create Expected Switch using Core gRPC API")
		return swe.WrapErr(err)
	}
	logger.Info().Dur("grpc_duration", duration).Msg("Completed activity")

	return nil
}

// UpdateExpectedSwitchOnSite updates Expected Switch on NICo
func (mes *ManageExpectedSwitch) UpdateExpectedSwitchOnSite(ctx context.Context, request *corev1.ExpectedSwitch) error {
	logger := log.With().Str("Activity", "UpdateExpectedSwitchOnSite").Logger()

	logger.Info().Msg("Starting activity")

	var err error

	// Validate request
	if request == nil {
		err = errors.New("received empty update Expected Switch request")
	} else if request.GetExpectedSwitchId().GetValue() == "" {
		err = errors.New("received update Expected Switch request without required id field")
	} else if request.GetBmcMacAddress() == "" || request.GetSwitchSerialNumber() == "" {
		err = errors.New("received update Expected Switch request with missing MAC or serial")
	}

	if err != nil {
		return temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeInvalidRequest, err)
	}

	// Call Core gRPC API endpoint
	grpcClient := mes.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return cclient.ErrCoreGrpcClientNotConnected
	}
	grpcServiceClient := grpcClient.GrpcServiceClient()

	start := time.Now()
	_, err = grpcServiceClient.UpdateExpectedSwitch(ctx, request)
	duration := time.Since(start)
	if err != nil {
		logger.Warn().Err(err).Dur("grpc_duration", duration).Msg("Failed to update Expected Switch using Core gRPC API")
		return swe.WrapErr(err)
	}
	logger.Info().Dur("grpc_duration", duration).Msg("Completed activity")

	return nil
}

// CreateExpectedSwitchOnFlow is retained as a no-op for compatibility with
// workflow histories recorded before direct Flow writes were removed.
// Remove it after the matching `GetVersion` branch is retired and those
// histories can no longer be replayed.
func (*ManageExpectedSwitch) CreateExpectedSwitchOnFlow(context.Context, *corev1.ExpectedSwitch) error {
	return nil
}

// DeleteExpectedSwitchOnSite deletes Expected Switch on NICo
func (mes *ManageExpectedSwitch) DeleteExpectedSwitchOnSite(ctx context.Context, request *corev1.ExpectedSwitchRequest) error {
	logger := log.With().Str("Activity", "DeleteExpectedSwitchOnSite").Logger()

	logger.Info().Msg("Starting activity")

	var err error

	// Validate request
	if request == nil {
		err = errors.New("received empty delete Expected Switch request")
	} else if request.GetExpectedSwitchId().GetValue() == "" {
		err = errors.New("received delete Expected Switch request without required id field")
	}

	if err != nil {
		return temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeInvalidRequest, err)
	}

	// Call Core gRPC API endpoint
	grpcClient := mes.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return cclient.ErrCoreGrpcClientNotConnected
	}
	grpcServiceClient := grpcClient.GrpcServiceClient()

	start := time.Now()
	_, err = grpcServiceClient.DeleteExpectedSwitch(ctx, request)
	duration := time.Since(start)
	if err != nil {
		logger.Warn().Err(err).Dur("grpc_duration", duration).Msg("Failed to delete Expected Switch using Core gRPC API")
		return swe.WrapErr(err)
	}
	logger.Info().Dur("grpc_duration", duration).Msg("Completed activity")

	return nil
}
