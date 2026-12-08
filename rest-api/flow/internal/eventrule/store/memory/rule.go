// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package memory

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"slices"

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

	end := min(request.Offset+request.Limit, total)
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

// UpdateMetadata replaces descriptive fields without changing bindings.
func (s *Store) UpdateMetadata(_ context.Context, id uuid.UUID, metadata eventrule.RuleMetadata) (*eventrule.Rule, error) {
	return s.updateRule(id, func(rule *eventrule.Rule) {
		rule.Name = metadata.Name
		rule.Description = metadata.Description
	})
}

// ReplaceActions replaces the complete action list without changing bindings.
func (s *Store) ReplaceActions(_ context.Context, id uuid.UUID, actions []eventrule.Action) (*eventrule.Rule, error) {
	return s.updateRule(id, func(rule *eventrule.Rule) {
		rule.Actions = eventrule.CloneActions(actions)
	})
}

func (s *Store) updateRule(id uuid.UUID, mutate func(*eventrule.Rule)) (*eventrule.Rule, error) {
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
	mutate(rule)
	for _, existing := range s.rules {
		if existing.ID != id && existing.Name == rule.Name {
			return nil, &eventrule.RuleNameConflictError{ID: existing.ID, Name: existing.Name}
		}
	}
	rule.UpdatedAt = s.now().UTC()
	updated, err := converterdao.EventRuleTo(rule)
	if err != nil {
		return nil, fmt.Errorf("encode updated event rule: %w", err)
	}
	s.rules[id] = *updated
	return rule, nil
}

// Delete rejects a policy with any explicit assignment.
func (s *Store) Delete(_ context.Context, id uuid.UUID) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, ok := s.rules[id]; !ok {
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

// SetEnabled returns the policy snapshot captured under the mutation lock.
func (s *Store) SetEnabled(_ context.Context, id uuid.UUID, enabled bool) (*eventrule.Rule, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	persisted, ok := s.rules[id]
	if !ok {
		return nil, fmt.Errorf("%w: %s", eventrule.ErrRuleNotFound, id)
	}

	rule, err := converterdao.EventRuleFrom(&persisted)
	if err != nil {
		return nil, err
	}
	if rule.Enabled == enabled {
		return rule, nil
	}
	rule.Enabled = enabled
	rule.UpdatedAt = s.now().UTC()
	updated, err := converterdao.EventRuleTo(rule)
	if err != nil {
		return nil, err
	}
	s.rules[id] = *updated

	return rule, nil
}
