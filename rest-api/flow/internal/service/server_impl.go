// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

// Package service implements the gRPC server for NICo Flow, the rack-level asset management system.
// It provides APIs for managing rack-level assets including creating, retrieving, and updating
// rack and component information.
//
// TODO: This file is getting large. Consider splitting into multiple module files
package service

import (
	"bytes"
	"cmp"
	"context"
	"errors"
	"fmt"
	"regexp"
	"slices"
	"sort"
	"strings"

	"github.com/google/uuid"
	"github.com/rs/zerolog/log"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/types/known/emptypb"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/converter/protobuf"
	dbquery "github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/query"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/firmwareauth"
	inventorymanager "github.com/NVIDIA/infra-controller/rest-api/flow/internal/inventory/manager"
	inventoryresolver "github.com/NVIDIA/infra-controller/rest-api/flow/internal/inventory/resolver"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/nicoapi"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/operation"
	operationrunmanager "github.com/NVIDIA/infra-controller/rest-api/flow/internal/operationrun/manager"
	taskschedule "github.com/NVIDIA/infra-controller/rest-api/flow/internal/scheduler/taskschedule"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/secret"
	taskcommon "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/common"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/conflict"
	taskmanager "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/manager"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operationrules"
	operations "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	taskstore "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/store"
	identifier "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/Identifier"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/component"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/rack"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/metadata"
	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
)

// FlowServerImpl implements the gRPC Flow server interface.
// It acts as an adapter between gRPC protobuf messages and the internal managers,
// handling protobuf conversion and delegating business logic to the InventoryManager.
type FlowServerImpl struct {
	firmwareReader             componentFirmwareReader     // Shared NICo client for passive firmware details
	powerReader                componentPowerReader        // Shared NICo client for passive power details
	nvLinkDomains              nvLinkDomainClient          // Shared NICo client for Core NVLink Domains
	inventoryManager           inventorymanager.Manager    // Business logic manager for inventory operations
	taskManager                taskmanager.Manager         // Task manager for orchestrating task lifecycle
	taskStore                  taskstore.Store             // Task store for task queries
	taskScheduleStore          taskschedule.Store          // Persistence layer for task schedules
	taskScheduleDispatcher     *taskschedule.Dispatcher    // Background poller that fires due task schedules
	operationRunManager        operationrunmanager.Manager // Operation-run manager for run planning and persistence
	eventRuleManager           eventRuleManager
	conflictResolver           *conflict.Resolver // Reused for inter-schedule conflict detection
	dataCipher                 *secret.Cipher
	pb.UnimplementedFlowServer // Embedded protobuf server interface for forward compatibility
}

// newServerImplementation creates a new Flow gRPC server implementation.
// It initializes the server with the provided managers for handling business logic.
//
// Parameters:
//   - inventoryManager: The inventory manager instance for handling rack and component topology
//   - taskManager: The Task manager for orchestrating task lifecycle
//   - taskStore: The task store for task queries
//   - operationRunManager: The operation-run manager for planning and persisting operation runs
//   - eventRuleManager: The event-rule manager, which requires inventoryManager when configured
//   - core: Shared Core client, or nil when the NICo provider is absent
//
// Returns:
//   - *FlowServerImpl: A new server implementation instance
//   - error: An event-rule manager was provided without its inventory dependency
func newServerImplementation(
	inventoryManager inventorymanager.Manager,
	taskManager taskmanager.Manager,
	taskStore taskstore.Store,
	taskScheduleStore taskschedule.Store,
	taskScheduleDispatcher *taskschedule.Dispatcher,
	operationRunManager operationrunmanager.Manager,
	eventRuleManager eventRuleManager,
	dataCipher *secret.Cipher,
	core coreClient,
) (*FlowServerImpl, error) {
	// Event-rule RPCs require inventory to resolve source identities and scopes.
	if eventRuleManager != nil && inventoryManager == nil {
		return nil, errors.New("inventory manager is required when event rules are configured")
	}
	return &FlowServerImpl{
		inventoryManager:       inventoryManager,
		taskManager:            taskManager,
		taskStore:              taskStore,
		taskScheduleStore:      taskScheduleStore,
		taskScheduleDispatcher: taskScheduleDispatcher,
		operationRunManager:    operationRunManager,
		eventRuleManager:       eventRuleManager,
		dataCipher:             dataCipher,
		powerReader:            core,
		firmwareReader:         core,
		nvLinkDomains:          core,
		conflictResolver:       conflict.NewResolver(taskStore),
	}, nil
}

// Version returns the build information for this Flow service.
// This includes the version, build time, and git commit hash.
func (rs *FlowServerImpl) Version(
	ctx context.Context,
	req *pb.VersionRequest,
) (*pb.BuildInfo, error) {
	return &pb.BuildInfo{
		Version:   metadata.Version,
		BuildTime: metadata.BuildTime,
		GitCommit: metadata.GitCommit,
	}, nil
}

// CreateExpectedRack creates a new expected rack configuration in the system.
// It converts the protobuf rack definition to internal format and stores it
// for later matching against physical rack discoveries.
//
// Parameters:
//   - ctx: Request context for cancellation and deadline management
//   - req: CreateExpectedRackRequest containing the rack configuration
//
// Returns:
//   - *pb.CreateExpectedRackResponse: Response containing the generated or
//     existing or given rack ID
//   - error: Any error that occurred during rack creation
func (rs *FlowServerImpl) CreateExpectedRack(
	ctx context.Context,
	req *pb.CreateExpectedRackRequest,
) (*pb.CreateExpectedRackResponse, error) {
	r, err := protobuf.RackFrom(req.GetRack())
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "invalid rack: %v", err)
	}
	id, err := rs.inventoryManager.CreateExpectedRack(ctx, r)

	return &pb.CreateExpectedRackResponse{Id: protobuf.UUIDTo(id)}, err
}

// GetRackInfoByID retrieves rack information by external rack ID.
// Optionally includes component information if requested.
//
// Parameters:
//   - ctx: Request context for cancellation and deadline management
//   - req: GetRackInfoByIDRequest containing the rack ID and options
//
// Returns:
//   - *pb.GetRackInfoResponse: Response containing the rack information
//   - error: Any error that occurred during rack retrieval
func (rs *FlowServerImpl) GetRackInfoByID(
	ctx context.Context,
	req *pb.GetRackInfoByIDRequest,
) (*pb.GetRackInfoResponse, error) {
	rawID := req.GetId().GetId()
	if rawID == "" {
		return nil, status.Error(codes.InvalidArgument, "rack identifier is required")
	}

	r, err := rs.inventoryManager.GetRackByIdentifier(ctx, externalRackIdentifier(rawID), req.GetWithComponents())
	if err != nil {
		return nil, err
	}

	result := protobuf.RackTo(r)
	err = rs.populateDerivedFields(ctx, []*pb.Rack{result}, nil)
	if err != nil {
		return nil, err
	}
	return &pb.GetRackInfoResponse{Rack: result}, nil
}

// GetNVLinkDomain reads one NVLink Domain from Core, which owns it.
func (rs *FlowServerImpl) GetNVLinkDomain(ctx context.Context, req *pb.GetNVLinkDomainRequest) (*pb.GetNVLinkDomainResponse, error) {
	id, err := inventoryresolver.NVLinkDomainID(identifier.Identifier{ExternalID: req.GetId()})
	if err != nil {
		return nil, err
	}
	if rs.nvLinkDomains == nil {
		return nil, errNVLinkDomainsUnavailable
	}
	domain, err := rs.nvLinkDomains.GetNVLinkDomain(ctx, id)
	if err != nil {
		return nil, err
	}
	results, err := rs.nvLinkDomainsTo(ctx, []*nicoapi.NVLinkDomain{domain}, req.GetWithComponents())
	if err != nil {
		return nil, err
	}
	return &pb.GetNVLinkDomainResponse{Domain: results[0]}, nil
}

// GetListOfNVLinkDomains lists NVLink Domains from Core, filtered by name and
// ordered by name, then ID.
func (rs *FlowServerImpl) GetListOfNVLinkDomains(ctx context.Context, req *pb.GetListOfNVLinkDomainsRequest) (*pb.GetListOfNVLinkDomainsResponse, error) {
	descending := false
	switch req.GetOrderBy() {
	case "", "NAME_ASC":
	case "NAME_DESC":
		descending = true
	default:
		return nil, status.Error(codes.InvalidArgument, "order_by must be NAME_ASC or NAME_DESC")
	}
	page := protobuf.PaginationFrom(req.GetPagination())
	if err := page.Validate(); err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	if rs.nvLinkDomains == nil {
		return nil, errNVLinkDomainsUnavailable
	}
	all, err := rs.nvLinkDomains.GetNVLinkDomains(ctx)
	if err != nil {
		return nil, err
	}
	matched := make([]nicoapi.NVLinkDomain, 0, len(all))
	for _, domain := range all {
		if nvLinkDomainNameMatches(req.GetInfo(), domain.Name) {
			matched = append(matched, domain)
		}
	}
	slices.SortFunc(matched, func(a, b nicoapi.NVLinkDomain) int {
		order := cmp.Compare(nvLinkDomainName(a.Name), nvLinkDomainName(b.Name))
		if descending {
			order = -order
		}
		if order != 0 {
			return order
		}
		return cmp.Compare(a.ID, b.ID)
	})
	total := len(matched)
	start := min(page.Offset, total)
	matched = matched[start:min(start+page.Limit, total)]
	selected := make([]*nicoapi.NVLinkDomain, 0, len(matched))
	for i := range matched {
		selected = append(selected, &matched[i])
	}
	domains, err := rs.nvLinkDomainsTo(ctx, selected, req.GetWithComponents())
	if err != nil {
		return nil, err
	}
	return &pb.GetListOfNVLinkDomainsResponse{Domains: domains, Total: int32(total)}, nil
}

// DeleteNVLinkDomain asks Core to delete an NVLink Domain. Core keeps
// reporting the Domain, with its deletion time, until removal completes.
func (rs *FlowServerImpl) DeleteNVLinkDomain(ctx context.Context, req *pb.DeleteNVLinkDomainRequest) (*emptypb.Empty, error) {
	id, err := inventoryresolver.NVLinkDomainID(identifier.Identifier{ExternalID: req.GetId()})
	if err != nil {
		return nil, err
	}
	if rs.nvLinkDomains == nil {
		return nil, errNVLinkDomainsUnavailable
	}
	err = rs.nvLinkDomains.DeleteNVLinkDomain(ctx, id)
	if err != nil {
		return nil, err
	}
	return &emptypb.Empty{}, nil
}

var errNVLinkDomainsUnavailable = status.Error(codes.Unavailable, "NVLink domains require the NICo provider")

// nvLinkDomainsTo converts Domains with the Flow components of their
// discovered members. Inventory, Core switch observations, and racks are read
// once for all of them.
func (rs *FlowServerImpl) nvLinkDomainsTo(ctx context.Context, domains []*nicoapi.NVLinkDomain, withComponents bool) ([]*pb.NVLinkDomain, error) {
	components, err := inventoryresolver.NVLinkDomainsComponents(ctx, rs.inventoryManager, domains)
	if err != nil {
		return nil, err
	}
	var switchIDs []string
	for _, domain := range domains {
		for _, id := range domain.SwitchIDs {
			if !slices.Contains(switchIDs, id) {
				switchIDs = append(switchIDs, id)
			}
		}
	}
	observed, err := rs.nvLinkDomains.FindSwitchNVLinkDomainUUIDs(ctx, switchIDs)
	if err != nil {
		return nil, err
	}
	profiles, err := rs.rackProfiles(ctx, slices.Concat(components...))
	if err != nil {
		return nil, err
	}

	results := make([]*pb.NVLinkDomain, 0, len(domains))
	var memberComponents []*pb.Component
	for i, domain := range domains {
		result := protobuf.NVLinkDomainTo(domain, components[i], withComponents)
		result.NmxcClusterId = protobuf.NVLinkDomainClusterID(domain.ID, domain.SwitchIDs, observed)
		result.Topology = nvLinkDomainTopology(domain.ID, components[i], profiles)
		if withComponents {
			domainID := domain.ID
			for _, c := range result.GetComponents() {
				c.NvlDomainId = nil
				c.NvlDomainExternalId = &domainID
			}
			memberComponents = append(memberComponents, result.GetComponents()...)
		}
		results = append(results, result)
	}
	if len(memberComponents) > 0 {
		err := rs.populateTaskDerivedFields(ctx, nil, memberComponents)
		if err != nil {
			return nil, err
		}
	}
	return results, nil
}

// rackProfiles returns the rack profile ID of each Flow rack holding one of
// the components. A rack without a profile is absent.
func (rs *FlowServerImpl) rackProfiles(ctx context.Context, components []*component.Component) (map[uuid.UUID]string, error) {
	var rackIDs []uuid.UUID
	for _, comp := range components {
		if comp.RackID != uuid.Nil && !slices.Contains(rackIDs, comp.RackID) {
			rackIDs = append(rackIDs, comp.RackID)
		}
	}
	if len(rackIDs) == 0 {
		return nil, nil
	}
	racks, err := rs.inventoryManager.GetRacksByIDs(ctx, rackIDs, false)
	if err != nil {
		return nil, err
	}
	profiles := make(map[uuid.UUID]string, len(racks))
	for _, r := range racks {
		if r != nil && r.RackProfileID != nil {
			profiles[r.Info.ID] = *r.RackProfileID
		}
	}
	return profiles, nil
}

// nvLinkDomainTopology derives a Domain's topology from the rack profiles of
// the Flow racks holding its member components. It is unknown when any of
// those racks has no profile.
func nvLinkDomainTopology(domainID string, components []*component.Component, profiles map[uuid.UUID]string) *string {
	var rackProfiles []string
	var seen []uuid.UUID
	for _, comp := range components {
		if comp.RackID == uuid.Nil || slices.Contains(seen, comp.RackID) {
			continue
		}
		seen = append(seen, comp.RackID)
		profile, ok := profiles[comp.RackID]
		if !ok {
			log.Debug().Str("nvlink_domain_id", domainID).Str("rack_id", comp.RackID.String()).
				Msg("NVLink Domain member rack has no rack profile; reporting no topology")
			return nil
		}
		rackProfiles = append(rackProfiles, profile)
	}
	if len(rackProfiles) == 0 {
		return nil
	}
	topology := protobuf.NVLinkDomainTopology(rackProfiles)
	if topology == nil {
		log.Debug().Str("nvlink_domain_id", domainID).Strs("rack_profiles", rackProfiles).
			Msg("NVLink Domain member rack profiles name no common topology; reporting none")
	}
	return topology
}

// nvLinkDomainName treats an absent Domain name as empty.
func nvLinkDomainName(name *string) string {
	if name == nil {
		return ""
	}
	return *name
}

// nvLinkDomainNameMatches applies a name filter with the semantics of Flow's
// SQL name filters: exact names, or SQL LIKE patterns when the filter is a
// wildcard, where a pattern without a leading or trailing % matches a
// substring. Several patterns match any one with UseOr, or else all of them.
func nvLinkDomainNameMatches(info *pb.StringQueryInfo, name *string) bool {
	patterns := info.GetPatterns()
	if len(patterns) == 0 {
		return true
	}
	value := nvLinkDomainName(name)
	matches := func(pattern string) bool {
		if info.GetIsWildcard() {
			return sqlLikeMatches(value, pattern)
		}
		return value == pattern
	}
	if info.GetUseOr() || !info.GetIsWildcard() {
		return slices.ContainsFunc(patterns, matches)
	}
	for _, pattern := range patterns {
		if !matches(pattern) {
			return false
		}
	}
	return true
}

// sqlLikeMatches reports whether value matches a PostgreSQL LIKE pattern: %
// matches any sequence, _ any one character, and a backslash escapes the next
// character. Like the SQL filters, a pattern that neither starts nor ends with
// % matches a substring.
func sqlLikeMatches(value, pattern string) bool {
	if pattern != "" && !strings.HasPrefix(pattern, "%") && !strings.HasSuffix(pattern, "%") {
		pattern = "%" + pattern + "%"
	}
	var expr strings.Builder
	expr.WriteString("(?s)^")
	runes := []rune(pattern)
	for i := 0; i < len(runes); i++ {
		switch r := runes[i]; {
		case r == '\\' && i+1 < len(runes):
			i++
			expr.WriteString(regexp.QuoteMeta(string(runes[i])))
		case r == '%':
			expr.WriteString(".*")
		case r == '_':
			expr.WriteString(".")
		default:
			expr.WriteString(regexp.QuoteMeta(string(r)))
		}
	}
	expr.WriteString("$")
	return regexp.MustCompile(expr.String()).MatchString(value)
}

func externalRackIdentifier(rawID string) identifier.Identifier {
	return identifier.Identifier{ExternalID: rawID}
}

// GetRackInfoBySerial retrieves rack information by its manufacturer and serial number.
// This allows lookup of racks using their physical identification rather than system-generated ID.
// Optionally includes component information if requested.
//
// Parameters:
//   - ctx: Request context for cancellation and deadline management
//   - req: GetRackInfoBySerialRequest containing manufacturer, serial number, and options
//
// Returns:
//   - *pb.GetRackInfoResponse: Response containing the rack information
//   - error: Any error that occurred during rack retrieval
func (rs *FlowServerImpl) GetRackInfoBySerial(
	ctx context.Context,
	req *pb.GetRackInfoBySerialRequest,
) (*pb.GetRackInfoResponse, error) {
	r, err := rs.inventoryManager.GetRackBySerial(
		ctx,
		req.GetSerialInfo().GetManufacturer(),
		req.GetSerialInfo().GetSerialNumber(),
		req.GetWithComponents(),
	)
	if err != nil {
		return nil, err
	}

	result := protobuf.RackTo(r)
	err = rs.populateDerivedFields(ctx, []*pb.Rack{result}, nil)
	if err != nil {
		return nil, err
	}
	return &pb.GetRackInfoResponse{Rack: result}, nil
}

// PatchRack updates an existing rack configuration with new information.
// This method performs intelligent merging of rack and component data, creating
// new components as needed and updating existing ones. It returns a detailed
// report of all operations performed during the patching process.
//
// Parameters:
//   - ctx: Request context for cancellation and deadline management
//   - req: PatchRackRequest containing the updated rack configuration
//
// Returns:
//   - *pb.PatchRackResponse: Response containing a JSON report of patch operations
//   - error: Any error that occurred during rack patching
func (rs *FlowServerImpl) PatchRack(
	ctx context.Context,
	req *pb.PatchRackRequest,
) (*pb.PatchRackResponse, error) {
	r, err := protobuf.RackFrom(req.GetRack())
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "invalid rack: %v", err)
	}

	report, err := rs.inventoryManager.PatchRack(ctx, r)

	return &pb.PatchRackResponse{
		Report: report,
	}, err
}

// AddComponent creates a single component. The component may optionally be
// attached to an existing rack via component.rack_id; if rack_id is not set
// the component is ingested without a rack assignment and can be moved into a
// rack later via PatchComponent.
func (rs *FlowServerImpl) AddComponent(
	ctx context.Context,
	req *pb.AddComponentRequest,
) (*pb.AddComponentResponse, error) {
	pbComp := req.GetComponent()
	if pbComp == nil {
		return nil, errors.New("component is required")
	}

	// Convert proto component to internal; rack_id comes from the component
	// itself and is optional.
	comp, err := protobuf.ComponentFrom(pbComp)
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "invalid component: %v", err)
	}
	rackID, err := protobuf.OptionalUUIDFrom(pbComp.GetRackId())
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "component.rack_id %v", err)
	}
	if rackID != nil {
		comp.RackID = *rackID
	}

	// Verify the rack exists only when one has been specified.
	if comp.RackID != uuid.Nil {
		_, err = rs.inventoryManager.GetRackByID(ctx, comp.RackID, false)
		if err != nil {
			return nil, fmt.Errorf("rack not found: %w", err)
		}
	}

	// Ensure the component has an ID
	if comp.Info.ID == uuid.Nil {
		comp.Info.ID = uuid.New()
	}

	id, err := rs.inventoryManager.AddComponent(ctx, comp)
	if err != nil {
		return nil, fmt.Errorf("failed to add component: %w", err)
	}

	// Re-read the created component to return full state
	created, err := rs.inventoryManager.GetComponentByID(ctx, id)
	if err != nil {
		return nil, fmt.Errorf("failed to get created component: %w", err)
	}

	result := protobuf.ComponentTo(created)
	err = rs.populateNVLinkDomains(ctx, nil, []*pb.Component{result})
	if err != nil {
		return nil, err
	}
	return &pb.AddComponentResponse{
		Component: result,
	}, nil
}

// DeleteComponent soft-deletes a component by UUID.
func (rs *FlowServerImpl) DeleteComponent(
	ctx context.Context,
	req *pb.DeleteComponentRequest,
) (*pb.DeleteComponentResponse, error) {
	compID := protobuf.UUIDFrom(req.GetId())
	if compID == uuid.Nil {
		return nil, errors.New("component id is required")
	}

	// Verify the component exists
	if _, err := rs.inventoryManager.GetComponentByID(ctx, compID); err != nil {
		return nil, fmt.Errorf("component not found: %w", err)
	}

	if err := rs.inventoryManager.DeleteComponent(ctx, compID); err != nil {
		return nil, fmt.Errorf("failed to delete component: %w", err)
	}

	return &pb.DeleteComponentResponse{}, nil
}

// DeleteRack soft-deletes a rack and all its components.
func (rs *FlowServerImpl) DeleteRack(
	ctx context.Context,
	req *pb.DeleteRackRequest,
) (*pb.DeleteRackResponse, error) {
	rackID := protobuf.UUIDFrom(req.GetId())
	if rackID == uuid.Nil {
		return nil, errors.New("rack id is required")
	}

	if err := rs.inventoryManager.DeleteRack(ctx, rackID); err != nil {
		return nil, fmt.Errorf("failed to delete rack: %w", err)
	}

	return &pb.DeleteRackResponse{}, nil
}

// PurgeRack permanently removes a soft-deleted rack and its components.
func (rs *FlowServerImpl) PurgeRack(
	ctx context.Context,
	req *pb.PurgeRackRequest,
) (*pb.PurgeRackResponse, error) {
	rackID := protobuf.UUIDFrom(req.GetId())
	if rackID == uuid.Nil {
		return nil, errors.New("rack id is required")
	}

	if err := rs.inventoryManager.PurgeRack(ctx, rackID); err != nil {
		return nil, fmt.Errorf("failed to purge rack: %w", err)
	}

	return &pb.PurgeRackResponse{}, nil
}

// PurgeComponent permanently removes a soft-deleted component.
func (rs *FlowServerImpl) PurgeComponent(
	ctx context.Context,
	req *pb.PurgeComponentRequest,
) (*pb.PurgeComponentResponse, error) {
	compID := protobuf.UUIDFrom(req.GetId())
	if compID == uuid.Nil {
		return nil, errors.New("component id is required")
	}

	if err := rs.inventoryManager.PurgeComponent(ctx, compID); err != nil {
		return nil, fmt.Errorf("failed to purge component: %w", err)
	}

	return &pb.PurgeComponentResponse{}, nil
}

// PatchComponent updates a single component's patchable fields.
func (rs *FlowServerImpl) PatchComponent(
	ctx context.Context,
	req *pb.PatchComponentRequest,
) (*pb.PatchComponentResponse, error) {
	compID := protobuf.UUIDFrom(req.GetId())
	if compID == uuid.Nil {
		return nil, errors.New("component id is required")
	}
	positionPaths, err := patchComponentPositionPaths(req)
	if err != nil {
		return nil, err
	}

	rackID, err := protobuf.OptionalUUIDFrom(req.RackId)
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "rack_id %v", err)
	}

	// Confirm the component exists before validating related resources.
	_, err = rs.inventoryManager.GetComponentByID(ctx, compID)
	if err != nil {
		return nil, fmt.Errorf("failed to get component: %w", err)
	}

	patch := inventorymanager.ComponentPatch{ID: compID}
	if req.FirmwareVersion != nil {
		patch.FirmwareVersion = req.FirmwareVersion
	}

	if req.Position != nil {
		if positionPaths == nil || positionPaths["position.slot_id"] {
			slotID := int(req.Position.SlotId)
			patch.SlotID = &slotID
		}
		if positionPaths == nil || positionPaths["position.tray_idx"] {
			trayIndex := int(req.Position.TrayIdx)
			patch.TrayIndex = &trayIndex
		}
		if positionPaths == nil || positionPaths["position.host_id"] {
			hostID := int(req.Position.HostId)
			patch.HostID = &hostID
		}
	}

	if req.Description != nil {
		patch.Description = req.Description
	}

	if rackID != nil {
		_, err = rs.inventoryManager.GetRackByID(ctx, *rackID, false)
		if err != nil {
			return nil, fmt.Errorf("rack not found: %w", err)
		}
		patch.RackID = rackID
	}

	if len(req.GetBmcs()) > 0 {
		patch.BMCsByType = protobuf.BMCsFrom(req.GetBmcs())
	}

	// Persist the update
	if err := rs.inventoryManager.PatchComponent(ctx, patch); err != nil {
		return nil, fmt.Errorf("failed to patch component: %w", err)
	}

	// Re-read the updated component to return current state
	updated, err := rs.inventoryManager.GetComponentByID(ctx, compID)
	if err != nil {
		return nil, fmt.Errorf("failed to get updated component: %w", err)
	}

	result := protobuf.ComponentTo(updated)
	err = rs.populateNVLinkDomains(ctx, nil, []*pb.Component{result})
	if err != nil {
		return nil, err
	}
	return &pb.PatchComponentResponse{
		Component: result,
	}, nil
}

func patchComponentPositionPaths(req *pb.PatchComponentRequest) (map[string]bool, error) {
	if req.UpdateMask == nil {
		return nil, nil
	}
	if req.Position == nil {
		return nil, status.Error(codes.InvalidArgument, "position is required when update_mask contains position fields")
	}

	paths := make(map[string]bool, len(req.UpdateMask.Paths))
	for _, path := range req.UpdateMask.Paths {
		switch path {
		case "position.slot_id", "position.tray_idx", "position.host_id":
			paths[path] = true
		default:
			return nil, status.Errorf(codes.InvalidArgument, "unsupported PatchComponent update_mask path %q", path)
		}
	}
	if len(paths) == 0 {
		return nil, status.Error(codes.InvalidArgument, "update_mask paths are required")
	}
	return paths, nil
}

// GetComponentInfoByID retrieves component information by external component ID
// or BMC MAC address.
// Optionally includes the parent rack information if requested. This method
// performs a two-step lookup: first retrieving the component and its rack ID,
// then fetching rack details if requested.
//
// Parameters:
//   - ctx: Request context for cancellation and deadline management
//   - req: GetComponentInfoByIDRequest containing the component ID and options
//
// Returns:
//   - *pb.GetComponentInfoResponse: Response containing component and optionally rack information
//   - error: Any error that occurred during component or rack retrieval
func (rs *FlowServerImpl) GetComponentInfoByID(
	ctx context.Context,
	req *pb.GetComponentInfoByIDRequest,
) (*pb.GetComponentInfoResponse, error) {
	c, err := rs.resolveComponentIdentifier(ctx, req.GetId().GetId())
	if err != nil {
		return nil, err
	}
	if c.ComponentID == "" {
		return nil, status.Errorf(codes.FailedPrecondition, "component %q has no external ID", req.GetId().GetId())
	}

	var r *rack.Rack

	if req.GetWithRack() && c.RackID != uuid.Nil {
		// Get the rack information; skip the lookup when the component is
		// not yet attached to a rack.
		r, err = rs.inventoryManager.GetRackByID(ctx, c.RackID, false)
		if err != nil {
			return nil, err
		}
	}

	result := protobuf.ComponentTo(c)
	rackResult := protobuf.RackTo(r)
	err = rs.populateComponentInfo(ctx, result, rackResult)
	if err != nil {
		return nil, err
	}
	return &pb.GetComponentInfoResponse{
		Component: result,
		Rack:      rackResult,
	}, nil
}

// resolveComponentIdentifier resolves an external component ID or BMC MAC
// address. The identifier must select exactly one component.
func (rs *FlowServerImpl) resolveComponentIdentifier(
	ctx context.Context,
	componentIdentifier string,
) (*component.Component, error) {
	return inventoryresolver.ResolveComponentIdentifier(
		ctx,
		rs.inventoryManager,
		componentIdentifier,
		devicetypes.ComponentTypeUnknown,
	)
}

// GetComponentInfoBySerial retrieves component information by its manufacturer and serial number.
// This allows lookup of components using their physical identification rather than system-generated ID.
// Optionally includes the parent rack information if requested. Like GetComponentInfoByID,
// this method performs a two-step lookup when rack information is requested.
//
// Parameters:
//   - ctx: Request context for cancellation and deadline management
//   - req: GetComponentInfoBySerialRequest containing manufacturer, serial number, and options
//
// Returns:
//   - *pb.GetComponentInfoResponse: Response containing component and optionally rack information
//   - error: Any error that occurred during component or rack retrieval
func (rs *FlowServerImpl) GetComponentInfoBySerial(
	ctx context.Context,
	req *pb.GetComponentInfoBySerialRequest,
) (*pb.GetComponentInfoResponse, error) {
	c, err := rs.inventoryManager.GetComponentBySerial(
		ctx,
		req.GetSerialInfo().GetManufacturer(),
		req.GetSerialInfo().GetSerialNumber(),
		req.GetWithRack(),
	)

	if err != nil {
		return nil, err
	}

	var r *rack.Rack

	if req.GetWithRack() && c.RackID != uuid.Nil {
		// Get the rack information; skip the lookup when the component is
		// not yet attached to a rack.
		r, err = rs.inventoryManager.GetRackByID(ctx, c.RackID, false)
		if err != nil {
			return nil, err
		}
	}

	result := protobuf.ComponentTo(c)
	rackResult := protobuf.RackTo(r)
	err = rs.populateComponentInfo(ctx, result, rackResult)
	if err != nil {
		return nil, err
	}
	return &pb.GetComponentInfoResponse{
		Component: result,
		Rack:      rackResult,
	}, nil
}

func (rs *FlowServerImpl) GetListOfRacks(
	ctx context.Context,
	req *pb.GetListOfRacksRequest,
) (*pb.GetListOfRacksResponse, error) {
	pg := protobuf.PaginationFrom(req.GetPagination())
	if err := pg.Validate(); err != nil {
		return nil, fmt.Errorf("invalid pagination information: %w", err)
	}

	orderBy, orderByErr := protobuf.RackOrderByFrom(req.GetOrderBy())
	if orderByErr != nil {
		return nil, status.Errorf(codes.InvalidArgument, "invalid order by: %v", orderByErr)
	}

	// Extract filters from the filters array
	var infoFilter *dbquery.StringQueryInfo
	var manufacturerFilter *dbquery.StringQueryInfo
	var modelFilter *dbquery.StringQueryInfo

	if len(req.GetFilters()) > 0 {
		for _, filter := range req.GetFilters() {
			if filter == nil {
				continue
			}
			fieldName, queryInfo, err := protobuf.FilterFrom(filter)
			if err != nil {
				return nil, fmt.Errorf("invalid filter: %w", err)
			}
			if queryInfo == nil {
				continue
			}

			switch fieldName {
			case "name":
				infoFilter = queryInfo
			case "manufacturer":
				manufacturerFilter = queryInfo
			case "description->>'model'":
				modelFilter = queryInfo
			default:
				return nil, fmt.Errorf("unsupported filter field: %s", fieldName)
			}
		}
	}

	// If info filter is not provided, use empty filter (matches all)
	if infoFilter == nil {
		infoFilter = &dbquery.StringQueryInfo{Patterns: []string{}, IsWildcard: false, UseOR: false}
	}

	racks, total, err := rs.inventoryManager.GetListOfRacks(
		ctx,
		*infoFilter,
		manufacturerFilter,
		modelFilter,
		pg,
		orderBy,
		req.GetWithComponents(),
		req.GetWithExternalIdOnly(),
	)
	if err != nil {
		return nil, err
	}

	results := make([]*pb.Rack, 0, len(racks))
	for _, r := range racks {
		results = append(results, protobuf.RackTo(r))
	}
	err = rs.populateDerivedFields(ctx, results, nil)
	if err != nil {
		return nil, err
	}

	return &pb.GetListOfRacksResponse{
		Racks: results,
		Total: total,
	}, nil
}

func (rs *FlowServerImpl) CreateNVLDomain(
	ctx context.Context,
	req *pb.CreateNVLDomainRequest,
) (*pb.CreateNVLDomainResponse, error) {
	id, err := rs.inventoryManager.CreateNVLDomain(
		ctx,
		protobuf.NVLDomainFrom(req.GetNvlDomain()),
	)

	return &pb.CreateNVLDomainResponse{Id: protobuf.UUIDTo(id)}, err
}

func (rs *FlowServerImpl) AttachRacksToNVLDomain(
	ctx context.Context,
	req *pb.AttachRacksToNVLDomainRequest,
) (*emptypb.Empty, error) {
	if req.GetNvlDomainIdentifier() == nil {
		return &emptypb.Empty{}, errors.New(
			"nvl domain identifier is required",
		)
	}

	if req.GetRackIdentifiers() == nil {
		// Nothing to do, return as no error.
		return &emptypb.Empty{}, nil
	}

	rackIDs := make([]identifier.Identifier, 0, len(req.GetRackIdentifiers()))
	for _, pbRackID := range req.GetRackIdentifiers() {
		rackIDs = append(rackIDs, *protobuf.IdentifierFrom(pbRackID))
	}

	return &emptypb.Empty{}, rs.inventoryManager.AttachRacksToNVLDomain(
		ctx,
		*protobuf.IdentifierFrom(req.GetNvlDomainIdentifier()),
		rackIDs,
	)
}

func (rs *FlowServerImpl) DetachRacksFromNVLDomain(
	ctx context.Context,
	req *pb.DetachRacksFromNVLDomainRequest,
) (*emptypb.Empty, error) {
	if req.GetRackIdentifiers() == nil {
		// Nothing to do, return as no error.
		return &emptypb.Empty{}, nil
	}

	rackIDs := make([]identifier.Identifier, 0, len(req.GetRackIdentifiers()))
	for _, pbRackID := range req.GetRackIdentifiers() {
		rackIDs = append(rackIDs, *protobuf.IdentifierFrom(pbRackID))
	}

	return &emptypb.Empty{}, rs.inventoryManager.DetachRacksFromNVLDomain(
		ctx,
		rackIDs,
	)
}

func (rs *FlowServerImpl) GetListOfNVLDomains(
	ctx context.Context,
	req *pb.GetListOfNVLDomainsRequest,
) (*pb.GetListOfNVLDomainsResponse, error) {
	pg := protobuf.PaginationFrom(req.GetPagination())
	if err := pg.Validate(); err != nil {
		return nil, fmt.Errorf("invalid pagination information: %w", err)
	}

	if req.GetInfo() == nil {
		return nil, errors.New("info is required")
	}

	nvlDomains, total, err := rs.inventoryManager.GetListOfNVLDomains(
		ctx,
		*protobuf.StringQueryInfoFrom(req.GetInfo()),
		pg,
	)

	results := make([]*pb.NVLDomain, 0, len(nvlDomains))
	for _, n := range nvlDomains {
		results = append(results, protobuf.NVLDomainTo(n))
	}

	return &pb.GetListOfNVLDomainsResponse{
		NvlDomains: results,
		Total:      total,
	}, err
}

func (rs *FlowServerImpl) GetRacksForNVLDomain(
	ctx context.Context,
	req *pb.GetRacksForNVLDomainRequest,
) (*pb.GetRacksForNVLDomainResponse, error) {
	if req.GetNvlDomainIdentifier() == nil {
		return nil, errors.New(
			"nvl domain identifier is required",
		)
	}

	racks, err := rs.inventoryManager.GetRacksForNVLDomain(
		ctx,
		*protobuf.IdentifierFrom(req.GetNvlDomainIdentifier()),
		true,
	)

	results := make([]*pb.Rack, 0, len(racks))
	for _, r := range racks {
		results = append(results, protobuf.RackTo(r))
	}

	return &pb.GetRacksForNVLDomainResponse{Racks: results}, err
}

func powerOnInfo(req *pb.PowerOnRackRequest) *operations.PowerControlTaskInfo {
	return &operations.PowerControlTaskInfo{
		Operation:              operations.PowerOperationPowerOn,
		OverrideReadinessCheck: req.GetOverrideReadinessCheck(),
	}
}

func powerOffInfo(req *pb.PowerOffRackRequest) *operations.PowerControlTaskInfo {
	op := operations.PowerOperationPowerOff
	if req.GetForced() {
		op = operations.PowerOperationForcePowerOff
	}
	return &operations.PowerControlTaskInfo{
		Operation:              op,
		Forced:                 req.GetForced(),
		OverrideReadinessCheck: req.GetOverrideReadinessCheck(),
	}
}

func powerResetInfo(req *pb.PowerResetRackRequest) *operations.PowerControlTaskInfo {
	op := operations.PowerOperationRestart
	if req.GetForced() {
		op = operations.PowerOperationForceRestart
	}
	return &operations.PowerControlTaskInfo{
		Operation:              op,
		Forced:                 req.GetForced(),
		OverrideReadinessCheck: req.GetOverrideReadinessCheck(),
	}
}

func acPowerCycleInfo(req *pb.ACPowerCycleRackRequest) *operations.PowerControlTaskInfo {
	return &operations.PowerControlTaskInfo{
		Operation:              operations.PowerOperationColdReset,
		OverrideReadinessCheck: req.GetOverrideReadinessCheck(),
	}
}

func (rs *FlowServerImpl) PowerOnRack(
	ctx context.Context,
	req *pb.PowerOnRackRequest,
) (*pb.SubmitTaskResponse, error) {
	return rs.handlePowerControlTask(
		ctx, req.GetTargetSpec(), req.GetDescription(), req.GetQueueOptions(),
		req.GetRuleId(), powerOnInfo(req), req.ExecutionMode, req.GetDeviceCredentialOverrides(),
	)
}

func (rs *FlowServerImpl) PreviewPowerOnRack(
	ctx context.Context,
	req *pb.PowerOnRackRequest,
) (*pb.PreviewTaskResponse, error) {
	return rs.previewPowerControlTask(
		ctx, req.GetTargetSpec(), req.GetDescription(), req.GetQueueOptions(),
		req.GetRuleId(), powerOnInfo(req), req.ExecutionMode, req.GetDeviceCredentialOverrides(),
	)
}

func (rs *FlowServerImpl) PowerOffRack(
	ctx context.Context,
	req *pb.PowerOffRackRequest,
) (*pb.SubmitTaskResponse, error) {
	return rs.handlePowerControlTask(
		ctx, req.GetTargetSpec(), req.GetDescription(), req.GetQueueOptions(),
		req.GetRuleId(), powerOffInfo(req), req.ExecutionMode, req.GetDeviceCredentialOverrides(),
	)
}

func (rs *FlowServerImpl) PreviewPowerOffRack(
	ctx context.Context,
	req *pb.PowerOffRackRequest,
) (*pb.PreviewTaskResponse, error) {
	return rs.previewPowerControlTask(
		ctx, req.GetTargetSpec(), req.GetDescription(), req.GetQueueOptions(),
		req.GetRuleId(), powerOffInfo(req), req.ExecutionMode, req.GetDeviceCredentialOverrides(),
	)
}

func (rs *FlowServerImpl) PowerResetRack(
	ctx context.Context,
	req *pb.PowerResetRackRequest,
) (*pb.SubmitTaskResponse, error) {
	return rs.handlePowerControlTask(
		ctx, req.GetTargetSpec(), req.GetDescription(), req.GetQueueOptions(),
		req.GetRuleId(), powerResetInfo(req), req.ExecutionMode, req.GetDeviceCredentialOverrides(),
	)
}

func (rs *FlowServerImpl) PreviewPowerResetRack(
	ctx context.Context,
	req *pb.PowerResetRackRequest,
) (*pb.PreviewTaskResponse, error) {
	return rs.previewPowerControlTask(
		ctx, req.GetTargetSpec(), req.GetDescription(), req.GetQueueOptions(),
		req.GetRuleId(), powerResetInfo(req), req.ExecutionMode, req.GetDeviceCredentialOverrides(),
	)
}

// ACPowerCycleRack triggers a cold AC power cycle for the selected targets.
func (rs *FlowServerImpl) ACPowerCycleRack(
	ctx context.Context,
	req *pb.ACPowerCycleRackRequest,
) (*pb.SubmitTaskResponse, error) {
	return rs.handlePowerControlTask(
		ctx, req.GetTargetSpec(), req.GetDescription(), req.GetQueueOptions(),
		req.GetRuleId(), acPowerCycleInfo(req), req.ExecutionMode, req.GetDeviceCredentialOverrides(),
	)
}

func (rs *FlowServerImpl) PreviewACPowerCycleRack(
	ctx context.Context,
	req *pb.ACPowerCycleRackRequest,
) (*pb.PreviewTaskResponse, error) {
	return rs.previewPowerControlTask(
		ctx, req.GetTargetSpec(), req.GetDescription(), req.GetQueueOptions(),
		req.GetRuleId(), acPowerCycleInfo(req), req.ExecutionMode, req.GetDeviceCredentialOverrides(),
	)
}

func (rs *FlowServerImpl) BringUpRack(
	ctx context.Context,
	req *pb.BringUpRackRequest,
) (*pb.SubmitTaskResponse, error) {
	if rs.taskManager == nil {
		return nil, errors.New(
			"task manager is not available",
		)
	}

	targetSpec := req.GetTargetSpec()
	if targetSpec == nil {
		return nil, errors.New(
			"target_spec is required",
		)
	}
	ruleID, err := protobuf.OptionalUUIDFrom(req.GetRuleId())
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "rule_id %v", err)
	}

	info := &operations.BringUpTaskInfo{
		OverrideReadinessCheck: req.GetOverrideReadinessCheck(),
	}
	if ruleID != nil {
		info.RuleID = ruleID.String()
	}
	opReq, err := rs.convertTargetSpecToOperationRequest(
		targetSpec, req.GetDescription(), info,
	)
	if err != nil {
		return nil, err
	}

	opReq.RuleID = ruleID
	opReq.ExecutionMode, err = executionModeFromProto(req.ExecutionMode)
	if err != nil {
		return nil, err
	}

	taskIDs, err := rs.taskManager.SubmitTask(ctx, opReq)
	if err != nil {
		return nil, taskSubmissionStatusError(err)
	}

	if len(taskIDs) == 0 {
		return nil, errors.New(
			"failed to create any tasks",
		)
	}

	return &pb.SubmitTaskResponse{
		TaskIds: protobuf.UUIDsTo(taskIDs),
	}, nil
}

// IngestRack is a convenience API that triggers component ingestion by reusing
// the BringUp workflow with an ingestion-only rule. This registers expected
// components with their respective component manager services without
// performing power or firmware operations.
func (rs *FlowServerImpl) IngestRack(
	ctx context.Context,
	req *pb.IngestRackRequest,
) (*pb.SubmitTaskResponse, error) {
	if rs.taskManager == nil {
		return nil, errors.New("task manager is not available")
	}

	targetSpec := req.GetTargetSpec()
	if targetSpec == nil {
		return nil, errors.New("target_spec is required")
	}
	ruleID, err := protobuf.OptionalUUIDFrom(req.GetRuleId())
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "rule_id %v", err)
	}

	info := &operations.BringUpTaskInfo{}
	if ruleID != nil {
		info.RuleID = ruleID.String()
	}

	opReq, err := rs.convertTargetSpecToOperationRequest(
		targetSpec, req.GetDescription(), info,
	)
	if err != nil {
		return nil, err
	}

	// Override the operation code so the rule resolver picks the
	// ingestion-only rule instead of the full bring-up rule.
	opReq.Operation.Code = taskcommon.OpCodeIngest
	opReq.RuleID = ruleID
	opReq.ExecutionMode, err = executionModeFromProto(req.ExecutionMode)
	if err != nil {
		return nil, err
	}

	taskIDs, err := rs.taskManager.SubmitTask(ctx, opReq)
	if err != nil {
		return nil, taskSubmissionStatusError(err)
	}

	if len(taskIDs) == 0 {
		return nil, errors.New("failed to create any tasks")
	}

	return &pb.SubmitTaskResponse{
		TaskIds: protobuf.UUIDsTo(taskIDs),
	}, nil
}

// DecommissionRack is not yet available: the Core decommission RPCs
// (DecommissionMachine, DecommissionSwitch, DecommissionPowerShelf) are
// pending. Reject requests synchronously so no tasks are created for work
// that cannot start.
//
// TODO: remove this guard once Core RPCs are merged.
func (rs *FlowServerImpl) DecommissionRack(
	_ context.Context,
	_ *pb.DecommissionRackRequest,
) (*pb.SubmitTaskResponse, error) {
	return nil, status.Error(
		codes.Unimplemented,
		"decommission is not yet available: Core decommission RPCs are pending",
	)
}

// decommissionRackImpl is the real implementation, wired up once Core RPCs exist.
//
//nolint:unused
func (rs *FlowServerImpl) decommissionRackImpl(
	ctx context.Context,
	req *pb.DecommissionRackRequest,
) (*pb.SubmitTaskResponse, error) {
	if rs.taskManager == nil {
		return nil, errors.New(
			"task manager is not available",
		)
	}

	targetSpec := req.GetTargetSpec()
	if targetSpec == nil {
		return nil, errors.New(
			"target_spec is required",
		)
	}
	if targetSpec.GetComponents() != nil {
		return nil, status.Error(
			codes.InvalidArgument,
			"decommission requires rack targets; component targets are not supported",
		)
	}
	ruleID, err := protobuf.OptionalUUIDFrom(req.GetRuleId())
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "rule_id %v", err)
	}

	info := &operations.DecommissionTaskInfo{}
	if ruleID != nil {
		info.RuleID = ruleID.String()
	}
	opReq, err := rs.convertTargetSpecToOperationRequest(
		targetSpec, req.GetDescription(), info,
	)
	if err != nil {
		return nil, err
	}

	opReq.ConflictStrategy, opReq.QueueTimeout = protobuf.QueueOptionsFrom(req.GetQueueOptions())
	opReq.RuleID = ruleID
	opReq.ExecutionMode, err = executionModeFromProto(req.ExecutionMode)
	if err != nil {
		return nil, err
	}

	taskIDs, err := rs.taskManager.SubmitTask(ctx, opReq)
	if err != nil {
		return nil, taskSubmissionStatusError(err)
	}

	if len(taskIDs) == 0 {
		return nil, errors.New(
			"failed to create any tasks",
		)
	}

	return &pb.SubmitTaskResponse{
		TaskIds: protobuf.UUIDsTo(taskIDs),
	}, nil
}

// powerControlRequest builds the task request shared by a power control
// submission and its preview.
func (rs *FlowServerImpl) powerControlRequest(
	targetSpec *pb.OperationTargetSpec,
	description string,
	queueOptions *pb.QueueOptions,
	pbRuleID *pb.UUID,
	info *operations.PowerControlTaskInfo,
	executionMode pb.ExecutionMode,
	credentials *pb.DeviceCredentialOverrides,
) (*operation.Request, error) {
	if rs.taskManager == nil {
		return nil, errors.New("task manager is not available")
	}

	if targetSpec == nil {
		return nil, errors.New("target_spec is required")
	}
	ruleID, err := protobuf.OptionalUUIDFrom(pbRuleID)
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "rule_id %v", err)
	}

	if ruleID != nil {
		info.RuleID = ruleID.String()
	}

	if credentials != nil {
		if !info.OverrideReadinessCheck {
			return nil, status.Error(codes.InvalidArgument, "device credential overrides require override_readiness_check")
		}
		info.DeviceCredentials, err = firmwareauth.EncryptPowerDeviceCredentials(rs.dataCipher, credentials)
		if err != nil {
			return nil, protectedAuthenticationStatusError(err)
		}
	}

	// Convert pb.OperationTargetSpec to internal operation.Request
	req, err := rs.convertTargetSpecToOperationRequest(targetSpec, description, info)
	if err != nil {
		return nil, err
	}

	req.ConflictStrategy, req.QueueTimeout = protobuf.QueueOptionsFrom(queueOptions)
	req.RuleID = ruleID
	req.ExecutionMode, err = executionModeFromProto(executionMode)
	if err != nil {
		return nil, err
	}
	return req, nil
}

func (rs *FlowServerImpl) handlePowerControlTask(
	ctx context.Context,
	targetSpec *pb.OperationTargetSpec,
	description string,
	queueOptions *pb.QueueOptions,
	pbRuleID *pb.UUID,
	info *operations.PowerControlTaskInfo,
	executionMode pb.ExecutionMode,
	credentials *pb.DeviceCredentialOverrides,
) (*pb.SubmitTaskResponse, error) {
	req, err := rs.powerControlRequest(targetSpec, description, queueOptions, pbRuleID, info, executionMode, credentials)
	if err != nil {
		return nil, err
	}

	// Task Manager handles resolve + split by rack + create tasks
	taskIDs, err := rs.taskManager.SubmitTask(ctx, req)
	if err != nil {
		return nil, taskSubmissionStatusError(err)
	}

	if len(taskIDs) == 0 {
		return nil, errors.New("failed to create any tasks")
	}

	return &pb.SubmitTaskResponse{TaskIds: protobuf.UUIDsTo(taskIDs)}, nil
}

func (rs *FlowServerImpl) previewPowerControlTask(
	ctx context.Context,
	targetSpec *pb.OperationTargetSpec,
	description string,
	queueOptions *pb.QueueOptions,
	pbRuleID *pb.UUID,
	info *operations.PowerControlTaskInfo,
	executionMode pb.ExecutionMode,
	credentials *pb.DeviceCredentialOverrides,
) (*pb.PreviewTaskResponse, error) {
	req, err := rs.powerControlRequest(targetSpec, description, queueOptions, pbRuleID, info, executionMode, credentials)
	if err != nil {
		return nil, err
	}

	previews, err := rs.taskManager.PreviewTask(ctx, req)
	if err != nil {
		return nil, err
	}
	return &pb.PreviewTaskResponse{WouldBeTasks: wouldBeTasksTo(previews)}, nil
}

// convertTargetSpecToOperationRequest converts pb.OperationTargetSpec to internal operation.Request.
// This is a simple translation without DB queries. Task Manager handles resolve + split.
func (rs *FlowServerImpl) convertTargetSpecToOperationRequest(
	targetSpec *pb.OperationTargetSpec,
	description string,
	info operations.Operation,
) (*operation.Request, error) {
	raw, err := info.Marshal()
	if err != nil {
		return nil, err
	}

	ts, err := protobuf.TargetSpecFrom(targetSpec)
	if err != nil {
		return nil, err
	}

	return &operation.Request{
		Operation: operation.Wrapper{
			Type: info.Type(),
			Code: info.CodeString(),
			Info: raw,
		},
		TargetSpec:  ts,
		Description: description,
	}, nil
}

func (rs *FlowServerImpl) ListTasks(
	ctx context.Context,
	req *pb.ListTasksRequest,
) (*pb.ListTasksResponse, error) {
	// Validate selectors and filters before inventory lookups can mask invalid input.
	pagination := protobuf.PaginationFrom(req.GetPagination())
	err := pagination.Validate()
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "invalid pagination information: %v", err)
	}
	if req.GetRackId() != nil && req.GetRackId().GetId() == "" {
		return nil, status.Error(codes.InvalidArgument, "rack_id must contain a nonempty ID")
	}
	if req.GetComponentId() != nil {
		err = flowvalidation.ValidateExternalID(req.GetComponentId().GetId())
		if err != nil {
			return nil, status.Error(codes.InvalidArgument, err.Error())
		}
	}

	options := &taskcommon.TaskListOptions{
		TaskType:   taskcommon.TaskTypeUnknown,
		ActiveOnly: req.GetActiveOnly(),
	}

	filter := req.GetEventFilter()
	if filter != nil {
		options.EventFilter = &taskcommon.EventTaskFilter{}
		if filter.EventType != nil {
			manager, err := rs.requireEventRuleManager()
			if err != nil {
				return nil, err
			}
			err = manager.ValidateEventType(eventrule.Type(filter.GetEventType()))
			if filter.GetEventType() == "" || err != nil {
				return nil, status.Error(codes.InvalidArgument, "event_type must be a supported, nonempty event type")
			}
			options.EventFilter.EventType = filter.GetEventType()
		}
		if filter.PolicyId != nil {
			id, err := requiredEventRuleUUID(filter.PolicyId, "event_filter.policy_id")
			if err != nil {
				return nil, status.Error(codes.InvalidArgument, err.Error())
			}
			options.EventFilter.PolicyID = id
		}
	}

	if req.GetRackId() != nil {
		resolved, err := rs.inventoryManager.ResolveRackID(ctx, externalRackIdentifier(req.GetRackId().GetId()))
		if err != nil {
			rpcStatus, ok := status.FromError(err)
			if ok && rpcStatus.Code() != codes.Internal && rpcStatus.Code() != codes.Unknown {
				return nil, err
			}
			log.Error().Err(err).Msg("failed to resolve Task Rack filter")
			return nil, status.Error(codes.Internal, "Failed to resolve Rack filter")
		}
		options.RackID = resolved
	}
	if req.GetComponentId() != nil {
		resolved, err := rs.resolveComponentIdentifier(ctx, req.GetComponentId().GetId())
		if err != nil {
			return nil, err
		}
		options.ComponentID = resolved.Info.ID
	}

	tasks, total, err := rs.taskStore.ListTasks(ctx, options, pagination)
	if err != nil {
		log.Error().Err(err).Msg("failed to list Tasks")
		return nil, status.Error(codes.Internal, "Failed to list Tasks")
	}

	results := make([]*pb.Task, 0, len(tasks))
	for _, t := range tasks {
		results = append(results, protobuf.TaskTo(t))
	}
	if !req.GetWithReport() {
		stripTaskReports(results)
	}

	return &pb.ListTasksResponse{
		Tasks: results,
		Total: total,
		AppliedFilters: &pb.TaskListAppliedFilters{
			RackId: req.GetRackId(), ComponentId: req.GetComponentId(), EventFilter: req.GetEventFilter(),
		},
	}, nil
}

// stripTaskReports clears the report field on each task in place. Used by
// list-style RPCs whose callers did not opt in to receiving execution
// reports, so the multi-KB report blobs are dropped before they cross the
// gRPC wire and get persisted in any caller-side Temporal payload store.
// Single-task RPCs (GetTasksByIDs, CancelTask) intentionally do not call
// this helper.
func stripTaskReports(tasks []*pb.Task) {
	for _, t := range tasks {
		if t != nil {
			t.Report = ""
		}
	}
}

func (rs *FlowServerImpl) GetTasksByIDs(
	ctx context.Context,
	req *pb.GetTasksByIDsRequest,
) (*pb.GetTasksByIDsResponse, error) {
	taskIDs, err := protobuf.RequiredUUIDsFrom(req.GetTaskIds())
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "task_ids %v", err)
	}

	tasks, err := rs.taskStore.GetTasks(ctx, taskIDs)
	if err != nil {
		return nil, err
	}

	results := make([]*pb.Task, 0, len(tasks))
	for _, t := range tasks {
		results = append(results, protobuf.TaskTo(t))
	}

	return &pb.GetTasksByIDsResponse{Tasks: results}, nil
}

func (rs *FlowServerImpl) CancelTask(
	ctx context.Context,
	req *pb.CancelTaskRequest,
) (*pb.CancelTaskResponse, error) {
	if rs.taskManager == nil {
		return nil, errors.New("task manager is not available")
	}

	taskID, err := protobuf.OptionalUUIDFrom(req.GetTaskId())
	if err != nil || taskID == nil {
		return nil, status.Error(codes.InvalidArgument, "task_id must be a valid non-zero UUID")
	}

	if err := rs.taskManager.CancelTask(ctx, *taskID); err != nil {
		if errors.Is(err, taskmanager.ErrTaskNotCancellable) {
			return nil, status.Error(codes.FailedPrecondition, err.Error())
		}
		return nil, err
	}

	task, err := rs.taskStore.GetTask(ctx, *taskID)
	if err != nil {
		return &pb.CancelTaskResponse{}, nil
	}

	return &pb.CancelTaskResponse{Task: protobuf.TaskTo(task)}, nil
}

// ========================================
// Operation Rules API
// ========================================

func (rs *FlowServerImpl) CreateOperationRule(
	ctx context.Context,
	req *pb.CreateOperationRuleRequest,
) (*pb.CreateOperationRuleResponse, error) {
	// Parse the rule definition through the version-aware decoder so every
	// accepted definition can also be decoded after it is persisted.
	ruleDef, err := operationrules.UnmarshalRuleDefinition(
		[]byte(req.GetRuleDefinitionJson()),
	)
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "invalid rule definition: %v", err)
	}

	// Create rule object
	rule := &operationrules.OperationRule{
		ID:             uuid.New(),
		Name:           req.GetName(),
		Description:    req.GetDescription(),
		OperationType:  protobuf.OperationTypeFromProto(req.GetOperationType()),
		OperationCode:  req.GetOperationCode(),
		RuleDefinition: *ruleDef,
		IsDefault:      req.GetIsDefault(),
	}

	// Validate rule
	if err := rule.Validate(); err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "rule validation failed: %v", err)
	}

	// Store in database
	if err := rs.taskStore.CreateRule(ctx, rule); err != nil {
		return nil, err
	}

	// Return UUID only
	return &pb.CreateOperationRuleResponse{
		Id: protobuf.UUIDTo(rule.ID),
	}, nil
}

func (rs *FlowServerImpl) UpdateOperationRule(
	ctx context.Context,
	req *pb.UpdateOperationRuleRequest,
) (*emptypb.Empty, error) {
	ruleID := protobuf.UUIDFrom(req.GetRuleId())

	if ruleID == uuid.Nil {
		return nil, errors.New("rule ID is required")
	}

	updates := make(map[string]interface{})

	if req.Name != nil {
		updates["name"] = req.GetName()
	}
	if req.Description != nil {
		updates["description"] = req.GetDescription()
	}
	if req.RuleDefinitionJson != nil {
		ruleDef, err := operationrules.UnmarshalRuleDefinition(
			[]byte(req.GetRuleDefinitionJson()),
		)
		if err != nil {
			return nil, status.Errorf(codes.InvalidArgument, "invalid rule definition: %v", err)
		}
		// Validate the rule definition
		if err := ruleDef.Validate(); err != nil {
			return nil, status.Errorf(codes.InvalidArgument, "rule definition validation failed: %v", err)
		}
		updates["rule_definition"] = *ruleDef
	}
	// Note: is_default is NOT updatable via UpdateRule - use SetRuleAsDefault instead

	if err := rs.taskStore.UpdateRule(ctx, ruleID, updates); err != nil {
		return nil, err
	}

	return &emptypb.Empty{}, nil
}

func (rs *FlowServerImpl) DeleteOperationRule(
	ctx context.Context,
	req *pb.DeleteOperationRuleRequest,
) (*emptypb.Empty, error) {
	ruleID := protobuf.UUIDFrom(req.GetRuleId())

	if ruleID == uuid.Nil {
		return nil, errors.New("rule ID is required")
	}

	if err := rs.taskStore.DeleteRule(ctx, ruleID); err != nil {
		return nil, err
	}

	return &emptypb.Empty{}, nil
}

func (rs *FlowServerImpl) SetRuleAsDefault(
	ctx context.Context,
	req *pb.SetRuleAsDefaultRequest,
) (*emptypb.Empty, error) {
	ruleID := protobuf.UUIDFrom(req.GetRuleId())

	if ruleID == uuid.Nil {
		return nil, errors.New("rule ID is required")
	}

	if err := rs.taskStore.SetRuleAsDefault(ctx, ruleID); err != nil {
		return nil, err
	}

	return &emptypb.Empty{}, nil
}

func (rs *FlowServerImpl) GetOperationRule(
	ctx context.Context,
	req *pb.GetOperationRuleRequest,
) (*pb.OperationRule, error) {
	ruleID := protobuf.UUIDFrom(req.GetRuleId())

	if ruleID == uuid.Nil {
		return nil, errors.New("rule ID is required")
	}

	rule, err := rs.taskStore.GetRule(ctx, ruleID)
	if err != nil {
		return nil, err
	}

	return protobuf.OperationRuleTo(rule)
}

func (rs *FlowServerImpl) ListOperationRules(
	ctx context.Context,
	req *pb.ListOperationRulesRequest,
) (*pb.ListOperationRulesResponse, error) {
	options := &taskcommon.OperationRuleListOptions{
		OperationType: taskcommon.TaskTypeUnknown,
	}

	if req.OperationType != nil {
		options.OperationType = protobuf.OperationTypeFromProto(req.GetOperationType())
	}

	options.IsDefault = req.IsDefault

	pagination := &dbquery.Pagination{
		Offset: 0,
		Limit:  100,
	}
	if req.Offset != nil {
		pagination.Offset = int(req.GetOffset())
	}
	if req.Limit != nil {
		pagination.Limit = int(req.GetLimit())
	}

	rules, total, err := rs.taskStore.ListRules(ctx, options, pagination)
	if err != nil {
		return nil, err
	}

	pbRules := make([]*pb.OperationRule, 0, len(rules))
	for _, rule := range rules {
		pbRule, err := protobuf.OperationRuleTo(rule)
		if err != nil {
			return nil, fmt.Errorf("failed to convert rule to protobuf: %w", err)
		}
		pbRules = append(pbRules, pbRule)
	}

	return &pb.ListOperationRulesResponse{
		Rules:      pbRules,
		TotalCount: total,
	}, nil
}

// ========================================
// Rack-Rule Associations API
// ========================================

func (rs *FlowServerImpl) AssociateRuleWithRack(
	ctx context.Context,
	req *pb.AssociateRuleWithRackRequest,
) (*emptypb.Empty, error) {
	rackID := protobuf.UUIDFrom(req.GetRackId())
	ruleID := protobuf.UUIDFrom(req.GetRuleId())

	if rackID == uuid.Nil {
		return nil, errors.New("rack ID is required")
	}

	if ruleID == uuid.Nil {
		return nil, errors.New("rule ID is required")
	}

	// Associate the rule with the rack (store will extract operation type/code from the rule)
	if err := rs.taskStore.AssociateRuleWithRack(ctx, rackID, ruleID); err != nil {
		return nil, err
	}

	return &emptypb.Empty{}, nil
}

func (rs *FlowServerImpl) DisassociateRuleFromRack(
	ctx context.Context,
	req *pb.DisassociateRuleFromRackRequest,
) (*emptypb.Empty, error) {
	rackID := protobuf.UUIDFrom(req.GetRackId())
	opType := protobuf.OperationTypeFromProto(req.GetOperationType())
	operation := req.GetOperationCode()

	if rackID == uuid.Nil {
		return nil, errors.New("rack ID is required")
	}

	if operation == "" {
		return nil, errors.New("operation code is required")
	}

	if err := rs.taskStore.DisassociateRuleFromRack(ctx, rackID, opType, operation); err != nil {
		return nil, err
	}

	return &emptypb.Empty{}, nil
}

func (rs *FlowServerImpl) GetRackRuleAssociation(
	ctx context.Context,
	req *pb.GetRackRuleAssociationRequest,
) (*pb.GetRackRuleAssociationResponse, error) {
	rackID := protobuf.UUIDFrom(req.GetRackId())
	opType := protobuf.OperationTypeFromProto(req.GetOperationType())
	operation := req.GetOperationCode()

	if rackID == uuid.Nil {
		return nil, errors.New("rack ID is required")
	}

	if operation == "" {
		return nil, errors.New("operation code is required")
	}

	ruleID, err := rs.taskStore.GetRackRuleAssociation(ctx, rackID, opType, operation)
	if err != nil {
		return nil, err
	}

	if ruleID == nil {
		return &pb.GetRackRuleAssociationResponse{
			RuleId: &pb.UUID{Id: uuid.Nil.String()},
		}, nil
	}

	return &pb.GetRackRuleAssociationResponse{
		RuleId: protobuf.UUIDTo(*ruleID),
	}, nil
}

func (rs *FlowServerImpl) ListRackRuleAssociations(
	ctx context.Context,
	req *pb.ListRackRuleAssociationsRequest,
) (*pb.ListRackRuleAssociationsResponse, error) {
	rackID := protobuf.UUIDFrom(req.GetRackId())

	if rackID == uuid.Nil {
		return nil, errors.New("rack ID is required")
	}

	associations, err := rs.taskStore.ListRackRuleAssociations(ctx, rackID)
	if err != nil {
		return nil, err
	}

	pbAssocs := make([]*pb.RackRuleAssociation, 0, len(associations))
	for _, assoc := range associations {
		pbAssocs = append(pbAssocs, protobuf.RackRuleAssociationTo(assoc))
	}

	return &pb.ListRackRuleAssociationsResponse{
		Associations: pbAssocs,
	}, nil
}

// UpgradeFirmware upgrades firmware for components.
// It uses OperationTargetSpec to specify targets and creates a task via the Task framework.
func (rs *FlowServerImpl) UpgradeFirmware(
	ctx context.Context,
	req *pb.UpgradeFirmwareRequest,
) (*pb.SubmitTaskResponse, error) {
	if rs.taskManager == nil {
		return nil, errors.New("task manager is not available")
	}

	targetSpec := req.GetTargetSpec()
	if targetSpec == nil {
		return nil, errors.New("target_spec is required")
	}
	ruleID, err := protobuf.OptionalUUIDFrom(req.GetRuleId())
	if err != nil {
		return nil, status.Errorf(codes.InvalidArgument, "rule_id %v", err)
	}

	// Build FirmwareControlTaskInfo
	info := &operations.FirmwareControlTaskInfo{
		Operation:              operations.FirmwareOperationUpgrade,
		TargetVersion:          req.GetTargetVersion(),
		SubTargets:             req.GetSubTargets(),
		OverrideReadinessCheck: req.GetOverrideReadinessCheck(),
		OverrideVersionCheck:   req.GetOverrideVersionCheck(),
	}
	if ruleID != nil {
		info.RuleID = ruleID.String()
	}
	if req.GetDeviceCredentialOverrides() != nil {
		if !req.GetOverrideReadinessCheck() {
			return nil, status.Error(codes.InvalidArgument, "device credential overrides require override_readiness_check")
		}
		for _, subTarget := range req.GetSubTargets() {
			if subTarget == "dpu" {
				return nil, status.Error(codes.InvalidArgument, "device credential overrides do not support DPU updates")
			}
		}
		info.DeviceCredentials, err = firmwareauth.EncryptDeviceCredentials(rs.dataCipher, req.GetDeviceCredentialOverrides())
		if err != nil {
			return nil, protectedAuthenticationStatusError(err)
		}
	}
	if req.GetReuseCredentialsForTargetPower() {
		if info.DeviceCredentials == nil || len(targetSpec.GetComponents().GetTargets()) != 1 {
			return nil, status.Error(codes.InvalidArgument, "power credential reuse requires overrides and one explicit component target")
		}
		info.PostFirmwarePowerCredentials, err = firmwareauth.EncryptPowerDeviceCredentials(rs.dataCipher, req.GetDeviceCredentialOverrides())
		if err != nil {
			return nil, protectedAuthenticationStatusError(err)
		}
	}
	err = rs.encryptFirmwareAuthenticationData(info, req.GetAuthenticationData())
	if err != nil {
		return nil, protectedAuthenticationStatusError(err)
	}

	// Parse optional time parameters for scheduled upgrade
	if req.GetStartTime() != nil {
		info.StartTime = req.GetStartTime().AsTime().Unix()
	}
	if req.GetEndTime() != nil {
		info.EndTime = req.GetEndTime().AsTime().Unix()
	}

	// Convert pb.OperationTargetSpec to internal operation.Request
	opReq, err := rs.convertTargetSpecToOperationRequest(targetSpec, req.GetDescription(), info)
	if err != nil {
		return nil, err
	}

	opReq.ConflictStrategy, opReq.QueueTimeout = protobuf.QueueOptionsFrom(
		req.GetQueueOptions(),
	)
	opReq.RuleID = ruleID
	opReq.ExecutionMode, err = executionModeFromProto(req.ExecutionMode)
	if err != nil {
		return nil, err
	}

	// Task Manager handles resolve + split by rack + create tasks
	taskIDs, err := rs.taskManager.SubmitTask(ctx, opReq)
	if err != nil {
		return nil, taskSubmissionStatusError(err)
	}

	if len(taskIDs) == 0 {
		return nil, errors.New("failed to create any tasks")
	}

	return &pb.SubmitTaskResponse{TaskIds: protobuf.UUIDsTo(taskIDs)}, nil
}

func (rs *FlowServerImpl) encryptFirmwareAuthenticationData(
	info *operations.FirmwareControlTaskInfo,
	authenticationData *pb.FirmwareAuthenticationData,
) error {
	encrypted, err := firmwareauth.Encrypt(
		rs.dataCipher,
		authenticationData,
		info.SubTargets,
	)
	if err != nil {
		return err
	}

	info.AuthenticationData = encrypted
	return nil
}

func protectedAuthenticationStatusError(err error) error {
	if firmwareauth.IsInvalidData(err) {
		return status.Error(codes.InvalidArgument, err.Error())
	}
	if errors.Is(err, firmwareauth.ErrDataCipherNotConfigured) {
		return status.Error(codes.FailedPrecondition, err.Error())
	}

	return status.Error(codes.Internal, err.Error())
}

// GetComponents retrieves components from local database with filtering, pagination, and ordering support.
// If target_spec is provided, it extracts components from the specified racks, NVLink domains, or components first,
// then applies additional filters (name, manufacturer, model, component_types), pagination, and ordering.
// If target_spec is not provided, it queries all components matching the filters.
func (rs *FlowServerImpl) GetComponents(
	ctx context.Context,
	req *pb.GetComponentsRequest,
) (*pb.GetComponentsResponse, error) {
	pg := protobuf.PaginationFrom(req.GetPagination())
	if err := pg.Validate(); err != nil {
		return nil, fmt.Errorf("invalid pagination information: %w", err)
	}

	orderBy, orderByErr := protobuf.ComponentOrderByFrom(req.GetOrderBy())
	if orderByErr != nil {
		return nil, status.Errorf(codes.InvalidArgument, "invalid order by: %v", orderByErr)
	}

	// Extract filters from the filters array
	var infoFilter *dbquery.StringQueryInfo
	var manufacturerFilter *dbquery.StringQueryInfo
	var modelFilter *dbquery.StringQueryInfo
	var componentTypes []devicetypes.ComponentType

	if len(req.GetFilters()) > 0 {
		for _, filter := range req.GetFilters() {
			if filter == nil {
				continue
			}
			fieldName, queryInfo, err := protobuf.FilterFrom(filter)
			if err != nil {
				return nil, fmt.Errorf("invalid filter: %w", err)
			}
			if queryInfo == nil {
				continue
			}

			switch fieldName {
			case "name":
				infoFilter = queryInfo
			case "manufacturer":
				manufacturerFilter = queryInfo
			case "model":
				modelFilter = queryInfo
			case "type":
				// Convert string patterns to ComponentType enums. Reject unknown
				// type names rather than silently dropping them, which would
				// otherwise turn a typo into "no type filter" and quietly
				// broaden the result set.
				if len(queryInfo.Patterns) > 0 {
					componentTypes = make([]devicetypes.ComponentType, 0, len(queryInfo.Patterns))
					for _, pattern := range queryInfo.Patterns {
						ct := devicetypes.ComponentTypeFromString(pattern)
						if ct == devicetypes.ComponentTypeUnknown {
							return nil, fmt.Errorf("unsupported component type filter: %s", pattern)
						}
						componentTypes = append(componentTypes, ct)
					}
				}
			default:
				return nil, fmt.Errorf("unsupported filter field: %s", fieldName)
			}
		}
	}

	// If info filter is not provided, use empty filter (matches all)
	if infoFilter == nil {
		infoFilter = &dbquery.StringQueryInfo{Patterns: []string{}, IsWildcard: false, UseOR: false}
	}

	var components []*component.Component
	var total int32

	// If target_spec is provided, extract components from it first, then apply filters
	if req.GetTargetSpec() != nil {
		// Extract components from target_spec.
		targetComponents, err := rs.extractComponentsFromTargetSpec(ctx, req.GetTargetSpec())
		if err != nil {
			return nil, fmt.Errorf("failed to extract components from target_spec: %w", err)
		}

		// Apply additional filters to the extracted components
		filteredComponents := rs.applyComponentFilters(
			targetComponents,
			*infoFilter,
			manufacturerFilter,
			modelFilter,
			componentTypes,
		)

		// Apply ordering before pagination, using the default when omitted.
		if err := rs.sortComponents(filteredComponents, orderBy); err != nil {
			return nil, fmt.Errorf("failed to sort components: %w", err)
		}

		// Apply pagination
		total = int32(len(filteredComponents))
		start := pg.Offset
		end := start + pg.Limit
		if start > len(filteredComponents) {
			components = []*component.Component{}
		} else if end > len(filteredComponents) {
			components = filteredComponents[start:]
		} else {
			components = filteredComponents[start:end]
		}
	} else {
		// No target_spec provided, query all components matching filters directly from database
		var err error
		components, total, err = rs.inventoryManager.GetListOfComponents(
			ctx,
			*infoFilter,
			manufacturerFilter,
			modelFilter,
			componentTypes,
			pg,
			orderBy,
		)
		if err != nil {
			return nil, err
		}
	}

	results := make([]*pb.Component, 0, len(components))
	for _, c := range components {
		results = append(results, protobuf.ComponentTo(c))
	}
	err := rs.populateDerivedFields(ctx, nil, results)
	if err != nil {
		return nil, err
	}

	return &pb.GetComponentsResponse{
		Components: results,
		Total:      total,
	}, nil
}

// ValidateComponents returns pre-computed drifts between expected (local DB) and actual
// (source system) components. Results are computed asynchronously by the inventory loop,
// so this API returns quickly without calling external systems.
//
// If target_spec is provided, only drifts for the specified components are returned.
// Rack filters select parent racks; component filters narrow their components.
// Without targets or filters, all drifts are returned.
func (rs *FlowServerImpl) ValidateComponents(
	ctx context.Context,
	req *pb.ValidateComponentsRequest,
) (*pb.ValidateComponentsResponse, error) {
	pg := protobuf.PaginationFrom(req.GetPagination())
	if err := pg.Validate(); err != nil {
		return nil, fmt.Errorf("invalid pagination information: %w", err)
	}

	orderBy, orderByErr := protobuf.ComponentOrderByFrom(req.GetOrderBy())
	if orderByErr != nil {
		return nil, status.Errorf(codes.InvalidArgument, "invalid order by: %v", orderByErr)
	}

	// Extract filters from the filters array
	var infoFilter *dbquery.StringQueryInfo
	var manufacturerFilter *dbquery.StringQueryInfo
	var modelFilter *dbquery.StringQueryInfo
	var componentTypes []devicetypes.ComponentType
	var rackFilters []*pb.Filter
	var hasFilters bool

	if len(req.GetFilters()) > 0 {
		for _, filter := range req.GetFilters() {
			if filter == nil {
				continue
			}
			fieldName, queryInfo, err := protobuf.FilterFrom(filter)
			if err != nil {
				return nil, fmt.Errorf("invalid filter: %w", err)
			}
			if queryInfo == nil || len(queryInfo.Patterns) == 0 {
				continue
			}
			hasFilters = true
			if _, isRackFilter := filter.GetField().(*pb.Filter_RackField); isRackFilter {
				rackFilters = append(rackFilters, filter)
				continue
			}

			switch fieldName {
			case "name":
				infoFilter = queryInfo
			case "manufacturer":
				manufacturerFilter = queryInfo
			case "model":
				modelFilter = queryInfo
			case "type":
				// See note on the matching block in GetComponents: reject
				// unknown type names so that filtering by a typo doesn't
				// silently expand the result set.
				if len(queryInfo.Patterns) > 0 {
					componentTypes = make([]devicetypes.ComponentType, 0, len(queryInfo.Patterns))
					for _, pattern := range queryInfo.Patterns {
						ct := devicetypes.ComponentTypeFromString(pattern)
						if ct == devicetypes.ComponentTypeUnknown {
							return nil, fmt.Errorf("unsupported component type filter: %s", pattern)
						}
						componentTypes = append(componentTypes, ct)
					}
				}
			default:
				return nil, fmt.Errorf("unsupported filter field: %s", fieldName)
			}
		}
	}

	// If info filter is not provided, use empty filter (matches all)
	if infoFilter == nil {
		infoFilter = &dbquery.StringQueryInfo{Patterns: []string{}, IsWildcard: false, UseOR: false}
	}

	targetSpec := req.GetTargetSpec()
	isScoped := targetSpec != nil || hasFilters

	var storeDrifts []inventorymanager.ComponentDrift
	var componentIDs []uuid.UUID
	var filteredComponentCount int32
	var err error

	if isScoped {
		components, selectErr := rs.validationCandidates(ctx, targetSpec, rackFilters)
		if selectErr != nil {
			return nil, fmt.Errorf("failed to select validation components: %w", selectErr)
		}

		// Apply filters to narrow down components
		if hasFilters {
			components = rs.applyComponentFilters(components, *infoFilter, manufacturerFilter, modelFilter, componentTypes)
		}

		// Apply ordering, including the default, before deriving drift order.
		if sortErr := rs.sortComponents(components, orderBy); sortErr != nil {
			return nil, fmt.Errorf("failed to sort components: %w", sortErr)
		}

		filteredComponentCount = int32(len(components))

		componentIDs = make([]uuid.UUID, 0, len(components))
		for _, comp := range components {
			componentIDs = append(componentIDs, comp.Info.ID)
		}

		storeDrifts, err = rs.inventoryManager.GetDriftsByComponentIDs(ctx, componentIDs)
	} else {
		storeDrifts, err = rs.inventoryManager.GetAllDrifts(ctx)
	}

	if err != nil {
		return nil, fmt.Errorf("failed to get drifts: %w", err)
	}

	componentOrder := make(map[uuid.UUID]int, len(storeDrifts))
	if isScoped {
		for index, componentID := range componentIDs {
			componentOrder[componentID] = index
		}
	}
	sort.Slice(storeDrifts, func(i, j int) bool {
		left, right := storeDrifts[i], storeDrifts[j]
		if left.ComponentID != nil && right.ComponentID != nil && isScoped {
			leftIndex, leftFound := componentOrder[*left.ComponentID]
			rightIndex, rightFound := componentOrder[*right.ComponentID]
			if leftFound && rightFound && leftIndex != rightIndex {
				return leftIndex < rightIndex
			}
		}
		leftKey := componentDriftSortKey(left)
		rightKey := componentDriftSortKey(right)
		if leftKey != rightKey {
			return leftKey < rightKey
		}
		return bytes.Compare(left.ID[:], right.ID[:]) < 0
	})

	// Convert store drifts to proto response
	var diffs []*pb.ComponentDiff
	var missingCount, unexpectedCount, mismatchCount, matchCount int32

	for _, sd := range storeDrifts {
		var compUUID *pb.UUID
		if sd.ComponentID != nil {
			compUUID = &pb.UUID{Id: sd.ComponentID.String()}
		}
		componentID := ""
		if sd.ExternalID != nil {
			componentID = *sd.ExternalID
		}

		switch sd.DriftType {
		case "missing_in_expected":
			diffs = append(diffs, &pb.ComponentDiff{
				Type:        pb.DiffType_DIFF_TYPE_UNEXPECTED,
				ComponentId: componentID,
			})
			unexpectedCount++
		case "missing_in_actual":
			if sd.ComponentID == nil {
				return nil, status.Error(codes.FailedPrecondition, "missing component has no inventory reference")
			}
			expected, lookupErr := rs.inventoryManager.GetComponentByID(ctx, *sd.ComponentID)
			if lookupErr != nil {
				return nil, lookupErr
			}
			macAddress := componentBMCMAC(expected)
			if macAddress == "" {
				return nil, status.Error(codes.FailedPrecondition, "missing component has no BMC MAC address")
			}
			diffs = append(diffs, &pb.ComponentDiff{
				Type:                pb.DiffType_DIFF_TYPE_MISSING,
				ComponentMacAddress: macAddress,
			})
			missingCount++
		case "mismatch":
			fieldDiffs := make([]*pb.FieldDiff, 0, len(sd.Diffs))
			for _, fd := range sd.Diffs {
				fieldDiffs = append(fieldDiffs, &pb.FieldDiff{
					FieldName:     fd.FieldName,
					ExpectedValue: fd.ExpectedValue,
					ActualValue:   fd.ActualValue,
				})
			}
			diffs = append(diffs, &pb.ComponentDiff{
				Type:        pb.DiffType_DIFF_TYPE_MISMATCH,
				Id:          compUUID,
				ComponentId: componentID,
				FieldDiffs:  fieldDiffs,
			})
			mismatchCount++
		}
	}

	// Calculate match count: if we have targeted components, matches = targeted - mismatches
	if isScoped {
		matchCount = filteredComponentCount - missingCount - mismatchCount
		if matchCount < 0 {
			matchCount = 0
		}
	}

	// Apply pagination to diffs
	totalDiffs := int32(len(diffs))
	start := pg.Offset
	end := start + pg.Limit
	if start > len(diffs) {
		diffs = []*pb.ComponentDiff{}
	} else if end > len(diffs) {
		diffs = diffs[start:]
	} else {
		diffs = diffs[start:end]
	}

	return &pb.ValidateComponentsResponse{
		Diffs:           diffs,
		TotalDiffs:      totalDiffs,
		MissingCount:    missingCount,
		UnexpectedCount: unexpectedCount,
		MismatchCount:   mismatchCount,
		MatchCount:      matchCount,
	}, nil
}

func componentDriftSortKey(drift inventorymanager.ComponentDrift) string {
	if drift.ComponentID != nil {
		return "component/" + drift.ComponentID.String() + "/" + drift.DriftType
	}
	componentType := ""
	if drift.ComponentType != nil {
		componentType = *drift.ComponentType
	}
	externalID := ""
	if drift.ExternalID != nil {
		externalID = *drift.ExternalID
	}
	return "external/" + componentType + "/" + externalID + "/" + drift.DriftType
}

func componentBMCMAC(comp *component.Component) string {
	if comp == nil {
		return ""
	}
	macAddresses := make([]string, 0)
	for _, bmcType := range devicetypes.BMCTypes() {
		for _, controller := range comp.BmcsByType[bmcType] {
			if macAddress := controller.MAC.String(); macAddress != "" {
				macAddresses = append(macAddresses, macAddress)
			}
		}
	}
	if len(macAddresses) == 0 {
		return ""
	}
	sort.Strings(macAddresses)
	return macAddresses[0]
}

// applyComponentFilters applies filters to a list of components in memory.
// It filters by name, manufacturer, model, and component types.
func (rs *FlowServerImpl) applyComponentFilters(
	components []*component.Component,
	info dbquery.StringQueryInfo,
	manufacturerFilter *dbquery.StringQueryInfo,
	modelFilter *dbquery.StringQueryInfo,
	componentTypes []devicetypes.ComponentType,
) []*component.Component {
	var filtered []*component.Component

	for _, comp := range components {
		// Filter by component type
		if len(componentTypes) > 0 {
			found := false
			for _, ct := range componentTypes {
				if comp.Type == ct {
					found = true
					break
				}
			}
			if !found {
				continue
			}
		}

		// Filter by name
		if !rs.matchesStringQuery(comp.Info.Name, info) {
			continue
		}

		// Filter by manufacturer
		if manufacturerFilter != nil {
			if !rs.matchesStringQuery(comp.Info.Manufacturer, *manufacturerFilter) {
				continue
			}
		}

		// Filter by model
		if modelFilter != nil {
			if !rs.matchesStringQuery(comp.Info.Model, *modelFilter) {
				continue
			}
		}

		filtered = append(filtered, comp)
	}

	return filtered
}

// matchesStringQuery checks if a string matches the StringQueryInfo criteria.
// Exact patterns use membership matching, like StringQueryInfo.ToFilterable's IN
// predicate. Wildcard patterns use UseOR to choose between OR and AND.
func (rs *FlowServerImpl) matchesStringQuery(value string, query dbquery.StringQueryInfo) bool {
	if len(query.Patterns) == 0 {
		return true
	}

	matches := func(pattern string) bool {
		if !query.IsWildcard {
			return value == pattern
		}
		normalizedPattern := pattern
		if len(normalizedPattern) > 0 && normalizedPattern[0] != '%' && normalizedPattern[len(normalizedPattern)-1] != '%' {
			normalizedPattern = "%" + normalizedPattern + "%"
		}
		return rs.matchesWildcard(value, normalizedPattern)
	}

	if !query.IsWildcard || query.UseOR {
		for _, pattern := range query.Patterns {
			if matches(pattern) {
				return true
			}
		}
		return false
	}

	for _, pattern := range query.Patterns {
		if !matches(pattern) {
			return false
		}
	}
	return true
}

// matchesWildcard checks if a string matches a wildcard pattern (simple % matching).
func (rs *FlowServerImpl) matchesWildcard(value, pattern string) bool {
	// Simple wildcard matching: convert pattern to regex-like matching
	// For now, use simple contains check for %pattern% or startsWith/endsWith
	if len(pattern) == 0 {
		return true
	}

	// Remove leading/trailing %
	trimmed := pattern
	startMatch := false
	endMatch := false
	if len(trimmed) > 0 && trimmed[0] == '%' {
		startMatch = true
		trimmed = trimmed[1:]
	}
	if len(trimmed) > 0 && trimmed[len(trimmed)-1] == '%' {
		endMatch = true
		trimmed = trimmed[:len(trimmed)-1]
	}

	if len(trimmed) == 0 {
		return true
	}

	if startMatch && endMatch {
		// Contains (case-insensitive)
		return strings.Contains(strings.ToLower(value), strings.ToLower(trimmed))
	} else if startMatch {
		// Ends with
		return len(value) >= len(trimmed) && strings.HasSuffix(value, trimmed)
	} else if endMatch {
		// Starts with
		return len(value) >= len(trimmed) && strings.HasPrefix(value, trimmed)
	} else {
		// Exact match
		return value == trimmed
	}
}

// sortComponents sorts components according to the OrderBy specification.
func (rs *FlowServerImpl) sortComponents(components []*component.Component, orderBy *dbquery.OrderBy) error {
	effectiveOrderBy := dbquery.OrderBy{
		Column:    "name",
		Direction: dbquery.OrderAscending,
	}
	if orderBy != nil {
		effectiveOrderBy = *orderBy
	}
	less := func(i, j int, left, right string) bool {
		if left == right {
			return bytes.Compare(components[i].Info.ID[:], components[j].Info.ID[:]) < 0
		}
		if effectiveOrderBy.Direction == dbquery.OrderAscending {
			return left < right
		}
		return left > right
	}

	// Support sorting by common fields
	switch effectiveOrderBy.Column {
	case "name":
		sort.Slice(components, func(i, j int) bool {
			return less(i, j, components[i].Info.Name, components[j].Info.Name)
		})
	case "manufacturer":
		sort.Slice(components, func(i, j int) bool {
			return less(i, j, components[i].Info.Manufacturer, components[j].Info.Manufacturer)
		})
	case "model":
		sort.Slice(components, func(i, j int) bool {
			return less(i, j, components[i].Info.Model, components[j].Info.Model)
		})
	case "type":
		sort.Slice(components, func(i, j int) bool {
			typeI := devicetypes.ComponentTypeToString(components[i].Type)
			typeJ := devicetypes.ComponentTypeToString(components[j].Type)
			return less(i, j, typeI, typeJ)
		})
	default:
		return fmt.Errorf("unsupported order by column: %s", effectiveOrderBy.Column)
	}

	return nil
}

// extractComponentsByTypes extracts components matching any of the specified types from a rack.
// If compTypes is empty, returns all components.
func extractComponentsByTypes(r *rack.Rack, compTypes []devicetypes.ComponentType) []*component.Component {
	var result []*component.Component

	// If no types specified, return all components
	if len(compTypes) == 0 {
		for i := range r.Components {
			result = append(result, &r.Components[i])
		}
		return result
	}

	// Build a set of allowed types for O(1) lookup
	allowedTypes := make(map[devicetypes.ComponentType]bool)
	for _, ct := range compTypes {
		allowedTypes[ct] = true
	}

	for i := range r.Components {
		if allowedTypes[r.Components[i].Type] {
			result = append(result, &r.Components[i])
		}
	}
	return result
}

// extractComponentsFromTargetSpec parses and validates targetSpec via
// protobuf.TargetSpecFrom (the same converter used by the submission path),
// then resolves each rack, NVLink domain, or component target against the inventory.
// Validation errors (malformed UUIDs, empty names, unknown types) are
// surfaced identically to the submission path rather than deferring to an
// inventory-lookup failure.
func (rs *FlowServerImpl) extractComponentsFromTargetSpec(
	ctx context.Context,
	targetSpec *pb.OperationTargetSpec,
) ([]*component.Component, error) {
	spec, err := protobuf.TargetSpecFrom(targetSpec)
	if err != nil {
		return nil, err
	}

	var components []*component.Component

	for _, rt := range spec.Racks {
		resolved, err := rs.resolveRackTarget(ctx, rt)
		if err != nil {
			return nil, err
		}
		components = append(components, resolved...)
	}

	domainComponentTargets, err := inventoryresolver.ResolveNVLDomainComponentTargets(
		ctx,
		rs.nvLinkDomains,
		rs.inventoryManager,
		spec.NVLDomains,
	)
	if err != nil {
		return nil, fmt.Errorf("failed to resolve NVLink domain targets: %w", err)
	}

	for _, ct := range append(slices.Clone(spec.Components), domainComponentTargets...) {
		resolved, err := rs.fetchComponentTarget(ctx, ct)
		if err != nil {
			return nil, err
		}
		components = append(components, resolved...)
	}

	uniqueComponents := make([]*component.Component, 0, len(components))
	seenComponentIDs := make(map[uuid.UUID]struct{}, len(components))
	for _, comp := range components {
		_, exists := seenComponentIDs[comp.Info.ID]
		if exists {
			continue
		}
		seenComponentIDs[comp.Info.ID] = struct{}{}
		uniqueComponents = append(uniqueComponents, comp)
	}

	return uniqueComponents, nil
}

// resolveRackTarget fetches the rack from inventory and returns its components,
// filtered by rt.ComponentTypes (empty = all types).
func (rs *FlowServerImpl) resolveRackTarget(
	ctx context.Context,
	rt operation.RackTarget,
) ([]*component.Component, error) {
	r, err := rs.inventoryManager.GetRackByIdentifier(ctx, rt.Identifier, true)
	if err != nil {
		return nil, err
	}

	return extractComponentsByTypes(r, rt.ComponentTypes), nil
}

// fetchComponentTarget fetches a single component from inventory by its
// internal UUID, external ID, or BMC MAC address, with an optional type filter.
func (rs *FlowServerImpl) fetchComponentTarget(
	ctx context.Context,
	ct operation.ComponentTarget,
) ([]*component.Component, error) {
	if ct.UUID != uuid.Nil {
		comp, err := rs.inventoryManager.GetComponentByID(ctx, ct.UUID)
		if err != nil {
			return nil, fmt.Errorf("failed to get component by uuid %s: %w", ct.UUID, err)
		}
		return []*component.Component{comp}, nil
	}

	resolved, err := inventoryresolver.ResolveComponentIdentifier(
		ctx,
		rs.inventoryManager,
		ct.External.ID,
		ct.External.Type,
	)
	if err != nil {
		return nil, err
	}
	return []*component.Component{resolved}, nil
}

// executionModeFromProto validates explicit wire values before task admission.
func executionModeFromProto(value pb.ExecutionMode) (taskcommon.ExecutionMode, error) {
	switch value {
	case pb.ExecutionMode_EXECUTION_MODE_UNSPECIFIED, pb.ExecutionMode_EXECUTION_MODE_STRICT:
		return taskcommon.ExecutionModeStrict, nil
	case pb.ExecutionMode_EXECUTION_MODE_BEST_EFFORT:
		return taskcommon.ExecutionModeBestEffort, nil
	default:
		return "", status.Error(codes.InvalidArgument, "execution_mode must be Strict or BestEffort")
	}
}
