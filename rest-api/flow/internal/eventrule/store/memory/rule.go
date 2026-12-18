// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package memory

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"slices"
	"time"

	converterdao "github.com/NVIDIA/infra-controller/rest-api/flow/internal/converter/dao"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	"github.com/google/uuid"
)

// GetByID returns one persisted rule.
func (s *Store) GetByID(_ context.Context, id uuid.UUID) (*eventrule.Rule, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()

	persisted, ok := s.rules[id]
	if !ok {
		return nil, fmt.Errorf("%w: %s", eventrule.ErrRuleNotFound, id)
	}
	return converterdao.EventRuleFrom(&persisted)
}

// List returns persisted rules matching the filter.
func (s *Store) List(
	_ context.Context,
	request eventrule.RuleListRequest,
) (eventrule.RuleListPage, error) {
	if err := request.Validate(); err != nil {
		return eventrule.RuleListPage{}, err
	}

	s.mu.RLock()
	defer s.mu.RUnlock()

	var boundRuleIDs map[uuid.UUID]struct{}
	if request.Filter.Bound != nil {
		boundRuleIDs = make(map[uuid.UUID]struct{})
		for _, binding := range s.bindings {
			boundRuleIDs[binding.RuleID] = struct{}{}
		}
	}
	rules := make([]*eventrule.Rule, 0, len(s.rules))
	for _, persisted := range s.rules {
		rule, err := converterdao.EventRuleFrom(&persisted)
		if err != nil {
			return eventrule.RuleListPage{}, err
		}
		if request.Filter.Bound != nil {
			_, bound := boundRuleIDs[rule.ID]
			if *request.Filter.Bound != bound {
				continue
			}
		}
		if request.Filter.Matches(rule) {
			rules = append(rules, rule)
		}
	}
	slices.SortFunc(rules, func(a, b *eventrule.Rule) int {
		return bytes.Compare(a.ID[:], b.ID[:])
	})

	total := len(rules)
	if request.Offset >= total {
		return eventrule.RuleListPage{Total: total}, nil
	}

	end := request.Offset + min(request.Limit, total-request.Offset)
	return eventrule.RuleListPage{
		Rules: rules[request.Offset:end],
		Total: total,
	}, nil
}

// Create stores a new persisted rule.
func (s *Store) Create(
	_ context.Context,
	rule *eventrule.Rule,
) (*eventrule.Rule, error) {
	if rule == nil {
		return nil, errors.New("event rule is nil")
	}

	s.mu.Lock()
	defer s.mu.Unlock()

	if _, ok := s.rules[rule.ID]; ok {
		return nil, fmt.Errorf("event rule %s already exists", rule.ID)
	}
	canonical := rule.Clone()
	now := s.now().UTC()
	canonical.CreatedAt = now
	canonical.UpdatedAt = now
	persisted, err := converterdao.EventRuleTo(&canonical)
	if err != nil {
		return nil, err
	}
	for _, existing := range s.rules {
		if existing.Name == canonical.Name {
			return nil, &eventrule.RuleNameConflictError{ID: existing.ID, Name: existing.Name}
		}
	}
	s.rules[canonical.ID] = *persisted
	return &canonical, nil
}

// Update applies mutable fields and returns an independent snapshot under the lock.
func (s *Store) Update(_ context.Context, id uuid.UUID, update eventrule.RuleUpdate) (*eventrule.Rule, error) {
	err := update.Validate()
	if err != nil {
		return nil, fmt.Errorf("%w: %w", eventrule.ErrInvalidRuleInput, err)
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	persisted, ok := s.rules[id]
	if !ok {
		return nil, fmt.Errorf("%w: %s", eventrule.ErrRuleNotFound, id)
	}
	rule, err := converterdao.EventRuleFrom(&persisted)
	if err != nil {
		return nil, fmt.Errorf("read event rule for update: %w", err)
	}
	changed := false
	if update.Description != nil && rule.Description != *update.Description {
		rule.Description = *update.Description
		changed = true
	}
	if update.Enabled != nil && rule.Enabled != *update.Enabled {
		rule.Enabled = *update.Enabled
		changed = true
	}
	if !changed {
		return rule, nil
	}
	now := s.now().UTC()
	if !now.After(rule.UpdatedAt) {
		// A real change must advance the timestamp even if the clock stalls
		// or moves backward. Memory timestamps retain nanosecond precision.
		now = rule.UpdatedAt.Add(time.Nanosecond)
	}
	rule.UpdatedAt = now
	updated, err := converterdao.EventRuleTo(rule)
	if err != nil {
		return nil, fmt.Errorf("encode updated event rule: %w", err)
	}
	s.rules[id] = *updated
	return rule, nil
}

// Delete atomically removes an unbound policy, preserving any bound policy.
func (s *Store) Delete(_ context.Context, id uuid.UUID) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, ok := s.rules[id]
	if !ok {
		return eventrule.ErrRuleNotFound
	}
	for _, binding := range s.bindings {
		if binding.RuleID == id {
			return fmt.Errorf("%w: policy still has bindings", eventrule.ErrBindingConflict)
		}
	}
	delete(s.rules, id)
	return nil
}
