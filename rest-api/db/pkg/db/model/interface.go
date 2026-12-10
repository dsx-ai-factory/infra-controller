// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"context"
	"database/sql"
	"fmt"
	"net/netip"
	"net/url"
	"strconv"
	"time"

	"github.com/google/uuid"
	"github.com/uptrace/bun"
	"go.opentelemetry.io/otel/attribute"
	otrace "go.opentelemetry.io/otel/trace"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	// InterfaceStatusPending status is pending
	InterfaceStatusPending = "Pending"
	// InterfaceStatusProvisioning status is provisioning
	InterfaceStatusProvisioning = "Provisioning"
	// InterfaceStatusReady status is ready
	InterfaceStatusReady = "Ready"
	// InterfaceStatusError status is error
	InterfaceStatusError = "Error"
	// InterfaceStatusDeleting status is deleting
	InterfaceStatusDeleting = "Deleting"
	// InterfaceRelationName is the relation name for the Interface model
	InterfaceRelationName = "Interface"

	// InterfaceOrderByStatus field to be used for ordering by status
	InterfaceOrderByStatus = "status"
	// InterfaceOrderByCreated field to be used for ordering by created
	InterfaceOrderByCreated = "created"
	// InterfaceOrderByUpdated field to be used for ordering by updated
	InterfaceOrderByUpdated = "updated"

	// InterfaceOrderByDefault default field to be used for ordering when none specified
	InterfaceOrderByDefault = InterfaceOrderByCreated
)

// InterfaceVpcIPFamilyMode is the requested IP family mode for Core-managed VPC prefix selection.
type InterfaceVpcIPFamilyMode string

const (
	// InterfaceVpcIPFamilyModeIPv4Only requests an IPv4 VPC prefix.
	InterfaceVpcIPFamilyModeIPv4Only InterfaceVpcIPFamilyMode = "IPv4Only"
	// InterfaceVpcIPFamilyModeIPv6Only requests an IPv6 VPC prefix.
	InterfaceVpcIPFamilyModeIPv6Only InterfaceVpcIPFamilyMode = "IPv6Only"
	// InterfaceVpcIPFamilyModeDualStack requests both IPv4 and IPv6 VPC prefixes.
	InterfaceVpcIPFamilyModeDualStack InterfaceVpcIPFamilyMode = "DualStack"
)

var (
	// InterfaceOrderByFields is a list of valid order by fields for the Interface model
	InterfaceOrderByFields = []string{"status", "created", "updated"}
	// InterfaceRelatedEntities is a list of valid relation by fields for the Interface model
	InterfaceRelatedEntities = map[string]bool{InstanceRelationName: true, SubnetRelationName: true, VpcPrefixRelationName: true}
	// InterfaceStatusMap is a list of valid status for the Interface model
	InterfaceStatusMap = map[string]bool{
		InterfaceStatusPending:      true,
		InterfaceStatusReady:        true,
		InterfaceStatusError:        true,
		InterfaceStatusDeleting:     true,
		InterfaceStatusProvisioning: true,
	}
)

// InterfaceInlineRoutingProfile is the DB representation of interface-local routing options.
type InterfaceInlineRoutingProfile struct {
	AllowedAnycastPrefixes []string `json:"allowedAnycastPrefixes"`
}

// ToProto converts this interface routing profile into its workflow proto representation.
func (irp *InterfaceInlineRoutingProfile) ToProto() *corev1.InstanceInterfaceRoutingProfile {
	if irp == nil {
		return nil
	}
	profile := &corev1.InstanceInterfaceRoutingProfile{
		AllowedAnycastPrefixes: make([]*corev1.PrefixFilterPolicyEntry, 0, len(irp.AllowedAnycastPrefixes)),
	}
	for _, prefix := range irp.AllowedAnycastPrefixes {
		profile.AllowedAnycastPrefixes = append(profile.AllowedAnycastPrefixes, &corev1.PrefixFilterPolicyEntry{Prefix: prefix})
	}
	return profile
}

// FromProto populates this routing profile from its workflow proto representation.
func (irp *InterfaceInlineRoutingProfile) FromProto(proto *corev1.InstanceInterfaceRoutingProfile) {
	if proto == nil {
		*irp = InterfaceInlineRoutingProfile{}
		return
	}
	irp.AllowedAnycastPrefixes = make([]string, 0, len(proto.GetAllowedAnycastPrefixes()))
	for _, entry := range proto.GetAllowedAnycastPrefixes() {
		irp.AllowedAnycastPrefixes = append(irp.AllowedAnycastPrefixes, entry.GetPrefix())
	}
}

// InterfaceRoceConfig is the DB representation of RoCE runtime QoS parameters.
type InterfaceRoceConfig struct {
	TrustMode     *string `json:"trustMode"`
	PfcPriorities []int   `json:"pfcPriorities"`
	Tos           *int    `json:"tos"`
}

// ToProto converts this RoCE config into its Core proto representation.
func (irc *InterfaceRoceConfig) ToProto() *corev1.InstanceInterfaceRoceConfig {
	if irc == nil {
		return nil
	}
	config := &corev1.InstanceInterfaceRoceConfig{
		PfcPriorities: make([]uint32, 0, len(irc.PfcPriorities)),
	}
	for _, priority := range irc.PfcPriorities {
		config.PfcPriorities = append(config.PfcPriorities, uint32(priority))
	}
	if irc.Tos != nil {
		tos := uint32(*irc.Tos)
		config.Tos = &tos
	}
	if irc.TrustMode != nil {
		switch *irc.TrustMode {
		case "Dscp":
			mode := corev1.InstanceInterfaceRoceTrustMode_INSTANCE_INTERFACE_ROCE_TRUST_MODE_DSCP
			config.TrustMode = &mode
		case "Pcp":
			mode := corev1.InstanceInterfaceRoceTrustMode_INSTANCE_INTERFACE_ROCE_TRUST_MODE_PCP
			config.TrustMode = &mode
		}
	}
	return config
}

// FromProto populates this RoCE config from its Core proto representation.
func (irc *InterfaceRoceConfig) FromProto(proto *corev1.InstanceInterfaceRoceConfig) {
	if proto == nil {
		*irc = InterfaceRoceConfig{}
		return
	}
	irc.PfcPriorities = make([]int, 0, len(proto.GetPfcPriorities()))
	for _, priority := range proto.GetPfcPriorities() {
		irc.PfcPriorities = append(irc.PfcPriorities, int(priority))
	}
	if proto.Tos != nil {
		tos := int(*proto.Tos)
		irc.Tos = &tos
	} else {
		irc.Tos = nil
	}
	if proto.TrustMode == nil {
		irc.TrustMode = nil
		return
	}
	switch *proto.TrustMode {
	case corev1.InstanceInterfaceRoceTrustMode_INSTANCE_INTERFACE_ROCE_TRUST_MODE_DSCP:
		mode := "Dscp"
		irc.TrustMode = &mode
	case corev1.InstanceInterfaceRoceTrustMode_INSTANCE_INTERFACE_ROCE_TRUST_MODE_PCP:
		mode := "Pcp"
		irc.TrustMode = &mode
	default:
		irc.TrustMode = nil
	}
}

// Interface table maintains an Instance network association and its resolved state.
type Interface struct {
	bun.BaseModel `bun:"table:interface,alias:ifc"`

	ID                   uuid.UUID                      `bun:"type:uuid,pk"`
	InstanceID           uuid.UUID                      `bun:"instance_id,type:uuid,notnull"`
	Instance             *Instance                      `bun:"rel:belongs-to,join:instance_id=id"`
	SubnetID             *uuid.UUID                     `bun:"subnet_id,type:uuid"`
	Subnet               *Subnet                        `bun:"rel:belongs-to,join:subnet_id=id"`
	VpcID                *uuid.UUID                     `bun:"vpc_id,type:uuid"`
	Vpc                  *Vpc                           `bun:"rel:belongs-to,join:vpc_id=id"`
	VpcIPFamilyMode      *InterfaceVpcIPFamilyMode      `bun:"vpc_ip_family_mode"`
	VpcPrefixID          *uuid.UUID                     `bun:"vpc_prefix_id,type:uuid"`
	VpcPrefix            *VpcPrefix                     `bun:"rel:belongs-to,join:vpc_prefix_id=id"`
	SecondaryVpcPrefixID *uuid.UUID                     `bun:"secondary_vpc_prefix_id,type:uuid"`
	MachineInterfaceID   *uuid.UUID                     `bun:"machine_interface_id,type:uuid"`
	MachineInterface     *MachineInterface              `bun:"rel:belongs-to,join:machine_interface_id=id"`
	Device               *string                        `bun:"device"`
	DeviceInstance       *int                           `bun:"device_instance"`
	IsPhysical           bool                           `bun:"is_physical,notnull"`
	VirtualFunctionID    *int                           `bun:"virtual_function_id"`
	RequestedIpAddress   *string                        `bun:"requested_ip_address"`
	MacAddress           *string                        `bun:"mac_address"`
	IPAddresses          []string                       `bun:"ip_addresses,type:text[]"`
	IPPrefixes           []string                       `bun:"ip_prefixes,type:text[]"`
	InlineRoutingProfile *InterfaceInlineRoutingProfile `bun:"inline_routing_profile,type:jsonb"`
	RoceConfig           *InterfaceRoceConfig           `bun:"roce_config,type:jsonb"`
	Status               string                         `bun:"status,notnull"`
	Created              time.Time                      `bun:"created,nullzero,notnull,default:current_timestamp"`
	Updated              time.Time                      `bun:"updated,nullzero,notnull,default:current_timestamp"`
	Deleted              *time.Time                     `bun:"deleted,soft_delete"`
	CreatedBy            uuid.UUID                      `bun:"type:uuid,notnull"`
}

// EthernetInterfaceKey returns a stable string key for the Interface fields controlled by an update request.
// Equivalent requested IP addresses and anycast prefixes must reuse the interface instead of replacing it.
func (ifc Interface) EthernetInterfaceKey() string {
	values := url.Values{}
	if ifc.SubnetID != nil {
		values.Set("subnet_id", ifc.SubnetID.String())
	}

	if ifc.VpcID != nil {
		values.Set("vpc_id", ifc.VpcID.String())
		if ifc.VpcIPFamilyMode != nil {
			values.Set("vpc_ip_family_mode", string(*ifc.VpcIPFamilyMode))
		}
	} else if ifc.VpcPrefixID != nil {
		// A Core-selected VPC interface may also have a resolved prefix. Its
		// desired identity remains the VPC selector, not that resolved result.
		values.Set("vpc_prefix_id", ifc.VpcPrefixID.String())
	}

	values.Set("is_physical", strconv.FormatBool(ifc.IsPhysical))
	if ifc.VirtualFunctionID != nil {
		values.Set("virtual_function_id", strconv.Itoa(*ifc.VirtualFunctionID))
	}
	if ifc.Device != nil {
		values.Set("device", *ifc.Device)
	}
	if ifc.DeviceInstance != nil {
		values.Set("device_instance", strconv.Itoa(*ifc.DeviceInstance))
	}
	if ifc.RequestedIpAddress != nil {
		requestedIPAddress := *ifc.RequestedIpAddress
		address, err := netip.ParseAddr(requestedIPAddress)
		if err == nil {
			requestedIPAddress = address.String()
		}
		values.Set("requested_ip_address", requestedIPAddress)
	}
	if ifc.InlineRoutingProfile != nil {
		values.Set("has_inline_routing_profile", "true")
		// Only normalize address text; preserve host bits, prefix order, and duplicates.
		for _, prefix := range ifc.InlineRoutingProfile.AllowedAnycastPrefixes {
			parsedPrefix, err := netip.ParsePrefix(prefix)
			if err == nil {
				prefix = parsedPrefix.String()
			}
			values.Add("inline_routing_prefix", prefix)
		}
	}
	if ifc.RoceConfig != nil {
		values.Set("has_roce_config", "true")
		if ifc.RoceConfig.TrustMode != nil {
			values.Set("roce_trust_mode", *ifc.RoceConfig.TrustMode)
		}
		if ifc.RoceConfig.Tos != nil {
			values.Set("roce_tos", strconv.Itoa(*ifc.RoceConfig.Tos))
		}
		for _, priority := range ifc.RoceConfig.PfcPriorities {
			values.Add("roce_pfc_priority", strconv.Itoa(priority))
		}
	}

	return values.Encode()
}

// InterfaceCreateInput input parameters for Create method
type InterfaceCreateInput struct {
	InstanceID           uuid.UUID
	SubnetID             *uuid.UUID
	VpcID                *uuid.UUID
	VpcIPFamilyMode      *InterfaceVpcIPFamilyMode
	VpcPrefixID          *uuid.UUID
	IsPhysical           bool
	Device               *string
	DeviceInstance       *int
	VirtualFunctionID    *int
	RequestedIpAddress   *string
	InlineRoutingProfile *InterfaceInlineRoutingProfile
	RoceConfig           *InterfaceRoceConfig
	Status               string
	CreatedBy            uuid.UUID
}

// InterfaceUpdateInput input parameters for Update method
type InterfaceUpdateInput struct {
	InterfaceID          uuid.UUID
	InstanceID           *uuid.UUID
	SubnetID             *uuid.UUID
	VpcID                *uuid.UUID
	VpcIPFamilyMode      *InterfaceVpcIPFamilyMode
	VpcPrefixID          *uuid.UUID
	SecondaryVpcPrefixID *uuid.UUID
	Device               *string
	DeviceInstance       *int
	IsPhysical           *bool
	VirtualFunctionID    *int
	RequestedIpAddress   *string
	InlineRoutingProfile *InterfaceInlineRoutingProfile
	RoceConfig           *InterfaceRoceConfig
	MacAddress           *string
	IpAddresses          []string
	IPPrefixes           []string // Nil preserves stored prefixes; an empty slice clears them.
	Status               *string
}

// InterfaceFilterInput input parameters for Filter method
type InterfaceFilterInput struct {
	InstanceIDs       []uuid.UUID
	InstanceTenantID  *uuid.UUID
	VpcTenantID       *uuid.UUID
	VisibleToTenantID *uuid.UUID
	CrossTenant       *bool
	SubnetID          *uuid.UUID
	VpcID             *uuid.UUID
	VpcPrefixID       *uuid.UUID
	Device            *string
	DeviceInstance    *int
	IsPhysical        *bool
	Statuses          []string
	IPAddresses       []string
	// IncludeDeleted returns soft-deleted rows in addition to active rows.
	IncludeDeleted bool
}

// InterfaceClearInput input parameters for Clear method
type InterfaceClearInput struct {
	InterfaceID          uuid.UUID
	VpcPrefixID          bool
	SecondaryVpcPrefixID bool
	RequestedIpAddress   bool
	InlineRoutingProfile bool
	RoceConfig           bool
	MacAddress           bool
	Device               bool
	DeviceInstance       bool
	VirtualFunctionID    bool
	// Deleted clears the soft-delete timestamp.
	Deleted bool
}

var _ bun.BeforeAppendModelHook = (*Interface)(nil)

// BeforeAppendModel is a hook that is called before the model is appended to the query
func (ifc *Interface) BeforeAppendModel(ctx context.Context, query bun.Query) error {
	switch query.(type) {
	case *bun.InsertQuery:
		ifc.Created = db.GetCurTime()
		ifc.Updated = db.GetCurTime()
	case *bun.UpdateQuery:
		ifc.Updated = db.GetCurTime()
	}
	return nil
}

var _ bun.BeforeCreateTableHook = (*Interface)(nil)

// BeforeCreateTable is a hook that is called before the table is created
func (it *Interface) BeforeCreateTable(ctx context.Context, query *bun.CreateTableQuery) error {
	query.ForeignKey(`("instance_id") REFERENCES "instance" ("id")`).
		ForeignKey(`("subnet_id") REFERENCES "subnet" ("id")`).
		ForeignKey(`("vpc_id") REFERENCES "vpc" ("id")`).
		ForeignKey(`("machine_interface_id") REFERENCES "machine_interface" ("id")`)
	return nil
}

// InterfaceDAO is an interface for interacting with the Interface model
type InterfaceDAO interface {
	//
	Create(ctx context.Context, tx *db.Tx, input InterfaceCreateInput) (*Interface, error)
	//
	CreateMultiple(ctx context.Context, tx *db.Tx, inputs []InterfaceCreateInput) ([]Interface, error)
	//
	GetByID(ctx context.Context, tx *db.Tx, id uuid.UUID, includeRelations []string) (*Interface, error)
	//
	GetAll(ctx context.Context, tx *db.Tx, filter InterfaceFilterInput, page paginator.PageInput, includeRelations []string) ([]Interface, int, error)
	//
	Update(ctx context.Context, tx *db.Tx, input InterfaceUpdateInput) (*Interface, error)
	//
	Clear(ctx context.Context, tx *db.Tx, input InterfaceClearInput) (*Interface, error)
	//
	Delete(ctx context.Context, tx *db.Tx, id uuid.UUID) error
	//
	DeleteAllByInstanceIDs(ctx context.Context, tx *db.Tx, instanceIDs []uuid.UUID) error
}

// InterfaceSQLDAO is an implementation of the InterfaceDAO interface
type InterfaceSQLDAO struct {
	dbSession *db.Session
	InterfaceDAO
}

// Create creates a new Interface from the given parameters
func (ifcd InterfaceSQLDAO) Create(ctx context.Context, tx *db.Tx, input InterfaceCreateInput) (_ *Interface, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, interfaceDAOSpan := cotel.StartSpan(ctx, "InterfaceDAO.Create")
	defer func() { cotel.EndSpan(interfaceDAOSpan, retErr) }()

	results, err := ifcd.CreateMultiple(ctx, tx, []InterfaceCreateInput{input})
	if err != nil {
		return nil, err
	}
	return &results[0], nil
}

// GetByID returns a Interface by ID
// returns db.ErrDoesNotExist error if the record is not found
func (ifcd InterfaceSQLDAO) GetByID(ctx context.Context, tx *db.Tx, id uuid.UUID, includeRelations []string) (_ *Interface, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, interfaceDAOSpan := cotel.StartSpan(ctx, "InterfaceDAO.GetByID")
	defer func() { cotel.EndSpan(interfaceDAOSpan, retErr) }()
	cotel.SetAttribute(interfaceDAOSpan, attribute.String("id", id.String()))

	is := &Interface{}

	query := db.GetIDB(tx, ifcd.dbSession).NewSelect().Model(is).Where("ifc.id = ?", id)

	for _, relation := range includeRelations {
		query = query.Relation(relation)
	}

	err := query.Scan(ctx)
	if err != nil {
		if err == sql.ErrNoRows {
			return nil, db.ErrDoesNotExist
		}
		return nil, err
	}

	return is, nil
}

func (ifcd InterfaceSQLDAO) setQueryWithFilter(filter InterfaceFilterInput, query *bun.SelectQuery, interfaceDAOSpan otrace.Span) (*bun.SelectQuery, error) {
	if filter.InstanceIDs != nil {
		if len(filter.InstanceIDs) == 1 {
			query = query.Where("ifc.instance_id = ?", filter.InstanceIDs[0])
		} else {
			query = query.Where("ifc.instance_id IN (?)", bun.In(filter.InstanceIDs))
		}
	}

	if filter.VisibleToTenantID != nil ||
		filter.InstanceTenantID != nil ||
		filter.VpcTenantID != nil ||
		filter.CrossTenant != nil ||
		filter.VpcID != nil {
		query = query.
			Join("JOIN instance AS fi ON fi.id = ifc.instance_id AND fi.deleted IS NULL").
			Join("LEFT JOIN vpc AS fv ON fv.id = ifc.vpc_id AND fv.deleted IS NULL").
			Join("LEFT JOIN vpc_prefix AS fvp ON fvp.id = ifc.vpc_prefix_id AND fvp.deleted IS NULL")
	}

	if filter.VisibleToTenantID != nil {
		query = query.Where(
			"(fi.tenant_id = ? OR COALESCE(fv.tenant_id, fvp.tenant_id) = ?)",
			*filter.VisibleToTenantID,
			*filter.VisibleToTenantID,
		)
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("visible_to_tenant_id", filter.VisibleToTenantID.String()))
	}

	if filter.InstanceTenantID != nil {
		query = query.Where("fi.tenant_id = ?", *filter.InstanceTenantID)
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("instance_tenant_id", filter.InstanceTenantID.String()))
	}

	if filter.VpcTenantID != nil {
		query = query.Where("COALESCE(fv.tenant_id, fvp.tenant_id) = ?", *filter.VpcTenantID)
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("vpc_tenant_id", filter.VpcTenantID.String()))
	}

	if filter.CrossTenant != nil {
		if *filter.CrossTenant {
			query = query.Where("COALESCE(fv.tenant_id, fvp.tenant_id) <> fi.tenant_id")
		} else {
			query = query.Where("(ifc.subnet_id IS NOT NULL OR COALESCE(fv.tenant_id, fvp.tenant_id) = fi.tenant_id)")
		}
		cotel.SetAttribute(interfaceDAOSpan, attribute.Bool("cross_tenant", *filter.CrossTenant))
	}

	if filter.SubnetID != nil {
		query = query.Where("ifc.subnet_id = ?", *filter.SubnetID)
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("subnet_id", filter.SubnetID.String()))
	}

	if filter.VpcID != nil {
		query = query.Where("COALESCE(ifc.vpc_id, fvp.vpc_id) = ?", *filter.VpcID)
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("vpc_id", filter.VpcID.String()))
	}

	if filter.VpcPrefixID != nil {
		query = query.Where(
			"(ifc.vpc_prefix_id = ? OR ifc.secondary_vpc_prefix_id = ?)",
			*filter.VpcPrefixID,
			*filter.VpcPrefixID,
		)
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("vpc_prefix_id", filter.VpcPrefixID.String()))
	}

	if filter.IsPhysical != nil {
		query = query.Where("ifc.is_physical = ?", *filter.IsPhysical)
	}

	if filter.Device != nil {
		query = query.Where("ifc.device = ?", *filter.Device)
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("device", *filter.Device))
	}

	if filter.DeviceInstance != nil {
		query = query.Where("ifc.device_instance = ?", *filter.DeviceInstance)
	}

	if filter.Statuses != nil {
		if len(filter.Statuses) == 1 {
			query = query.Where("ifc.status = ?", filter.Statuses[0])
		} else {
			query = query.Where("ifc.status IN (?)", bun.In(filter.Statuses))
		}
	}

	if filter.IPAddresses != nil {
		// Use array overlap operator to find interfaces with any matching IP address
		query = query.Where("ifc.ip_addresses && ARRAY[?]::text[]", bun.In(filter.IPAddresses))
	}

	return query, nil
}

// GetAll returns all Interfaces
// errors are returned only when there is a db related error
// if records not found, then error is nil, but length of returned slice is 0
// if orderBy is nil, then records are ordered by column specified in InterfaceOrderByDefault in ascending order
func (ifcd InterfaceSQLDAO) GetAll(ctx context.Context, tx *db.Tx, filter InterfaceFilterInput, page paginator.PageInput, includeRelations []string) (_ []Interface, _ int, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, interfaceDAOSpan := cotel.StartSpan(ctx, "InterfaceDAO.GetAll")
	defer func() { cotel.EndSpan(interfaceDAOSpan, retErr) }()

	iss := []Interface{}

	query := db.GetIDB(tx, ifcd.dbSession).NewSelect().Model(&iss)
	if filter.IncludeDeleted {
		query = query.WhereAllWithDeleted()
	}

	query, err := ifcd.setQueryWithFilter(filter, query, interfaceDAOSpan)
	if err != nil {
		return iss, 0, err
	}

	for _, relation := range includeRelations {
		query = query.Relation(relation)
	}

	// if no order is passed, set default to make sure objects return always in the same order and pagination works properly
	if page.OrderBy == nil {
		page.OrderBy = paginator.NewDefaultOrderBy(InterfaceOrderByDefault)
	}

	dbPaginator, err := paginator.NewPaginator(ctx, query, page.Offset, page.Limit, page.OrderBy, InterfaceOrderByFields)
	if err != nil {
		return nil, 0, err
	}
	if filter.VpcID != nil || filter.VisibleToTenantID != nil {
		dbPaginator.Query = dbPaginator.Query.OrderExpr("ifc.id ASC")
	}

	err = dbPaginator.Query.Limit(dbPaginator.Limit).Offset(dbPaginator.Offset).Scan(ctx)
	if err != nil {
		return nil, 0, err
	}

	return iss, dbPaginator.Total, nil
}

// Update updates specified fields of an existing Interface
// The updated fields are assumed to be set to non-null values
func (ifcd InterfaceSQLDAO) Update(ctx context.Context, tx *db.Tx, input InterfaceUpdateInput) (_ *Interface, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, interfaceDAOSpan := cotel.StartSpan(ctx, "InterfaceDAO.Update")
	defer func() { cotel.EndSpan(interfaceDAOSpan, retErr) }()

	is := &Interface{
		ID: input.InterfaceID,
	}

	updatedFields := []string{}

	if input.InstanceID != nil {
		is.InstanceID = *input.InstanceID
		updatedFields = append(updatedFields, "instance_id")
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("instance_id", input.InstanceID.String()))
	}
	if input.SubnetID != nil {
		is.SubnetID = input.SubnetID
		updatedFields = append(updatedFields, "subnet_id")
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("subnet_id", input.SubnetID.String()))
	}
	if input.VpcID != nil {
		is.VpcID = input.VpcID
		updatedFields = append(updatedFields, "vpc_id")
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("vpc_id", input.VpcID.String()))
	}
	if input.VpcIPFamilyMode != nil {
		is.VpcIPFamilyMode = input.VpcIPFamilyMode
		updatedFields = append(updatedFields, "vpc_ip_family_mode")
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("vpc_ip_family_mode", string(*input.VpcIPFamilyMode)))
	}
	if input.VpcPrefixID != nil {
		is.VpcPrefixID = input.VpcPrefixID
		updatedFields = append(updatedFields, "vpc_prefix_id")
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("vpc_prefix_id", input.VpcPrefixID.String()))
	}
	if input.SecondaryVpcPrefixID != nil {
		is.SecondaryVpcPrefixID = input.SecondaryVpcPrefixID
		updatedFields = append(updatedFields, "secondary_vpc_prefix_id")
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("secondary_vpc_prefix_id", input.SecondaryVpcPrefixID.String()))
	}
	if input.Device != nil {
		is.Device = input.Device
		updatedFields = append(updatedFields, "device")
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("device", *input.Device))
	}

	if input.DeviceInstance != nil {
		is.DeviceInstance = input.DeviceInstance
		updatedFields = append(updatedFields, "device_instance")
	}

	if input.IsPhysical != nil {
		is.IsPhysical = *input.IsPhysical
		updatedFields = append(updatedFields, "is_physical")
	}
	if input.VirtualFunctionID != nil {
		is.VirtualFunctionID = input.VirtualFunctionID
		updatedFields = append(updatedFields, "virtual_function_id")
	}
	if input.RequestedIpAddress != nil {
		is.RequestedIpAddress = input.RequestedIpAddress
		updatedFields = append(updatedFields, "requested_ip_address")
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("requested_ip_address", *input.RequestedIpAddress))
	}
	if input.InlineRoutingProfile != nil {
		is.InlineRoutingProfile = input.InlineRoutingProfile
		updatedFields = append(updatedFields, "inline_routing_profile")
	}
	if input.RoceConfig != nil {
		is.RoceConfig = input.RoceConfig
		updatedFields = append(updatedFields, "roce_config")
	}
	if input.MacAddress != nil {
		is.MacAddress = input.MacAddress
		updatedFields = append(updatedFields, "mac_address")
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("mac_address", *input.MacAddress))
	}
	if input.IpAddresses != nil {
		for _, ipAddress := range input.IpAddresses {
			_, parseErr := netip.ParseAddr(ipAddress)
			if parseErr != nil {
				return nil, fmt.Errorf("invalid Interface IP address %q: %w", ipAddress, parseErr)
			}
		}

		is.IPAddresses = input.IpAddresses
		updatedFields = append(updatedFields, "ip_addresses")
	}
	if input.IPPrefixes != nil {
		for _, prefix := range input.IPPrefixes {
			_, parseErr := netip.ParsePrefix(prefix)
			if parseErr != nil {
				return nil, fmt.Errorf("invalid Interface IP prefix %q: %w", prefix, parseErr)
			}
		}

		is.IPPrefixes = input.IPPrefixes
		updatedFields = append(updatedFields, "ip_prefixes")
	}
	if input.Status != nil {
		is.Status = *input.Status
		updatedFields = append(updatedFields, "status")
		cotel.SetAttribute(interfaceDAOSpan, attribute.String("status", *input.Status))
	}

	if len(updatedFields) > 0 {
		updatedFields = append(updatedFields, "updated")

		_, err := db.GetIDB(tx, ifcd.dbSession).NewUpdate().Model(is).Column(updatedFields...).Where("id = ?", input.InterfaceID).Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	nv, err := ifcd.GetByID(ctx, tx, is.ID, nil)

	if err != nil {
		return nil, err
	}
	return nv, nil
}

// Delete deletes an Interface by ID
// error is returned only if there is a db error
// if the object being deleted doesnt exist, error is not returned
func (ifcd InterfaceSQLDAO) Delete(ctx context.Context, tx *db.Tx, id uuid.UUID) (retErr error) {
	// Create a child span and set the attributes for current request
	ctx, interfaceDAOSpan := cotel.StartSpan(ctx, "InterfaceDAO.DeleteByID")
	defer func() { cotel.EndSpan(interfaceDAOSpan, retErr) }()
	cotel.SetAttribute(interfaceDAOSpan, attribute.String("id", id.String()))

	is := &Interface{
		ID: id,
	}

	_, err := db.GetIDB(tx, ifcd.dbSession).NewDelete().Model(is).Where("id = ?", id).Exec(ctx)
	if err != nil {
		return err
	}

	return nil
}

// DeleteAllByInstanceIDs soft-deletes every Interface whose instance id is in
// the provided list.
// error is returned only if there is a db error
func (ifcd InterfaceSQLDAO) DeleteAllByInstanceIDs(ctx context.Context, tx *db.Tx, instanceIDs []uuid.UUID) (retErr error) {
	ctx, interfaceDAOSpan := cotel.StartSpan(ctx, "InterfaceDAO.DeleteAllByInstanceIDs")
	defer func() { cotel.EndSpan(interfaceDAOSpan, retErr) }()

	if len(instanceIDs) == 0 { // no-op
		return nil
	}

	for start := 0; start < len(instanceIDs); start += db.MaxBatchItems {
		end := start + db.MaxBatchItems
		if end > len(instanceIDs) {
			end = len(instanceIDs)
		}

		_, err := db.GetIDB(tx, ifcd.dbSession).
			NewDelete().
			Model((*Interface)(nil)).
			Where("ifc.instance_id IN (?)", bun.In(instanceIDs[start:end])).
			Exec(ctx)
		if err != nil {
			return err
		}
	}

	return nil
}

// CreateMultiple creates multiple Interfaces from the given parameters
func (ifcd InterfaceSQLDAO) CreateMultiple(ctx context.Context, tx *db.Tx, inputs []InterfaceCreateInput) (_ []Interface, retErr error) {
	if len(inputs) > db.MaxBatchItems {
		return nil, fmt.Errorf("batch size %d exceeds maximum allowed %d", len(inputs), db.MaxBatchItems)
	}

	// Create a child span and set the attributes for current request
	ctx, interfaceDAOSpan := cotel.StartSpan(ctx, "InterfaceDAO.CreateMultiple")
	defer func() { cotel.EndSpan(interfaceDAOSpan, retErr) }()

	if len(inputs) == 0 {
		return []Interface{}, nil
	}

	interfaces := make([]Interface, 0, len(inputs))
	ids := make([]uuid.UUID, 0, len(inputs))

	for _, input := range inputs {
		is := Interface{
			ID:                   uuid.New(),
			InstanceID:           input.InstanceID,
			SubnetID:             input.SubnetID,
			VpcID:                input.VpcID,
			VpcIPFamilyMode:      input.VpcIPFamilyMode,
			VpcPrefixID:          input.VpcPrefixID,
			Device:               input.Device,
			DeviceInstance:       input.DeviceInstance,
			VirtualFunctionID:    input.VirtualFunctionID,
			RequestedIpAddress:   input.RequestedIpAddress,
			InlineRoutingProfile: input.InlineRoutingProfile,
			RoceConfig:           input.RoceConfig,
			IsPhysical:           input.IsPhysical,
			Status:               input.Status,
			CreatedBy:            input.CreatedBy,
		}
		interfaces = append(interfaces, is)
		ids = append(ids, is.ID)
	}

	_, err := db.GetIDB(tx, ifcd.dbSession).NewInsert().Model(&interfaces).Exec(ctx)
	if err != nil {
		return nil, err
	}

	// Fetch the created interfaces
	var result []Interface
	err = db.GetIDB(tx, ifcd.dbSession).NewSelect().Model(&result).Where("ifc.id IN (?)", bun.In(ids)).Scan(ctx)
	if err != nil {
		return nil, err
	}

	// Sort result to match input order (O(n) direct index placement)
	// This check should never fail since we just inserted these records with the exact ids
	if len(result) != len(ids) {
		return nil, fmt.Errorf("unexpected result count: got %d, expected %d", len(result), len(ids))
	}
	idToIndex := make(map[uuid.UUID]int, len(ids))
	for i, id := range ids {
		idToIndex[id] = i
	}
	sorted := make([]Interface, len(result))
	for _, item := range result {
		sorted[idToIndex[item.ID]] = item
	}

	return sorted, nil
}

// NewInterfaceDAO returns a new InterfaceDAO
func NewInterfaceDAO(dbSession *db.Session) InterfaceDAO {
	return &InterfaceSQLDAO{
		dbSession: dbSession,
	}
}

// Clear sets parameters of an existing Interface to null values in db.
// Since there are 2 operations (UPDATE, SELECT), this must be within
// a transaction.
func (ifcd InterfaceSQLDAO) Clear(ctx context.Context, tx *db.Tx, input InterfaceClearInput) (_ *Interface, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, interfaceDAOSpan := cotel.StartSpan(ctx, "InterfaceDAO.Clear")
	defer func() { cotel.EndSpan(interfaceDAOSpan, retErr) }()
	cotel.SetAttribute(interfaceDAOSpan, attribute.String("id", input.InterfaceID.String()))

	i := &Interface{
		ID: input.InterfaceID,
	}

	updatedFields := []string{}

	if input.VpcPrefixID {
		i.VpcPrefixID = nil
		updatedFields = append(updatedFields, "vpc_prefix_id")
	}
	if input.SecondaryVpcPrefixID {
		i.SecondaryVpcPrefixID = nil
		updatedFields = append(updatedFields, "secondary_vpc_prefix_id")
	}
	if input.RequestedIpAddress {
		i.RequestedIpAddress = nil
		updatedFields = append(updatedFields, "requested_ip_address")
	}
	if input.InlineRoutingProfile {
		i.InlineRoutingProfile = nil
		updatedFields = append(updatedFields, "inline_routing_profile")
	}
	if input.RoceConfig {
		i.RoceConfig = nil
		updatedFields = append(updatedFields, "roce_config")
	}
	if input.MacAddress {
		i.MacAddress = nil
		updatedFields = append(updatedFields, "mac_address")
	}
	if input.Device {
		i.Device = nil
		updatedFields = append(updatedFields, "device")
	}
	if input.DeviceInstance {
		i.DeviceInstance = nil
		updatedFields = append(updatedFields, "device_instance")
	}
	if input.VirtualFunctionID {
		i.VirtualFunctionID = nil
		updatedFields = append(updatedFields, "virtual_function_id")
	}
	if input.Deleted {
		i.Deleted = nil
		updatedFields = append(updatedFields, "deleted")
	}

	if len(updatedFields) > 0 {
		updatedFields = append(updatedFields, "updated")

		query := db.GetIDB(tx, ifcd.dbSession).NewUpdate().Model(i).Column(updatedFields...).Where("id = ?", input.InterfaceID)
		if input.Deleted {
			query = query.WhereAllWithDeleted()
		}
		_, err := query.Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	nv, err := ifcd.GetByID(ctx, tx, i.ID, nil)
	if err != nil {
		return nil, err
	}
	return nv, nil
}
