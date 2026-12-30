// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package tui

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"strconv"
	"sync/atomic"
	"testing"
	"time"

	appcli "github.com/NVIDIA/infra-controller/rest-api/cli/pkg"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// TestQuoteCommandArgument checks that the TUI can parse every value it inserts.
func TestQuoteCommandArgument(t *testing.T) {
	for _, value := range []string{
		"", // Quoted empty flag values still occupy an argument slot.
		"two words",
		"tab\tseparated",
		"line\nseparated",
		"control\x01byte",
		`quote"and\backslash`,
		"râck-北",
		"$rack;*",
	} {
		t.Run(strconv.Quote(value), func(t *testing.T) {
			args, err := splitCommandArguments(quoteCommandArgument(value))
			require.NoError(t, err)
			assert.Equal(t, []string{value}, args)
		})
	}
}

// suggestionLines returns the text an operator sees for each choice.
func suggestionLines(suggestions []commandSuggestion) []string {
	var lines []string
	for _, suggestion := range suggestions {
		lines = append(lines, suggestion.line)
	}
	return lines
}

// TestLineCompletion_GetGeneratedResourceSuggestions checks that a cold lookup returns control to the editor.
func TestLineCompletion_GetGeneratedResourceSuggestions(t *testing.T) {
	resolver := NewResolver(NewCache())
	var remaining time.Duration
	resolver.RegisterFetcher("machine", func(ctx context.Context) ([]NamedItem, error) {
		deadline, ok := ctx.Deadline()
		require.True(t, ok)
		remaining = time.Until(deadline)
		return nil, context.DeadlineExceeded
	})
	session := &Session{Resolver: resolver}

	got := new(lineCompletion).getGeneratedResourceSuggestions(
		session,
		appcli.GeneratedCommandInfo{
			Name:           "machine inspect",
			PathParameters: []string{"machineId"},
		},
		"",
	)

	assert.Nil(t, got)
	assert.Greater(t, remaining, time.Duration(0))
	assert.LessOrEqual(t, remaining, 2*time.Second)
}

// TestMatchGeneratedAutocompleteItem prevents ambiguous names from selecting the wrong parent resource.
func TestMatchGeneratedAutocompleteItem(t *testing.T) {
	items := []NamedItem{
		{Name: "duplicate", ID: "machine-1"},
		{Name: "duplicate", ID: "machine-2"},
	}

	_, found := matchGeneratedAutocompleteItem(GeneratedResourceDescriptor{}, items, "duplicate")
	assert.False(t, found)

	item, found := matchGeneratedAutocompleteItem(GeneratedResourceDescriptor{}, items, "machine-2")
	assert.True(t, found)
	assert.Equal(t, "machine-2", item.ID)
}

// TestLineCompletion_GetAllSuggestions keeps command routing, resource names and option parsing
// together so generated completion changes preserve manual and sibling commands.
func TestLineCompletion_GetAllSuggestions(t *testing.T) {
	for _, test := range []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "canonical resource fetchers", run: testGetAllSuggestions_GeneratedResourcesUseCanonicalFetchers},
		{name: "dependent path", run: testGetAllSuggestions_GeneratedDependentSecondPathUsesResolvedParent},
		{name: "parent-scoped association", run: testGetAllSuggestions_GeneratedAssociationUsesParentScopedMachineNames},
		{name: "manual alias", run: testGetAllSuggestions_PreservesManualAliasCompletion},
		{name: "value flags", run: testGetAllSuggestions_GeneratedResourceAfterValueFlag},
		{name: "rack selectors", run: testGetAllSuggestions_RackSelectors},
		{name: "prefix names that look like options", run: testGetAllSuggestions_PrefixOptionNames},
	} {
		t.Run(test.name, test.run)
	}
}

// testGetAllSuggestions_PrefixOptionNames runs the inserted completion through
// the registered command so option-like names neither request help nor select
// another resource when their whitespace differs.
func testGetAllSuggestions_PrefixOptionNames(t *testing.T) {
	const resourceID = "8c1d1a06-90a2-4863-8ee1-6029265b9f0a"
	for _, test := range []struct{ label, resource, path, value, completion string }{
		{label: "IP Block option name", resource: "ip-block", path: "ipblock", value: "--help", completion: "-- --help"},
		{label: "VPC Prefix option name", resource: "vpc-prefix", path: "vpc-prefix", value: "--help", completion: "-- --help"},
		{label: "VPC Prefix trailing space", resource: "vpc-prefix", path: "vpc-prefix", value: "--help ", completion: `-- "--help "`},
	} {
		t.Run(test.label, func(t *testing.T) {
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				assert.Equal(t, http.MethodGet, r.Method)
				assert.Equal(t, "/v2/org/acme/nico/"+test.path+"/"+resourceID, r.URL.Path)
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, `{"id":"`+resourceID+`","name":"--help"}`)
			}))
			t.Cleanup(server.Close)
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = "site-1"
			command := test.resource + " get"
			items := []NamedItem{{ID: resourceID, Name: test.value}}
			expected := []string{command + " " + test.completion}
			if test.value != "--help" {
				// Trimming this name must not select the other prefix's UUID.
				items = append(items, NamedItem{ID: "7c1d1a06-90a2-4863-8ee1-6029265b9f0a", Name: "--help"})
				expected = append(expected, command+" -- --help")
			}
			session.Cache.Set(test.resource, items)
			choices := new(lineCompletion).getAllSuggestions(session, command+" ", []string{command})
			require.Equal(t, expected, suggestionLines(choices))
			args, err := splitCommandArguments(choices[0].line[len(command)+1:])
			require.NoError(t, err)
			_, err = runSpecializedCommandWithInput(t, "", func() error {
				return specializedRegressionCommand(t, command).Run(session, args)
			})
			require.NoError(t, err)
			assert.EqualValues(t, 1, calls.Load())
		})
	}
}

// testGetAllSuggestions_GeneratedResourcesUseCanonicalFetchers preserves name
// insertion for commands whose resolvers accept names instead of exact IDs.
func testGetAllSuggestions_GeneratedResourcesUseCanonicalFetchers(t *testing.T) {
	tests := []struct {
		name         string
		command      string
		input        string
		resourceType string
		item         NamedItem
	}{
		{
			// The OpenAPI acronym must select the registered resource fetcher.
			name:         "InfiniBand acronym",
			command:      "infiniband-partition delete",
			input:        "infiniband-partition delete fab",
			resourceType: "infiniband-partition",
			item:         NamedItem{Name: "fabric-a", ID: "ib-1"},
		},
		{
			// NVLink's mixed capitalization has a separate canonicalization rule.
			name:         "NVLink acronym",
			command:      "nvlink-logical-partition update",
			input:        "nvlink-logical-partition update train",
			resourceType: "nvlink-logical-partition",
			item:         NamedItem{Name: "training-fabric", ID: "nvlink-1"},
		},
		{
			// New generated resources must not depend on the manual alias map.
			name:         "newly registered iPXE resource",
			command:      "ipxe-template get",
			input:        "ipxe-template get boot",
			resourceType: "ipxe-template",
			item:         NamedItem{Name: "boot-template", ID: "ipxe-1"},
		},
		{
			// The handwritten command accepts the rack name directly, even when
			// its first character is a dash.
			name: "manual rack firmware command", command: "rack firmware",
			input: "rack firmware --fri", resourceType: "rack",
			item: NamedItem{Name: "--friendly", ID: "rack-a"},
		},
		{
			// The generated rack commands complete ordinary display names.
			name:         "rack power keeps display names",
			command:      "rack power-state get",
			input:        "rack power-state get friendly",
			resourceType: "rack",
			item:         NamedItem{Name: "friendly-rack", ID: "rack-a"},
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			cache := NewCache()
			resolver := NewResolver(cache)
			resolver.RegisterFetcher(
				test.resourceType,
				func(ctx context.Context) ([]NamedItem, error) {
					// Handwritten and generated rack suggestions both bound a cold inventory fetch.
					if test.resourceType == "rack" {
						deadline, ok := ctx.Deadline()
						require.True(t, ok)
						remaining := time.Until(deadline)
						assert.Positive(t, remaining)
						assert.LessOrEqual(t, remaining, 2*time.Second)
					}
					return []NamedItem{test.item}, nil
				},
			)
			session := &Session{Cache: cache, Resolver: resolver, Scope: Scope{SiteID: "site-1"}}

			suggestions := new(lineCompletion).getAllSuggestions(
				session,
				test.input,
				[]string{test.command},
			)

			assert.Equal(t, []string{test.command + " " + test.item.Name}, suggestionLines(suggestions))
		})
	}
}

// testGetAllSuggestions_GeneratedDependentSecondPathUsesResolvedParent ensures
// the second selector fetches only children of the resolved first resource.
func testGetAllSuggestions_GeneratedDependentSecondPathUsesResolvedParent(t *testing.T) {
	// Missing or duplicate requests must fail assertions without blocking cleanup.
	var requestCount atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requestCount.Add(1)
		assert.Equal(t, "/v2/org/acme/nico/allocation/allocation-1", r.URL.Path)
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, `{
			"allocationConstraints": [{
				"id": "constraint-1",
				"resourceType": "InstanceType",
				"resourceTypeId": "instance-type-1",
				"instanceType": {"name": "gpu.large"},
				"constraintType": "ExactMatch"
			}]
		}`)
	}))
	defer server.Close()

	client := appcli.NewClient(server.URL, "acme", "token", nil, false)
	session := NewSession(client, "acme", "")
	session.Resolver.RegisterFetcher(
		"allocation",
		func(context.Context) ([]NamedItem, error) {
			return []NamedItem{{Name: "workload-a", ID: "allocation-1"}}, nil
		},
	)

	suggestions := new(lineCompletion).getAllSuggestions(
		session,
		"allocation constraint update workload-a gpu",
		[]string{"allocation constraint update"},
	)

	assert.Equal(t, int32(1), requestCount.Load())
	require.Equal(
		t,
		[]string{`allocation constraint update workload-a "InstanceType / gpu.large"`},
		suggestionLines(suggestions),
	)
	args, err := splitCommandArguments(
		suggestions[0].line[len("allocation constraint update "):],
	)
	require.NoError(t, err)
	assert.Equal(t, []string{"workload-a", "InstanceType / gpu.large"}, args)

	// After the parent operand, the delimiter is another positional value;
	// completion must not move it ahead of the child.
	choices := new(lineCompletion).getAllSuggestions(session, "allocation constraint update workload-a -- gpu", []string{"allocation constraint update"})
	assert.Empty(t, choices)
	assert.Equal(t, int32(1), requestCount.Load())
}

// testGetAllSuggestions_GeneratedAssociationUsesParentScopedMachineNames keeps
// machine-name suggestions limited to the selected instance type's associations.
func testGetAllSuggestions_GeneratedAssociationUsesParentScopedMachineNames(t *testing.T) {
	var requestCount atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requestCount.Add(1)
		assert.Equal(t, "/v2/org/acme/nico/instance/type/instance-type-1/machine", r.URL.Path)
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(
			w,
			`[{"id":"association-1","machineId":"machine-1"}]`,
		)
	}))
	defer server.Close()

	client := appcli.NewClient(server.URL, "acme", "token", nil, false)
	session := NewSession(client, "acme", "")
	session.Resolver.RegisterFetcher(
		"instance-type",
		func(context.Context) ([]NamedItem, error) {
			return []NamedItem{{Name: "gpu.large", ID: "instance-type-1"}}, nil
		},
	)
	session.Resolver.RegisterFetcher(
		"machine",
		func(context.Context) ([]NamedItem, error) {
			return []NamedItem{{Name: "host-one", ID: "machine-1"}}, nil
		},
	)

	suggestions := new(lineCompletion).getAllSuggestions(
		session,
		"instance-type machine-association delete gpu.large host",
		[]string{"instance-type machine-association delete"},
	)

	assert.Equal(t, int32(1), requestCount.Load())
	assert.Equal(
		t,
		[]string{"instance-type machine-association delete gpu.large host-one"},
		suggestionLines(suggestions),
	)
}

// testGetAllSuggestions_PreservesManualAliasCompletion protects aliases that
// still use the manual resource map instead of generated command metadata.
func testGetAllSuggestions_PreservesManualAliasCompletion(t *testing.T) {
	cache := NewCache()
	resolver := NewResolver(cache)
	resolver.RegisterFetcher("machine", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "host-one", ID: "machine-1"}}, nil
	})
	session := &Session{Cache: cache, Resolver: resolver}

	suggestions := new(lineCompletion).getAllSuggestions(
		session,
		"machine dpu get host",
		[]string{"machine dpu get"},
	)

	assert.Equal(t, []string{"machine dpu get host-one"}, suggestionLines(suggestions))
}

// testGetAllSuggestions_GeneratedResourceAfterValueFlag retains complete options
// without treating an option's unfinished value as a resource selector.
func testGetAllSuggestions_GeneratedResourceAfterValueFlag(t *testing.T) {
	cache := NewCache()
	resolver := NewResolver(cache)
	resolver.RegisterFetcher("machine", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{{Name: "host-one", ID: "machine-1"}}, nil
	})
	session := &Session{Cache: cache, Resolver: resolver}

	for _, test := range []struct {
		name  string
		input string
		want  []string
	}{
		{
			name:  "separate flag value before resource",
			input: "machine status-history --page-size 10 host",
			want:  []string{"machine status-history --page-size 10 host-one"},
		},
		{
			name:  "inline flag value before resource",
			input: "machine status-history --page-size=10 host",
			want:  []string{"machine status-history --page-size=10 host-one"},
		},
		{
			name:  "completed flag value offers all resources",
			input: "machine status-history --page-size 10 ",
			want:  []string{"machine status-history --page-size 10 host-one"},
		},
		{
			name:  "incomplete flag value is not a resource filter",
			input: "machine status-history --page-size ",
		},
		{
			// A delimiter or another known flag cannot provide the missing page size.
			name: "delimiter in value position", input: "machine status-history --page-size -- host",
		},
		{
			name: "another flag in value position", input: "machine status-history --page-size --page-number=2 host",
		},
		{
			// Help is provided by the CLI itself, outside the generated flag metadata.
			name: "built-in help in value position", input: "machine status-history --page-size --help host",
		},
		{
			name: "short help prints usage without choosing a machine", input: "machine status-history -h host",
		},
		{
			name:  "unknown flag suppresses resource completion",
			input: "machine status-history --unknown value host",
		},
		{
			name:  "flag after positional is invalid",
			input: "machine status-history host-one --page-size 10 ",
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			assert.Equal(
				t,
				test.want,
				suggestionLines(new(lineCompletion).getAllSuggestions(
					session,
					test.input,
					[]string{"machine status-history"},
				)),
			)
		})
	}
}

// testGetAllSuggestions_RackSelectors checks which inputs can list inventory.
// Suppressed choices must also avoid contacting a site the command cannot use.
func testGetAllSuggestions_RackSelectors(t *testing.T) {
	for _, test := range []struct {
		name, command, args, activeSite string
		want                            []string
	}{
		{name: "missing site", command: "rack firmware-state get"},
		{name: "blank explicit site overrides active site", command: "rack firmware-state get", args: "--site-id=\"\" ", activeSite: "site-a"},
		{name: "site can come from the request body", command: "rack firmware-update firmware-update-rack", args: "--data '{}' ", activeSite: "site-a"},
		{name: "handwritten task takes a task ID", command: "rack task get", args: "rack", activeSite: "site-a"},
		{
			// The existing positional delimiter must survive in the completed command.
			name: "dash-prefixed rack after delimiter", command: "rack firmware-state get",
			args: "-- --ra", activeSite: "site-a", want: []string{"rack firmware-state get -- --rack"},
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			session := &Session{Scope: Scope{SiteID: test.activeSite}, Resolver: NewResolver(NewCache())}
			calls := 0
			session.Resolver.RegisterFetcher("rack", func(context.Context) ([]NamedItem, error) {
				calls++
				return []NamedItem{{Name: "--rack", ID: "rack-id"}}, nil
			})
			choices := new(lineCompletion).getAllSuggestions(session, test.command+" "+test.args, []string{test.command})
			assert.Equal(t, test.want, suggestionLines(choices))
			if test.want == nil {
				assert.Zero(t, calls)
			} else {
				assert.Equal(t, 1, calls)
			}
		})
	}
}
