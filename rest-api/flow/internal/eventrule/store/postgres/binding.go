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
	"github.com/google/uuid"
	"github.com/uptrace/bun"
)

// Unbind checks and deletes an assignment while holding the same scope lock as
// binding writers, so replacement cannot occur between the comparison and delete.
func (s *Store) Unbind(
	ctx context.Context,
	eventType eventrule.Type,
	scope eventrule.Scope,
	expectedRuleID uuid.UUID,
	expectedRevision int64,
) error {
	if expectedRevision < 0 {
		return fmt.Errorf("%w: expected revision must not be negative", eventrule.ErrInvalidRuleInput)
	}
	err := eventType.Validate()
	if err != nil {
		return err
	}
	err = scope.Validate()
	if err != nil {
		return err
	}
	return s.runInTx(ctx, func(ctx context.Context, tx bun.Tx) error {
		_, err := tx.ExecContext(ctx, "SELECT pg_advisory_xact_lock(hashtextextended(?, 0))", scopeLockKey(eventType, scope))
		if err != nil {
			return err
		}

		binding, err := bindingForScope(ctx, tx, eventType, scope)
		if err != nil {
			return err
		}

		if binding == nil {
			return eventrule.ErrBindingNotFound
		}
		if expectedRevision > 0 && binding.Revision != expectedRevision {
			return eventrule.ErrBindingRevisionMismatch
		}
		if expectedRuleID != uuid.Nil && binding.RuleID != expectedRuleID {
			return eventrule.ErrBindingRuleMismatch
		}

		// Match the version we read even without a caller revision: inventory
		// cleanup can remove it and another scope can reuse its UUID and policy.
		result, err := tx.NewDelete().Model((*dbmodel.EventRuleBinding)(nil)).
			Where("id = ?", binding.ID).
			Where("rule_id = ?", binding.RuleID).
			Where("revision = ?", binding.Revision).
			Exec(ctx)
		if err != nil {
			return err
		}

		deleted, err := result.RowsAffected()
		if err != nil {
			return err
		}
		// Policy cascades and Rack cleanup do not take the scope lock. If they
		// remove the validated assignment, report its absence even if another
		// assignment has since reused the UUID.
		if deleted == 0 {
			return eventrule.ErrBindingNotFound
		}

		return nil
	})
}

// GetForScope returns the binding for an event type and scope.
func (s *Store) GetForScope(
	ctx context.Context,
	eventType eventrule.Type,
	scope eventrule.Scope,
) (*eventrule.Binding, error) {
	if err := eventType.Validate(); err != nil {
		return nil, err
	}
	if err := scope.Validate(); err != nil {
		return nil, err
	}

	return bindingForScope(ctx, s.pg.DB, eventType, scope)
}

func bindingForScope(
	ctx context.Context,
	db bun.IDB,
	eventType eventrule.Type,
	scope eventrule.Scope,
) (*eventrule.Binding, error) {
	var record dbmodel.EventRuleBinding
	query := db.NewSelect().
		Model(&record).
		Where("erb.event_type = ?", string(eventType)).
		Where("erb.scope_type = ?", string(scope.Type))

	if scope.Type == eventrule.ScopeTypeSite {
		query = query.Where("erb.scope_id IS NULL")
	} else {
		query = query.Where("erb.scope_id = ?", scope.ID)
	}

	err := query.Scan(ctx)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}

	return converterdao.EventRuleBindingFrom(&record)
}

// Bind creates or replaces an explicit assignment, serialized with policy deletion.
func (s *Store) Bind(ctx context.Context, binding eventrule.Binding, expectedRevision int64) (*eventrule.Binding, bool, error) {
	if expectedRevision < 0 {
		return nil, false, fmt.Errorf("%w: expected revision must not be negative", eventrule.ErrInvalidRuleInput)
	}
	err := binding.Validate()
	if err != nil {
		return nil, false, err
	}
	var result *eventrule.Binding
	var created bool
	err = s.runInTx(ctx, func(ctx context.Context, tx bun.Tx) error {
		err := lockBindingRack(ctx, tx, binding.Scope)
		if err != nil {
			return err
		}
		// Lock the slot before its occupant, matching override writers' lock order.
		_, err = tx.ExecContext(ctx, "SELECT pg_advisory_xact_lock(hashtextextended(?, 0))", scopeLockKey(binding.EventType, binding.Scope))
		if err != nil {
			return err
		}
		var rule dbmodel.EventRule
		err = tx.NewSelect().Model(&rule).Where("er.id = ?", binding.RuleID).For("UPDATE").Scan(ctx)
		if errors.Is(err, sql.ErrNoRows) {
			return eventrule.ErrRuleNotFound
		}
		if err != nil {
			return err
		}
		if rule.EventType != string(binding.EventType) {
			return fmt.Errorf("%w: policy event type does not match binding", eventrule.ErrInvalidRuleInput)
		}
		existing, err := bindingForScope(ctx, tx, binding.EventType, binding.Scope)
		if err != nil {
			return err
		}
		if existing != nil {
			// An occupied slot requires its current revision, including when
			// the caller requests the policy that is already assigned.
			if existing.Revision != expectedRevision {
				return eventrule.ErrBindingRevisionMismatch
			}
			if existing.RuleID == binding.RuleID {
				// Preserve the revision and timestamps for a matching no-op.
				result = existing
				return nil
			}
			now, err := s.timestamp(ctx, tx)
			if err != nil {
				return err
			}
			// Preserve the binding UUID and advance its revision so requests
			// based on the previous assignment can no longer replace it.
			// Match the validated revision as well: a cascade can remove the
			// binding and another scope can reuse its UUID with a new revision.
			err = tx.NewUpdate().Model((*dbmodel.EventRuleBinding)(nil)).Set("rule_id = ?", binding.RuleID).Set("updated_at = ?", now).
				Set("revision = nextval('event_rule_binding_revision_seq')").Where("id = ?", existing.ID).
				Where("revision = ?", expectedRevision).Returning("revision").Scan(ctx, &existing.Revision)
			// The destination policy lock does not block a cascade deleting the
			// current policy's binding after our revision check. Its removal is
			// a stale binding revision, including when its UUID has been reused.
			if errors.Is(err, sql.ErrNoRows) {
				return eventrule.ErrBindingRevisionMismatch
			}
			if err != nil {
				return err
			}
			existing.RuleID = binding.RuleID
			result = existing
		} else {
			// An empty slot accepts only creation, without an expected revision.
			// A supplied revision refers to an assignment that no longer exists.
			if expectedRevision > 0 {
				return eventrule.ErrBindingRevisionMismatch
			}
			now, err := s.timestamp(ctx, tx)
			if err != nil {
				return err
			}
			record, err := converterdao.EventRuleBindingTo(binding, now, now)
			if err != nil {
				return err
			}
			err = tx.NewInsert().Model(record).ExcludeColumn("revision").Returning("revision").Scan(ctx, &binding.Revision)
			if err != nil {
				return err
			}
			result = &binding
			created = true
		}
		return nil
	})
	if err != nil {
		return nil, false, err
	}
	return result, created, nil
}

// ListBindings includes disabled policies' references and orders before slicing.
func (s *Store) ListBindings(ctx context.Context, request eventrule.BindingListRequest) ([]eventrule.Binding, int, error) {
	err := request.Validate()
	if err != nil {
		return nil, 0, err
	}
	var records []dbmodel.EventRuleBinding
	var total int
	// Keep the count and page in one snapshot even when bindings change between
	// statements. READ COMMITTED would give each statement its own snapshot.
	err = s.pg.DB.RunInTx(ctx, &sql.TxOptions{
		Isolation: sql.LevelRepeatableRead,
		ReadOnly:  true,
	}, func(ctx context.Context, tx bun.Tx) error {
		query := tx.NewSelect().Model(&records)
		if request.RuleID != uuid.Nil {
			query = query.Where("erb.rule_id = ?", request.RuleID)
		}
		if request.EventType != "" {
			query = query.Where("erb.event_type = ?", string(request.EventType))
		}
		if request.ScopeType != "" {
			query = query.Where("erb.scope_type = ?", string(request.ScopeType))
		}
		if request.RackID != uuid.Nil {
			query = query.Where("erb.scope_type = ? AND erb.scope_id = ?", string(eventrule.ScopeTypeRack), request.RackID)
		}
		count, err := query.Count(ctx)
		if err != nil {
			return err
		}
		total = count
		return query.
			OrderExpr("CASE WHEN erb.scope_type = 'site' THEN 0 ELSE 1 END, erb.scope_id ASC, erb.event_type ASC, erb.id ASC").
			Offset(request.Offset).
			Limit(request.Limit).
			Scan(ctx)
	})
	if err != nil {
		return nil, 0, err
	}
	result := make([]eventrule.Binding, 0, len(records))
	for i := range records {
		value, err := converterdao.EventRuleBindingFrom(&records[i])
		if err != nil {
			return nil, 0, err
		}
		result = append(result, *value)
	}
	return result, total, nil
}

func scopeLockKey(eventType eventrule.Type, scope eventrule.Scope) string {
	return fmt.Sprintf("%s/%s/%s", eventType, scope.Type, scope.ID)
}

// lockBindingRack admits bindings only while their rack is active. Take this lock
// before policy or binding locks: rack removal locks the row before its cleanup.
func lockBindingRack(ctx context.Context, tx bun.Tx, scope eventrule.Scope) error {
	if scope.Type != eventrule.ScopeTypeRack {
		return nil
	}
	var id uuid.UUID
	err := tx.NewSelect().Model((*dbmodel.Rack)(nil)).Column("id").
		Where("r.id = ?", scope.ID).For("SHARE").Scan(ctx, &id)
	if errors.Is(err, sql.ErrNoRows) {
		return fmt.Errorf("%w: rack %s does not exist", eventrule.ErrRuleTargetNotFound, scope.ID)
	}
	if err != nil {
		return fmt.Errorf("lock event rule binding rack %s: %w", scope.ID, err)
	}
	return nil
}
