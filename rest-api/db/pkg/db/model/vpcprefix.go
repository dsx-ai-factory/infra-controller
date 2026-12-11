// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"context"
	"database/sql"
	"fmt"
	"net/netip"
	"strings"
	"time"

	"go.opentelemetry.io/otel/attribute"

	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"

	"github.com/google/uuid"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cipam "github.com/NVIDIA/infra-controller/rest-api/ipam"

	"github.com/uptrace/bun"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	// VpcPrefixStatusProvisioning status is provisioning
	VpcPrefixStatusProvisioning = "Provisioning"
	// VpcPrefixStatusReady status is ready
	VpcPrefixStatusReady = "Ready"
	// VpcPrefixStatusError status is error
	VpcPrefixStatusError = "Error"
	// VpcPrefixStatusDeleting indicates that the VpcPrefix is being deleted
	VpcPrefixStatusDeleting = "Deleting"
	// VpcPrefixStatusDeleted indicates that the VpcPrefix has been deleted
	VpcPrefixStatusDeleted = "Deleted"
	// VpcPrefixRelationName is the relation name for the VpcPrefix model
	VpcPrefixRelationName = "VpcPrefix"

	// VpcPrefixOrderByDefault default field to be used for ordering when none specified
	VpcPrefixOrderByDefault = "created"

	vpcPrefixInterfaceBits          = 31
	vpcPrefixIPsPerInterface uint64 = 2
)

var (
	// VpcPrefixOrderByFields is a list of valid order by fields for the VpcPrefix model
	VpcPrefixOrderByFields = []string{"name", "status", "created", "updated"}
	// VpcPrefixRelatedEntities is a list of valid relation by fields for the VpcPrefix model
	VpcPrefixRelatedEntities = map[string]bool{
		SiteRelationName:    true,
		VpcRelationName:     true,
		TenantRelationName:  true,
		IPBlockRelationName: true,
	}
	// VpcPrefixStatusMap is a list of valid status for the VpcPrefix model
	VpcPrefixStatusMap = map[string]bool{
		VpcPrefixStatusProvisioning: true,
		VpcPrefixStatusReady:        true,
		VpcPrefixStatusError:        true,
		VpcPrefixStatusDeleting:     true,
		VpcPrefixStatusDeleted:      true,
	}
)

// VpcPrefix is a network construct for bare-metal machines
type VpcPrefix struct {
	bun.BaseModel `bun:"table:vpc_prefix,alias:vp"`

	ID              uuid.UUID  `bun:"type:uuid,pk"`
	Name            string     `bun:"name,notnull"`
	Org             string     `bun:"org,notnull"`
	SiteID          uuid.UUID  `bun:"site_id,type:uuid,notnull"`
	Site            *Site      `bun:"rel:belongs-to,join:site_id=id"`
	VpcID           uuid.UUID  `bun:"vpc_id,type:uuid,notnull"`
	Vpc             *Vpc       `bun:"rel:belongs-to,join:vpc_id=id"`
	TenantID        uuid.UUID  `bun:"tenant_id,type:uuid"`
	Tenant          *Tenant    `bun:"rel:belongs-to,join:tenant_id=id"`
	IPBlockID       *uuid.UUID `bun:"ip_block_id,type:uuid"`
	IPBlock         *IPBlock   `bun:"rel:belongs-to,join:ip_block_id=id"`
	Labels          Labels     `bun:"labels,type:jsonb,notnull,default:'{}'"`
	Prefix          string     `bun:"prefix,notnull"`
	PrefixLength    int        `bun:"prefix_length,notnull"`
	Status          string     `bun:"status,notnull"`
	IsMissingOnSite bool       `bun:"is_missing_on_site,notnull"`
	Created         time.Time  `bun:"created,nullzero,notnull,default:current_timestamp"`
	Updated         time.Time  `bun:"updated,nullzero,notnull,default:current_timestamp"`
	Deleted         *time.Time `bun:"deleted,soft_delete"`
	CreatedBy       uuid.UUID  `bun:"type:uuid,notnull"`
}

// ToProto converts this VpcPrefix into its workflow proto representation.
// Used as the canonical entity-to-proto conversion; request-shape protos
// (create / update) are produced by `ToProto` methods on the corresponding
// API request types in api/pkg/api/model/vpcprefix.go.
//
// The parent `vpc` is passed as a side input because the Site-facing VPC
// ID can differ from the cloud-side `vp.VpcID` (see `Vpc.GetSiteID`), and
// handlers typically already have a hydrated *Vpc from a separate query.
// A nil `vpc` leaves the wire `VpcId` unset.
func (vp *VpcPrefix) ToProto(vpc *Vpc) *corev1.VpcPrefix {
	proto := &corev1.VpcPrefix{
		Id: &corev1.VpcPrefixId{Value: vp.ID.String()},
		Config: &corev1.VpcPrefixConfig{
			Prefix: vp.Prefix,
		},
		Metadata: &corev1.Metadata{
			Name:   vp.Name,
			Labels: vp.Labels.ToProto(),
		},
	}
	if vpc != nil {
		proto.VpcId = &corev1.VpcId{Value: vpc.GetSiteID().String()}
	}
	return proto
}

// GetCIDR parses the stored VPC Prefix into a canonical netip.Prefix.
// PrefixLength completes legacy rows that store an address without CIDR
// notation. Valid prefixes are masked to their network address. An unset
// prefix returns an invalid zero value, while malformed stored prefixes return
// an error.
func (vp *VpcPrefix) GetCIDR() (netip.Prefix, error) {
	if vp.Prefix == "" {
		return netip.Prefix{}, nil
	}
	cidr := vp.Prefix
	if !strings.Contains(cidr, "/") {
		cidr = fmt.Sprintf("%s/%d", cidr, vp.PrefixLength)
	}
	prefix, err := netip.ParsePrefix(cidr)
	if err != nil {
		return netip.Prefix{}, fmt.Errorf("invalid stored VPC Prefix CIDR %q: %w", cidr, err)
	}
	return prefix.Masked(), nil
}

// FromProto populates this VpcPrefix from its workflow proto representation.
// A nil proto is a no-op. This is the inverse of `ToProto` and exists for
// convention symmetry — currently no code path on the cloud side
// reconstructs a full VpcPrefix entity from a `corev1.VpcPrefix` (the
// site is the destination, not the source), but the method is provided so
// future reconciliation flows have a single canonical entry point.
//
// Field-level contract:
//   - `vp.ID` is preserved on a missing or unparseable `proto.Id`,
//     because callers pre-validate the UUID before calling.
//   - `Name` is sourced from `proto.Metadata.Name` when set, falling back
//     to the (deprecated) top-level `proto.Name` so the method keeps
//     working through the deprecation window.
//   - `Prefix` is sourced from `proto.Config.Prefix` when set, falling
//     back to the (deprecated) top-level `proto.Prefix`.
//   - `Name` and `Prefix` are similarly reset to the empty string when
//     the proto omits both the deprecated top-level field and the
//     structured `Metadata` / `Config` field; `FromProto` is a full
//     overwrite of those fields, not a merge.
//   - `Labels` is replaced from `Metadata.Labels`; omitted metadata clears it.
//   - `VpcID` is cleared when the proto omits it OR when the proto value
//     is unparseable, so `FromProto` is a clean reset rather than a
//     partial merge.
func (vp *VpcPrefix) FromProto(proto *corev1.VpcPrefix) {
	if proto == nil {
		return
	}
	if proto.Id != nil {
		if id, err := uuid.Parse(proto.Id.Value); err == nil {
			vp.ID = id
		}
	}
	vp.Name = proto.Name
	if proto.Metadata != nil && proto.Metadata.Name != "" {
		vp.Name = proto.Metadata.Name
	}
	vp.Labels.FromProto(proto.Metadata.GetLabels())
	vp.Prefix = proto.Prefix
	if proto.Config != nil && proto.Config.Prefix != "" {
		vp.Prefix = proto.Config.Prefix
	}
	if proto.VpcId != nil {
		if id, err := uuid.Parse(proto.VpcId.Value); err == nil {
			vp.VpcID = id
		} else {
			vp.VpcID = uuid.Nil
		}
	} else {
		vp.VpcID = uuid.Nil
	}
}

// ToDeletionRequestProto builds the workflow request that asks a Site to
// delete this VpcPrefix.
func (vp *VpcPrefix) ToDeletionRequestProto() *corev1.VpcPrefixDeletionRequest {
	return &corev1.VpcPrefixDeletionRequest{
		Id: &corev1.VpcPrefixId{Value: vp.ID.String()},
	}
}

// VpcPrefixCreateInput input parameters for Create method
type VpcPrefixCreateInput struct {
	VpcPrefixID  *uuid.UUID
	Name         string
	TenantOrg    string
	SiteID       uuid.UUID
	VpcID        uuid.UUID
	TenantID     uuid.UUID
	IpBlockID    *uuid.UUID
	Labels       map[string]string
	Prefix       string
	PrefixLength int
	Status       string
	CreatedBy    uuid.UUID
}

// VpcPrefixUpdateInput input parameters for Update method
type VpcPrefixUpdateInput struct {
	VpcPrefixID     uuid.UUID
	Name            *string
	TenantOrg       *string
	VpcID           *uuid.UUID
	TenantID        *uuid.UUID
	IpBlockID       *uuid.UUID
	Labels          map[string]string
	Prefix          *string
	PrefixLength    *int
	Status          *string
	IsMissingOnSite *bool
}

// VpcPrefixClearInput input parameters for Clear method
type VpcPrefixClearInput struct {
	VpcPrefixID uuid.UUID
	// Deleted clears the soft-delete timestamp (undelete).
	Deleted bool
}

// VpcPrefixFilterInput input parameters for Filter method
type VpcPrefixFilterInput struct {
	VpcPrefixIDs  []uuid.UUID
	Names         []string
	VpcIDs        []uuid.UUID
	TenantOrgs    []string
	TenantIDs     []uuid.UUID
	IpBlockIDs    []uuid.UUID
	SiteIDs       []uuid.UUID
	Statuses      []string
	SearchQuery   *string
	Prefixes      []string
	PrefixLengths []int
	// IncludeDeleted returns soft-deleted rows in addition to active ones.
	IncludeDeleted bool
}

var _ bun.BeforeAppendModelHook = (*VpcPrefix)(nil)

// BeforeAppendModel is a hook that is called before the model is appended to the query
func (vp *VpcPrefix) BeforeAppendModel(ctx context.Context, query bun.Query) error {
	switch query.(type) {
	case *bun.InsertQuery:
		vp.Created = db.GetCurTime()
		vp.Updated = db.GetCurTime()
	case *bun.UpdateQuery:
		vp.Updated = db.GetCurTime()
	}
	return nil
}

var _ bun.BeforeCreateTableHook = (*VpcPrefix)(nil)

// BeforeCreateTable is a hook that is called before the table is created
func (vp *VpcPrefix) BeforeCreateTable(ctx context.Context, query *bun.CreateTableQuery) error {
	query.ForeignKey(`("site_id") REFERENCES "site" ("id")`).
		ForeignKey(`("vpc_id") REFERENCES "vpc" ("id")`).
		ForeignKey(`("tenant_id") REFERENCES "tenant" ("id")`).
		ForeignKey(`("ip_block_id") REFERENCES "ip_block" ("id")`)
	return nil
}

// LockVpcPrefixName serializes writers for a tenant/Site name and returns the ID
// of an active prefix already using it. The caller holds the lock through commit.
func LockVpcPrefixName(ctx context.Context, tx *db.Tx, tenantID, siteID uuid.UUID, name string) (*uuid.UUID, error) {
	if tx == nil {
		return nil, fmt.Errorf("locking a VPC Prefix name requires a transaction")
	}
	key := db.GetAdvisoryLockIDFromString(fmt.Sprintf("vpc-prefix-name:%s:%s:%s", tenantID, siteID, name))
	err := tx.TryAcquireAdvisoryLock(ctx, key, nil)
	if err != nil {
		return nil, err
	}
	query := tx.GetBunTx().NewSelect().Model((*VpcPrefix)(nil)).Column("id").
		Where("tenant_id = ? AND site_id = ? AND name = ?", tenantID, siteID, name).Limit(1)
	var id uuid.UUID
	err = query.Scan(ctx, &id)
	if err == sql.ErrNoRows {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	return &id, nil
}

// VpcPrefixDAO is an interface for interacting with the VpcPrefix model
type VpcPrefixDAO interface {
	//
	Create(ctx context.Context, tx *db.Tx, input VpcPrefixCreateInput) (*VpcPrefix, error)
	//
	GetByID(ctx context.Context, tx *db.Tx, id uuid.UUID, includeRelations []string) (*VpcPrefix, error)
	//
	GetAll(ctx context.Context, tx *db.Tx, filter VpcPrefixFilterInput, page paginator.PageInput, includeRelations []string) ([]VpcPrefix, int, error)
	//
	Update(ctx context.Context, tx *db.Tx, input VpcPrefixUpdateInput) (*VpcPrefix, error)
	UpdateStatusByIDIfCurrent(ctx context.Context, tx *db.Tx, id uuid.UUID, currentStatus, newStatus string) (bool, error)
	//
	Clear(ctx context.Context, tx *db.Tx, input VpcPrefixClearInput) (*VpcPrefix, error)
	//
	Delete(ctx context.Context, tx *db.Tx, id uuid.UUID) error
	//
	// GetPrefixUsage returns IPv4 interface usage per VPC prefix ID (in-memory IPAM simulation).
	// Unset and IPv6 prefixes are omitted; malformed stored prefixes return an error.
	GetPrefixUsage(ctx context.Context, tx *db.Tx, vpcPrefixes ...*VpcPrefix) (map[uuid.UUID]*cipam.Usage, error)
}

// VpcPrefixSQLDAO is an implementation of the VpcPrefixDAO interface
type VpcPrefixSQLDAO struct {
	dbSession *db.Session
	VpcPrefixDAO
}

// Create creates a new VpcPrefix from the given parameters
func (vpsd VpcPrefixSQLDAO) Create(ctx context.Context, tx *db.Tx, input VpcPrefixCreateInput) (_ *VpcPrefix, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, vpDAOSpan := cotel.StartSpan(ctx, "VpcPrefixDAO.Create")
	defer func() { cotel.EndSpan(vpDAOSpan, retErr) }()
	cotel.SetAttribute(vpDAOSpan, attribute.String("name", input.Name))

	id := input.VpcPrefixID
	if id == nil {
		id = cutil.GetPtr(uuid.New())
	}
	labels := Labels(input.Labels)
	if labels == nil {
		labels = Labels{}
	}

	vpp := &VpcPrefix{
		ID:              *id,
		Name:            input.Name,
		Org:             input.TenantOrg,
		SiteID:          input.SiteID,
		VpcID:           input.VpcID,
		TenantID:        input.TenantID,
		IPBlockID:       input.IpBlockID,
		Labels:          labels,
		Prefix:          input.Prefix,
		PrefixLength:    input.PrefixLength,
		IsMissingOnSite: false,
		Status:          input.Status,
		CreatedBy:       input.CreatedBy,
	}

	_, err := db.GetIDB(tx, vpsd.dbSession).NewInsert().Model(vpp).Exec(ctx)
	if err != nil {
		return nil, err
	}

	nvp, err := vpsd.GetByID(ctx, tx, vpp.ID, nil)
	if err != nil {
		return nil, err
	}

	return nvp, nil
}

// GetByID returns a VpcPrefix by ID
// includeRelation can be a subset of Vpc
// returns db.ErrDoesNotExist error if the record is not found
func (vpsd VpcPrefixSQLDAO) GetByID(ctx context.Context, tx *db.Tx, id uuid.UUID, includeRelations []string) (_ *VpcPrefix, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, vpDAOSpan := cotel.StartSpan(ctx, "VpcPrefixDAO.GetByID")
	defer func() { cotel.EndSpan(vpDAOSpan, retErr) }()
	cotel.SetAttribute(vpDAOSpan, attribute.String("id", id.String()))

	vpp := &VpcPrefix{}

	query := db.GetIDB(tx, vpsd.dbSession).NewSelect().Model(vpp).Where("vp.id = ?", id)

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

	return vpp, nil
}

// GetAll returns all VpcPrefixs filtering by Vpc, Domain, Tenant
// errors are returned only when there is a db related error
// if records not found, then error is nil, but length of returned slice is 0
// if orderBy is nil, then records are ordered by column specified in VpcPrefixOrderByDefault in ascending order
func (vpsd VpcPrefixSQLDAO) GetAll(ctx context.Context, tx *db.Tx, filter VpcPrefixFilterInput, page paginator.PageInput, includeRelations []string) (_ []VpcPrefix, _ int, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, vpDAOSpan := cotel.StartSpan(ctx, "VpcPrefixDAO.GetAll")
	defer func() { cotel.EndSpan(vpDAOSpan, retErr) }()

	vps := []VpcPrefix{}

	query := db.GetIDB(tx, vpsd.dbSession).NewSelect().Model(&vps)
	// Soft-deleted rows are excluded by default.
	if filter.IncludeDeleted {
		query = query.WhereAllWithDeleted()
	}
	if filter.VpcPrefixIDs != nil {
		query = query.Where("vp.id IN (?)", bun.In(filter.VpcPrefixIDs))
	}
	if filter.Names != nil {
		query = query.Where("vp.name IN (?)", bun.In(filter.Names))
	}
	if filter.SiteIDs != nil {
		query = query.Where("vp.site_id IN (?)", bun.In(filter.SiteIDs))
	}
	if filter.VpcIDs != nil {
		query = query.Where("vp.vpc_id IN (?)", bun.In(filter.VpcIDs))
	}
	if filter.TenantIDs != nil {
		query = query.Where("vp.tenant_id IN (?)", bun.In(filter.TenantIDs))
	}
	if filter.IpBlockIDs != nil {
		query = query.Where("vp.ip_block_id IN (?)", bun.In(filter.IpBlockIDs))
	}
	if filter.Prefixes != nil {
		query = query.Where("vp.prefix IN (?)", bun.In(filter.Prefixes))
	}
	if filter.PrefixLengths != nil {
		query = query.Where("vp.prefix_length IN (?)", bun.In(filter.PrefixLengths))
	}
	if filter.Statuses != nil {
		query = query.Where("vp.status IN (?)", bun.In(filter.Statuses))
	}
	searchQuery, normalizedTokens, ok := db.NormalizeSearchQuery(filter.SearchQuery)
	if ok {
		query = query.WhereGroup(" AND ", func(q *bun.SelectQuery) *bun.SelectQuery {
			return q.
				Where("to_tsvector('english', (coalesce(vp.name, ' ') || ' ' || coalesce(vp.status, ' ') || ' ' || coalesce(vp.labels::text, ' '))) @@ to_tsquery('english', ?)", *normalizedTokens).
				WhereOr("vp.name ILIKE ?", "%"+searchQuery+"%").
				WhereOr("vp.status ILIKE ?", "%"+searchQuery+"%").
				WhereOr("vp.labels::text ILIKE ?", "%"+searchQuery+"%")
		})
		cotel.SetAttribute(vpDAOSpan, attribute.String("search_query", searchQuery))
	}

	for _, relation := range includeRelations {
		query = query.Relation(relation)
	}

	// if no order is passed, set default to make sure objects return always in the same order and pagination works properly
	if page.OrderBy == nil {
		page.OrderBy = paginator.NewDefaultOrderBy(VpcPrefixOrderByDefault)
	}

	paginator, err := paginator.NewPaginator(ctx, query, page.Offset, page.Limit, page.OrderBy, VpcPrefixOrderByFields)
	if err != nil {
		return nil, 0, err
	}

	err = paginator.Query.Limit(paginator.Limit).Offset(paginator.Offset).Scan(ctx)
	if err != nil {
		return nil, 0, err
	}

	return vps, paginator.Total, nil
}

// Update updates specified fields of an existing VpcPrefix
// The updated fields are assumed to be set to non-null values
// For setting to null values, use: Clear
// since there are 2 operations (UPDATE, SELECT), in this, it is required that
// this library call happens within a transaction
func (vpsd VpcPrefixSQLDAO) Update(ctx context.Context, tx *db.Tx, input VpcPrefixUpdateInput) (_ *VpcPrefix, retErr error) {
	// Create a child span and set the attributes for current request
	ctx, vpDAOSpan := cotel.StartSpan(ctx, "VpcPrefixDAO.Update")
	defer func() { cotel.EndSpan(vpDAOSpan, retErr) }()

	vp := &VpcPrefix{
		ID: input.VpcPrefixID,
	}
	updatedFields := []string{}

	if input.Name != nil {
		vp.Name = *input.Name
		updatedFields = append(updatedFields, "name")
		cotel.SetAttribute(vpDAOSpan, attribute.String("name", *input.Name))
	}
	if input.TenantOrg != nil {
		vp.Org = *input.TenantOrg
		updatedFields = append(updatedFields, "org")
		cotel.SetAttribute(vpDAOSpan, attribute.String("org", *input.TenantOrg))
	}
	if input.VpcID != nil {
		vp.VpcID = *input.VpcID
		updatedFields = append(updatedFields, "vpc_id")
		cotel.SetAttribute(vpDAOSpan, attribute.String("vpc_id", input.VpcID.String()))
	}
	if input.TenantID != nil {
		vp.TenantID = *input.TenantID
		updatedFields = append(updatedFields, "tenant_id")
		cotel.SetAttribute(vpDAOSpan, attribute.String("tenant_id", input.TenantID.String()))
	}
	if input.IpBlockID != nil {
		vp.IPBlockID = input.IpBlockID
		updatedFields = append(updatedFields, "ip_block_id")
		cotel.SetAttribute(vpDAOSpan, attribute.String("ip_block_id", input.IpBlockID.String()))
	}
	if input.Labels != nil {
		vp.Labels = input.Labels
		updatedFields = append(updatedFields, "labels")
	}
	if input.Prefix != nil {
		vp.Prefix = *input.Prefix
		updatedFields = append(updatedFields, "prefix")
		cotel.SetAttribute(vpDAOSpan, attribute.String("prefix", *input.Prefix))
	}
	if input.PrefixLength != nil {
		vp.PrefixLength = *input.PrefixLength
		updatedFields = append(updatedFields, "prefix_length")
	}
	if input.Status != nil {
		vp.Status = *input.Status
		updatedFields = append(updatedFields, "status")
		cotel.SetAttribute(vpDAOSpan, attribute.String("status", *input.Status))
	}
	if input.IsMissingOnSite != nil {
		vp.IsMissingOnSite = *input.IsMissingOnSite
		updatedFields = append(updatedFields, "is_missing_on_site")
	}

	if len(updatedFields) > 0 {
		updatedFields = append(updatedFields, "updated")

		_, err := db.GetIDB(tx, vpsd.dbSession).NewUpdate().Model(vp).Column(updatedFields...).Where("id = ?", input.VpcPrefixID).Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	nvp, err := vpsd.GetByID(ctx, tx, vp.ID, nil)

	if err != nil {
		return nil, err
	}
	return nvp, nil
}

// UpdateStatusByIDIfCurrent writes a known status if the active row still has the observed value.
// The observed value can come from an older writer.
func (vpsd VpcPrefixSQLDAO) UpdateStatusByIDIfCurrent(ctx context.Context, tx *db.Tx, id uuid.UUID, currentStatus, newStatus string) (_ bool, retErr error) {
	if !VpcPrefixStatusMap[newStatus] {
		return false, db.ErrInvalidValue
	}
	ctx, span := cotel.StartSpan(ctx, "VpcPrefixDAO.UpdateStatusByIDIfCurrent")
	defer func() { cotel.EndSpan(span, retErr) }()
	cotel.SetAttribute(span, attribute.String("status", newStatus))

	result, err := db.GetIDB(tx, vpsd.dbSession).NewUpdate().Model((*VpcPrefix)(nil)).
		Set("status = ?", newStatus).Set("updated = ?", db.GetCurTime()).
		Where("id = ?", id).Where("status = ?", currentStatus).Exec(ctx)
	if err != nil {
		return false, err
	}
	updated, err := result.RowsAffected()
	return updated > 0, err
}

// Clear clears VpcPrefix attributes based on provided arguments
func (vpsd VpcPrefixSQLDAO) Clear(ctx context.Context, tx *db.Tx, input VpcPrefixClearInput) (_ *VpcPrefix, retErr error) {
	ctx, vpDAOSpan := cotel.StartSpan(ctx, "VpcPrefixDAO.Clear")
	defer func() { cotel.EndSpan(vpDAOSpan, retErr) }()
	cotel.SetAttribute(vpDAOSpan, attribute.String("id", input.VpcPrefixID.String()))

	vp := &VpcPrefix{
		ID: input.VpcPrefixID,
	}
	updatedFields := []string{}

	if input.Deleted {
		vp.Deleted = nil
		updatedFields = append(updatedFields, "deleted")
	}

	if len(updatedFields) > 0 {
		updatedFields = append(updatedFields, "updated")

		query := db.GetIDB(tx, vpsd.dbSession).NewUpdate().Model(vp).Column(updatedFields...).Where("id = ?", input.VpcPrefixID)
		// Soft-deleted rows are excluded by default; include them when undeleting.
		if input.Deleted {
			query = query.WhereAllWithDeleted()
		}
		_, err := query.Exec(ctx)
		if err != nil {
			return nil, err
		}
	}

	nvp, err := vpsd.GetByID(ctx, tx, vp.ID, nil)
	if err != nil {
		return nil, err
	}
	return nvp, nil
}

// Delete deletes an VpcPrefix by ID
// error is returned only if there is a db error
// if the object being deleted doesnt exist, error is not returned (idempotent delete)
func (vpsd VpcPrefixSQLDAO) Delete(ctx context.Context, tx *db.Tx, id uuid.UUID) (retErr error) {
	// Create a child span and set the attributes for current request
	ctx, vpDAOSpan := cotel.StartSpan(ctx, "VpcPrefixDAO.Delete")
	defer func() { cotel.EndSpan(vpDAOSpan, retErr) }()
	cotel.SetAttribute(vpDAOSpan, attribute.String("id", id.String()))

	vp := &VpcPrefix{
		ID: id,
	}

	_, err := db.GetIDB(tx, vpsd.dbSession).NewDelete().Model(vp).Where("id = ?", id).Exec(ctx)
	if err != nil {
		return err
	}

	return nil
}

//nolint:cyclop,funlen // Sequential guards intentionally keep address handling inline.
func vpcPrefixUsageFromInterfaces(ctx context.Context, cidr string, ifcCountWithoutIPs uint64, ips []string) (*cipam.Usage, error) {
	ipamer := cipam.New(ctx)
	ipamPrefix, err := ipamer.NewPrefix(ctx, cidr)
	if err != nil {
		return nil, err
	}

	validatedCidr := ipamPrefix.Cidr
	validIpPrefixFromCidr, err := netip.ParsePrefix(validatedCidr)
	if err != nil {
		return nil, err
	}

	// A /31 VpcPrefix is itself the single Interface slot, and IPAM refuses a child
	// the same length as its parent. Every other length still goes through IPAM so
	// that genuinely impossible allocations keep surfacing as errors.
	acquiresChildPrefixes := validIpPrefixFromCidr.Bits() != vpcPrefixInterfaceBits
	acquiredPrefixes := make(map[string]struct{})
	for _, ipStr := range ips {
		ipAddress, parseErr := netip.ParseAddr(strings.TrimSpace(ipStr))
		if parseErr != nil || !ipAddress.Is4() {
			continue
		}

		if !validIpPrefixFromCidr.Contains(ipAddress) {
			continue
		}

		containedPrefix, prefixErr := ipAddress.Prefix(vpcPrefixInterfaceBits)
		if prefixErr != nil {
			continue
		}

		prefix := containedPrefix.Masked().String()
		if _, dup := acquiredPrefixes[prefix]; dup {
			continue
		}

		if acquiresChildPrefixes {
			_, acquireErr := ipamer.AcquireSpecificChildPrefix(ctx, validatedCidr, prefix)
			if acquireErr != nil {
				return nil, fmt.Errorf("failed to acquire Interface prefix %q from %q: %w", prefix, validatedCidr, acquireErr)
			}
		}

		acquiredPrefixes[prefix] = struct{}{}
	}

	ipamPrefix = ipamer.PrefixFrom(ctx, validatedCidr)
	if ipamPrefix == nil {
		return nil, fmt.Errorf("prefix %q was not found in IPAM after loading IPs", validatedCidr)
	}

	usage := ipamPrefix.Usage()

	// A /31 acquires no children, so IPAM reports zero for it. The locally tracked
	// set is what consumed capacity there, and it must agree with AcquiredIPs below.
	acquiredPrefixCount := usage.AcquiredPrefixes
	if !acquiresChildPrefixes {
		acquiredPrefixCount = uint64(len(acquiredPrefixes))
	}

	acquiredIPs := uint64(len(acquiredPrefixes))*vpcPrefixIPsPerInterface +
		ifcCountWithoutIPs*vpcPrefixIPsPerInterface
	if acquiredIPs > usage.AvailableIPs {
		acquiredIPs = usage.AvailableIPs
	}

	return &cipam.Usage{
		AvailableIPs:              usage.AvailableIPs,
		AcquiredIPs:               acquiredIPs,
		AvailableSmallestPrefixes: usage.AvailableSmallestPrefixes,
		AvailablePrefixes:         usage.AvailablePrefixes,
		AcquiredPrefixes:          acquiredPrefixCount,
	}, nil
}

// GetPrefixUsage derives IPv4 interface usage stats for each VpcPrefix via in-memory IPAM simulation.
func (vpsd VpcPrefixSQLDAO) GetPrefixUsage(ctx context.Context, tx *db.Tx, vpcPrefixes ...*VpcPrefix) (map[uuid.UUID]*cipam.Usage, error) {
	if len(vpcPrefixes) == 0 {
		return map[uuid.UUID]*cipam.Usage{}, nil
	}

	vpcPrefixCIDRs := make(map[uuid.UUID]string, len(vpcPrefixes))
	vpcPrefixIDs := make([]uuid.UUID, 0, len(vpcPrefixes))
	for _, vp := range vpcPrefixes {
		if vp == nil {
			return nil, fmt.Errorf("failed to calculate usage stats for VPC Prefix: nil argument")
		}
		prefix, err := vp.GetCIDR()
		if err != nil {
			return nil, fmt.Errorf("failed to calculate usage stats for VPC Prefix %s: %w", vp.ID, err)
		}
		if !prefix.Addr().Is4() {
			continue
		}
		vpcPrefixCIDRs[vp.ID] = prefix.String()
		vpcPrefixIDs = append(vpcPrefixIDs, vp.ID)
	}
	if len(vpcPrefixIDs) == 0 {
		return map[uuid.UUID]*cipam.Usage{}, nil
	}

	idb := db.GetIDB(tx, vpsd.dbSession)

	ifcCountsWithoutIPs := make(map[uuid.UUID]uint64, len(vpcPrefixIDs))
	ifcIPs := make(map[uuid.UUID][]string, len(vpcPrefixIDs))
	for _, id := range vpcPrefixIDs {
		ifcCountsWithoutIPs[id] = 0
		ifcIPs[id] = nil
	}

	type row struct {
		VpcPrefixID uuid.UUID `bun:"vpc_prefix_id"`
		IPAddresses []string  `bun:"ip_addresses,array"`
	}
	var rows []row
	err := idb.NewRaw(
		`SELECT ifc.vpc_prefix_id, ifc.ip_addresses FROM "interface" AS ifc INNER JOIN instance AS inst ON inst.id = ifc.instance_id
		 WHERE ifc.vpc_prefix_id IN (?) AND ifc.deleted IS NULL AND inst.deleted IS NULL
		   AND inst.status NOT IN ('Terminating', 'Terminated')`,
		bun.In(vpcPrefixIDs),
	).Scan(ctx, &rows)
	if err != nil {
		return nil, err
	}
	for _, r := range rows {
		if len(r.IPAddresses) == 0 {
			ifcCountsWithoutIPs[r.VpcPrefixID]++

			continue
		}

		ifcIPs[r.VpcPrefixID] = append(ifcIPs[r.VpcPrefixID], r.IPAddresses...)
	}

	usageByID := make(map[uuid.UUID]*cipam.Usage, len(vpcPrefixIDs))
	for _, vpcPrefixID := range vpcPrefixIDs {
		usage, uerr := vpcPrefixUsageFromInterfaces(ctx, vpcPrefixCIDRs[vpcPrefixID], ifcCountsWithoutIPs[vpcPrefixID], ifcIPs[vpcPrefixID])
		if uerr != nil {
			return nil, uerr
		}
		usageByID[vpcPrefixID] = usage
	}
	return usageByID, nil
}

// NewVpcPrefixDAO returns a new VpcPrefixDAO
func NewVpcPrefixDAO(dbSession *db.Session) VpcPrefixDAO {
	return &VpcPrefixSQLDAO{
		dbSession: dbSession,
	}
}
