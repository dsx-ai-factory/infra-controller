// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package store

import (
	"context"
	"database/sql"
	stderrors "errors"
	"fmt"

	"github.com/google/uuid"
	"github.com/rs/zerolog/log"
	"github.com/uptrace/bun"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/converter/dao"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/model"
	dbquery "github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/query"
	identifier "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/Identifier"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/deviceinfo"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/errors"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/rackopreport"
	commonutils "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/utils"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/component"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/nvldomain"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/rack"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/types"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
)

// PostgresStore implements the Store interface using PostgreSQL.
type PostgresStore struct {
	pg *cdb.Session
}

// NewPostgres creates a new PostgreSQL-backed inventory store.
func NewPostgres(pg *cdb.Session) *PostgresStore {
	return &PostgresStore{pg: pg}
}

// Start starts the PostgresStore instance. Currently, it is no-op.
func (s *PostgresStore) Start(ctx context.Context) error {
	return nil
}

// Stop stops the PostgresStore instance by closing the PostgreSQL connection.
func (s *PostgresStore) Stop(ctx context.Context) error {
	s.pg.Close()
	return nil
}

// CreateExpectedRack creates an expected rack in the database and returns its UUID.
func (s *PostgresStore) CreateExpectedRack(
	ctx context.Context,
	rack *rack.Rack,
) (uuid.UUID, error) {
	if !rack.VerifyIDs() {
		return uuid.Nil, errors.GRPCErrorInvalidArgument(
			"rack or components have no IDs",
		)
	}

	rackDevInfo := rack.Info

	operation := func(ctx context.Context, tx bun.Tx) error {
		if err := dao.RackTo(rack).Create(ctx, tx); err != nil {
			if !s.pg.GetErrorChecker().IsUniqueConstraintError(err) {
				rackDevInfo.ID = uuid.Nil
				return err
			}

			_, err := s.getRack(ctx, tx, rackDevInfo, false)
			if err != nil {
				rackDevInfo.ID = uuid.Nil

				if err = s.checkDBGetError(err, ""); err != nil {
					return err
				}

				cur, err := s.getRack(ctx, tx, rackDevInfo, false)
				if err != nil {
					return s.checkDBGetError(
						err,
						rackDevInfo.InfoMsg("rack", false),
					)
				}

				rackDevInfo.ID = cur.Info.ID
			}

			return errors.GRPCErrorAlreadyExists(
				fmt.Sprintf(
					"%s exists",
					rackDevInfo.InfoMsg("rack", rackDevInfo.ID != uuid.Nil),
				),
			)
		}

		for _, c := range rack.Components {
			compDao := dao.ComponentTo(&c, rackDevInfo.ID)
			if err := compDao.Create(ctx, tx); err != nil {
				return errors.GRPCErrorInternal(err.Error())
			}

			for _, bmcDao := range compDao.BMCs {
				if err := bmcDao.Create(ctx, tx); err != nil {
					log.Info().Msgf("failed to create bmc entry: %s", bmcDao.MacAddress)
					return errors.GRPCErrorInternal(err.Error())
				}
			}
		}

		return nil
	}

	return rackDevInfo.ID, s.runInTx(ctx, operation)
}

// GetRackByID retrieves a rack by its UUID, optionally with its components.
func (s *PostgresStore) GetRackByID(
	ctx context.Context,
	id uuid.UUID,
	withComponents bool,
) (*rack.Rack, error) {
	racks, err := s.GetRacksByIDs(ctx, []uuid.UUID{id}, withComponents)
	if err != nil {
		return nil, err
	}
	if len(racks) == 0 {
		return nil, errors.GRPCErrorNotFound("rack not found")
	}
	return racks[0], nil
}

// GetRacksByIDs retrieves multiple racks by their UUIDs, optionally with their components.
func (s *PostgresStore) GetRacksByIDs(
	ctx context.Context,
	ids []uuid.UUID,
	withComponents bool,
) ([]*rack.Rack, error) {
	if len(ids) == 0 {
		return nil, errors.GRPCErrorInvalidArgument("rack ids are not specified")
	}

	validIDs := make([]uuid.UUID, 0, len(ids))
	for _, id := range ids {
		if id != uuid.Nil {
			validIDs = append(validIDs, id)
		}
	}

	if len(validIDs) == 0 {
		return nil, errors.GRPCErrorInvalidArgument("no valid rack ids specified")
	}

	rackDaos, err := model.GetRacksByIDs(ctx, s.pg.DB, validIDs, withComponents)
	if err != nil {
		return nil, errors.GRPCErrorInternal(err.Error())
	}

	return s.racksFromDAOs(ctx, s.pg.DB, rackDaos)
}

// ResolveRackID reads an active Rack UUID without loading status or relations.
// Explicit ExternalID selectors never fall back to UUID or name matching.
func (s *PostgresStore) ResolveRackID(ctx context.Context, ref identifier.Identifier) (uuid.UUID, error) {
	if ref.Name != "" || (ref.ID != uuid.Nil) == (ref.ExternalID != "") {
		return uuid.Nil, errors.GRPCErrorInvalidArgument("exactly one rack ID or external ID is required; name is unsupported")
	}
	if ref.ExternalID != "" {
		err := flowvalidation.ValidateExternalID(ref.ExternalID)
		if err != nil {
			return uuid.Nil, errors.GRPCErrorInvalidArgument(err.Error())
		}
	}
	query := s.pg.DB.NewSelect().Model((*model.Rack)(nil)).Column("r.id")
	if ref.ID != uuid.Nil {
		query = query.Where("r.id = ?", ref.ID)
	} else {
		query = query.Where("r.external_id = ?", ref.ExternalID)
	}
	var id uuid.UUID
	err := query.Scan(ctx, &id)
	if stderrors.Is(err, sql.ErrNoRows) {
		return uuid.Nil, errors.GRPCErrorNotFound("rack not found")
	}
	if err != nil {
		return uuid.Nil, fmt.Errorf("resolve Rack identity: %w", err)
	}
	return id, nil
}

// GetRackExternalIDs reads only active Rack UUIDs and nonempty external IDs.
// Duplicate inputs are queried once; zero UUIDs are invalid. Empty input performs
// no query, and missing or retired Racks are omitted from the returned map.
func (s *PostgresStore) GetRackExternalIDs(ctx context.Context, rackIDs []uuid.UUID) (map[uuid.UUID]string, error) {
	externalIDs := make(map[uuid.UUID]string)
	if len(rackIDs) == 0 {
		return externalIDs, nil
	}
	uniqueIDs := make([]uuid.UUID, 0, len(rackIDs))
	seen := make(map[uuid.UUID]struct{}, len(rackIDs))
	for _, id := range rackIDs {
		if id == uuid.Nil {
			return nil, fmt.Errorf("rack ID must be a non-zero UUID")
		}
		_, exists := seen[id]
		if !exists {
			seen[id] = struct{}{}
			uniqueIDs = append(uniqueIDs, id)
		}
	}
	var rows []struct {
		ID         uuid.UUID
		ExternalID *string
	}
	err := s.pg.DB.NewSelect().Model((*model.Rack)(nil)).
		Column("r.id", "r.external_id").Where("r.id IN (?)", bun.In(uniqueIDs)).Scan(ctx, &rows)
	if err != nil {
		return nil, fmt.Errorf("read Rack external IDs: %w", err)
	}
	for _, row := range rows {
		if row.ExternalID != nil && *row.ExternalID != "" {
			externalIDs[row.ID] = *row.ExternalID
		}
	}
	return externalIDs, nil
}

// GetRacksByIDsIncludingDeleted retrieves multiple racks by UUID, including
// soft-deleted rows.
func (s *PostgresStore) GetRacksByIDsIncludingDeleted(
	ctx context.Context,
	ids []uuid.UUID,
	withComponents bool,
) ([]*rack.Rack, error) {
	if len(ids) == 0 {
		return []*rack.Rack{}, nil
	}

	rackDaos, err := model.GetRacksByIDsIncludingDeleted(ctx, s.pg.DB, ids, withComponents)
	if err != nil {
		return nil, s.checkDBGetError(err, "")
	}

	return s.racksFromDAOs(ctx, s.pg.DB, rackDaos)
}

// GetRackByExternalID retrieves a rack by its external ID.
func (s *PostgresStore) GetRackByExternalID(
	ctx context.Context,
	externalID string,
	withComponents bool,
) (*rack.Rack, error) {
	if externalID == "" {
		return nil, errors.GRPCErrorInvalidArgument("rack external id is not specified")
	}

	err := flowvalidation.ValidateExternalID(externalID)
	if err != nil {
		return nil, errors.GRPCErrorInvalidArgument(err.Error())
	}

	var rackDAO model.Rack
	query := s.pg.DB.NewSelect().Model(&rackDAO).Where("r.external_id = ?", externalID)
	if withComponents {
		query = query.Relation("Components").Relation("Components.BMCs")
	}
	if err := query.Scan(ctx); err != nil {
		return nil, s.checkDBGetError(err, fmt.Sprintf("rack with external id %s", externalID))
	}

	return s.rackFromDAO(ctx, s.pg.DB, &rackDAO)
}

// GetRackBySerial retrieves a rack by its serial number and manufacturer.
func (s *PostgresStore) GetRackBySerial(
	ctx context.Context,
	manufacturer string,
	serialNumber string,
	withComponents bool,
) (*rack.Rack, error) {
	if len(serialNumber) == 0 {
		return nil,
			errors.GRPCErrorInvalidArgument("serial number is not specfied")
	}

	deviceInfo := deviceinfo.DeviceInfo{
		ID:           uuid.Nil,
		Manufacturer: manufacturer,
		SerialNumber: serialNumber,
	}

	return s.getRack(ctx, s.pg.DB, deviceInfo, withComponents)
}

// GetRackByIdentifier retrieves a rack by its identifier (ID or name).
func (s *PostgresStore) GetRackByIdentifier(
	ctx context.Context,
	identifier identifier.Identifier,
	withComponents bool,
) (*rack.Rack, error) {
	if !identifier.ValidateAtLeastOne() {
		return nil, errors.GRPCErrorInvalidArgument(
			"rack id and name both are not specfied",
		)
	}

	if identifier.ExternalID != "" {
		r, err := s.GetRackByExternalID(ctx, identifier.ExternalID, withComponents)
		if err == nil {
			return r, nil
		}
		if status.Code(err) != codes.NotFound || (identifier.ID == uuid.Nil && identifier.Name == "") {
			return nil, err
		}
	}
	if identifier.ID != uuid.Nil {
		deviceInfo := deviceinfo.DeviceInfo{
			ID: identifier.ID,
		}
		return s.getRack(ctx, s.pg.DB, deviceInfo, withComponents)
	}

	rackDaos, _, err := model.GetListOfRacks(
		ctx,
		s.pg.DB,
		dbquery.StringQueryInfo{
			Patterns:   []string{identifier.Name},
			IsWildcard: false,
			UseOR:      true,
		},
		nil,
		nil,
		&dbquery.Pagination{Limit: 2},
		nil,
		withComponents,
		false,
	)

	if err != nil {
		return nil, errors.GRPCErrorInternal(err.Error())
	}

	rackDao, err := uniqueRackByName(rackDaos, identifier.Name)
	if err != nil {
		return nil, err
	}
	return s.rackFromDAO(ctx, s.pg.DB, rackDao)
}

func uniqueRackByName(racks []model.Rack, name string) (*model.Rack, error) {
	switch len(racks) {
	case 0:
		return nil, errors.GRPCErrorNotFound(fmt.Sprintf("rack %s", name))
	case 1:
		return &racks[0], nil
	default:
		return nil, errors.GRPCErrorInvalidArgument(
			fmt.Sprintf("rack name %q matches multiple racks; use rack id", name),
		)
	}
}

// PatchRack updates an existing rack.
func (s *PostgresStore) PatchRack(
	ctx context.Context,
	r *rack.Rack,
) (string, error) {
	report := ""

	if r == nil {
		return report, nil
	}

	if !r.VerifyIDOrSerial() {
		return report, errors.GRPCErrorInvalidArgument(
			"rack or components have no IDs and serial information",
		)
	}

	operation := func(ctx context.Context, tx bun.Tx) error {
		patchInfo, err := s.buildRackPatchInfo(ctx, tx, r)
		if err != nil {
			return err
		}

		if err := patchInfo.patch(); err != nil {
			return err
		}

		report = patchInfo.opReport.Finalize()

		return nil
	}

	return report, s.runInTx(ctx, operation)
}

// GetListOfRacks lists racks matching the given criteria.
func (s *PostgresStore) GetListOfRacks(
	ctx context.Context,
	info dbquery.StringQueryInfo,
	manufacturerFilter *dbquery.StringQueryInfo,
	modelFilter *dbquery.StringQueryInfo,
	pagination *dbquery.Pagination,
	orderBy *dbquery.OrderBy,
	withComponents bool,
	withExternalIDOnly bool,
) ([]*rack.Rack, int32, error) {
	racks, total, err := model.GetListOfRacks(
		ctx, s.pg.DB, info, manufacturerFilter, modelFilter, pagination, orderBy, withComponents, withExternalIDOnly,
	)
	if err != nil {
		return nil, 0, err
	}

	results, err := s.racksFromDAOs(ctx, s.pg.DB, racks)
	return results, total, err
}

// GetListOfComponents lists components matching the given criteria.
func (s *PostgresStore) GetListOfComponents(
	ctx context.Context,
	info dbquery.StringQueryInfo,
	manufacturerFilter *dbquery.StringQueryInfo,
	modelFilter *dbquery.StringQueryInfo,
	componentTypes []devicetypes.ComponentType,
	pagination *dbquery.Pagination,
	orderBy *dbquery.OrderBy,
) ([]*component.Component, int32, error) {
	components, total, err := model.GetListOfComponents(
		ctx, s.pg.DB, info, manufacturerFilter, modelFilter, componentTypes, pagination, orderBy,
	)
	if err != nil {
		return nil, 0, errors.GRPCErrorInternal(err.Error())
	}

	results := make([]*component.Component, 0, len(components))
	for _, compDao := range components {
		results = append(results, dao.ComponentFrom(compDao))
	}

	return results, total, nil
}

// GetComponentByID retrieves a component by its UUID.
func (s *PostgresStore) GetComponentByID(
	ctx context.Context,
	id uuid.UUID,
) (*component.Component, error) {
	if id == uuid.Nil {
		return nil, errors.GRPCErrorInvalidArgument("component id is not specfied")
	}

	deviceInfo := deviceinfo.DeviceInfo{ID: id}
	cur, err := s.getComponent(ctx, s.pg.DB, deviceInfo)
	if err != nil {
		return nil, s.checkDBGetError(
			err,
			deviceInfo.InfoMsg("component", true),
		)
	}

	return cur, nil
}

// GetComponentBySerial retrieves a component by its serial number and manufacturer.
func (s *PostgresStore) GetComponentBySerial(
	ctx context.Context,
	manufacturer string,
	serialNumber string,
	withRack bool,
) (*component.Component, error) {
	if len(serialNumber) == 0 {
		return nil, errors.GRPCErrorInvalidArgument("serial number is not specfied")
	}

	deviceInfo := deviceinfo.DeviceInfo{
		ID:           uuid.Nil,
		Manufacturer: manufacturer,
		SerialNumber: serialNumber,
	}

	cur, err := s.getComponent(ctx, s.pg.DB, deviceInfo)
	if err != nil {
		return nil, s.checkDBGetError(
			err,
			deviceInfo.InfoMsg("component", true),
		)
	}

	return cur, nil
}

// GetComponentByBMCMAC retrieves a component by its BMC MAC address.
func (s *PostgresStore) GetComponentByBMCMAC(
	ctx context.Context,
	macAddress string,
) (*component.Component, error) {
	if len(macAddress) == 0 {
		return nil, errors.GRPCErrorInvalidArgument("mac address is not specified")
	}

	c, err := model.GetComponentByBMCMAC(ctx, s.pg.DB, macAddress)
	if stderrors.Is(err, model.ErrAmbiguousBMCMAC) {
		return nil, status.Errorf(codes.FailedPrecondition, "component with BMC MAC %q is ambiguous", macAddress)
	}
	if err != nil {
		return nil, s.checkDBGetError(err, fmt.Sprintf("component with BMC MAC %s", macAddress))
	}

	if c == nil {
		return nil, errors.GRPCErrorNotFound(fmt.Sprintf("component with BMC MAC %s not found", macAddress))
	}

	return dao.ComponentFrom(*c), nil
}

// GetComponentsByExternalIDs retrieves components by their external IDs.
func (s *PostgresStore) GetComponentsByExternalIDs(
	ctx context.Context,
	externalIDs []string,
) ([]*component.Component, error) {
	if len(externalIDs) == 0 {
		return nil, nil
	}

	var componentModels []model.Component
	err := s.pg.DB.NewSelect().
		Model(&componentModels).
		Where("c.external_id IN (?)", bun.In(externalIDs)).
		Relation("BMCs").
		Relation("Rack").
		Relation("Rack.NVLDomain").
		Scan(ctx)
	if err != nil {
		return nil, fmt.Errorf("failed to query components by external IDs: %w", err)
	}

	result := make([]*component.Component, 0, len(componentModels))
	for _, compModel := range componentModels {
		comp := dao.ComponentFrom(compModel)
		result = append(result, comp)
	}

	return result, nil
}

// GetComponentIdentitiesByIDsIncludingDeleted reads only the identity fields
// needed to display recorded task targets. Rack membership is deliberately not
// filtered: a component may have moved since the task was recorded.
func (s *PostgresStore) GetComponentIdentitiesByIDsIncludingDeleted(
	ctx context.Context,
	ids []uuid.UUID,
) ([]component.Identity, error) {
	if len(ids) == 0 {
		return nil, nil
	}

	var rows []struct {
		ID         uuid.UUID
		Type       string
		ExternalID *string
	}
	err := s.pg.DB.NewSelect().Model((*model.Component)(nil)).
		Column("c.id", "c.type", "c.external_id").
		WhereAllWithDeleted().Where("c.id IN (?)", bun.In(ids)).Scan(ctx, &rows)
	if err != nil {
		return nil, fmt.Errorf("failed to read retained component identities: %w", err)
	}

	identities := make([]component.Identity, 0, len(rows))
	for _, row := range rows {
		identity := component.Identity{ID: row.ID, Type: devicetypes.ComponentTypeFromString(row.Type)}
		if row.ExternalID != nil {
			identity.ExternalID = *row.ExternalID
		}
		identities = append(identities, identity)
	}
	return identities, nil
}

// CreateNVLDomain creates a new NVL domain.
func (s *PostgresStore) CreateNVLDomain(
	ctx context.Context,
	nvlDomain *nvldomain.NVLDomain,
) (uuid.UUID, error) {
	if err := nvlDomain.Validate(); err != nil {
		return uuid.Nil, errors.GRPCErrorInvalidArgument(err.Error())
	}

	nvlDomainID := nvlDomain.Identifier.ID

	operation := func(ctx context.Context, tx bun.Tx) error {
		if err := dao.NVLDomainTo(nvlDomain).Create(ctx, tx); err != nil {
			if !s.pg.GetErrorChecker().IsUniqueConstraintError(err) {
				return errors.GRPCErrorInternal(err.Error())
			}

			queryNVLDomain := model.NVLDomain{ID: nvlDomain.Identifier.ID}
			if cur, err := queryNVLDomain.Get(ctx, tx); err == nil {
				nvlDomainID = cur.ID
			} else {
				queryNVLDomain = model.NVLDomain{
					ID:   uuid.Nil,
					Name: nvlDomain.Identifier.Name,
				}
				if cur, err := queryNVLDomain.Get(ctx, tx); err == nil {
					nvlDomainID = cur.ID
				} else {
					return errors.GRPCErrorInternal(err.Error())
				}
			}
		}

		return nil
	}

	if err := s.runInTx(ctx, operation); err != nil {
		return uuid.Nil, err
	}

	return nvlDomainID, nil
}

// AttachRacksToNVLDomain attaches racks to an NVL domain.
func (s *PostgresStore) AttachRacksToNVLDomain(
	ctx context.Context,
	nvlDomainID identifier.Identifier,
	rackIDs []identifier.Identifier,
) error {
	if !nvlDomainID.ValidateAtLeastOne() {
		return errors.GRPCErrorInvalidArgument(
			"nvl domain id and name both are not specfied",
		)
	}

	for _, rackID := range rackIDs {
		if !rackID.ValidateAtLeastOne() {
			return errors.GRPCErrorInvalidArgument(
				"rack id and name both are not specfied",
			)
		}
	}

	operation := func(ctx context.Context, tx bun.Tx) error {
		nvlDomain, err := s.getNVLDomain(ctx, tx, nvlDomainID)
		if err != nil {
			return err
		}

		if nvlDomain == nil {
			return errors.GRPCErrorNotFound(
				fmt.Sprintf("nvl domain %+v", nvlDomainID),
			)
		}

		racks := make([]*model.Rack, 0, len(rackIDs))
		for _, rackID := range rackIDs {
			rackDevInfo := deviceinfo.DeviceInfo{
				ID:   rackID.ID,
				Name: rackID.Name,
			}

			rack, err := s.getRackDao(ctx, tx, rackDevInfo, false)
			if err != nil {
				return err
			}

			if rack == nil {
				return errors.GRPCErrorNotFound(
					fmt.Sprintf("rack %+v", rackID),
				)
			}

			if rack.NVLDomainID != uuid.Nil {
				if rack.NVLDomainID != nvlDomain.ID {
					return errors.GRPCErrorAlreadyExists(
						fmt.Sprintf("rack %+v is already attached", rackID),
					)
				}
			} else {
				racks = append(racks, rack)
			}
		}

		for _, rack := range racks {
			err := updateRackNVLDomain(ctx, tx, rack.ID, &nvlDomain.ID)
			if err != nil {
				return errors.GRPCErrorInternal(err.Error())
			}
		}

		return nil
	}

	return s.runInTx(ctx, operation)
}

// DetachRacksFromNVLDomain detaches racks from their NVL domain.
func (s *PostgresStore) DetachRacksFromNVLDomain(
	ctx context.Context,
	rackIDs []identifier.Identifier,
) error {
	for _, rackID := range rackIDs {
		if !rackID.ValidateAtLeastOne() {
			return errors.GRPCErrorInvalidArgument(
				"rack id and name both are not specfied",
			)
		}
	}

	operation := func(ctx context.Context, tx bun.Tx) error {
		racks := make([]*model.Rack, 0, len(rackIDs))
		for _, rackID := range rackIDs {
			rackDevInfo := deviceinfo.DeviceInfo{
				ID:   rackID.ID,
				Name: rackID.Name,
			}

			rack, err := s.getRackDao(ctx, tx, rackDevInfo, false)
			if err != nil {
				return err
			}

			if rack == nil {
				return errors.GRPCErrorNotFound(
					fmt.Sprintf("rack %+v", rackID),
				)
			}

			if rack.NVLDomainID != uuid.Nil {
				racks = append(racks, rack)
			} else {
				return nil
			}
		}

		for _, rack := range racks {
			err := updateRackNVLDomain(ctx, tx, rack.ID, nil)
			if err != nil {
				return errors.GRPCErrorInternal(err.Error())
			}
		}

		return nil
	}

	return s.runInTx(ctx, operation)
}

func updateRackNVLDomain(
	ctx context.Context,
	tx bun.Tx,
	rackID uuid.UUID,
	nvlDomainID *uuid.UUID,
) error {
	query := tx.NewUpdate().
		Model((*model.Rack)(nil)).
		Where("id = ?", rackID)
	if nvlDomainID == nil {
		query = query.Set("nvldomain_id = NULL")
	} else {
		query = query.Set("nvldomain_id = ?", *nvlDomainID)
	}

	result, err := query.Exec(ctx)
	if err != nil {
		return err
	}
	rowsAffected, err := result.RowsAffected()
	if err != nil {
		return err
	}
	if rowsAffected != 1 {
		return fmt.Errorf("update rack %s NVL domain affected %d rows", rackID, rowsAffected)
	}
	return nil
}

// GetListOfNVLDomains lists NVL domains matching the given criteria.
func (s *PostgresStore) GetListOfNVLDomains(
	ctx context.Context,
	info dbquery.StringQueryInfo,
	pagination *dbquery.Pagination,
	options ...nvldomain.ListOptions,
) ([]*nvldomain.NVLDomain, int32, error) {
	domains, total, err := model.GetListOfNVLDomains(
		ctx, s.pg.DB, info, pagination, options...,
	)
	if err != nil {
		return nil, 0, err
	}

	results := make([]*nvldomain.NVLDomain, 0, len(domains))
	for _, domainDao := range domains {
		results = append(results, dao.NVLDomainFrom(&domainDao))
	}

	return results, total, nil
}

// GetNVLDomain resolves typed internal or external domain identity.
func (s *PostgresStore) GetNVLDomain(ctx context.Context, id identifier.Identifier) (*nvldomain.NVLDomain, error) {
	domain, err := s.getNVLDomain(ctx, s.pg.DB, id)
	if err != nil {
		return nil, err
	}
	return dao.NVLDomainFrom(domain), nil
}

// GetRacksForNVLDomain retrieves all racks belonging to an NVL domain.
func (s *PostgresStore) GetRacksForNVLDomain(
	ctx context.Context,
	nvlDomainID identifier.Identifier,
	withComponents bool,
) ([]*rack.Rack, error) {
	if !nvlDomainID.ValidateAtLeastOne() {
		return nil, errors.GRPCErrorInvalidArgument(
			"nvl domain id, external id, or name is required",
		)
	}

	results := make([]*rack.Rack, 0)

	operation := func(ctx context.Context, tx bun.Tx) error {
		domainUUID := nvlDomainID.ID
		if domainUUID == uuid.Nil {
			nvlDomain, err := s.getNVLDomain(ctx, tx, nvlDomainID)
			if err != nil {
				return err
			}

			if nvlDomain == nil {
				return errors.GRPCErrorNotFound(
					fmt.Sprintf("nvl domain %+v", nvlDomainID),
				)
			}

			domainUUID = nvlDomain.ID
		}

		racks, err := model.GetRacksForNVLDomain(ctx, tx, domainUUID, withComponents)
		if err != nil {
			return err
		}

		results, err = s.racksFromDAOs(ctx, tx, racks)
		if err != nil {
			return err
		}

		return nil
	}

	if err := s.runInTx(ctx, operation); err != nil {
		return nil, err
	}

	return results, nil
}

// GetRacksForNVLDomains bounds database round trips independently of page size.
// Unknown or empty domains have no members; the caller owns domain existence.
func (s *PostgresStore) GetRacksForNVLDomains(ctx context.Context, domainIDs []uuid.UUID, withComponents bool) (map[uuid.UUID][]*rack.Rack, error) {
	results := make(map[uuid.UUID][]*rack.Rack)
	if len(domainIDs) == 0 {
		return results, nil
	}
	err := s.runInTx(ctx, func(ctx context.Context, tx bun.Tx) error {
		var rows []model.Rack
		query := tx.NewSelect().Model(&rows).Where("nvldomain_id IN (?)", bun.In(domainIDs)).Order("r.id ASC")
		if withComponents {
			query = query.Relation("Components").Relation("Components.BMCs")
		}
		if err := query.Scan(ctx); err != nil {
			return err
		}
		racks, err := s.racksFromDAOs(ctx, tx, rows)
		if err != nil {
			return err
		}
		for _, rack := range racks {
			results[rack.NVLDomainID] = append(results[rack.NVLDomainID], rack)
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	return results, nil
}

// Helper methods

func (s *PostgresStore) checkDBGetError(err error, info string) error {
	if !s.pg.GetErrorChecker().IsErrNoRows(err) {
		return errors.GRPCErrorInternal(err.Error())
	}

	if len(info) == 0 {
		return nil
	}

	return errors.GRPCErrorNotFound(fmt.Sprintf("%s is not found", info))
}

func (s *PostgresStore) runInTx(
	ctx context.Context,
	operation func(ctx context.Context, tx bun.Tx) error,
) error {
	if err := s.pg.RunInTx(ctx, operation); err != nil {
		if !errors.IsGRPCError(err) {
			err = errors.GRPCErrorInternal(err.Error())
		}
		return err
	}
	return nil
}

func (s *PostgresStore) getNVLDomain(
	ctx context.Context,
	idb bun.IDB,
	nvlDomainID identifier.Identifier,
) (*model.NVLDomain, error) {
	var nvlDomain model.NVLDomain

	if nvlDomainID.ID != uuid.Nil {
		nvlDomain.ID = nvlDomainID.ID
	} else if nvlDomainID.ExternalID != "" {
		nvlDomain.ExternalID = &nvlDomainID.ExternalID
	} else {
		nvlDomain.Name = nvlDomainID.Name
	}

	cur, err := nvlDomain.Get(ctx, idb)
	if err != nil {
		return nil, s.checkDBGetError(
			err,
			fmt.Sprintf("nvl domain %+v", nvlDomainID),
		)
	}

	return cur, nil
}

func (s *PostgresStore) getRack(
	ctx context.Context,
	idb bun.IDB,
	deviceInfo deviceinfo.DeviceInfo,
	withComponents bool,
) (*rack.Rack, error) {
	cur, err := s.getRackDao(ctx, idb, deviceInfo, withComponents)
	if err != nil {
		return nil, err
	}

	return s.rackFromDAO(ctx, idb, cur)
}

func (s *PostgresStore) rackFromDAO(
	ctx context.Context,
	idb bun.IDB,
	rackDAO *model.Rack,
) (*rack.Rack, error) {
	if rackDAO == nil {
		return nil, nil
	}

	racks, err := s.racksFromDAOs(ctx, idb, []model.Rack{*rackDAO})
	if err != nil {
		return nil, err
	}
	return racks[0], nil
}

// racksFromDAOs converts racks and derives their operation statuses with one
// bulk component-status read. The derivation is independent of whether the
// caller requested component expansion.
func (s *PostgresStore) racksFromDAOs(
	ctx context.Context,
	idb bun.IDB,
	rackDAOs []model.Rack,
) ([]*rack.Rack, error) {
	rackIDs := make([]uuid.UUID, 0, len(rackDAOs))
	for i := range rackDAOs {
		rackIDs = append(rackIDs, rackDAOs[i].ID)
	}

	counts, err := model.GetRackOperationStatusCounts(ctx, idb, rackIDs)
	if err != nil {
		return nil, errors.GRPCErrorInternal(err.Error())
	}

	results := make([]*rack.Rack, 0, len(rackDAOs))
	domainIDs := make([]uuid.UUID, 0, len(rackDAOs))
	for _, row := range rackDAOs {
		if row.NVLDomainID != uuid.Nil {
			domainIDs = append(domainIDs, row.NVLDomainID)
		}
	}
	domainsByID := make(map[uuid.UUID]*model.NVLDomain)
	if len(domainIDs) > 0 {
		var domains []model.NVLDomain
		err = idb.NewSelect().Model(&domains).Where("id IN (?)", bun.In(domainIDs)).Scan(ctx)
		if err != nil {
			return nil, err
		}
		for i := range domains {
			domainsByID[domains[i].ID] = &domains[i]
		}
	}
	for i := range rackDAOs {
		rackDAOs[i].NVLDomain = domainsByID[rackDAOs[i].NVLDomainID]
		converted := dao.RackFrom(&rackDAOs[i])
		trayCounts := counts[rackDAOs[i].ID]
		converted.OperationStatus = trayCounts.Phase()
		converted.OperationStatusDetails = &types.RackOperationStatusDetails{TrayCountsByType: trayCounts}
		results = append(results, converted)
	}
	return results, nil
}

func (s *PostgresStore) getComponent(
	ctx context.Context,
	idb bun.IDB,
	deviceInfo deviceinfo.DeviceInfo,
) (*component.Component, error) {
	infoMsg := deviceInfo.InfoMsg("component", deviceInfo.ID != uuid.Nil)

	c := component.New(devicetypes.ComponentTypeUnknown, &deviceInfo, "", nil)
	cur, err := dao.ComponentTo(&c, uuid.Nil).Get(ctx, idb)
	if err != nil {
		return nil, s.checkDBGetError(err, infoMsg)
	}

	return dao.ComponentFrom(*cur), nil
}

func (s *PostgresStore) getRackDao(
	ctx context.Context,
	idb bun.IDB,
	deviceInfo deviceinfo.DeviceInfo,
	withComponents bool,
) (*model.Rack, error) {
	infoMsg := deviceInfo.InfoMsg("rack", deviceInfo.ID != uuid.Nil)

	r := &model.Rack{
		ID:           deviceInfo.ID,
		Manufacturer: deviceInfo.Manufacturer,
		SerialNumber: deviceInfo.SerialNumber,
	}

	cur, err := r.Get(ctx, idb, withComponents)
	if err != nil {
		return nil, s.checkDBGetError(err, infoMsg)
	}

	return cur, nil
}

// Rack patch helpers

type rackPatchInfo struct {
	ctx         context.Context
	tx          bun.Tx
	cdao        *model.Rack
	ndao        *model.Rack
	opReport    *rackopreport.RackOpReport
	compIDToDao map[uuid.UUID]*model.Component
}

func (s *PostgresStore) buildRackPatchInfo(
	ctx context.Context,
	tx bun.Tx,
	r *rack.Rack,
) (*rackPatchInfo, error) {
	curDao, err := s.getRackDao(ctx, tx, r.Info, len(r.Components) > 0)
	if err != nil {
		log.Debug().Msgf("failed to get current rack: %s", err.Error())
		if nerr := s.checkDBGetError(err, ""); nerr != nil {
			return nil, nerr
		}

		if curDao != nil {
			panic("Don't expect the rack to be found")
		}
	}

	compIDToDao := make(map[uuid.UUID]*model.Component)
	compSerialToDao := make(map[deviceinfo.SerialInfo]*model.Component)

	if curDao != nil {
		for _, compDao := range curDao.Components {
			compIDToDao[compDao.ID] = &compDao
			compSerialToDao[compDao.SerialInfo()] = &compDao
		}

		r.Info.ID = curDao.ID
		for i, c := range r.Components {
			var cdao *model.Component
			if c.Info.ID != uuid.Nil {
				cdao = compIDToDao[c.Info.ID]
			} else {
				cdao = compSerialToDao[c.Info.GetSerialInfo()]
			}

			if cdao != nil {
				r.Components[i].Info.ID = cdao.ID
			} else {
				r.Components[i].Info.ID = uuid.New()
			}
		}
	}

	return &rackPatchInfo{
		ctx:         ctx,
		tx:          tx,
		cdao:        curDao,
		ndao:        dao.RackTo(r),
		opReport:    rackopreport.New(r.Info.ID, r.Info.GetSerialInfo()),
		compIDToDao: compIDToDao,
	}, nil
}

func (pi *rackPatchInfo) patch() error {
	if pi.isInvalid() {
		panic("unexpected invalid rackPatchInfo")
	}

	if pi.cdao == nil {
		pi.opReport.UpdateReport("NoExistingRack")
		return nil
	}

	for _, nc := range pi.ndao.Components {
		if nc.ID == uuid.Nil {
			panic("unexpected component with no ID")
		}

		err := pi.patchComponent(&nc, pi.compIDToDao[nc.ID])
		if err != nil {
			log.Debug().Msgf("failed to patch component: %s", err.Error())
			return err
		}
	}

	pr := pi.ndao.BuildColumnPatch(pi.cdao)
	if pr != nil {
		err := pr.Patch(pi.ctx, pi.tx)
		if err != nil {
			log.Debug().Msgf("failed to patch rack: %s", err.Error())
			return err
		}

		pi.opReport.UpdateReport("Patched")
	} else {
		pi.opReport.UpdateReport("NoChange")
	}

	return nil
}

func (pi *rackPatchInfo) patchComponent(
	nc *model.Component,
	cc *model.Component,
) error {
	if nc == nil {
		panic("don't expect the input component to be nil")
	}

	if cc == nil {
		if nc.InvalidType() {
			pi.opReport.UpdateCompReport(nc.ID, nc.SerialInfo(), "InvalidType")
			return nil
		}

		if err := nc.Create(pi.ctx, pi.tx); err != nil {
			return errors.GRPCErrorInternal(err.Error())
		}

		pi.opReport.UpdateCompReport(nc.ID, nc.SerialInfo(), "Added")
	} else {
		pc := nc.BuildColumnPatch(cc)
		if pc != nil {
			err := pc.Patch(pi.ctx, pi.tx)
			if err != nil {
				log.Debug().Msgf("failed to patch component: %s", err.Error())
				return err
			}

			pi.opReport.UpdateCompReport(nc.ID, nc.SerialInfo(), "Patched")
		} else {
			pi.opReport.UpdateCompReport(nc.ID, nc.SerialInfo(), "NoChange")
		}
	}

	bmcsByMac := make(map[string]*model.BMC)
	if cc != nil {
		for _, bd := range cc.BMCs {
			bmcsByMac[bd.MacAddress] = &bd
		}
	}

	for _, nb := range nc.BMCs {
		var op string

		if cb := bmcsByMac[nb.MacAddress]; cb != nil {
			if pb := nb.BuildPatch(cb); pb != nil {
				if err := pb.Patch(pi.ctx, pi.tx); err != nil {
					log.Debug().Msgf("failed to patch bmc: %s", err.Error())
					return err
				}

				op = "Patched"
			} else {
				op = "NoChange"
			}
		} else {
			if nb.InvalidType() {
				op = "InvalidType"
			} else {
				if err := nb.Create(pi.ctx, pi.tx); err != nil {
					log.Debug().Msgf("failed to create bmc: %s", err.Error())
					return err
				}
				op = "Added"
			}
		}

		pi.opReport.UpdateBMCReport(nc.ID, nc.SerialInfo(), nb.MacAddress, op)
	}

	return nil
}

func (pi *rackPatchInfo) isInvalid() bool {
	return pi == nil || pi.ndao == nil || pi.opReport == nil || pi.compIDToDao == nil
}

// AddComponent creates a single component (with BMCs) in the database and returns its UUID.
func (s *PostgresStore) AddComponent(ctx context.Context, comp *component.Component) (uuid.UUID, error) {
	compDAO := dao.ComponentTo(comp, comp.RackID)

	operation := func(ctx context.Context, tx bun.Tx) error {
		if err := compDAO.Create(ctx, tx); err != nil {
			return err
		}
		for _, bmcDAO := range compDAO.BMCs {
			if err := bmcDAO.Create(ctx, tx); err != nil {
				return err
			}
		}
		return nil
	}

	if err := s.runInTx(ctx, operation); err != nil {
		return uuid.Nil, err
	}
	return compDAO.ID, nil
}

// PatchComponent updates a single component's fields and reconciles BMCs in the database.
func (s *PostgresStore) PatchComponent(ctx context.Context, patch ComponentPatch) error {
	componentPatch := model.ComponentPatch{
		ID:              patch.ID,
		FirmwareVersion: patch.FirmwareVersion,
		RackID:          patch.RackID,
		SlotID:          patch.SlotID,
		TrayIndex:       patch.TrayIndex,
		HostID:          patch.HostID,
	}
	if patch.Description != nil {
		description := commonutils.JSONStringToMap("description", *patch.Description)
		componentPatch.Description = &description
	}

	componentDAO := &model.Component{ID: patch.ID}
	for _, bmcType := range devicetypes.BMCTypes() {
		bmcs := patch.BMCsByType[bmcType]
		for i := range bmcs {
			componentDAO.BMCs = append(componentDAO.BMCs, *dao.BMCTo(bmcType, &bmcs[i], componentDAO))
		}
	}

	operation := func(ctx context.Context, tx bun.Tx) error {
		err := componentPatch.Patch(ctx, tx)
		if err != nil {
			return err
		}

		if len(componentDAO.BMCs) == 0 {
			return nil
		}

		// Load existing BMCs for this component
		var existingBMCs []model.BMC
		if err := tx.NewSelect().Model(&existingBMCs).
			Where("component_id = ?", componentDAO.ID).Scan(ctx); err != nil {
			return err
		}

		bmcsByMac := make(map[string]*model.BMC, len(existingBMCs))
		for i := range existingBMCs {
			bmcsByMac[existingBMCs[i].MacAddress] = &existingBMCs[i]
		}

		for i := range componentDAO.BMCs {
			nb := &componentDAO.BMCs[i]
			if cb, ok := bmcsByMac[nb.MacAddress]; ok {
				if pb := nb.BuildPatch(cb); pb != nil {
					if err := pb.Patch(ctx, tx); err != nil {
						return err
					}
				}
			} else {
				if !nb.InvalidType() {
					if err := nb.Create(ctx, tx); err != nil {
						return err
					}
				}
			}
		}

		return nil
	}

	return s.runInTx(ctx, operation)
}

// DeleteRack soft-deletes a rack and its components and removes its event-rule
// bindings in a single transaction.
func (s *PostgresStore) DeleteRack(ctx context.Context, id uuid.UUID) error {
	operation := func(ctx context.Context, tx bun.Tx) error {
		rackDAO := &model.Rack{ID: id}
		_, err := rackDAO.Get(ctx, tx, false)
		if err != nil {
			return s.checkDBGetError(err, fmt.Sprintf("rack %s", id))
		}

		// Soft-delete all components belonging to this rack.
		_, err = tx.NewDelete().Model((*model.Component)(nil)).
			Where("rack_id = ?", id).
			Exec(ctx)
		if err != nil {
			return err
		}

		err = rackDAO.Delete(ctx, tx)
		if err != nil {
			return err
		}
		return model.DeleteEventRuleBindingsForRack(ctx, tx, id)
	}
	return s.runInTx(ctx, operation)
}

// PurgeRack permanently removes a soft-deleted rack and its components.
func (s *PostgresStore) PurgeRack(ctx context.Context, id uuid.UUID) error {
	operation := func(ctx context.Context, tx bun.Tx) error {
		rackDAO := &model.Rack{ID: id}
		var r model.Rack
		err := tx.NewSelect().Model(&r).Where("r.id = ?", id).
			WhereAllWithDeleted().For("UPDATE").Scan(ctx)
		if err != nil {
			return s.checkDBGetError(err, fmt.Sprintf("rack %s", id))
		}
		if r.DeletedAt == nil {
			return errors.GRPCErrorPreconditionFailed(
				fmt.Sprintf("rack %s is not soft-deleted; call DeleteRack first", id))
		}

		// Hard-delete all components (including already soft-deleted ones).
		_, err = tx.NewDelete().Model((*model.Component)(nil)).
			Where("rack_id = ?", id).
			ForceDelete().
			Exec(ctx)
		if err != nil {
			return err
		}

		err = model.DeleteEventRuleBindingsForRack(ctx, tx, id)
		if err != nil {
			return err
		}
		return rackDAO.ForceDelete(ctx, tx)
	}
	return s.runInTx(ctx, operation)
}

// DeleteComponent soft-deletes a component by UUID.
func (s *PostgresStore) DeleteComponent(ctx context.Context, id uuid.UUID) error {
	compDAO := &model.Component{ID: id}
	return compDAO.Delete(ctx, s.pg.DB)
}

// PurgeComponent permanently removes a soft-deleted component.
func (s *PostgresStore) PurgeComponent(ctx context.Context, id uuid.UUID) error {
	compDAO := &model.Component{ID: id}
	c, err := compDAO.GetIncludingDeleted(ctx, s.pg.DB)
	if err != nil {
		return s.checkDBGetError(err, fmt.Sprintf("component %s", id))
	}
	if c.DeletedAt == nil {
		return errors.GRPCErrorPreconditionFailed(
			fmt.Sprintf("component %s is not soft-deleted; call DeleteComponent first", id))
	}
	return compDAO.ForceDelete(ctx, s.pg.DB)
}

// GetDriftsByComponentIDs retrieves drift records for the given component UUIDs.
func (s *PostgresStore) GetDriftsByComponentIDs(ctx context.Context, componentIDs []uuid.UUID) ([]ComponentDrift, error) {
	drifts, err := model.GetDriftsByComponentIDs(ctx, s.pg.DB, componentIDs)
	if err != nil {
		return nil, err
	}
	return convertDriftsFromModel(drifts), nil
}

// GetAllDrifts retrieves all drift records.
func (s *PostgresStore) GetAllDrifts(ctx context.Context) ([]ComponentDrift, error) {
	drifts, err := model.GetAllDrifts(ctx, s.pg.DB)
	if err != nil {
		return nil, err
	}
	return convertDriftsFromModel(drifts), nil
}

// convertDriftsFromModel converts model-layer drift records to store-layer ones.
func convertDriftsFromModel(drifts []model.ComponentDrift) []ComponentDrift {
	result := make([]ComponentDrift, 0, len(drifts))
	for _, d := range drifts {
		fieldDiffs := make([]FieldDiff, 0, len(d.Diffs))
		for _, fd := range d.Diffs {
			fieldDiffs = append(fieldDiffs, FieldDiff{
				FieldName:     fd.FieldName,
				ExpectedValue: fd.ExpectedValue,
				ActualValue:   fd.ActualValue,
			})
		}
		result = append(result, ComponentDrift{
			ID:            d.ID,
			ComponentID:   d.ComponentID,
			ExternalID:    d.ExternalID,
			ComponentType: d.ComponentType,
			DriftType:     string(d.DriftType),
			Diffs:         fieldDiffs,
			CheckedAt:     d.CheckedAt,
		})
	}
	return result
}
