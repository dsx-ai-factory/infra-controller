// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package postgres

import (
	"context"
	"database/sql"
	"errors"
	"fmt"

	converterdao "github.com/NVIDIA/infra-controller/rest-api/flow/internal/converter/dao"
	dbmodel "github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	eventrulecodec "github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/codec"
	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/uptrace/bun"
)

// GetByID returns one persisted rule.
func (s *Store) GetByID(
	ctx context.Context,
	id uuid.UUID,
) (*eventrule.Rule, error) {
	var record dbmodel.EventRule
	err := s.pg.DB.NewSelect().
		Model(&record).
		Where("er.id = ?", id).
		Scan(ctx)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, fmt.Errorf("%w: %s", eventrule.ErrRuleNotFound, id)
	}
	if err != nil {
		return nil, err
	}

	return converterdao.EventRuleFrom(&record)
}

// List returns persisted rules matching the filter in stable ID order.
func (s *Store) List(
	ctx context.Context,
	request eventrule.RuleListRequest,
) (eventrule.RuleListPage, error) {
	if err := request.Validate(); err != nil {
		return eventrule.RuleListPage{}, err
	}

	var total int
	var records []dbmodel.EventRule
	// Count and page must share a snapshot, including binding-based eligibility.
	// READ COMMITTED would take a new snapshot for each statement.
	err := s.pg.DB.RunInTx(ctx, &sql.TxOptions{
		Isolation: sql.LevelRepeatableRead,
		ReadOnly:  true,
	}, func(ctx context.Context, tx bun.Tx) error {
		countQuery := eventRuleListQuery(
			tx.NewSelect().Model((*dbmodel.EventRule)(nil)),
			request.Filter,
		)
		count, err := countQuery.Count(ctx)
		if err != nil {
			return err
		}
		total = count

		query := eventRuleListQuery(tx.NewSelect().Model(&records), request.Filter)
		return query.
			OrderExpr("er.id ASC").
			Offset(request.Offset).
			Limit(request.Limit).
			Scan(ctx)
	})
	if err != nil {
		return eventrule.RuleListPage{}, err
	}

	rules := make([]*eventrule.Rule, len(records))
	for i := range records {
		rule, err := converterdao.EventRuleFrom(&records[i])
		if err != nil {
			return eventrule.RuleListPage{}, err
		}

		rules[i] = rule
	}

	return eventrule.RuleListPage{Rules: rules, Total: total}, nil
}

func eventRuleListQuery(
	query *bun.SelectQuery,
	filter eventrule.RuleFilter,
) *bun.SelectQuery {
	if filter.Name != nil {
		query = query.Where("er.name = ?", *filter.Name)
	}
	if filter.EventType != nil {
		query = query.Where("er.event_type = ?", string(*filter.EventType))
	}
	if filter.Bound != nil {
		predicate := "EXISTS (SELECT 1 FROM event_rule_bindings AS binding WHERE binding.rule_id = er.id)"
		if !*filter.Bound {
			predicate = "NOT " + predicate
		}
		query = query.Where(predicate)
	}
	if filter.Enabled != nil {
		query = query.Where("er.enabled = ?", *filter.Enabled)
	}

	return query
}

// Create stores a new persisted rule using database-owned timestamps.
func (s *Store) Create(
	ctx context.Context,
	rule *eventrule.Rule,
) (*eventrule.Rule, error) {
	if rule == nil {
		return nil, fmt.Errorf("event rule is nil")
	}

	record, err := converterdao.EventRuleTo(rule)
	if err != nil {
		return nil, err
	}

	// READ COMMITTED lets the lookup see a conflicting insertion that committed
	// while INSERT waited. Lock the existing row while capturing its identity.
	err = s.pg.DB.RunInTx(ctx, &sql.TxOptions{Isolation: sql.LevelReadCommitted}, func(ctx context.Context, tx bun.Tx) error {
		// A concurrent deletion can release the name before the lookup. Retry the
		// insertion within this transaction, bounded to avoid starving the caller.
		for range 3 {
			insertErr := tx.NewInsert().Model(record).
				Column("id", "name", "description", "enabled", "event_type", "policy").
				On("CONFLICT (name) DO NOTHING").Returning("?Columns").Scan(ctx)
			if insertErr == nil {
				return nil
			}
			if !errors.Is(insertErr, sql.ErrNoRows) {
				return fmt.Errorf("insert event rule: %w", insertErr)
			}
			var existing dbmodel.EventRule
			lookupErr := tx.NewSelect().Model(&existing).Column("id", "name").
				Where("er.name = ?", rule.Name).For("KEY SHARE").Scan(ctx)
			if errors.Is(lookupErr, sql.ErrNoRows) {
				continue
			}
			if lookupErr != nil {
				return fmt.Errorf("lookup conflicting event rule: %w", lookupErr)
			}
			return &eventrule.RuleNameConflictError{ID: existing.ID, Name: existing.Name}
		}
		return fmt.Errorf("event rule creation could not resolve concurrent name changes")
	})
	if err != nil {
		return nil, fmt.Errorf("create event rule: %w", err)
	}
	return converterdao.EventRuleFrom(record)
}

// UpdateMetadata replaces descriptive fields without changing bindings.
func (s *Store) UpdateMetadata(ctx context.Context, id uuid.UUID, metadata eventrule.RuleMetadata) (*eventrule.Rule, error) {
	err := metadata.Validate()
	if err != nil {
		return nil, err
	}
	return s.updateRule(ctx, id, "name = ?, description = ?", metadata.Name, metadata.Description)
}

// ReplaceActions replaces the complete action list without changing bindings.
func (s *Store) ReplaceActions(ctx context.Context, id uuid.UUID, actions []eventrule.Action) (*eventrule.Rule, error) {
	if len(actions) == 0 {
		return nil, fmt.Errorf("actions are required")
	}
	err := eventrule.ValidateActions(actions)
	if err != nil {
		return nil, err
	}
	policy, err := eventrulecodec.MarshalPolicy(eventrule.Policy{Actions: eventrule.CloneActions(actions)})
	if err != nil {
		return nil, fmt.Errorf("encode updated event rule actions: %w", err)
	}
	return s.updateRule(ctx, id, "policy = ?", policy)
}

// updateRule returns the row from the UPDATE itself, before a later writer can replace it.
func (s *Store) updateRule(ctx context.Context, id uuid.UUID, assignment string, args ...any) (*eventrule.Rule, error) {
	now, err := s.timestamp(ctx, s.pg.DB)
	if err != nil {
		return nil, fmt.Errorf("read event rule update timestamp: %w", err)
	}
	var record dbmodel.EventRule
	err = s.pg.DB.NewUpdate().Model(&record).
		Set(assignment, args...).Set("updated_at = ?", now).
		Where("id = ?", id).Returning("?Columns").Scan(ctx)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, fmt.Errorf("%w: %s", eventrule.ErrRuleNotFound, id)
	}
	var conflict *pgconn.PgError
	if errors.As(err, &conflict) && conflict.Code == "23505" && conflict.ConstraintName == "event_rules_name_key" {
		return nil, fmt.Errorf("%w: %w", eventrule.ErrRuleNameConflict, err)
	}
	if err != nil {
		return nil, fmt.Errorf("update event rule: %w", err)
	}
	return converterdao.EventRuleFrom(&record)
}

// Delete locks the parent just as binding writers do, preventing check/delete races.
func (s *Store) Delete(ctx context.Context, id uuid.UUID) error {
	return s.runInTx(ctx, func(ctx context.Context, tx bun.Tx) error {
		var rule dbmodel.EventRule
		err := tx.NewSelect().Model(&rule).Where("er.id = ?", id).For("UPDATE").Scan(ctx)
		if errors.Is(err, sql.ErrNoRows) {
			return eventrule.ErrRuleNotFound
		}
		if err != nil {
			return err
		}
		bound, err := tx.NewSelect().Model((*dbmodel.EventRuleBinding)(nil)).Where("erb.rule_id = ?", id).Exists(ctx)
		if err != nil {
			return err
		}
		if bound {
			return fmt.Errorf("%w: policy still has bindings", eventrule.ErrBindingConflict)
		}
		_, err = tx.NewDelete().Model((*dbmodel.EventRule)(nil)).Where("id = ?", id).Exec(ctx)
		return err
	})
}

// SetEnabled returns the policy snapshot read or written by its transaction.
func (s *Store) SetEnabled(
	ctx context.Context,
	id uuid.UUID,
	enabled bool,
) (*eventrule.Rule, error) {
	var snapshot *eventrule.Rule
	err := s.runInTx(ctx, func(ctx context.Context, tx bun.Tx) error {
		var rule dbmodel.EventRule
		err := tx.NewSelect().
			Model(&rule).
			Where("er.id = ?", id).
			For("UPDATE").
			Scan(ctx)
		if errors.Is(err, sql.ErrNoRows) {
			return fmt.Errorf("%w: %s", eventrule.ErrRuleNotFound, id)
		}
		if err != nil {
			return err
		}
		if rule.Enabled != enabled {
			now, err := s.timestamp(ctx, tx)
			if err != nil {
				return err
			}
			err = tx.NewUpdate().
				Model(&rule).
				Set("enabled = ?", enabled).
				Set("updated_at = ?", now).
				Where("id = ?", id).
				Returning("?Columns").
				Scan(ctx)
			if err != nil {
				return err
			}
		}

		snapshot, err = converterdao.EventRuleFrom(&rule)
		return err
	})
	if err != nil {
		return nil, err
	}
	return snapshot, nil
}
