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

// ManageExpectedMachineInventory is an activity wrapper for Expected Machine inventory collection and publishing
type ManageExpectedMachineInventory struct {
	config ManageInventoryConfig
}

// linkedExpectedMachineInfo pairs an Expected Machine with its linked record, so both are published on the same page
type linkedExpectedMachineInfo struct {
	expectedMachine       *corev1.ExpectedMachine
	linkedExpectedMachine *corev1.LinkedExpectedMachine
}

// DiscoverExpectedMachineInventory is an activity to collect Expected Machine inventory and publish to Temporal queue
func (memi *ManageExpectedMachineInventory) DiscoverExpectedMachineInventory(ctx context.Context) error {
	logger := log.With().Str("Activity", "DiscoverExpectedMachineInventory").Logger()
	logger.Info().Msg("Starting activity")

	inventoryImpl := manageInventoryImpl[string, linkedExpectedMachineInfo, *corev1.ExpectedMachineInventory]{
		itemType:               "ExpectedMachine",
		config:                 memi.config,
		internalFindIDs:        expectedMachineFindIDs,
		internalFindByIDs:      expectedMachineFindByIDs,
		internalPagedInventory: expectedMachinePagedInventory,
		internalFindFallback: func(ctx context.Context, grpcClient *cclient.CoreGrpcClient) ([]string, []linkedExpectedMachineInfo, error) {
			return expectedMachineFindFallback(ctx, &logger, grpcClient)
		},
	}
	return inventoryImpl.CollectAndPublishInventory(ctx, &logger)
}

// Core has no paged find API for Expected Machines, so the ID-based collection path is
// unimplemented and collection goes through the fallback.
func expectedMachineFindIDs(ctx context.Context, grpcClient *cclient.CoreGrpcClient) ([]string, error) {
	return nil, status.Error(codes.Unimplemented, "")
}

func expectedMachineFindByIDs(ctx context.Context, grpcClient *cclient.CoreGrpcClient, ids []string) ([]linkedExpectedMachineInfo, error) {
	return nil, status.Error(codes.Unimplemented, "")
}

// expectedMachineFindFallback returns every Expected Machine on the Site paired with its linked record.
// A record without an ID is left out of both results, so the two stay the same length.
func expectedMachineFindFallback(ctx context.Context, logger *zerolog.Logger, grpcClient *cclient.CoreGrpcClient) ([]string, []linkedExpectedMachineInfo, error) {
	grpcServiceClient := grpcClient.GrpcServiceClient()

	// Call GetAllExpectedMachines to get full list of ExpectedMachines on Site
	emList, err := grpcServiceClient.GetAllExpectedMachines(ctx, &emptypb.Empty{})
	if err != nil {
		logger.Warn().Err(err).Msg("Failed to retrieve ExpectedMachines using Core gRPC API")
		return nil, nil, err
	}

	// Call GetAllExpectedMachinesLinked to get linked Machine IDs
	linkedList, err := grpcServiceClient.GetAllExpectedMachinesLinked(ctx, &emptypb.Empty{})
	if err != nil {
		logger.Warn().Err(err).Msg("Failed to retrieve linked Machine IDs using Core gRPC API")
		return nil, nil, err
	}

	// Linked records are paired with their Expected Machine by BMC MAC address
	linkedMachinesByKey := make(map[string]*corev1.LinkedExpectedMachine)
	for _, linked := range linkedList.GetExpectedMachines() {
		linkedMachinesByKey[linked.BmcMacAddress] = linked
	}

	ids := []string{}
	items := []linkedExpectedMachineInfo{}
	for _, em := range emList.GetExpectedMachines() {
		// Discard records without ID
		if em.Id == nil || em.Id.Value == "" {
			logger.Warn().Str("MAC", em.BmcMacAddress).Str("Serial", em.ChassisSerialNumber).Msg("Discarding ExpectedMachine without ID")
			continue
		}
		ids = append(ids, em.Id.Value)
		items = append(items, linkedExpectedMachineInfo{
			expectedMachine:       em,
			linkedExpectedMachine: linkedMachinesByKey[em.BmcMacAddress],
		})
	}

	return ids, items, nil
}

func expectedMachinePagedInventory(allItemIDs []string, pagedItems []linkedExpectedMachineInfo, input *pagedInventoryInput) *corev1.ExpectedMachineInventory {
	pagedExpectedMachines := make([]*corev1.ExpectedMachine, 0, len(pagedItems))
	pagedLinkedMachines := make([]*corev1.LinkedExpectedMachine, 0, len(pagedItems))
	for _, info := range pagedItems {
		pagedExpectedMachines = append(pagedExpectedMachines, info.expectedMachine)
		// Only add LinkedExpectedMachine if it exists (it may be nil if no match was found)
		if info.linkedExpectedMachine != nil {
			pagedLinkedMachines = append(pagedLinkedMachines, info.linkedExpectedMachine)
		}
	}

	// Create an inventory page with the subset of ExpectedMachines and matching LinkedMachines
	inventory := &corev1.ExpectedMachineInventory{
		ExpectedMachines: pagedExpectedMachines,
		LinkedMachines:   pagedLinkedMachines,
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

// NewManageExpectedMachineInventory returns a ManageInventory implementation for Expected Machine activity
func NewManageExpectedMachineInventory(config ManageInventoryConfig) ManageExpectedMachineInventory {
	return ManageExpectedMachineInventory{
		config: config,
	}
}

// ManageExpectedMachine is an activity wrapper for Expected Machine management
type ManageExpectedMachine struct {
	coreGrpcAtomicClient *cclient.CoreGrpcAtomicClient
}

// NewManageExpectedMachine returns a new ManageExpectedMachine client
func NewManageExpectedMachine(coreGrpcAtomicClient *cclient.CoreGrpcAtomicClient) ManageExpectedMachine {
	return ManageExpectedMachine{
		coreGrpcAtomicClient: coreGrpcAtomicClient,
	}
}

// CreateExpectedMachineOnSite creates Expected Machine with NICo
func (mem *ManageExpectedMachine) CreateExpectedMachineOnSite(ctx context.Context, request *corev1.ExpectedMachine) error {
	logger := log.With().Str("Activity", "CreateExpectedMachineOnSite").Logger()

	logger.Info().Msg("Starting activity")

	var err error

	// Validate request
	if request == nil {
		err = errors.New("received empty create Expected Machine request")
	} else if request.GetId().GetValue() == "" {
		err = errors.New("received create Expected Machine request without required id field")
	} else if request.GetBmcMacAddress() == "" || request.GetChassisSerialNumber() == "" {
		err = errors.New("received create Expected Machine request with missing MAC or serial")
	}

	if err != nil {
		return temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeInvalidRequest, err)
	}

	// Call Core gRPC API endpoint
	grpcClient := mem.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return cclient.ErrCoreGrpcClientNotConnected
	}
	grpcServiceClient := grpcClient.GrpcServiceClient()

	// Call Core gRPC endpoint
	start := time.Now()
	_, err = grpcServiceClient.AddExpectedMachine(ctx, request)
	duration := time.Since(start)
	if err != nil {
		logger.Warn().Err(err).Dur("grpc_duration", duration).Msg("Failed to create Expected Machine using Core gRPC API")
		return swe.WrapErr(err)
	}
	logger.Info().Dur("grpc_duration", duration).Msg("Completed activity")

	return nil
}

// UpdateExpectedMachineOnSite updates Expected Machine on NICo
func (mem *ManageExpectedMachine) UpdateExpectedMachineOnSite(ctx context.Context, request *corev1.ExpectedMachine) error {
	logger := log.With().Str("Activity", "UpdateExpectedMachineOnSite").Logger()

	logger.Info().Msg("Starting activity")

	var err error

	// Validate request
	if request == nil {
		err = errors.New("received empty update Expected Machine request")
	} else if request.GetId().GetValue() == "" {
		err = errors.New("received update Expected Machine request without required id field")
	} else if request.GetBmcMacAddress() == "" || request.GetChassisSerialNumber() == "" {
		err = errors.New("received update Expected Machine request with missing MAC or serial")
	}

	if err != nil {
		return temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeInvalidRequest, err)
	}

	// Call Core gRPC API endpoint
	grpcClient := mem.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return cclient.ErrCoreGrpcClientNotConnected
	}
	grpcServiceClient := grpcClient.GrpcServiceClient()

	start := time.Now()
	_, err = grpcServiceClient.UpdateExpectedMachine(ctx, request)
	duration := time.Since(start)
	if err != nil {
		logger.Warn().Err(err).Dur("grpc_duration", duration).Msg("Failed to update Expected Machine using Core gRPC API")
		return swe.WrapErr(err)
	}
	logger.Info().Dur("grpc_duration", duration).Msg("Completed activity")

	return nil
}

// DeleteExpectedMachineOnSite deletes Expected Machine on NICo
func (mem *ManageExpectedMachine) DeleteExpectedMachineOnSite(ctx context.Context, request *corev1.ExpectedMachineRequest) error {
	logger := log.With().Str("Activity", "DeleteExpectedMachineOnSite").Logger()

	logger.Info().Msg("Starting activity")

	var err error

	// Validate request
	if request == nil {
		err = errors.New("received empty delete Expected Machine request")
	} else if request.GetId().GetValue() == "" {
		err = errors.New("received delete Expected Machine request without required id field")
	}

	if err != nil {
		return temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeInvalidRequest, err)
	}

	// Call Core gRPC API endpoint
	grpcClient := mem.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return cclient.ErrCoreGrpcClientNotConnected
	}
	grpcServiceClient := grpcClient.GrpcServiceClient()

	start := time.Now()
	_, err = grpcServiceClient.DeleteExpectedMachine(ctx, request)
	duration := time.Since(start)
	if err != nil {
		logger.Warn().Err(err).Dur("grpc_duration", duration).Msg("Failed to delete Expected Machine using Core gRPC API")
		return swe.WrapErr(err)
	}
	logger.Info().Dur("grpc_duration", duration).Msg("Completed activity")

	return nil
}

// CreateExpectedMachinesOnSite creates multiple Expected Machines with NICo using the nico batch endpoint
func (mem *ManageExpectedMachine) CreateExpectedMachinesOnSite(ctx context.Context, request *corev1.BatchExpectedMachineOperationRequest) (*corev1.BatchExpectedMachineOperationResponse, error) {
	logger := log.With().Str("Activity", "CreateExpectedMachinesOnSite").Logger()

	logger.Info().Msg("Starting activity")

	var err error

	// Validate request
	if request == nil {
		err = errors.New("received empty batch create Expected Machine request")
	} else if request.GetExpectedMachines() == nil || len(request.GetExpectedMachines().GetExpectedMachines()) == 0 {
		err = errors.New("received batch create Expected Machine request with empty list")
	}

	if err != nil {
		return nil, temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeInvalidRequest, err)
	}

	// Call Site Controller gRPC batch endpoint
	grpcClient := mem.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return nil, cclient.ErrCoreGrpcClientNotConnected
	}
	grpcServiceClient := grpcClient.GrpcServiceClient()

	// Call the batch CreateExpectedMachines endpoint
	start := time.Now()
	response, err := grpcServiceClient.CreateExpectedMachines(ctx, request)
	duration := time.Since(start)
	if err != nil {
		logger.Warn().Err(err).Dur("grpc_duration", duration).Msg("Failed to create Expected Machines using Core gRPC API")
		return nil, swe.WrapErr(err)
	}

	// Calculate success/failure counts from results for logging
	successes := 0
	failures := 0
	for _, result := range response.GetResults() {
		if result.GetSuccess() {
			successes++
		} else {
			failures++
		}
	}

	logger.Info().
		Int("Total", len(request.GetExpectedMachines().GetExpectedMachines())).
		Int("Succeeded", successes).
		Int("Failed", failures).
		Dur("grpc_duration", duration).
		Msg("Completed activity")

	return response, nil
}

// CreateExpectedMachineOnFlow is retained as a no-op for compatibility with
// workflow histories recorded before direct Flow writes were removed.
// Remove it after the matching `GetVersion` branch is retired and those
// histories can no longer be replayed.
func (*ManageExpectedMachine) CreateExpectedMachineOnFlow(context.Context, *corev1.ExpectedMachine) error {
	return nil
}

// CreateExpectedMachinesOnFlow is retained as a no-op for compatibility with
// workflow histories recorded before direct Flow writes were removed.
// Remove it after the matching `GetVersion` branch is retired and those
// histories can no longer be replayed.
func (*ManageExpectedMachine) CreateExpectedMachinesOnFlow(context.Context, *corev1.BatchExpectedMachineOperationRequest) error {
	return nil
}

// UpdateExpectedMachinesOnSite updates multiple Expected Machines on NICo using the batch endpoint
func (mem *ManageExpectedMachine) UpdateExpectedMachinesOnSite(ctx context.Context, request *corev1.BatchExpectedMachineOperationRequest) (*corev1.BatchExpectedMachineOperationResponse, error) {
	logger := log.With().Str("Activity", "UpdateExpectedMachinesOnSite").Logger()

	logger.Info().Msg("Starting activity")

	var err error

	// Validate request
	if request == nil {
		err = errors.New("received empty batch update Expected Machine request")
	} else if request.GetExpectedMachines() == nil || len(request.GetExpectedMachines().GetExpectedMachines()) == 0 {
		err = errors.New("received batch update Expected Machine request with empty list")
	}

	if err != nil {
		return nil, temporal.NewNonRetryableApplicationError(err.Error(), swe.ErrTypeInvalidRequest, err)
	}

	// Call Site Controller gRPC batch endpoint
	grpcClient := mem.coreGrpcAtomicClient.GetClient()
	if grpcClient == nil {
		return nil, cclient.ErrCoreGrpcClientNotConnected
	}
	grpcServiceClient := grpcClient.GrpcServiceClient()

	// Call the batch UpdateExpectedMachines endpoint
	start := time.Now()
	response, err := grpcServiceClient.UpdateExpectedMachines(ctx, request)
	duration := time.Since(start)
	if err != nil {
		logger.Warn().Err(err).Dur("grpc_duration", duration).Msg("Failed to update Expected Machines using Core gRPC API")
		return nil, swe.WrapErr(err)
	}

	// Calculate success/failure counts from results for logging
	successes := 0
	failures := 0
	for _, result := range response.GetResults() {
		if result.GetSuccess() {
			successes++
		} else {
			failures++
		}
	}

	logger.Info().
		Int("Total", len(request.GetExpectedMachines().GetExpectedMachines())).
		Int("Succeeded", successes).
		Int("Failed", failures).
		Dur("grpc_duration", duration).
		Msg("Completed activity")

	return response, nil
}
