// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package eventrule

import (
	"strings"
	"testing"

	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
)

func TestRuleMetadata_Validate(t *testing.T) {
	asciiName := strings.Repeat("a", flowvalidation.MaxEventRuleNameBytes)
	unicodeName := strings.Repeat("é", flowvalidation.MaxEventRuleNameBytes/len("é")) + strings.Repeat("a", flowvalidation.MaxEventRuleNameBytes%len("é"))
	for _, tc := range []struct {
		name     string
		metadata RuleMetadata
		bad      bool
	}{
		{name: "name at byte limit", metadata: RuleMetadata{Name: asciiName}},
		{name: "name one byte over limit", metadata: RuleMetadata{Name: asciiName + "a"}, bad: true},
		{name: "multibyte name at byte limit", metadata: RuleMetadata{Name: unicodeName}},
		{name: "multibyte name one byte over limit", metadata: RuleMetadata{Name: unicodeName + "a"}, bad: true},
		{name: "description above REST creation limit", metadata: RuleMetadata{Name: "Policy", Description: strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := tc.metadata.Validate()
			if tc.bad {
				require.ErrorContains(t, err, "bytes")
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestRuleCreate_Validate(t *testing.T) {
	for _, tc := range []struct {
		name        string
		description string
		wantErr     string
	}{
		{name: "empty description"},
		{name: "description above REST creation limit", description: strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)},
		{name: "description whitespace", description: "Policy ", wantErr: "leading or trailing whitespace"},
		{name: "description NUL hides trailing whitespace", description: "A \x00", wantErr: "NUL"},
		{name: "description invalid UTF-8", description: "A\xffB", wantErr: "UTF-8"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			input := RuleCreate{
				Metadata:  RuleMetadata{Name: "Policy", Description: tc.description},
				EventType: "test.event",
				Policy:    Policy{Actions: []Action{{Name: "record", Spec: &Noop{}}}},
			}
			err := input.Validate()
			if tc.wantErr != "" {
				require.ErrorContains(t, err, tc.wantErr)
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestPolicy_Clone(t *testing.T) {
	policy := Policy{Actions: []Action{{Name: "noop", Spec: &Noop{Reason: "test"}}}}
	cloned := policy.Clone()
	require.Equal(t, policy, cloned)
	require.NotSame(t, policy.Actions[0].Spec, cloned.Actions[0].Spec)
}

func TestScopeHasID(t *testing.T) {
	require.False(t, Scope{Type: ScopeTypeSite}.HasID())
	require.True(t, Scope{Type: ScopeTypeRack, ID: uuid.New()}.HasID())
}

func TestBindingValidateRequiresEventType(t *testing.T) {
	binding := Binding{
		ID:     uuid.New(),
		RuleID: uuid.New(),
		Scope:  Scope{Type: ScopeTypeSite},
	}

	require.ErrorContains(t, binding.Validate(), "event rule binding event type")

	binding.EventType = "test.event"
	require.NoError(t, binding.Validate())
}

func TestRuleUpdate_Validate(t *testing.T) {
	for _, test := range []struct {
		name    string
		update  RuleUpdate
		wantErr string
	}{
		{name: "empty update", wantErr: "at least one mutable field"},
		{name: "description", update: RuleUpdate{Description: new("Valid Unicode é")}},
		{name: "clear description", update: RuleUpdate{Description: new("")}},
		{name: "disable", update: RuleUpdate{Enabled: new(false)}},
		{name: "combined", update: RuleUpdate{Description: new("updated"), Enabled: new(true)}},
		{name: "description above REST limit", update: RuleUpdate{Description: new(strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1))}},
		{name: "description whitespace", update: RuleUpdate{Description: new("invalid ")}, wantErr: "leading or trailing whitespace"},
		{name: "description NUL", update: RuleUpdate{Description: new("A\x00B")}, wantErr: "NUL"},
		{name: "description invalid UTF-8", update: RuleUpdate{Description: new("A\xffB")}, wantErr: "UTF-8"},
	} {
		t.Run(test.name, func(t *testing.T) {
			err := test.update.Validate()
			if test.wantErr != "" {
				require.ErrorContains(t, err, test.wantErr)
				return
			}
			require.NoError(t, err)
		})
	}
}
