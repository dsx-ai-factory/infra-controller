// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"net/netip"
	"net/url"
	"strconv"
	"time"

	"github.com/google/uuid"
	"go.opentelemetry.io/otel/attribute"
	otrace "go.opentelemetry.io/otel/trace"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	"github.com/uptrace/bun"
)

const (
	// IPBlockStatusPending status is pending
	IPBlockStatusPending = "Pending"
	// IPBlockStatusProvisioning status is provisioning
	IPBlockStatusProvisioning = "Provisioning"
	// IPBlockStatusReady status is ready
	IPBlockStatusReady = "Ready"
	// IPBlockStatusError status is error
	IPBlockStatusError = "Error"
	// IPBlockStatusDeleting indicates that the IPBlock is being deleted
	IPBlockStatusDeleting = "Deleting"

	// IPBlockRoutingTypePublic routing type is Public
	IPBlockRoutingTypePublic = "Public"
	// IPBlockRoutingTypeDatacenterOnly routing type is DatacenterOnly
	IPBlockRoutingTypeDatacenterOnly = "DatacenterOnly"

	// IPBlockProtocolVersionV4 protocol version is ipv4
	IPBlockProtocolVersionV4 = "IPv4"
	// IPBlockProtocolVersionV6 protocol version is ipv6
	IPBlockProtocolVersionV6 = "IPv6"
	// IPBlockRelationName is the relation name for the IPBlock model
	IPBlockRelationName = "IPBlock"
	// IPv4BlockRelationName is the relation name for the IPBlock model
	IPv4BlockRelationName = "IPv4Block"
	// IPv6BlockRelationName is the relation name for the IPBlock model
	IPv6BlockRelationName = "IPv6Block"

	// IPBlockOrderByDefault default field to be used for ordering when none specified
	IPBlockOrderByDefault = "created"
)

var (
	// ErrChildPrefixLengthTooShort identifies a requested prefix larger than its source IP Block.
	ErrChildPrefixLengthTooShort = errors.New("child prefix length must be at least the source prefix length")

	// IPBlockOrderByFields is a list of valid order by fields for the IPBlock model
	IPBlockOrderByFields = []string{"name", "prefix", "status", "created", "updated"}
	// IPBlockRelatedEntities is a list of valid relation by fields for the IPBlock model
	IPBlockRelatedEntities = map[string]bool{
		SiteRelationName:                   true,
		InfrastructureProviderRelationName: true,
		TenantRelationName:                 true,
	}
	// IPBlockStatusMap is a list of valid status for the IPBlock model
	IPBlockStatusMap = map[string]bool{
		IPBlockStatusPending:      true,
		IPBlockStatusProvisioning: true,
		IPBlockStatusReady:        true,
		IPBlockStatusError:        true,
		IPBlockStatusDeleting:     true,
	}
)

// TenantIPBlockLockID coordinates prefix creation, inventory recovery, and
// grant removal for one tenant IP Block. Callers choose how to acquire the lock.
func TenantIPBlockLockID(tenantID, ipBlockID uuid.UUID) uint64 {
	return db.GetAdvisoryLockIDFromString(fmt.Sprintf("%s-%s", tenantID, ipBlockID))
}

// SitePrefixIPBlockLockID coordinates a tenant mutation with inventory for one
// globally unique Core prefix. Inventory takes this guard before any Site-wide or row locks.
func SitePrefixIPBlockLockID(prefixID uuid.UUID) uint64 {
	return db.GetAdvisoryLockIDFromString("site-prefix-ip-block:" + prefixID.String())
}

// VpcPrefixLockID identifies the parent lock shared by VPC Prefix admission and cleanup.
func (ipb *IPBlock) VpcPrefixLockID() (uint64, error) {
	if ipb.TenantID == nil {
		return 0, fmt.Errorf("VPC Prefix parent %s has no tenant", ipb.ID)
	}
	if ipb.Managed {
		return TenantIPBlockLockID(*ipb.TenantID, ipb.ID), nil
	}
	if ipb.SitePrefixID == nil {
		return 0, fmt.Errorf("tenant IP Block %s has no SitePrefix", ipb.ID)
	}
	return SitePrefixIPBlockLockID(*ipb.SitePrefixID), nil
}

// SiteFabricIPBlockLockID returns the advisory lock shared by root IP Block
// creation and SitePrefix inventory reconciliation for one Site.
// The key keeps its DatacenterOnly suffix, so an upgrade doesn't change the ID
// that processes from the previous release still take.
func SiteFabricIPBlockLockID(infrastructureProviderID, siteID uuid.UUID) uint64 {
	return db.GetAdvisoryLockIDFromString(fmt.Sprintf(
		"site-fabric-ip-blocks:%s:%s:%s",
		infrastructureProviderID,
		siteID,
		IPBlockRoutingTypeDatacenterOnly,
	))
}

// GetSiteFabricIPBlockRoutingType returns DatacenterOnly for a prefix entirely
// inside RFC 1918 or RFC 4193 space, and Public otherwise. Testing only the
// starting address would misclassify ranges such as 192.168.0.0/15.
func GetSiteFabricIPBlockRoutingType(prefix netip.Prefix) string {
	for _, privatePrefix := range []netip.Prefix{
		netip.MustParsePrefix("10.0.0.0/8"),
		netip.MustParsePrefix("172.16.0.0/12"),
		netip.MustParsePrefix("192.168.0.0/16"),
		netip.MustParsePrefix("fc00::/7"),
	} {
		if privatePrefix.Bits() <= prefix.Bits() && privatePrefix.Contains(prefix.Addr()) {
			return IPBlockRoutingTypeDatacenterOnly
		}
	}
	return IPBlockRoutingTypePublic
}

// IPBlock is REST's local record for an IPv4 or IPv6 address pool associated
// with a Site. SitePrefixID optionally links the record to its corresponding
// Core SitePrefix.
type IPBlock struct {
	bun.BaseModel `bun:"table:ip_block,alias:ipb"`

	ID                       uuid.UUID               `bun:"type:uuid,pk"`
	Name                     string                  `bun:"name,notnull"`
	Description              *string                 `bun:"description"`
	SiteID                   uuid.UUID               `bun:"site_id,type:uuid,notnull"`
	Site                     *Site                   `bun:"rel:belongs-to,join:site_id=id"`
	InfrastructureProviderID uuid.UUID               `bun:"infrastructure_provider_id,type:uuid,notnull"`
	InfrastructureProvider   *InfrastructureProvider `bun:"rel:belongs-to,join:infrastructure_provider_id=id"`
	TenantID                 *uuid.UUID              `bun:"tenant_id,type:uuid"`
	Tenant                   *Tenant                 `bun:"rel:belongs-to,join:tenant_id=id"`
	SitePrefixID             *uuid.UUID              `bun:"site_prefix_id,type:uuid"`
	// Managed is true for Site fabric/root/overlay blocks and blocks allocated to Tenants by the Provider, false for blocks created by Tenants.
	// Bun's default tag replaces zero values with the SQL default, so default:true
	// would override explicit false inserts. Create supplies the default instead.
	Managed         bool       `bun:"managed,notnull"`
	Labels          Labels     `bun:"labels,type:jsonb,notnull,default:'{}'"`
	RoutingType     string     `bun:"routing_type,notnull"`
	Prefix          string     `bun:"prefix,notnull"`
	PrefixLength    int        `bun:"prefix_length,notnull"`
	ProtocolVersion string     `bun:"protocol_version,notnull"`
	FullGrant       bool       `bun:"full_grant,notnull"`
	Status          string     `bun:"status,notnull"`
	Created         time.Time  `bun:"created,nullzero,notnull,default:current_timestamp"`
	Updated         time.Time  `bun:"updated,nullzero,notnull,default:current_timestamp"`
	Deleted         *time.Time `bun:"deleted,soft_delete"`
	CreatedBy       *uuid.UUID `bun:"created_by,type:uuid"`
}

// Key identifies an IP Block by Site, provider, tenant, management, CIDR, family,
// and routing type. REST/Core IDs, metadata, and lifecycle are checked separately.
func (ipb *IPBlock) Key() string {
	values := url.Values{
		"site_id":                    {ipb.SiteID.String()},
		"infrastructure_provider_id": {ipb.InfrastructureProviderID.String()},
		"managed":                    {strconv.FormatBool(ipb.Managed)},
		"prefix":                     {ipb.Prefix},
		"prefix_length":              {strconv.Itoa(ipb.PrefixLength)},
		"protocol_version":           {ipb.ProtocolVersion},
		"routing_type":               {ipb.RoutingType},
	}
	if ipb.TenantID != nil {
		values.Set("tenant_id", ipb.TenantID.String())
	}
	return values.Encode()
}

// ContainsPrefix reports whether prefix belongs to this IPBlock.
func (ipb *IPBlock) ContainsPrefix(prefix netip.Prefix) bool {
	if ipb == nil {
		return false
	}

	ipBlockPrefix, err := netip.ParsePrefix(fmt.Sprintf("%s/%d", ipb.Prefix, ipb.PrefixLength))
	return err == nil &&
		ipBlockPrefix.Addr().BitLen() == prefix.Addr().BitLen() &&
		ipBlockPrefix.Bits() <= prefix.Bits() &&
		ipBlockPrefix.Contains(prefix.Addr())
}

// ValidateChildPrefixLength accepts lengths from this IP Block's prefix length
// through its address family maximum, including an equal-length full grant.
func (ipb *IPBlock) ValidateChildPrefixLength(length int) error {
	prefix, err := netip.ParsePrefix(fmt.Sprintf("%s/%d", ipb.Prefix, ipb.PrefixLength))
	if err != nil {
		return err
	}
	if length < prefix.Bits() {
		return fmt.Errorf("%w: got %d, minimum %d", ErrChildPrefixLengthTooShort, length, prefix.Bits())
	}
	if length > prefix.Addr().BitLen() {
		return fmt.Errorf("prefix length must be between %d and %d", prefix.Bits(), prefix.Addr().BitLen())
	}
	return nil
}

// ToDeletionRequestProto builds a tenant retirement request for a Core-linked block.
// The caller validates SitePrefixID and tenant ownership before conversion.
func (ipb *IPBlock) ToDeletionRequestProto(tenantOrg string) *corev1.SitePrefixDeletionRequest {
	return &corev1.SitePrefixDeletionRequest{Id: &corev1.SitePrefixId{Value: ipb.SitePrefixID.String()}, TenantOrganizationId: tenantOrg}
}

// ToSitePrefixesByIdsRequest selects the authoritative Core snapshot of a linked block.
func (ipb *IPBlock) ToSitePrefixesByIdsRequest() *corev1.SitePrefixesByIdsRequest {
	return &corev1.SitePrefixesByIdsRequest{SitePrefixIds: []*corev1.SitePrefixId{{Value: ipb.SitePrefixID.String()}}}
}

// IPBlockCreateInput input parameters for Create method
type IPBlockCreateInput struct {
	IPBlockID                *uuid.UUID
	Name                     string
	Description              *string
	SiteID                   uuid.UUID
	InfrastructureProviderID uuid.UUID
	TenantID                 *uuid.UUID
	// SitePrefixID identifies the related Core SitePrefix for this block, if available.
	// Provider-allocated tenant blocks may have no Core SitePrefix; the link does not indicate management.
	SitePrefixID *uuid.UUID
	// Managed defaults to true. Tenant-created IP Blocks explicitly set false.
	Managed         *bool
	Labels          map[string]string
	RoutingType     string
	Prefix          string
	PrefixLength    int
	ProtocolVersion string
	FullGrant       bool
	Status          string
	CreatedBy       *uuid.UUID
}

// IPBlockUpdateInput input parameters for Update method
type IPBlockUpdateInput struct {
	IPBlockID                uuid.UUID
	Name                     *string
	Description              *string
	SiteID                   *uuid.UUID
	InfrastructureProviderID *uuid.UUID
	TenantID                 *uuid.UUID
	// Labels replaces the stored labels when non-nil; an empty map clears them.
	Labels          map[string]string
	RoutingType     *string
	Prefix          *string
	PrefixLength    *int
	ProtocolVersion *string
	FullGrant       *bool
	Status          *string
}

// IPBlockClearInput input parameters for Clear method
type IPBlockClearInput struct {
	IPBlockID    uuid.UUID
	SitePrefixID bool
	Description  bool
	TenantID     bool
	// Deleted clears the soft-delete timestamp (undelete).
	Deleted bool
}

// IPBlockFilterInput input parameters for Filter method
type IPBlockFilterInput struct {
	IPBlockIDs                []uuid.UUID
	SitePrefixIDs             []uuid.UUID
	Names                     []string
	SiteIDs                   []uuid.UUID
	InfrastructureProviderIDs []uuid.UUID
	TenantIDs                 []uuid.UUID
	RoutingTypes              []string
	Prefixes                  []string
	PrefixLengths             []int
	ProtocolVersions          []string
	FullGrant                 *bool
	Statuses                  []string
	ExcludeDerived            bool
	Managed                   *bool
	// CoreLinkedOnly limits the result to IP Blocks linked to a Core SitePrefix.
	CoreLinkedOnly bool
	SearchQuery    *string
	// IncludeDeleted returns soft-deleted rows in addition to active ones.
	IncludeDeleted bool
}

// ProviderVisible applies the provider's IPBlock visibility rules to the filter.
func (filter *IPBlockFilterInput) ProviderVisible(infrastructureProviderID uuid.UUID) {
	filter.InfrastructureProviderIDs = []uuid.UUID{infrastructureProviderID}
	filter.Managed = new(true)
}

// SiteFabric applies the provider's Site fabric root rules to the filter.
func (filter *IPBlockFilterInput) SiteFabric(infrastructureProviderID uuid.UUID) {
	filter.InfrastructureProviderIDs = []uuid.UUID{infrastructureProviderID}
	filter.ExcludeDerived = true
}

// TenantAllocated applies the tenant's Allocation IPBlock rules to the filter.
func (filter *IPBlockFilterInput) TenantAllocated(tenantID uuid.UUID) {
	filter.TenantIDs = []uuid.UUID{tenantID}
	filter.Managed = new(true)
}

var _ bun.BeforeAppendModelHook = (*IPBlock)(nil)

// BeforeAppendModel is a hook that is called before the model is appended to the query
func (ipb *IPBlock) BeforeAppendModel(ctx context.Context, query bun.Query) error {
	switch query.(type) {
	case *bun.InsertQuery:
		ipb.Created = db.GetCurTime()
		ipb.Updated = db.GetCurTime()
	case *bun.UpdateQuery:
		ipb.Updated = db.GetCurTime()
	}
	return nil
}

var _ bun.BeforeCreateTableHook = (*IPBlock)(nil)

// BeforeCreateTable is a hook that is called before the table is created
func (it *IPBlock) BeforeCreateTable(ctx context.Context, query *bun.CreateTableQuery) error {
	query.ForeignKey(`("site_id") REFERENCES "site" ("id")`).
		ForeignKey(`("infrastructure_provider_id") REFERENCES "infrastructure_provider" ("id")`).
		ForeignKey(`("tenant_id") REFERENCES "tenant" ("id")`)
	return nil
}

// IPBlockDAO is an interface for interacting with the IPBlock model
type IPBlockDAO interface {
	//
	Create(ctx context.Context, tx *db.Tx, input IPBlockCreateInput) (*IPBlock, error)
	//
	GetByID(ctx context.Context, tx *db.Tx, id uuid.UUID, includeRelations []string) (*IPBlock, error)
	// GetByIDForUpdate returns and locks one active IP Block for the transaction.
	GetByIDForUpdate(ctx context.Context, tx *db.Tx, id uuid.UUID) (*IPBlock, error)
	//
	GetOne(ctx context.Context, tx *db.Tx, id uuid.UUID, filter IPBlockFilterInput, includeRelations []string) (*IPBlock, error)
	//
	GetCountByStatus(ctx context.Context, tx *db.Tx, filter IPBlockFilterInput) (map[string]int, error)
	//
	GetAll(ctx context.Context, tx *db.Tx, filter IPBlockFilterInput, page paginator.PageInput, includeRelations []string) ([]IPBlock, int, error)
	//
	Update(ctx context.Context, tx *db.Tx, input IPBlockUpdateInput) (*IPBlock, error)
	// LinkSitePrefix attaches a Core SitePrefix ID, treats the same link as a
	// no-op, and does not allow reassignment.
	LinkSitePrefix(ctx context.Context, tx *db.Tx, id uuid.UUID, sitePrefixID uuid.UUID) (*IPBlock, error)
	//
	Clear(ctx context.Context, tx *db.Tx, input IPBlockClearInput) (*IPBlock, error)
	//
	Delete(ctx context.Context, tx *db.Tx, id uuid.UUID) error
}

// IPBlockSQLDAO is an implementation of the IPBlockDAO interface
type IPBlockSQLDAO struct {
	dbSession *db.Session
	IPBlockDAO
}

// Create creates a new IPBlock from the given parameters
// The returned IPBlock will not have any related structs (Site/InfrastructureProvider/Tenant) filled in
// since there are 2 operations (INSERT, SELECT), in this, it is required that
// this library call happens within a transaction
func (ipbsd IPBlockSQLDAO) Create(ctx context.Context, tx *db.Tx, input IPBlockCreateInput) (_ *IPBlock, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, ipblockDAOSpan := cotel.StartSpan(ctx, "IPBlockDAO.Create")
	defer func() { cotel.EndSpan(ipblockDAOSpan, retErr) }()
	cotel.SetAttribute(ipblockDAOSpan, attribute.String("name", input.Name))

	id := uuid.New()

	if input.IPBlockID != nil {
		id = *input.IPBlockID
	}
	managed := true
	if input.Managed != nil {
		managed = *input.Managed
	}
	labels := Labels(input.Labels)
	if labels == nil {
		labels = Labels{}
	}

	ipb := &IPBlock{
		ID:                       id,
		Name:                     input.Name,
		Description:              input.Description,
		SiteID:                   input.SiteID,
		InfrastructureProviderID: input.InfrastructureProviderID,
		TenantID:                 input.TenantID,
		SitePrefixID:             input.SitePrefixID,
		Managed:                  managed,
		Labels:                   labels,
		RoutingType:              input.RoutingType,
		Prefix:                   input.Prefix,
		PrefixLength:             input.PrefixLength,
		ProtocolVersion:          input.ProtocolVersion,
		FullGrant:                input.FullGrant,
		Status:                   input.Status,
		CreatedBy:                input.CreatedBy,
	}

	_, err := db.GetIDB(tx, ipbsd.dbSession).NewInsert().Model(ipb).Exec(ctx)
	if err != nil {
		return nil, err
	}

	nv, err := ipbsd.GetByID(ctx, tx, ipb.ID, nil)
	if err != nil {
		return nil, err
	}

	return nv, nil
}

// GetByID returns a IPBlock by ID
// includeRelation can be a subset of "Site", "InfrastructureProvider", "Tenant"
// returns db.ErrDoesNotExist error if the record is not found
func (ipbsd IPBlockSQLDAO) GetByID(ctx context.Context, tx *db.Tx, id uuid.UUID, includeRelations []string) (_ *IPBlock, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, ipblockDAOSpan := cotel.StartSpan(ctx, "IPBlockDAO.GetByID")
	defer func() { cotel.EndSpan(ipblockDAOSpan, retErr) }()
	cotel.SetAttribute(ipblockDAOSpan, attribute.String("id", id.String()))

	ipb := &IPBlock{}

	query := db.GetIDB(tx, ipbsd.dbSession).NewSelect().Model(ipb).Where("ipb.id = ?", id)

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

	return ipb, nil
}

// GetByIDForUpdate returns an active IP Block and keeps its row locked until
// the required transaction commits or rolls back.
func (ipbsd IPBlockSQLDAO) GetByIDForUpdate(ctx context.Context, tx *db.Tx, id uuid.UUID) (_ *IPBlock, retErr error) {
	if tx == nil {
		return nil, db.ErrInvalidParams
	}

	ctx, ipblockDAOSpan := cotel.StartSpan(ctx, "IPBlockDAO.GetByIDForUpdate")
	defer func() { cotel.EndSpan(ipblockDAOSpan, retErr) }()
	cotel.SetAttribute(ipblockDAOSpan, attribute.String("id", id.String()))

	ipBlock := &IPBlock{}
	err := db.GetIDB(tx, ipbsd.dbSession).
		NewSelect().
		Model(ipBlock).
		Where("ipb.id = ?", id).
		For("UPDATE").
		Scan(ctx)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, db.ErrDoesNotExist
	}
	if err != nil {
		return nil, err
	}
	return ipBlock, nil
}

// GetOne returns the IPBlock with the given ID when it also matches the filter.
func (ipbsd IPBlockSQLDAO) GetOne(ctx context.Context, tx *db.Tx, id uuid.UUID, filter IPBlockFilterInput, includeRelations []string) (_ *IPBlock, retErr error) {
	ctx, ipblockDAOSpan := cotel.StartSpan(ctx, "IPBlockDAO.GetOne")
	defer func() { cotel.EndSpan(ipblockDAOSpan, retErr) }()

	filter.IPBlockIDs = []uuid.UUID{id}
	ipb := &IPBlock{}
	query := db.GetIDB(tx, ipbsd.dbSession).NewSelect().Model(ipb)
	if filter.IncludeDeleted {
		query = query.WhereAllWithDeleted()
	}
	query, err := ipbsd.setQueryWithFilter(query, filter, ipblockDAOSpan)
	if err != nil {
		return nil, err
	}

	for _, relation := range includeRelations {
		query = query.Relation(relation)
	}

	err = query.Scan(ctx)
	if err != nil {
		if err == sql.ErrNoRows {
			return nil, db.ErrDoesNotExist
		}
		return nil, err
	}

	return ipb, nil
}

// GetCountByStatus returns count of IPBlocks for given status
// Errors are returned only when there is a db related error
// if records not found, then error is nil, but length of returned map is 0
func (ipbsd IPBlockSQLDAO) GetCountByStatus(ctx context.Context, tx *db.Tx, filter IPBlockFilterInput) (_ map[string]int, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, ipblockDAOSpan := cotel.StartSpan(ctx, "IPBlockDAO.GetCountByStatus")
	defer func() { cotel.EndSpan(ipblockDAOSpan, retErr) }()

	ipb := &IPBlock{}
	var statusQueryResults []map[string]interface{}

	query := db.GetIDB(tx, ipbsd.dbSession).NewSelect().Model(ipb)
	query, err := ipbsd.setQueryWithFilter(query, filter, ipblockDAOSpan)
	if err != nil {
		return nil, err
	}
	// Count callers scope by one provider, site, or tenant. Record that owner ID
	// as a string because the tracer ignores slice values.
	if len(filter.InfrastructureProviderIDs) == 1 {
		cotel.SetAttribute(ipblockDAOSpan, attribute.String("infrastructure_provider_id", filter.InfrastructureProviderIDs[0].String()))
	}
	if len(filter.SiteIDs) == 1 {
		cotel.SetAttribute(ipblockDAOSpan, attribute.String("site_id", filter.SiteIDs[0].String()))
	}
	if len(filter.TenantIDs) == 1 {
		cotel.SetAttribute(ipblockDAOSpan, attribute.String("tenant_id", filter.TenantIDs[0].String()))
	}

	err = query.Column("ipb.status").ColumnExpr("COUNT(*) AS total_count").GroupExpr("ipb.status").Scan(ctx, &statusQueryResults)
	if err != nil {
		return nil, err
	}

	// creare results map by holding key as status value with total count
	results := map[string]int{
		"total":                   0,
		IPBlockStatusDeleting:     0,
		IPBlockStatusError:        0,
		IPBlockStatusReady:        0,
		IPBlockStatusProvisioning: 0,
		IPBlockStatusPending:      0,
	}
	if len(statusQueryResults) > 0 {
		for _, statusMap := range statusQueryResults {
			results[statusMap["status"].(string)] = int(statusMap["total_count"].(int64))
			results["total"] = results["total"] + int(statusMap["total_count"].(int64))
		}
	}
	return results, nil
}

func (ipbsd IPBlockSQLDAO) setQueryWithFilter(query *bun.SelectQuery, filter IPBlockFilterInput, span otrace.Span) (*bun.SelectQuery, error) {
	if filter.TenantIDs != nil && filter.ExcludeDerived {
		return nil, db.ErrInvalidParams
	}

	if filter.SiteIDs != nil {
		query = query.Where("ipb.site_id IN (?)", bun.In(filter.SiteIDs))
	}
	if filter.InfrastructureProviderIDs != nil {
		query = query.Where("ipb.infrastructure_provider_id IN (?)", bun.In(filter.InfrastructureProviderIDs))
	}
	if filter.TenantIDs != nil {
		query = query.Where("ipb.tenant_id IN (?)", bun.In(filter.TenantIDs))
	}
	if filter.RoutingTypes != nil {
		query = query.Where("ipb.routing_type IN (?)", bun.In(filter.RoutingTypes))
	}
	if filter.Names != nil {
		query = query.Where("ipb.name IN (?)", bun.In(filter.Names))
	}
	if filter.FullGrant != nil {
		query = query.Where("ipb.full_grant = ?", *filter.FullGrant)
	}
	if filter.ExcludeDerived {
		query = query.Where("ipb.tenant_id IS NULL")
	}
	if filter.Managed != nil {
		query = query.Where("ipb.managed = ?", *filter.Managed)
	}
	if filter.CoreLinkedOnly {
		query = query.Where("ipb.site_prefix_id IS NOT NULL")
	}
	if filter.Prefixes != nil {
		query = query.Where("ipb.prefix IN (?)", bun.In(filter.Prefixes))
	}
	if filter.PrefixLengths != nil {
		query = query.Where("ipb.prefix_length IN (?)", bun.In(filter.PrefixLengths))
	}
	if filter.Statuses != nil {
		query = query.Where("ipb.status IN (?)", bun.In(filter.Statuses))
	}
	if filter.IPBlockIDs != nil {
		query = query.Where("ipb.id IN (?)", bun.In(filter.IPBlockIDs))
	}
	if filter.SitePrefixIDs != nil {
		query = query.Where("ipb.site_prefix_id IN (?)", bun.In(filter.SitePrefixIDs))
	}

	searchQuery, searchTokens, ok := db.NormalizeSearchQuery(filter.SearchQuery)
	if ok {
		query = query.WhereGroup(" AND ", func(q *bun.SelectQuery) *bun.SelectQuery {
			return q.
				Where("to_tsvector('english', (coalesce(ipb.name, ' ') || ' ' || coalesce(ipb.description, ' ') || ' ' || coalesce(ipb.status, ' ') || ' ' || coalesce(ipb.labels::text, ' '))) @@ to_tsquery('english', ?)", *searchTokens).
				WhereOr("ipb.name ILIKE ?", "%"+searchQuery+"%").
				WhereOr("ipb.description ILIKE ?", "%"+searchQuery+"%").
				WhereOr("ipb.status ILIKE ?", "%"+searchQuery+"%").
				WhereOr("ipb.labels::text ILIKE ?", "%"+searchQuery+"%")
		})
		cotel.SetAttribute(span, attribute.String("search_query", searchQuery))
	}

	return query, nil
}

// GetAll returns all IPBlocks filtering by Site, InfrastructureProvider
// Tenant,  RoutingType or Name
// errors are returned only when there is a db related error
// if records not found, then error is nil, but length of returned slice is 0
// if orderBy is nil, then records are ordered by column specified in IPBlockOrderByDefault in ascending order
func (ipbsd IPBlockSQLDAO) GetAll(ctx context.Context, tx *db.Tx, filter IPBlockFilterInput, page paginator.PageInput, includeRelations []string) (_ []IPBlock, _ int, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, ipblockDAOSpan := cotel.StartSpan(ctx, "IPBlockDAO.GetAll")
	defer func() { cotel.EndSpan(ipblockDAOSpan, retErr) }()

	ipbs := []IPBlock{}

	query := db.GetIDB(tx, ipbsd.dbSession).NewSelect().Model(&ipbs)
	if filter.IncludeDeleted {
		query = query.WhereAllWithDeleted()
	}
	query, err := ipbsd.setQueryWithFilter(query, filter, ipblockDAOSpan)
	if err != nil {
		return nil, 0, err
	}

	for _, relation := range includeRelations {
		query = query.Relation(relation)
	}

	// if no order is passed, set default to make sure objects return always in the same order and pagination works properly
	if page.OrderBy == nil {
		page.OrderBy = paginator.NewDefaultOrderBy(IPBlockOrderByDefault)
	}

	paginator, err := paginator.NewPaginator(ctx, query, page.Offset, page.Limit, page.OrderBy, IPBlockOrderByFields)
	if err != nil {
		return nil, 0, err
	}

	err = paginator.Query.OrderExpr("ipb.id ASC").Limit(paginator.Limit).Offset(paginator.Offset).Scan(ctx)
	if err != nil {
		return nil, 0, err
	}

	return ipbs, paginator.Total, nil
}

// Update updates specified fields of an existing IPBlock
// The updated fields are assumed to be set to non-null values
// For setting to null values, use: ClearFromParams
// since there are 2 operations (UPDATE, SELECT), in this, it is required that
// this library call happens within a transaction
func (ipbsd IPBlockSQLDAO) Update(ctx context.Context, tx *db.Tx, input IPBlockUpdateInput) (_ *IPBlock, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, ipblockDAOSpan := cotel.StartSpan(ctx, "IPBlockDAO.Update")
	defer func() { cotel.EndSpan(ipblockDAOSpan, retErr) }()

	ipb := &IPBlock{
		ID: input.IPBlockID,
	}

	updatedFields := []string{}

	if input.Name != nil {
		ipb.Name = *input.Name
		updatedFields = append(updatedFields, "name")
		cotel.SetAttribute(ipblockDAOSpan, attribute.String("name", *input.Name))
	}
	if input.Description != nil {
		ipb.Description = input.Description
		updatedFields = append(updatedFields, "description")
		cotel.SetAttribute(ipblockDAOSpan, attribute.String("description", *input.Description))
	}
	if input.SiteID != nil {
		ipb.SiteID = *input.SiteID
		updatedFields = append(updatedFields, "site_id")
	}
	if input.InfrastructureProviderID != nil {
		ipb.InfrastructureProviderID = *input.InfrastructureProviderID
		updatedFields = append(updatedFields, "infrastructure_provider_id")
	}
	if input.TenantID != nil {
		ipb.TenantID = input.TenantID
		updatedFields = append(updatedFields, "tenant_id")
	}
	if input.Labels != nil {
		ipb.Labels = input.Labels
		updatedFields = append(updatedFields, "labels")
	}
	if input.RoutingType != nil {
		ipb.RoutingType = *input.RoutingType
		updatedFields = append(updatedFields, "routing_type")
		cotel.SetAttribute(ipblockDAOSpan, attribute.String("routing_type", *input.RoutingType))
	}
	if input.Prefix != nil {
		ipb.Prefix = *input.Prefix
		updatedFields = append(updatedFields, "prefix")
		cotel.SetAttribute(ipblockDAOSpan, attribute.String("prefix", *input.Prefix))
	}
	if input.PrefixLength != nil {
		ipb.PrefixLength = *input.PrefixLength
		updatedFields = append(updatedFields, "prefix_length")
	}
	if input.ProtocolVersion != nil {
		ipb.ProtocolVersion = *input.ProtocolVersion
		updatedFields = append(updatedFields, "protocol_version")
		cotel.SetAttribute(ipblockDAOSpan, attribute.String("protocol_version", *input.ProtocolVersion))
	}
	if input.FullGrant != nil {
		ipb.FullGrant = *input.FullGrant
		updatedFields = append(updatedFields, "full_grant")
	}
	if input.Status != nil {
		ipb.Status = *input.Status
		updatedFields = append(updatedFields, "status")
		cotel.SetAttribute(ipblockDAOSpan, attribute.String("status", *input.Status))
	}

	if len(updatedFields) > 0 {
		updatedFields = append(updatedFields, "updated")

		_, err := db.GetIDB(tx, ipbsd.dbSession).NewUpdate().Model(ipb).Column(updatedFields...).Where("id = ?", ipb.ID).Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	nv, err := ipbsd.GetByID(ctx, tx, ipb.ID, nil)

	if err != nil {
		return nil, err
	}
	return nv, nil
}

// LinkSitePrefix attaches a Core SitePrefix ID to an active IP Block. Repeating
// the same link is a no-op, and an existing link cannot be reassigned.
func (ipbsd IPBlockSQLDAO) LinkSitePrefix(ctx context.Context, tx *db.Tx, id uuid.UUID, sitePrefixID uuid.UUID) (_ *IPBlock, retErr error) {
	ctx, ipblockDAOSpan := cotel.StartSpan(ctx, "IPBlockDAO.LinkSitePrefix")
	defer func() { cotel.EndSpan(ipblockDAOSpan, retErr) }()
	cotel.SetAttribute(ipblockDAOSpan, attribute.String("id", id.String()))
	cotel.SetAttribute(ipblockDAOSpan, attribute.String("site_prefix_id", sitePrefixID.String()))

	ipb := &IPBlock{}
	err := db.GetIDB(tx, ipbsd.dbSession).
		NewUpdate().
		Model(ipb).
		Set("site_prefix_id = ?", sitePrefixID).
		Set("updated = CASE WHEN site_prefix_id IS NULL THEN ? ELSE updated END", db.GetCurTime()).
		Where("id = ?", id).
		Where("deleted IS NULL").
		Where("(site_prefix_id IS NULL OR site_prefix_id = ?)", sitePrefixID).
		Returning("?TableColumns").
		Scan(ctx)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, fmt.Errorf("%w: IP Block is deleted or linked to another SitePrefix", db.ErrInvalidValue)
	}
	if err != nil {
		return nil, err
	}

	return ipb, nil
}

// ClearFromParams sets parameters of an existing IPBlock to null values in db
// parameters displayName, description, siteID when true, the are set to null in db
// since there are 2 operations (UPDATE, SELECT), it is required that
// this must be within a transaction
func (ipbsd IPBlockSQLDAO) Clear(ctx context.Context, tx *db.Tx, input IPBlockClearInput) (_ *IPBlock, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, ipblockDAOSpan := cotel.StartSpan(ctx, "IPBlockDAO.ClearFromParams")
	defer func() { cotel.EndSpan(ipblockDAOSpan, retErr) }()

	ipb := &IPBlock{
		ID: input.IPBlockID,
	}

	updatedFields := []string{}

	if input.Description {
		ipb.Description = nil
		updatedFields = append(updatedFields, "description")
	}
	if input.TenantID {
		ipb.TenantID = nil
		updatedFields = append(updatedFields, "tenant_id")
	}
	if input.SitePrefixID {
		ipb.SitePrefixID = nil
		updatedFields = append(updatedFields, "site_prefix_id")
	}
	if input.Deleted {
		ipb.Deleted = nil
		updatedFields = append(updatedFields, "deleted")
	}

	if len(updatedFields) > 0 {
		updatedFields = append(updatedFields, "updated")

		query := db.GetIDB(tx, ipbsd.dbSession).NewUpdate().Model(ipb).Column(updatedFields...).Where("id = ?", input.IPBlockID)
		if input.Deleted {
			query = query.WhereAllWithDeleted()
		}
		_, err := query.Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	nv, err := ipbsd.GetByID(ctx, tx, ipb.ID, nil)
	if err != nil {
		return nil, err
	}
	return nv, nil
}

// Delete deletes an IPBlock by ID
// error is returned only if there is a db error
// if the object being deleted doesnt exist, error is not returned (idempotent delete)
func (ipbsd IPBlockSQLDAO) Delete(ctx context.Context, tx *db.Tx, id uuid.UUID) (retErr error) {
	// Create a child span and set the attributes for current request
	ctx, ipblockDAOSpan := cotel.StartSpan(ctx, "IPBlockDAO.Delete")
	defer func() { cotel.EndSpan(ipblockDAOSpan, retErr) }()

	ipb := &IPBlock{
		ID: id,
	}

	_, err := db.GetIDB(tx, ipbsd.dbSession).NewDelete().Model(ipb).Where("id = ?", id).Exec(ctx)
	if err != nil {
		return err
	}

	return nil
}

// NewIPBlockDAO returns a new IPBlockDAO
func NewIPBlockDAO(dbSession *db.Session) IPBlockDAO {
	return &IPBlockSQLDAO{
		dbSession: dbSession,
	}
}
