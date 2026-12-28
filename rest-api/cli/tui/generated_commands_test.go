// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package tui

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"testing"

	appcli "github.com/NVIDIA/infra-controller/rest-api/cli/pkg"
	"github.com/NVIDIA/infra-controller/rest-api/openapi"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestQuoteShellCommandArgument(t *testing.T) {
	for _, test := range []struct {
		name  string
		value string
		want  string
	}{
		{name: "empty", want: "''"},
		{name: "safe characters", value: "abc-123_@%+=:,./", want: "abc-123_@%+=:,./"},
		{name: "whitespace", value: "two words", want: "'two words'"},
		{name: "single quote", value: "single'quote", want: "'single'\"'\"'quote'"},
		{name: "backslash", value: "path\\name", want: "'path\\name'"},
		{name: "control character", value: "line\nbreak", want: "'line\nbreak'"},
		{name: "non-ASCII", value: "caf\u00e9", want: "'caf\u00e9'"},
		{name: "shell metacharacters", value: "$HOME;rm", want: "'$HOME;rm'"},
	} {
		t.Run(test.name, func(t *testing.T) {
			assert.Equal(t, test.want, quoteShellCommandArgument(test.value))
		})
	}
}

func TestAllCommands_CoversGeneratedCLISurface(t *testing.T) {
	spec, err := appcli.ParseSpec(openapi.Spec)
	require.NoError(t, err)

	infos := appcli.GeneratedCommandInfos(spec)
	generatedNames := make([]string, 0, len(infos))
	for _, info := range infos {
		generatedNames = append(generatedNames, info.Name)
	}
	generated := make(map[string]struct{}, len(generatedNames))
	for _, name := range generatedNames {
		generated[name] = struct{}{}
	}

	tuiCommands := make(map[string]struct{}, len(AllCommands()))
	for _, command := range AllCommands() {
		tuiCommands[command.Name] = struct{}{}
	}

	for source, target := range generatedCommandAliases {
		_, sourceExists := generated[source]
		assert.Truef(t, sourceExists, "alias source %q is not a generated CLI command", source)
		_, targetExists := tuiCommands[target]
		assert.Truef(t, targetExists, "alias target %q is not a TUI command", target)
		_, sourceAvailable := tuiCommands[source]
		assert.Truef(t, sourceAvailable, "generated source %q is not a TUI command", source)
		_, alsoExcluded := generatedCommandExclusions[source]
		assert.Falsef(t, alsoExcluded, "generated command %q is both aliased and excluded", source)
	}
	for name, reason := range generatedCommandExclusions {
		_, exists := generated[name]
		assert.Truef(t, exists, "excluded command %q is not a generated CLI command", name)
		assert.NotEmptyf(t, strings.TrimSpace(reason), "excluded command %q needs a reviewed reason", name)
	}

	var missing []string
	for _, name := range generatedNames {
		if _, exists := tuiCommands[name]; exists {
			continue
		}
		if _, excluded := generatedCommandExclusions[name]; excluded {
			continue
		}
		missing = append(missing, name)
	}
	sort.Strings(missing)
	assert.Empty(t, missing, "generated CLI commands missing from the TUI")
}

func TestAllCommands_RegistersConciseAliases(t *testing.T) {
	commands := commandNames(AllCommands())
	for _, test := range []struct {
		name string
		want bool
	}{
		{name: "machine power", want: true},
		{name: "machine power-control-machine machine-power-control-machine", want: true},
		{name: "measured-boot machine approve", want: true},
		{name: "measured-boot machine list", want: true},
		{name: "measured-boot machine remove", want: true},
		{name: "measured-boot profile approve", want: true},
		{name: "measured-boot profile list", want: true},
		{name: "measured-boot profile remove", want: true},
		{name: "site-explorer endpoint action", want: true},
		{name: "machine health-report delete", want: true},
		{name: "machine health-report list", want: true},
		{name: "machine health-report update", want: true},
		{name: "machine bmc reset", want: true},
		{name: "machine dpu reprovision", want: true},
		{name: "machine validation results list", want: true},
		{name: "machine validation runs list", want: true},
		{name: "machine validation start", want: true},
		{name: "rack health-report delete", want: true},
		{name: "rack health-report list", want: true},
		{name: "rack health-report update", want: true},
		{name: "tray health-report delete", want: true},
		{name: "tray health-report list", want: true},
		{name: "tray health-report update", want: true},
		{name: "health-report delete", want: false},
		{name: "health-report list", want: false},
		{name: "health-report update", want: false},
		{name: "bmc-reset reset", want: false},
		{name: "dpu-reprovision reprovision", want: false},
		{name: "machine-validation results list", want: false},
		{name: "machine-validation runs list", want: false},
		{name: "machine-validation start", want: false},
		{name: "machine reprovision-machine-dpu reprovision-machine-dpu", want: false},
		{name: "machine reset-machine-bmc reset-machine-bmc", want: false},
		{name: "machine validation-results list", want: false},
		{name: "machine validation-runs list", want: false},
	} {
		t.Run(test.name, func(t *testing.T) {
			if test.want {
				assert.Containsf(t, commands, test.name, "expected concise command %q", test.name)
			} else {
				assert.NotContainsf(t, commands, test.name, "unexpected top-level command %q", test.name)
			}
		})
	}
}

func testMachinePowerAliasesExecuteSameOperation(t *testing.T) {
	t.Helper()
	for _, name := range []string{
		"machine power",
		"machine power-control-machine machine-power-control-machine",
	} {
		t.Run(name, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				assert.Equal(t, http.MethodPatch, r.Method)
				assert.Equal(t, "/v2/org/acme/nico/machine/machine-1/power", r.URL.Path)
				body, err := io.ReadAll(r.Body)
				require.NoError(t, err)
				assert.JSONEq(t, `{"action":"ForceRestart"}`, string(body))

				w.Header().Set("Content-Type", "application/json")
				_, err = io.WriteString(w, `{"status":"accepted"}`)
				require.NoError(t, err)
			}))
			defer server.Close()

			client := appcli.NewClient(server.URL, "acme", "token", nil, false)
			session := &Session{Client: client, Cache: NewCache()}
			command := requireTUICommand(t, name)

			_, err := withStdin(t, "y\n", func() (string, error) {
				var runErr error
				output := captureStdout(func() {
					runErr = command.Run(session, []string{
						"--action", "ForceRestart", "machine-1",
					})
				})
				return output, runErr
			})
			require.NoError(t, err)
		})
	}
}

func TestAllCommands_RegistersRepresentativeFormerGaps(t *testing.T) {
	commands := commandNames(AllCommands())
	for _, name := range []string{
		"allocation constraint update",
		"bmc-credential create",
		"dpu-extension-service version get",
		"expected-machine batch-create",
		"instance-type machine-association create",
		"ip-block derived list",
		"ipxe-template list",
		"machine capabilities list",
		"rack bringup-racks bringup-racks",
		"rule list-rules list-rules",
		"site-explorer create",
		"site-explorer list",
		"uefi-credential create",
		"vpc-peering list",
	} {
		assert.Containsf(t, commands, name, "expected generated fallback %q", name)
	}
}

func TestAppendGeneratedCommandInfos(t *testing.T) {
	for _, test := range []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "future operation", run: testAppendGeneratedCommandInfos_RegistersFutureOperation},
		{name: "pending measured boot operations", run: testAppendGeneratedCommandInfos_CoversPendingMeasuredBootOperations},
		{name: "explicit IP Block and VPC Prefix input", run: testAppendGeneratedCommandInfosExplicitPrefixInput},
	} {
		t.Run(test.name, test.run)
	}
}

func testAppendGeneratedCommandInfos_RegistersFutureOperation(t *testing.T) {
	spec, err := appcli.ParseSpec([]byte(`
info:
  title: test
  version: test
paths:
  /v2/org/{org}/nico/trusted-machine:
    get:
      tags: [Trusted Machine]
      summary: List trusted machines
      operationId: get-all-trusted-machine
`))
	require.NoError(t, err)

	commands := appendGeneratedCommandInfos(
		[]Command{{Name: "help", Run: cmdHelp}},
		appcli.GeneratedCommandInfos(spec),
	)

	require.Len(t, commands, 2)
	assert.Equal(t, "trusted-machine list", commands[1].Name)
	assert.NotNil(t, commands[1].Run)
}

func testAppendGeneratedCommandInfos_CoversPendingMeasuredBootOperations(t *testing.T) {
	spec, err := appcli.ParseSpec([]byte(`
info:
  title: measured boot parity
  version: test
paths:
  /v2/org/{org}/nico/measured-boot/trusted-machine:
    post:
      tags: [Measured Boot Trusted Machine]
      operationId: create-measurement-trusted-machine
    get:
      tags: [Measured Boot Trusted Machine]
      operationId: get-all-measurement-trusted-machine
  /v2/org/{org}/nico/measured-boot/trusted-machine/{id}:
    delete:
      tags: [Measured Boot Trusted Machine]
      operationId: delete-measurement-trusted-machine
  /v2/org/{org}/nico/measured-boot/trusted-profile:
    post:
      tags: [Measured Boot Trusted Profile]
      operationId: create-measurement-trusted-profile
    get:
      tags: [Measured Boot Trusted Profile]
      operationId: get-all-measurement-trusted-profile
  /v2/org/{org}/nico/measured-boot/trusted-profile/{id}:
    delete:
      tags: [Measured Boot Trusted Profile]
      operationId: delete-measurement-trusted-profile
`))
	require.NoError(t, err)

	commands := appendGeneratedCommandInfos(nil, appcli.GeneratedCommandInfos(spec))
	names := commandNames(commands)
	for _, name := range []string{
		"measured-boot-trusted-machine create",
		"measured-boot-trusted-machine list",
		"measured-boot-trusted-machine delete",
		"measured-boot-trusted-profile create",
		"measured-boot-trusted-profile list",
		"measured-boot-trusted-profile delete",
	} {
		assert.Contains(t, names, name)
	}
}

func testGeneratedCommand_ReadOnlyUsesSessionClientScopeAndFetchesAll(t *testing.T) {
	t.Helper()
	type request struct {
		path          string
		query         string
		authorization string
	}
	requests := make(chan request, 1)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests <- request{
			path:          r.URL.Path,
			query:         r.URL.RawQuery,
			authorization: r.Header.Get("Authorization"),
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, `[{"type":"GPU","name":"H100"}]`)
	}))
	defer server.Close()

	client := appcli.NewClient(server.URL, "acme", "session-token", nil, false)
	client.APIName = "custom-api"
	session := NewSession(client, "acme", "/tmp/config with spaces.yaml")
	session.Scope.SiteID = "site-1"

	command := requireTUICommand(t, "machine capabilities list")
	var runErr error
	output := captureStdout(func() {
		runErr = command.Run(session, nil)
	})
	require.NoError(t, runErr)

	got := <-requests
	assert.Equal(t, "/v2/org/acme/custom-api/machine-capability", got.path)
	assert.Contains(t, got.query, "siteId=site-1")
	assert.Contains(t, got.query, "pageNumber=1")
	assert.Contains(t, got.query, "pageSize=100")
	assert.Equal(t, "Bearer session-token", got.authorization)
	assert.Contains(t, output, "nicocli")
	assert.Contains(t, output, "--site-id site-1")
	assert.Contains(t, output, "--all")
	assert.Contains(t, output, `"H100"`)
}

func testGeneratedCommand_ExplicitPaginationIsNotOverridden(t *testing.T) {
	t.Helper()
	for _, test := range []struct {
		name           string
		args           []string
		wantPageNumber string
		wantPageSize   string
	}{
		{
			name:           "separate values",
			args:           []string{"--page-number", "3", "--page-size", "7"},
			wantPageNumber: "3",
			wantPageSize:   "7",
		},
		{
			name:           "inline values",
			args:           []string{"--page-number=4", "--page-size=9"},
			wantPageNumber: "4",
			wantPageSize:   "9",
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			requestQuery := make(chan string, 1)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requestQuery <- r.URL.RawQuery
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, `[]`)
			}))
			defer server.Close()

			session := NewSession(
				appcli.NewClient(server.URL, "acme", "token", nil, false),
				"acme",
				"",
			)
			var runErr error
			output := captureStdout(func() {
				runErr = requireTUICommand(t, "vpc-peering list").Run(session, test.args)
			})
			require.NoError(t, runErr)

			query, err := url.ParseQuery(<-requestQuery)
			require.NoError(t, err)
			assert.Equal(t, test.wantPageNumber, query.Get("pageNumber"))
			assert.Equal(t, test.wantPageSize, query.Get("pageSize"))
			assert.NotContains(t, output, "--all")
		})
	}
}

func testGeneratedCommand_PromptsForRequiredQuery(t *testing.T) {
	t.Helper()
	requestQuery := make(chan string, 1)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requestQuery <- r.URL.RawQuery
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, `[]`)
	}))
	defer server.Close()

	client := appcli.NewClient(server.URL, "acme", "token", nil, false)
	session := &Session{Client: client, Cache: NewCache()}
	command := requireTUICommand(t, "machine capabilities list")

	_, err := withStdin(t, "site-from-prompt\n", func() (string, error) {
		return "", command.Run(session, nil)
	})
	require.NoError(t, err)
	assert.Contains(t, <-requestQuery, "siteId=site-from-prompt")
}

func testGeneratedCommand_MutationConfirmsRedactsAndInvalidatesCache(t *testing.T) {
	t.Helper()
	type request struct {
		method        string
		path          string
		body          string
		authorization string
	}
	requests := make(chan request, 1)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		requests <- request{
			method:        r.Method,
			path:          r.URL.Path,
			body:          string(body),
			authorization: r.Header.Get("Authorization"),
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusCreated)
		_, _ = io.WriteString(w, `{"siteId":"site-1","kind":"Host"}`)
	}))
	defer server.Close()

	client := appcli.NewClient(server.URL, "acme", "session-token", nil, false)
	cache := NewCache()
	cache.Set("site", []NamedItem{{Name: "Site One", ID: "site-1"}})
	session := &Session{
		Client:     client,
		ConfigPath: "/tmp/config.yaml",
		Cache:      cache,
		Scope:      Scope{SiteID: "site-1"},
	}
	command := requireTUICommand(t, "uefi-credential create")
	body := `{"kind":"Host","password":"super-secret"}`

	output, err := withStdin(t, "y\n", func() (string, error) {
		var runErr error
		out := captureStdout(func() {
			runErr = command.Run(session, []string{"--data", body})
		})
		return out, runErr
	})
	require.NoError(t, err)

	got := <-requests
	assert.Equal(t, http.MethodPost, got.method)
	assert.Equal(t, "/v2/org/acme/nico/credential/uefi", got.path)
	assert.JSONEq(t, `{"siteId":"site-1","kind":"Host","password":"super-secret"}`, got.body)
	assert.Equal(t, "Bearer session-token", got.authorization)
	assert.Contains(t, output, "Run uefi-credential create (POST)?")
	assert.Contains(t, output, "nicocli")
	assert.Contains(t, output, "--data '<redacted>'")
	assert.NotContains(t, output, "super-secret")
	assert.Nil(t, cache.Get("site"), "successful mutations must invalidate cached resources")
}

func testGeneratedCommand_CancelledMutationDoesNotCallAPI(t *testing.T) {
	t.Helper()
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		calls.Add(1)
		w.WriteHeader(http.StatusNoContent)
	}))
	defer server.Close()

	client := appcli.NewClient(server.URL, "acme", "token", nil, false)
	cache := NewCache()
	cache.Set("machine", []NamedItem{{Name: "host-one", ID: "machine-1"}})
	session := &Session{Client: client, Cache: cache}
	command := requireTUICommand(t, "machine delete")

	output, err := withStdin(t, "n\nn\n", func() (string, error) {
		var runErr error
		out := captureStdout(func() {
			runErr = command.Run(session, []string{"machine-1"})
		})
		return out, runErr
	})
	require.NoError(t, err)
	assert.Zero(t, calls.Load())
	assert.NotNil(t, cache.Get("machine"), "cancelled mutations must preserve the cache")
	assert.Contains(t, output, "Force delete Machine machine-1?")
	assert.Contains(t, output, "Allocation capacity would be insufficient")
	assert.Contains(t, output, "Attached Instances require --allow-delete-with-instance")
	assert.Contains(t, output, "without a graceful workload shutdown; cleanup may forcibly restart the host")
	assert.Contains(t, output, "REST records are retained")
	assert.Contains(t, output, "Machines marked missing on Site can be force deleted without waiting 24 hours")
	assert.NotContains(t, output, "INFO:")
}

func testGeneratedCommand_MachineDeleteOffersForceMode(t *testing.T) {
	t.Helper()
	for _, tc := range []struct {
		name            string
		args            []string
		input           string
		wantQuery       string
		wantForcePrompt bool
		wantIncomplete  bool
		cancel          bool
	}{
		{name: "incomplete Site cleanup returns retry instructions", args: []string{"--force", "machine-1"}, input: "y\ny\n", wantQuery: "force=true", wantForcePrompt: true, wantIncomplete: true},
		{name: "guided force delete", args: []string{"machine-1"}, input: "y\ny\n", wantQuery: "force=true", wantForcePrompt: true},
		{name: "guided standard delete", args: []string{"machine-1"}, input: "n\ny\n", wantForcePrompt: true},
		{name: "explicit force flag", args: []string{"--force", "machine-1"}, input: "y\ny\n", wantQuery: "force=true", wantForcePrompt: true},
		{name: "explicit Instance and Allocation overrides", args: []string{"--force", "--allow-delete-with-instance", "--allow-delete-with-allocation", "machine-1"}, input: "y\ny\n", wantQuery: "allowDeleteWithAllocation=true&allowDeleteWithInstance=true&force=true", wantForcePrompt: true},
		{name: "explicit Instance Type override", args: []string{"--force", "--allow-delete-with-instance-type", "machine-1"}, input: "y\ny\n", wantQuery: "allowDeleteWithInstanceType=true&force=true", wantForcePrompt: true},
		{name: "explicit true value", args: []string{"--force=true", "machine-1"}, input: "y\ny\n", wantQuery: "force=true", wantForcePrompt: true},
		{name: "explicit false value", args: []string{"--force=false", "machine-1"}, input: "y\n", wantQuery: "force=false"},
		{name: "decline explicit force", args: []string{"--force", "machine-1"}, input: "n\n", wantForcePrompt: true, cancel: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			queries := make(chan string, 1)
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				queries <- r.URL.RawQuery
				w.Header().Set("Content-Type", "application/json")
				if tc.wantIncomplete {
					w.Header().Set("Retry-After", "5")
					w.WriteHeader(http.StatusConflict)
					_, _ = io.WriteString(w, `{"message":"Machine deletion is incomplete; after 5 seconds repeat this DELETE request with the same options until it returns 202. Cleanup is not automatically retried"}`)
					return
				}
				w.WriteHeader(http.StatusAccepted)
				_, _ = io.WriteString(w, `{"message":"Deletion request was accepted"}`)
			}))
			defer server.Close()

			cache := NewCache()
			cache.Set("machine", []NamedItem{{Name: "host-one", ID: "machine-1"}})
			session := &Session{
				Client: appcli.NewClient(server.URL, "acme", "token", nil, false),
				Cache:  cache,
			}
			command := requireTUICommand(t, "machine delete")
			output, err := withStdin(t, tc.input, func() (string, error) {
				var runErr error
				out := captureStdout(func() {
					runErr = command.Run(session, tc.args)
				})
				return out, runErr
			})
			if tc.wantIncomplete {
				require.Error(t, err)
				assert.Contains(t, err.Error(), "repeat this DELETE request with the same options")
				assert.Equal(t, int32(1), calls.Load())
				assert.Equal(t, tc.wantQuery, <-queries)
				assert.NotContains(t, output, "Deletion request was accepted")
				return
			}
			require.NoError(t, err)
			assert.Equal(t, tc.wantForcePrompt, strings.Contains(output, "Force delete Machine machine-1?"))
			if tc.wantForcePrompt {
				assert.Contains(t, output, "Allocation capacity would be insufficient")
				assert.Contains(t, output, "Attached Instances require --allow-delete-with-instance")
				assert.Contains(t, output, "without a graceful workload shutdown; cleanup may forcibly restart the host")
				assert.Contains(t, output, "REST records are retained")
				assert.Contains(t, output, "Machines marked missing on Site can be force deleted without waiting 24 hours")
			}
			if tc.cancel {
				assert.Zero(t, calls.Load())
				assert.NotNil(t, cache.Get("machine"), "cancelled mutations must preserve the cache")
				assert.NotContains(t, output, "Run machine delete (DELETE)?")
				assert.NotContains(t, output, "INFO:")
				return
			}
			assert.Equal(t, int32(1), calls.Load())
			assert.Equal(t, tc.wantQuery, <-queries)
			assert.Contains(t, output, "Run machine delete (DELETE)?")
			assert.Contains(t, output, "Deletion request was accepted")
		})
	}
}

func testGeneratedCommand_HelpLikeValuesDoNotBypassConfirmation(t *testing.T) {
	t.Helper()
	for name, args := range map[string][]string{
		"false help flag": {"--help=false", "--data", `{"kind":"Host"}`},
		"help-like value": {"--data=--help"},
	} {
		t.Run(name, func(t *testing.T) {
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				calls.Add(1)
				w.WriteHeader(http.StatusCreated)
			}))
			defer server.Close()

			session := &Session{
				Client: appcli.NewClient(server.URL, "acme", "token", nil, false),
				Cache:  NewCache(),
			}
			command := requireTUICommand(t, "uefi-credential create")

			output, err := withStdin(t, "n\n", func() (string, error) {
				var runErr error
				out := captureStdout(func() {
					runErr = command.Run(session, args)
				})
				return out, runErr
			})
			require.NoError(t, err)
			assert.Zero(t, calls.Load())
			assert.Contains(t, output, "Run uefi-credential create (POST)?")
			assert.NotContains(t, output, "USAGE:")
		})
	}
}

func TestGeneratedCommand_SensitiveNestedAndArrayBodiesRedactHistory(t *testing.T) {
	for _, name := range []string{
		"dpu-extension-service create",
		"expected-machine batch-create",
		"rack firmware",
		"rack firmware-all",
		"tray firmware",
		"tray firmware-all",
	} {
		command := requireTUICommand(t, name)
		assert.True(t, command.Sensitive, name)
		commandMap := map[string]Command{name: command}
		for _, field := range []string{"authenticationData", "downloadCredentials"} {
			line := fmt.Sprintf(`%s --data '{%q:{"shared":"synthetic-secret"}}'`, name, field)
			got := commandHistoryLine(line, commandMap, []Command{command})
			assert.Equal(t, name+" <redacted>", got)
		}
	}
}

func testGeneratedCommand_DataFileArrayInheritsSiteScope(t *testing.T) {
	t.Helper()
	requestBody := make(chan string, 1)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		requestBody <- string(body)
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusCreated)
		_, _ = io.WriteString(w, `[]`)
	}))
	defer server.Close()

	dataFile := t.TempDir() + "/expected-machines.json"
	require.NoError(t, os.WriteFile(
		dataFile,
		[]byte(`[{"bmcMacAddress":"00:11:22:33:44:55","defaultBmcPassword":"file-secret"}]`),
		0o600,
	))
	session := &Session{
		Client: appcli.NewClient(server.URL, "acme", "token", nil, false),
		Cache:  NewCache(),
		Scope:  Scope{SiteID: "site-from-scope"},
	}
	command := requireTUICommand(t, "expected-machine batch-create")

	output, err := withStdin(t, "y\n", func() (string, error) {
		var runErr error
		out := captureStdout(func() {
			runErr = command.Run(session, []string{"--data-file", dataFile})
		})
		return out, runErr
	})
	require.NoError(t, err)
	assert.JSONEq(t,
		`[{"siteId":"site-from-scope","bmcMacAddress":"00:11:22:33:44:55","defaultBmcPassword":"file-secret"}]`,
		<-requestBody,
	)
	assert.Contains(t, output, "--data '<redacted>'")
	assert.NotContains(t, output, "file-secret")
}

func testGeneratedCommand_UnpaginatedListDoesNotFetchAll(t *testing.T) {
	t.Helper()
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		if calls.Add(1) > 1 {
			http.Error(w, "unexpected repeated request", http.StatusInternalServerError)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		items := "[" + strings.TrimSuffix(strings.Repeat(`{"machineId":"machine-1"},`, 100), ",") + "]"
		_, _ = io.WriteString(w, items)
	}))
	defer server.Close()

	session := &Session{
		Client: appcli.NewClient(server.URL, "acme", "token", nil, false),
		Cache:  NewCache(),
		Scope:  Scope{SiteID: "site-1"},
	}
	command := requireTUICommand(t, "machine health-report list")
	var runErr error
	output := captureStdout(func() {
		runErr = command.Run(session, []string{"machine-1"})
	})
	require.NoError(t, runErr)
	assert.Equal(t, int32(1), calls.Load())
	assert.NotContains(t, output, "--all")
}

func testGeneratedCommand_ResolvesNamesAndReturnsAPIErrors(t *testing.T) {
	t.Helper()
	requestPath := make(chan string, 1)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requestPath <- r.URL.Path
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusNotFound)
		_, _ = io.WriteString(w, `{"message":"history unavailable"}`)
	}))
	defer server.Close()

	client := appcli.NewClient(server.URL, "acme", "token", nil, false)
	cache := NewCache()
	cache.Set("machine", []NamedItem{{Name: "host-one", ID: "machine-1"}})
	resolver := NewResolver(cache)
	resolver.RegisterFetcher("machine", func(context.Context) ([]NamedItem, error) {
		return nil, assert.AnError
	})
	session := &Session{Client: client, Cache: cache, Resolver: resolver}
	command := requireTUICommand(t, "machine status-history")

	err := command.Run(session, []string{"host-one"})
	require.Error(t, err)
	assert.Equal(t, "/v2/org/acme/nico/machine/machine-1/status-history", <-requestPath)
	assert.Contains(t, err.Error(), "history unavailable")
}

func TestGeneratedPathResourcePolicy_CoversEveryParameter(t *testing.T) {
	session := NewSession(
		appcli.NewClient("http://example.invalid", "acme", "token", nil, false),
		"acme",
		"",
	)
	var freeForm []string
	for _, info := range embeddedGeneratedCommandInfos {
		for _, parameter := range info.PathParameters {
			descriptor := GeneratedPathResourceDescriptor(info.Name, parameter)
			if descriptor.FreeFormReason != "" {
				freeForm = append(freeForm, info.Name+"|"+parameter)
				continue
			}
			selectorBacked := descriptor.ParentParameter != "" ||
				session.Resolver.HasFetcher(descriptor.ResourceType)
			assert.Truef(
				t,
				selectorBacked,
				"%s path parameter %s has neither a selector nor a reviewed free-form reason",
				info.Name,
				parameter,
			)
		}
	}
	assert.ElementsMatch(t, []string{
		"attestation job action|jobId",
		"attestation job get|jobId",
		"attestation profile delete|hardwareClass",
		"attestation profile get|hardwareClass",
		"attestation profile update|hardwareClass",
		"dns-domain delete|id",
		"dns-domain get|id",
		"dns-domain update|id",
		"measured-boot machine remove|id",
		"measured-boot profile remove|id",
		"measured-boot-trusted-machine delete|id",
		"measured-boot-trusted-profile delete|id",
		"rack health-report delete|source",
		"tray health-report delete|source",
		"task cancel|id",
		"task cancel cancel-task|id",
		"task get|id",
	}, freeForm)
}

// TestCanonicalGeneratedResourceType_NormalizesSelectorKeys preserves resource
// fetcher names across field spellings so guided selectors can list their resources.
func TestCanonicalGeneratedResourceType_NormalizesSelectorKeys(t *testing.T) {
	for name, test := range map[string]struct {
		command   string
		parameter string
		want      string
	}{
		"infiniband acronym": {
			command: "infiniband-partition delete", parameter: "infiniBandPartitionId",
			want: "infiniband-partition",
		},
		"nvlink acronym": {
			command: "nvlink-logical-partition delete", parameter: "nvLinkLogicalPartitionId",
			want: "nvlink-logical-partition",
		},
		"spectrumx acronym": {
			command: "spectrumx-partition get", parameter: "spectrumXPartitionId",
			want: "spectrumx-partition",
		},
		"numbered vpc": {
			command: "vpc-peering create", parameter: "vpc1Id", want: "vpc",
		},
		// Service VPC selections use the VPC fetcher despite the deployment-specific field name.
		"service vpc": {
			command: "instance batch-create", parameter: "serviceVpcIds", want: "vpc",
		},
		"tenant account": {
			command: "tenant-account get", parameter: "accountId", want: "tenant-account",
		},
		"audit entry": {
			command: "audit get", parameter: "auditEntryId", want: "audit",
		},
		"task automation rule": {
			command: "task automation rule get", parameter: "ruleId", want: "automation-rule",
		},
		"other policy family": {
			command: "other policy get", parameter: "policyId", want: "policy",
		},
		"tray component": {
			command:   "tray firmware-update-trays firmware-update-trays",
			parameter: "componentIds",
			want:      "tray-component",
		},
	} {
		t.Run(name, func(t *testing.T) {
			assert.Equal(
				t,
				test.want,
				CanonicalGeneratedResourceType(test.command, test.parameter),
			)
		})
	}
}

func testResolveGeneratedPathParameters_UsesDependentListSurfaces(t *testing.T) {
	t.Helper()
	tests := []struct {
		name         string
		command      string
		site         string
		cache        map[string][]NamedItem
		listPath     string
		listResponse string
		want         []string
	}{
		{
			name: "expected rack group", command: "expected-rack-group get", site: "site-1",
			listPath: "/v2/org/acme/nico/expected-rack-group", listResponse: `[{"id":"group-1","name":"Group One","siteId":"site-1"}]`,
			want: []string{"group-1"},
		},
		{
			name: "NVLink domain", command: "domain get", site: "site-1",
			listPath: "/v2/org/acme/nico/domain/nvlink", listResponse: `[{"id":"domain-1","name":"Domain One"}]`,
			want: []string{"domain-1"},
		},
		{
			name:    "allocation constraint",
			command: "allocation constraint update",
			cache: map[string][]NamedItem{
				"allocation": {{Name: "Allocation One", ID: "allocation-1"}},
			},
			listPath: "/v2/org/acme/nico/allocation/allocation-1",
			listResponse: `{
				"allocationConstraints": [{
					"id": "constraint-1",
					"resourceType": "InstanceType",
					"resourceTypeId": "instance-type-1",
					"constraintType": "Reserved",
					"instanceType": {"name": "x3.large"}
				}]
			}`,
			want: []string{"allocation-1", "constraint-1"},
		},
		{
			name:    "DPU extension service version",
			command: "dpu-extension-service version get",
			cache: map[string][]NamedItem{
				"dpu-extension-service": {{Name: "Service One", ID: "service-1"}},
			},
			listPath:     "/v2/org/acme/nico/dpu-extension-service/service-1",
			listResponse: `{"version":"v2","activeVersions":["v2"]}`,
			want:         []string{"service-1", "v2"},
		},
		{
			name:    "health report source",
			command: "machine health-report delete",
			cache: map[string][]NamedItem{
				"machine": {{Name: "host-one", ID: "machine-1"}},
			},
			listPath:     "/v2/org/acme/nico/machine/machine-1/health-report",
			listResponse: `[{"source":"overrides.sre","mode":"Replace"}]`,
			want:         []string{"machine-1", "overrides.sre"},
		},
		{
			name: "machine label key", command: "machine label-values list",
			listPath: "/v2/org/acme/nico/machine/label/key", listResponse: `["Failure-Domain"]`,
			want: []string{"Failure-Domain"},
		},
		{
			name: "expected machine label key", command: "expected-machine label-values list",
			listPath: "/v2/org/acme/nico/expected-machine/label/key", listResponse: `["Rack"]`,
			want: []string{"Rack"},
		},
		{
			name:    "instance type machine association",
			command: "instance-type machine-association delete",
			cache: map[string][]NamedItem{
				"instance-type": {{Name: "x3.large", ID: "instance-type-1"}},
				"machine":       {{Name: "host-one", ID: "machine-1"}},
			},
			listPath: "/v2/org/acme/nico/instance/type/instance-type-1/machine",
			listResponse: `[{
				"id":"deprecated-association-1",
				"machineId":"machine-1",
				"instanceTypeId":"instance-type-1"
			}]`,
			want: []string{"instance-type-1", "machine-1"},
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			var listCalls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				listCalls.Add(1)
				assert.Equal(t, test.listPath, r.URL.Path)
				assert.Equal(t, test.site, r.URL.Query().Get("siteId"))
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, test.listResponse)
			}))
			defer server.Close()

			session := NewSession(
				appcli.NewClient(server.URL, "acme", "token", nil, false),
				"acme",
				"",
			)
			session.Scope.SiteID = test.site
			for resourceType, items := range test.cache {
				session.Cache.Set(resourceType, items)
			}

			var (
				got []string
				err error
			)
			_ = captureStdout(func() {
				got, _, err = resolveGeneratedPathParameters(
					session,
					requireGeneratedInfo(t, test.command),
					nil, commandSuggestion{},
				)
			})
			require.NoError(t, err)
			assert.Equal(t, test.want, got)
			assert.Equal(t, int32(1), listCalls.Load())
		})
	}
}

func testGeneratedRuleGet_ResolvesSiteBeforeRule(t *testing.T) {
	t.Helper()
	type request struct {
		path  string
		query string
	}
	requests := make(chan request, 3)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests <- request{path: r.URL.Path, query: r.URL.RawQuery}
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case "/v2/org/acme/nico/site":
			_, _ = io.WriteString(w, `[{"id":"site-1","name":"Site One"}]`)
		case "/v2/org/acme/nico/task/rule":
			_, _ = io.WriteString(w, `[{
				"id":"rule-1",
				"name":"Power On",
				"operationType":"PowerControl",
				"operationCode":"power_on"
			}]`)
		case "/v2/org/acme/nico/task/rule/rule-1":
			_, _ = io.WriteString(w, `{"id":"rule-1","name":"Power On"}`)
		default:
			http.NotFound(w, r)
		}
	}))
	defer server.Close()

	session := NewSession(
		appcli.NewClient(server.URL, "acme", "token", nil, false),
		"acme",
		"",
	)
	var runErr error
	_ = captureStdout(func() {
		runErr = requireTUICommand(t, "rule get").Run(session, nil)
	})
	require.NoError(t, runErr)
	assert.Equal(t, "site-1", session.Scope.SiteID)

	siteRequest := <-requests
	ruleListRequest := <-requests
	ruleGetRequest := <-requests
	assert.Equal(t, "/v2/org/acme/nico/site", siteRequest.path)
	assert.Equal(t, "/v2/org/acme/nico/task/rule", ruleListRequest.path)
	assert.Contains(t, ruleListRequest.query, "siteId=site-1")
	assert.Equal(t, "/v2/org/acme/nico/task/rule/rule-1", ruleGetRequest.path)
	assert.Contains(t, ruleGetRequest.query, "siteId=site-1")
}

func testGeneratedRuleCreate_OpaqueJSONPreservesAuthoredSite(t *testing.T) {
	t.Helper()
	type request struct {
		path string
		body string
	}
	requests := make(chan request, 2)
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		body, _ := io.ReadAll(r.Body)
		requests <- request{path: r.URL.Path, body: string(body)}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusCreated)
		_, _ = io.WriteString(w, `{"id":"rule-1","name":"Power On"}`)
	}))
	defer server.Close()

	session := NewSession(
		appcli.NewClient(server.URL, "acme", "token", nil, false),
		"acme",
		"",
	)
	body := `{
		"siteId":"site-from-json",
		"name":"Power On",
		"operationType":"PowerControl",
		"operationCode":"power_on",
		"ruleDefinition":{"version":"v1","steps":[]}
	}`
	_, err := withStdin(t, "y\n", func() (string, error) {
		var runErr error
		output := captureStdout(func() {
			runErr = requireTUICommand(t, "rule create").Run(
				session,
				[]string{"--data", body},
			)
		})
		return output, runErr
	})
	require.NoError(t, err)
	assert.Equal(t, int32(1), calls.Load(), "opaque JSON must not trigger a Site-list request")
	assert.Empty(t, session.Scope.SiteID)

	got := <-requests
	assert.Equal(t, "/v2/org/acme/nico/task/rule", got.path)
	assert.JSONEq(t, body, got.body)
}

func testResolveGeneratedResourceMissingResolver(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, `[{"source":"overrides.sre","mode":"Replace"}]`)
	}))
	defer server.Close()

	session := &Session{
		Client: appcli.NewClient(server.URL, "acme", "token", nil, false),
	}
	_, supported, err := session.ResolveGeneratedResource(
		context.Background(),
		GeneratedPathResourceDescriptor("machine health-report delete", "source"),
		map[string]string{"machineId": "machine-1"},
		"Source",
		"",
	)
	assert.True(t, supported)
	require.Error(t, err)
	assert.Contains(t, err.Error(), "interactive resolver is required")

	for _, command := range []string{"rack health-report delete", "tray health-report delete"} {
		descriptor := GeneratedPathResourceDescriptor(command, "source")
		assert.NotEmpty(t, descriptor.FreeFormReason, "%s must explain why source is entered directly", command)
	}
}

func testResolveGeneratedPathParameters_PreservesExplicitUnsupportedID(t *testing.T) {
	t.Helper()
	session := &Session{Resolver: NewResolver(NewCache())}
	info := appcli.GeneratedCommandInfo{
		Name:           "widget get",
		PathParameters: []string{"widgetId"},
	}

	got, _, err := resolveGeneratedPathParameters(session, info, []string{"widget-123"}, commandSuggestion{})

	require.NoError(t, err)
	assert.Equal(t, []string{"widget-123"}, got)
}

func testResolveGeneratedResourceAmbiguousNames(t *testing.T) {
	resolver := NewResolver(NewCache())
	resolver.RegisterFetcher("machine", func(context.Context) ([]NamedItem, error) {
		return []NamedItem{
			{Name: "duplicate", ID: "machine-1"},
			{Name: "duplicate", ID: "machine-2"},
		}, nil
	})
	session := &Session{Resolver: resolver}
	descriptor := GeneratedPathResourceDescriptor("machine get", "machineId")

	_, supported, err := session.ResolveGeneratedResource(
		context.Background(),
		descriptor,
		nil,
		"Machine",
		"duplicate",
	)
	assert.True(t, supported)
	require.Error(t, err)
	assert.Contains(t, err.Error(), "ambiguous")

	item, supported, err := session.ResolveGeneratedResource(
		context.Background(),
		descriptor,
		nil,
		"Machine",
		"machine-2",
	)
	require.NoError(t, err)
	assert.True(t, supported)
	assert.Equal(t, "machine-2", item.ID)
}

func TestFetchAllocationConstraints_UsesIDWhenDisplayPartsAreEmpty(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = io.WriteString(w, `{"allocationConstraints":[{"id":"constraint-1"}]}`)
	}))
	defer server.Close()
	session := &Session{Client: appcli.NewClient(server.URL, "acme", "token", nil, false)}

	items, err := session.fetchAllocationConstraints(context.Background(), "allocation-1")

	require.NoError(t, err)
	require.Len(t, items, 1)
	assert.Equal(t, "constraint-1", items[0].Name)
}

func testGeneratedRackAndTrayPaths_SelectSiteBeforeResource(t *testing.T) {
	t.Helper()
	for _, test := range []struct {
		command      string
		resourcePath string
		resourceBody string
		finalPath    string
	}{
		{
			command:      "rack tasks get",
			resourcePath: "/v2/org/acme/nico/rack",
			resourceBody: `[{"id":"rack-1","name":"Rack One"}]`,
			finalPath:    "/v2/org/acme/nico/rack/rack-1/task",
		},
		{
			command:      "tray tasks get",
			resourcePath: "/v2/org/acme/nico/tray",
			resourceBody: `[{"id":"tray-1","name":"Tray One","componentId":"component-1"}]`,
			finalPath:    "/v2/org/acme/nico/tray/tray-1/task",
		},
	} {
		t.Run(test.command, func(t *testing.T) {
			requests := make(chan string, 3)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests <- r.URL.Path
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.Path {
				case "/v2/org/acme/nico/site":
					_, _ = io.WriteString(w, `[{"id":"site-1","name":"Site One"}]`)
				case test.resourcePath:
					_, _ = io.WriteString(w, test.resourceBody)
				case test.finalPath:
					_, _ = io.WriteString(w, `[]`)
				default:
					http.NotFound(w, r)
				}
			}))
			defer server.Close()

			session := NewSession(
				appcli.NewClient(server.URL, "acme", "token", nil, false),
				"acme",
				"",
			)
			var runErr error
			_ = captureStdout(func() {
				runErr = requireTUICommand(t, test.command).Run(session, nil)
			})
			require.NoError(t, runErr)
			assert.Equal(t, "site-1", session.Scope.SiteID)
			assert.Equal(t, "/v2/org/acme/nico/site", <-requests)
			assert.Equal(t, test.resourcePath, <-requests)
			assert.Equal(t, test.finalPath, <-requests)
		})
	}
}

func testGeneratedOptionalQueryFiltersAreNotForced(t *testing.T) {
	t.Helper()
	for _, test := range []struct {
		name     string
		args     []string
		wantType string
	}{
		{name: "required site only"},
		{name: "explicit optional filter", args: []string{"--type", "compute"}, wantType: "compute"},
	} {
		t.Run(test.name, func(t *testing.T) {
			requests := make(chan *http.Request, 2)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests <- r.Clone(r.Context())
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.Path {
				case "/v2/org/acme/nico/site":
					_, _ = io.WriteString(w, `[{"id":"site-1","name":"Site One"}]`)
				case "/v2/org/acme/nico/tray/validation":
					_, _ = io.WriteString(w, `{"valid":true}`)
				default:
					http.NotFound(w, r)
				}
			}))
			defer server.Close()

			session := NewSession(
				appcli.NewClient(server.URL, "acme", "token", nil, false),
				"acme",
				"",
			)
			var runErr error
			_ = captureStdout(func() {
				runErr = requireTUICommand(
					t,
					"tray validate-trays validate-trays",
				).Run(session, test.args)
			})
			require.NoError(t, runErr)

			siteRequest := <-requests
			assert.Equal(t, "/v2/org/acme/nico/site", siteRequest.URL.Path)
			validationRequest := <-requests
			assert.Equal(t, "/v2/org/acme/nico/tray/validation", validationRequest.URL.Path)
			assert.Equal(t, "site-1", validationRequest.URL.Query().Get("siteId"))
			assert.Equal(t, test.wantType, validationRequest.URL.Query().Get("type"))
			for _, optional := range []string{
				"componentId", "manufacturer", "name", "rackId", "rackName", "slotId",
			} {
				assert.Empty(t, validationRequest.URL.Query().Get(optional), optional)
			}
		})
	}
}

func TestSplitCommandArguments_PreservesQuotedJSON(t *testing.T) {
	got, err := splitCommandArguments(`--data '{"name": "two words"}' machine-1`)
	require.NoError(t, err)
	assert.Equal(t, []string{"--data", `{"name": "two words"}`, "machine-1"}, got)
}

func TestSplitCommandArguments_RejectsUnterminatedQuote(t *testing.T) {
	_, err := splitCommandArguments(`--data '{"name":"broken"}`)
	require.Error(t, err)
	assert.Contains(t, err.Error(), "unterminated")
}

func TestMergeGeneratedDataFieldPreservesJSONNumberLiterals(t *testing.T) {
	info := appcli.GeneratedCommandInfo{
		Flags: []appcli.GeneratedCommandFlag{{Name: "data", TakesValue: true}},
	}

	got, err := mergeGeneratedDataField(
		info,
		[]string{"--data", `{"count":9007199254740993}`},
		"siteId",
		"site-1",
	)

	require.NoError(t, err)
	require.Len(t, got, 2)
	assert.Contains(t, got[1], `"count":9007199254740993`)
	assert.Contains(t, got[1], `"siteId":"site-1"`)
}

func TestMergeGeneratedDataFieldRejectsTrailingJSON(t *testing.T) {
	info := appcli.GeneratedCommandInfo{
		Flags: []appcli.GeneratedCommandFlag{{Name: "data", TakesValue: true}},
	}

	_, err := mergeGeneratedDataField(
		info,
		[]string{"--data", `{"count":1}{"count":2}`},
		"siteId",
		"site-1",
	)

	require.Error(t, err)
	assert.Contains(t, err.Error(), "request body is not JSON")
}

func TestLogGeneratedCommandQuotesShellUnsafeArguments(t *testing.T) {
	output := captureStdout(func() {
		logGeneratedCommand(
			&Session{},
			appcli.GeneratedCommandInfo{Name: "machine get"},
			[]string{"plain", "$HOME;touch", "O'Brien"},
		)
	})

	assert.Contains(t, output, "machine get plain '$HOME;touch' 'O'\"'\"'Brien'")
}

func TestValidateGeneratedBodyArguments_RejectsCompetingInputs(t *testing.T) {
	info := appcli.GeneratedCommandInfo{
		Flags: []appcli.GeneratedCommandFlag{
			{Name: "data", TakesValue: true},
			{Name: "password", TakesValue: true},
		},
		BodyFields: []appcli.GeneratedCommandBodyField{{
			JSONName: "password",
			FlagName: "password",
		}},
	}
	err := validateGeneratedBodyArguments(info, []string{
		"--data", `{"password":"secret"}`,
		"--password", "other-secret",
	})
	require.Error(t, err)
	assert.Contains(t, err.Error(), "--data cannot be combined")
}

func TestMatchCommandLine_UsesLongestBoundaryMatch(t *testing.T) {
	commands := []Command{
		{Name: "rule list", Description: "short"},
		{Name: "rule list-rules list-rules", Description: "long"},
	}
	commandMap := map[string]Command{}
	for _, command := range commands {
		commandMap[command.Name] = command
	}

	command, rest, ok := matchCommandLine("rule list-rules list-rules --all", commandMap, commands)
	require.True(t, ok)
	assert.Equal(t, "rule list-rules list-rules", command.Name)
	assert.Equal(t, "--all", rest)
}

func commandNames(commands []Command) map[string]struct{} {
	names := make(map[string]struct{}, len(commands))
	for _, command := range commands {
		names[command.Name] = struct{}{}
	}
	return names
}

func requireTUICommand(t *testing.T, name string) Command {
	t.Helper()
	for _, command := range AllCommands() {
		if command.Name == name {
			return command
		}
	}
	t.Fatalf("TUI command %q not found", name)
	return Command{}
}

func requireGeneratedInfo(t *testing.T, name string) appcli.GeneratedCommandInfo {
	t.Helper()
	for _, info := range embeddedGeneratedCommandInfos {
		if info.Name == name {
			return info
		}
	}
	t.Fatalf("generated command info %q not found", name)
	return appcli.GeneratedCommandInfo{}
}

func TestRunGeneratedTUICommand(t *testing.T) {
	for _, test := range []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "machine power aliases", run: testMachinePowerAliasesExecuteSameOperation},
		{name: "read-only session client and scope", run: testGeneratedCommand_ReadOnlyUsesSessionClientScopeAndFetchesAll},
		{name: "explicit pagination", run: testGeneratedCommand_ExplicitPaginationIsNotOverridden},
		{name: "required query", run: testGeneratedCommand_PromptsForRequiredQuery},
		{name: "mutation confirmation and cache invalidation", run: testGeneratedCommand_MutationConfirmsRedactsAndInvalidatesCache},
		{name: "prefix mutation response validation", run: testRunGeneratedTUICommandPrefixResponses},
		{name: "cancelled mutation", run: testGeneratedCommand_CancelledMutationDoesNotCallAPI},
		{name: "machine force deletion", run: testGeneratedCommand_MachineDeleteOffersForceMode},
		{name: "help-like values", run: testGeneratedCommand_HelpLikeValuesDoNotBypassConfirmation},
		{name: "data-file array scope", run: testGeneratedCommand_DataFileArrayInheritsSiteScope},
		{name: "unpaginated list", run: testGeneratedCommand_UnpaginatedListDoesNotFetchAll},
		{name: "resource names and API errors", run: testGeneratedCommand_ResolvesNamesAndReturnsAPIErrors},
		{name: "rule Site selection", run: testGeneratedRuleGet_ResolvesSiteBeforeRule},
		{name: "task automation rule selectors", run: testRunGeneratedTUICommand_AutomationRules},
		{name: "rule JSON input", run: testGeneratedRuleCreate_OpaqueJSONPreservesAuthoredSite},
		{name: "rack and tray Site selection", run: testGeneratedRackAndTrayPaths_SelectSiteBeforeResource},
		{name: "tray state selectors", run: testGeneratedTrayState_Selectors},
		{name: "rack state selectors", run: testGeneratedRackState_Selectors},
		{name: "selected rack and JSON site", run: testSelectedRackBodySite},
		{name: "repeated site flags", run: testRepeatedSiteFilters},
		{name: "optional query filters", run: testGeneratedOptionalQueryFiltersAreNotForced},
		{name: "guided create resource names", run: testGeneratedTUICommandGuidedBodyResolvesNamesToIDs},
		{name: "resource selectors", run: testRunGeneratedTUICommand_ResourceSelectors},
		{name: "registered Sites", run: testRunGeneratedTUICommand_RegisteredSites},
		{name: "expected machine SKU Site", run: testRunGeneratedTUICommandExpectedMachineSKU},
		{name: "domain body Site", run: testRunGeneratedTUICommand_DomainBodyScope},
		{name: "DPU Machine body Site", run: testRunGeneratedTUICommand_DPUMachineBodyScope},
	} {
		t.Run(test.name, test.run)
	}
}

func testRunGeneratedTUICommandExpectedMachineSKU(t *testing.T) {
	for _, test := range []struct {
		name  string
		scope Scope
	}{
		{name: "expected machine update uses selected Site without saving scope"},
		{
			name:  "expected machine update preserves explicit Site scope",
			scope: Scope{SiteID: "site-a", SiteName: "Site A"},
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			const machineID = "00000000-0000-4000-8000-000000000001"
			type request struct {
				method string
				path   string
				query  url.Values
				body   string
			}
			machines := []map[string]string{
				{"id": "00000000-0000-4000-8000-000000000002", "siteId": "site-b", "bmcMacAddress": "00:11:22:33:44:66"},
				{"id": machineID, "siteId": "site-a", "bmcMacAddress": "00:11:22:33:44:55"},
			}
			skus := []map[string]string{
				{"id": "sku-a", "siteId": "site-a", "deviceType": "Host"},
				{"id": "sku-b", "siteId": "site-b", "deviceType": "Host"},
			}
			var requests []request
			var requestsMu sync.Mutex
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				body, err := io.ReadAll(r.Body)
				assert.NoError(t, err)
				requestsMu.Lock()
				requests = append(requests, request{method: r.Method, path: r.URL.Path, query: r.URL.Query(), body: string(body)})
				requestsMu.Unlock()
				w.Header().Set("Content-Type", "application/json")
				var items []map[string]string
				switch {
				case r.Method == http.MethodGet && r.URL.Path == "/v2/org/acme/nico/expected-machine":
					items = machines
				case r.Method == http.MethodGet && r.URL.Path == "/v2/org/acme/nico/sku":
					items = skus
				case r.Method == http.MethodPatch && r.URL.Path == "/v2/org/acme/nico/expected-machine/"+machineID:
					_, err = io.WriteString(w, `{"id":"`+machineID+`","siteId":"site-a","skuId":"sku-a"}`)
					assert.NoError(t, err)
					return
				default:
					http.NotFound(w, r)
					return
				}
				var filtered []map[string]string
				for _, item := range items {
					if r.URL.Query().Get("siteId") == "" || item["siteId"] == r.URL.Query().Get("siteId") {
						filtered = append(filtered, item)
					}
				}
				assert.NoError(t, json.NewEncoder(w).Encode(filtered))
			}))
			defer server.Close()

			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope = test.scope
			// A cached list spanning Sites must not replace the scoped SKU request.
			session.Cache.Set("sku", []NamedItem{
				{ID: "sku-a", Name: "Host", Extra: map[string]string{"siteId": "site-a"}},
				{ID: "sku-b", Name: "Host", Extra: map[string]string{"siteId": "site-b"}},
			})

			// Each optional field takes one answer: skip all but `skuId`, whose
			// single Site-filtered result is selected automatically.
			var input strings.Builder
			input.WriteString("\n") // Accept guided input.
			for _, field := range generatedCommandInfoByName(t, "expected-machine update").BodyFormFields {
				if field.JSONName == "skuId" {
					input.WriteString("y")
				}
				input.WriteString("\n")
			}
			input.WriteString("y\n") // Confirm the PATCH.
			command := requireTUICommand(t, "expected-machine update")
			require.NotNil(t, command.Run)
			_, err := withStdin(t, input.String(), func() (string, error) {
				return "", command.Run(session, []string{machineID})
			})
			require.NoError(t, err)

			requestsMu.Lock()
			defer requestsMu.Unlock()
			require.Len(t, requests, 3)
			machineRequest := requests[0]
			skuRequest := requests[1]
			updateRequest := requests[2]
			assert.Equal(t, "/v2/org/acme/nico/expected-machine", machineRequest.path)
			assert.Equal(t, test.scope.SiteID, machineRequest.query.Get("siteId"))
			assert.Equal(t, "/v2/org/acme/nico/sku", skuRequest.path)
			assert.Equal(t, "site-a", skuRequest.query.Get("siteId"))
			assert.Equal(t, http.MethodPatch, updateRequest.method)
			assert.Equal(t, "/v2/org/acme/nico/expected-machine/"+machineID, updateRequest.path)
			assert.JSONEq(t, `{"skuId":"sku-a"}`, updateRequest.body)
			assert.Equal(t, test.scope, session.Scope)
		})
	}
}

func TestResolveGeneratedPathParameters(t *testing.T) {
	for _, test := range []struct {
		name string
		run  func(*testing.T)
	}{
		{name: "dependent lists", run: testResolveGeneratedPathParameters_UsesDependentListSurfaces},
		{name: "explicit unsupported ID", run: testResolveGeneratedPathParameters_PreservesExplicitUnsupportedID},
		{name: "explicit discovery values", run: testResolveGeneratedPathParameters_ExplicitDiscoveryValues},
	} {
		t.Run(test.name, test.run)
	}
}

func testResolveGeneratedResourceCaseMatching(t *testing.T) {
	const domains = `[{"id":"domain-a"},{"id":"Domain-A"}]`
	tests := []struct {
		name         string
		command      string
		listResponse string
		value        string
		wantID       string
		wantErr      string
	}{
		{
			name: "NVLink domain lowercase ID", command: "domain get",
			listResponse: domains, value: "domain-a", wantID: "domain-a",
		},
		{
			name: "NVLink domain mixed-case ID", command: "domain get",
			listResponse: domains, value: "Domain-A", wantID: "Domain-A",
		},
		{
			name: "NVLink domain ID in another case", command: "domain get",
			listResponse: domains, value: "DOMAIN-A", wantErr: `no domain matching "DOMAIN-A"`,
		},
		{
			name: "expected rack group name in another case", command: "expected-rack-group get",
			listResponse: `[{"id":"group-1","name":"Group One","siteId":"site-1"}]`,
			value:        "group one", wantID: "group-1",
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, test.listResponse)
			}))
			defer server.Close()

			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = "site-1"
			info := requireGeneratedInfo(t, test.command)
			descriptor := GeneratedPathResourceDescriptor(
				info.Name,
				info.PathParameters[len(info.PathParameters)-1],
			)

			var (
				item *NamedItem
				err  error
			)
			_ = captureStdout(func() {
				item, _, err = session.ResolveGeneratedResource(
					context.Background(),
					descriptor,
					map[string]string{"siteId": "site-1"},
					"Resource",
					test.value,
				)
			})
			if test.wantErr != "" {
				require.Error(t, err)
				assert.Contains(t, err.Error(), test.wantErr)
				return
			}
			require.NoError(t, err)
			assert.Equal(t, test.wantID, item.ID)
		})
	}
}

// testSelectedRackBodySite checks that the JSON site matches the selected rack
// before the operator is asked to confirm a write.
func testSelectedRackBodySite(t *testing.T) {
	const site = "550e8400-e29b-41d4-a716-446655440000"
	for _, test := range []struct {
		name, siteID string
		wantRequest  bool
	}{
		// UUID spelling can differ between inventory and JSON.
		{"same site in uppercase", strings.ToUpper(site), true},
		// The other site can have a rack with the same external ID.
		{"other site", "550e8400-e29b-41d4-a716-446655440001", false},
	} {
		t.Run(test.name, func(t *testing.T) {
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				assert.Equal(t, http.MethodPatch, r.Method)
				assert.Equal(t, "/v2/org/acme/nico/rack/chosen/firmware", r.URL.Path)
				var body struct {
					SiteID string `json:"siteId"`
				}
				assert.NoError(t, json.NewDecoder(r.Body).Decode(&body))
				assert.Equal(t, test.siteID, body.SiteID)
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, `{"taskIds":[]}`)
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = site
			command := requireTUICommand(t, "rack firmware-update firmware-update-rack")
			selected := commandSuggestion{rackID: "chosen", siteID: site}

			input := "json\n" + fmt.Sprintf(`{"siteId":%q}`, test.siteID) + "\ny\n"
			output, err := withStdin(t, input, func() (string, error) {
				var runErr error
				out := captureStdout(func() {
					runErr = selected.run(session, command, []string{"Display Rack"})
				})
				return out, runErr
			})
			prompt := "Run rack firmware-update firmware-update-rack (PATCH)?"
			if test.wantRequest {
				require.NoError(t, err)
				assert.Contains(t, output, prompt)
				assert.Equal(t, int32(1), calls.Load())
			} else {
				require.ErrorContains(t, err, "request body specifies site")
				assert.NotContains(t, output, prompt)
				assert.Zero(t, calls.Load())
			}
		})
	}
}

// testRepeatedSiteFilters checks which sites reach REST and which one remains
// active for the next command when the operator repeats --site-id.
func testRepeatedSiteFilters(t *testing.T) {
	const siteA = "550e8400-e29b-41d4-a716-446655440001"
	const siteB = "550e8400-e29b-41d4-a716-446655440002"
	const previousSite = "550e8400-e29b-41d4-a716-446655440003"

	for _, test := range []struct {
		name, command, path, firstValue, activeSite string
		querySites                                  []string
		status                                      int
	}{
		{
			// A scalar option sends and selects only its last value.
			name: "scalar", command: "machine capabilities list", path: "machine-capability",
			activeSite: siteB, querySites: []string{siteB}, status: http.StatusOK,
		},
		{
			// An empty first filter is omitted on the wire. The first site sent becomes active.
			name: "empty first filter", command: "ipxe-template list", path: "ipxe-template",
			activeSite: siteA, querySites: []string{siteA, siteB}, status: http.StatusOK,
		},
		{
			// REST rejects the space. A later filter must not replace the active site.
			name: "whitespace first filter", command: "ipxe-template list", path: "ipxe-template",
			firstValue: " ", activeSite: previousSite, querySites: []string{" ", siteA, siteB}, status: http.StatusBadRequest,
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				assert.Equal(t, http.MethodGet, r.Method)
				assert.Equal(t, "/v2/org/acme/nico/"+test.path, r.URL.Path)
				assert.Equal(t, test.querySites, r.URL.Query()["siteId"])
				w.Header().Set("Content-Type", "application/json")
				w.WriteHeader(test.status)
				_, _ = io.WriteString(w, "[]")
			}))
			t.Cleanup(server.Close)
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = previousSite
			command := requireTUICommand(t, test.command)
			var err error
			_ = captureStdout(func() {
				err = command.Run(session, []string{"--site-id=" + test.firstValue, "--site-id", siteA, "--site-id", siteB})
			})
			if test.status == http.StatusOK {
				require.NoError(t, err)
			} else {
				require.ErrorContains(t, err, "400")
			}
			assert.Equal(t, int32(1), calls.Load())
			assert.Equal(t, test.activeSite, session.Scope.SiteID)
		})
	}
}

// testGeneratedRackState_Selectors checks which rack the TUI requests after an
// operator enters a name or ID, uses the picker, or accepts a completion.
func testGeneratedRackState_Selectors(t *testing.T) {
	for _, test := range []struct {
		name            string
		command         string
		args            []string
		completionInput string
		wantSuggestions []string
		wantMatchedName string
		wantErr         string
		listStatus      int
		listResponse    string
		escapedPath     string
		listCalls       int32
		initialScope    *Scope
		cachedRacks     []NamedItem
	}{
		{
			// A missing value must fail before replacing the active site or clearing its cache.
			name: "site flag followed by another option", args: []string{"--site-id", "site-2", "--site-id", "--output=json", "rack-a"},
			initialScope: &Scope{SiteID: "site-1", VpcID: "vpc-a"},
			cachedRacks:  []NamedItem{{ID: "rack-a"}}, wantErr: "option --site-id requires a value",
		},
		{
			// Power lookup still requires an exact ID when two rack names match.
			name: "ambiguous typed power target", command: "rack power-state get", args: []string{"SHARED"}, wantErr: "ambiguous rack",
			listResponse: `[{"id":"rack-a","name":"Shared"},{"id":"rack-b","name":"Shared"}]`, listCalls: 1,
		},
		{
			// Rack listing can fail while the firmware endpoint is healthy.
			name: "read by literal ID while inventory is unavailable",
			args: []string{"Rack-A"}, listStatus: http.StatusServiceUnavailable,
			escapedPath: "/v2/org/acme/nico/rack/Rack-A/firmware", listCalls: 1,
		},
		{
			// An exact external ID wins even if another rack uses it as a display name.
			name: "listed firmware ID also names a different rack", args: []string{"rack-a"},
			listResponse: `[{"id":"rack-b","name":"rack-a"},{"id":"rack-a","name":"Display Rack"}]`,
			escapedPath:  "/v2/org/acme/nico/rack/rack-a/firmware", listCalls: 1,
		},
		{
			// An ID repeated as a name must not redirect a case-sensitive firmware read.
			name: "literal ID differing only in case", args: []string{"Rack-A"},
			listResponse: `[{"id":"rack-a","name":"rack-a"}]`,
			escapedPath:  "/v2/org/acme/nico/rack/Rack-A/firmware", listCalls: 1,
		},
		{
			// Spaces and case belong to the supplied ID; inventory must not replace it.
			name: "unlisted ID retains surrounding spaces", args: []string{" Rack-A "},
			listResponse: `[{"id":"rack-a","name":"Lowercase rack"},{"id":"Rack-A","name":"Mixed case rack"}]`,
			escapedPath:  "/v2/org/acme/nico/rack/%20Rack-A%20/firmware", listCalls: 1,
		},
		{
			// The exact ID wins even when another rack differs only in case.
			name: "rack power prefers the exact ID", command: "rack power-state get",
			args: []string{"Rack-A"}, listCalls: 1,
			wantMatchedName: "Mixed case rack",
			listResponse:    `[{"id":"rack-a","name":"Lowercase rack"},{"id":"Rack-A","name":"Mixed case rack"}]`,
			escapedPath:     "/v2/org/acme/nico/rack/Rack-A/power",
		},
		{
			// A display name that is another rack's ID must not change the selection.
			name:            "completion inserts the selected ID",
			completionInput: "rack firmware-state get rack-b",
			wantSuggestions: []string{"rack firmware-state get rack-a", `rack firmware-state get "Other rack"`},
			listResponse:    `[{"id":"rack-a","name":"rack-b"},{"id":"rack-b","name":"Other rack"}]`,
			escapedPath:     "/v2/org/acme/nico/rack/rack-a/firmware", listCalls: 1,
		},
		{
			// A flag-like name stays positional through both argument parsers.
			name:            "completion inserts the positional delimiter",
			completionInput: "rack firmware-state get --site-id site-1 Selected",
			wantSuggestions: []string{"rack firmware-state get --site-id site-1 -- --Selected"},
			listResponse:    `[{"id":"--help","name":"--Selected"}]`,
			escapedPath:     "/v2/org/acme/nico/rack/--help/firmware", listCalls: 1,
		},
		{
			// Cached racks from the active Site must not supply an ID for another
			// Site. Completion itself must leave the active scope and cache intact.
			name:            "rack power completes names from the explicit Site",
			command:         "rack power-state get",
			completionInput: "rack power-state get --site-id site-a --site-id=site-1 Selected",
			wantSuggestions: []string{`rack power-state get --site-id site-a --site-id=site-1 "Selected rack"`},
			listResponse:    `[{"id":"rack-from-b","name":"Selected rack"}]`,
			escapedPath:     "/v2/org/acme/nico/rack/rack-from-b/power", listCalls: 1,
			initialScope: &Scope{SiteID: "site-a", SiteName: "Site A", VpcID: "vpc-a", VpcName: "VPC A"},
			cachedRacks:  []NamedItem{{ID: "rack-from-a", Name: "Selected rack"}},
		},
		{
			// A complete explicit Site flag also supports completion before the
			// session has selected any Site; it must not issue an unscoped list.
			name:            "completion uses an explicit Site without active scope",
			completionInput: "rack firmware-state get --site-id=site-1 Selected",
			wantSuggestions: []string{`rack firmware-state get --site-id=site-1 "Selected rack"`},
			listResponse:    `[{"id":"rack-from-b","name":"Selected rack"}]`,
			escapedPath:     "/v2/org/acme/nico/rack/rack-from-b/firmware", listCalls: 1,
			initialScope: &Scope{},
		},
		{
			// Dropping the explicit delimiter could print help successfully without a GET.
			name: "explicit dash-prefixed ID", args: []string{"--", "--help"},
			listResponse: `[]`,
			escapedPath:  "/v2/org/acme/nico/rack/--help/firmware", listCalls: 1,
		},
		{
			// The picker excludes the legacy row and passes the dash-prefixed ID as an argument.
			name:         "inventory picker",
			listResponse: `[{"name":"Legacy rack"},{"id":"--help","name":"Selected rack"}]`,
			escapedPath:  "/v2/org/acme/nico/rack/--help/firmware", listCalls: 1,
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			var listCalls, stateCalls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				assert.Equal(t, http.MethodGet, r.Method)
				assert.Equal(t, "site-1", r.URL.Query().Get("siteId"))
				w.Header().Set("Content-Type", "application/json")
				if r.URL.Path == "/v2/org/acme/nico/rack" {
					if listCalls.Add(1) > 1 {
						// Re-resolving a selected name could now send the request to this other rack.
						_, _ = io.WriteString(w, `[{"id":"different","name":"Selected rack"}]`)
						return
					}
					if test.listStatus != 0 {
						w.WriteHeader(test.listStatus)
						return
					}
					_, err := io.WriteString(w, test.listResponse)
					assert.NoError(t, err)
					return
				}
				stateCalls.Add(1)
				assert.Equal(t, test.escapedPath, r.URL.EscapedPath())
				_, err := io.WriteString(w, `{"id":"rack-result","components":[]}`)
				assert.NoError(t, err)
			}))
			t.Cleanup(server.Close)
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope = Scope{SiteID: "site-1", SiteName: "Site One"}
			if test.initialScope != nil {
				session.Scope = *test.initialScope
			}
			if test.cachedRacks != nil {
				session.Cache.Set("rack", test.cachedRacks)
			}
			commandName := test.command
			if commandName == "" {
				commandName = "rack firmware-state get"
			}
			command := requireTUICommand(t, commandName)
			require.NotNil(t, command.Run)

			var selected commandSuggestion
			args := test.args
			if test.completionInput != "" {
				// Pass the displayed completion through the REPL parser and selection handler.
				suggestions := new(lineCompletion).getAllSuggestions(session, test.completionInput, []string{command.Name})
				require.Equal(t, test.wantSuggestions, suggestionLines(suggestions))
				selected = suggestions[0]
				if test.initialScope != nil {
					// Only executing the completed command may persist the new Site.
					assert.Equal(t, *test.initialScope, session.Scope)
					assert.Equal(t, test.cachedRacks, session.Cache.Get("rack"))
				}
				var parseErr error
				args, parseErr = splitCommandArguments(strings.TrimPrefix(selected.line, command.Name+" "))
				require.NoError(t, parseErr)
			}

			var runErr error
			output := captureStdout(func() {
				runErr = selected.run(session, command, args)
			})

			assert.Equal(t, test.listCalls, listCalls.Load())
			if test.wantErr != "" {
				require.ErrorContains(t, runErr, test.wantErr)
				assert.Zero(t, stateCalls.Load())
				if test.initialScope != nil {
					assert.Equal(t, *test.initialScope, session.Scope)
					assert.Equal(t, test.cachedRacks, session.Cache.Get("rack"))
				}
				return
			}
			require.NoError(t, runErr)
			assert.Equal(t, int32(1), stateCalls.Load())
			assert.Contains(t, output, `"components"`)
			if test.wantMatchedName != "" {
				assert.Contains(t, output, test.wantMatchedName)
				assert.Contains(t, output, "(matched)")
			}
			assert.Equal(t, "site-1", session.Scope.SiteID)
		})
	}
}

// testGeneratedTrayState_Selectors distinguishes direct MAC reads from names
// that need inventory resolution before reaching a tray state endpoint.
func testGeneratedTrayState_Selectors(t *testing.T) {
	for _, test := range []struct {
		command  string
		endpoint string
		selector string
		id       string
		lookup   bool
	}{
		// Firmware must send the MAC directly to its read endpoint.
		{command: "tray firmware-state get", endpoint: "firmware", selector: "aa:bb:cc:dd:ee:ff", id: "aa:bb:cc:dd:ee:ff"},
		// Power also accepts MACs at the API, even before inventory assigns a managed ID.
		{command: "tray power-state get", endpoint: "power", selector: "aa:bb:cc:dd:ee:ff", id: "aa:bb:cc:dd:ee:ff"},
		// A name must still resolve to the managed component ID through inventory.
		{command: "tray firmware-state get", endpoint: "firmware", selector: "Tray One", id: "managed-tray", lookup: true},
	} {
		t.Run(test.endpoint+"/"+test.selector, func(t *testing.T) {
			path := "/v2/org/acme/nico/tray/" + test.id + "/" + test.endpoint
			requests := make(chan string, 10)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests <- r.Method + " " + r.URL.Path
				assert.Equal(t, "site-1", r.URL.Query().Get("siteId"))
				if test.lookup && r.Method == http.MethodGet && r.URL.Path == "/v2/org/acme/nico/tray" {
					w.Header().Set("Content-Type", "application/json")
					_, err := io.WriteString(w, `[{"id":"managed-tray","name":"Tray One","type":"NVSwitch"}]`)
					assert.NoError(t, err)
					return
				}
				if r.Method != http.MethodGet || r.URL.Path != path {
					http.NotFound(w, r)
					return
				}
				w.Header().Set("Content-Type", "application/json")
				_, err := io.WriteString(w, `{"id":null,"type":"NVSwitch","rackId":null,"actual":{},"desired":{},"operations":{}}`)
				assert.NoError(t, err)
			}))
			t.Cleanup(server.Close)
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope = Scope{SiteID: "site-1", SiteName: "Site One"}

			command := requireTUICommand(t, test.command)
			var runErr error
			output := captureStdout(func() {
				runErr = command.Run(session, []string{test.selector})
			})

			require.NoError(t, runErr)
			assert.Contains(t, output, "NVSwitch")
			if test.lookup {
				require.Len(t, requests, 2, "a name requires inventory resolution before reading state")
				assert.Equal(t, "GET /v2/org/acme/nico/tray", <-requests)
			} else {
				require.Len(t, requests, 1, "an explicit MAC bypasses inventory-name resolution")
			}
			assert.Equal(t, "GET "+path, <-requests)
		})
	}
}

func testRunGeneratedTUICommand_AutomationRules(t *testing.T) {
	const siteID = "550e8400-e29b-41d4-a716-446655440000"
	const policyID = "63f1c140-81c9-4711-8c3a-1664aaed2cd9"
	const secondID = "70e8d05e-4509-4623-a178-3761ce3a3b14"
	updateBody := `{"siteId":"` + siteID + `","enabled":true}`
	bindingUpdateBody := `{"siteId":"` + siteID + `","trigger":"HardwareLeak","ruleId":"` + policyID + `","scopeType":"Rack","rackId":"rack-one","expectedRevision":"7"}`
	bindingBody := `{"siteId":"` + siteID + `","trigger":"HardwareLeak","ruleId":"` + policyID + `","scopeType":"Rack","rackId":"rack-one"}`
	for _, test := range []struct {
		name      string
		command   string
		args      []string
		scopeSite string
		duplicate bool
		wantID    string
		body      string
		binding   bool
		wantError string
	}{
		{name: "select Site before policy", command: "task automation rule get", wantID: policyID},
		{name: "exact ID among duplicate names in explicit Site", command: "task automation rule get", scopeSite: "old-site", duplicate: true, args: []string{"--site-id", siteID, secondID}, wantID: secondID},
		{name: "ambiguous policy name", command: "task automation rule get", scopeSite: siteID, duplicate: true, args: []string{"Shared"}, wantError: "ambiguous automation-rule"},
		{name: "update name resolved in JSON Site", command: "task automation rule update", scopeSite: "old-site", args: []string{"--data", updateBody, "Leakage"}, wantID: policyID, body: updateBody},
		{name: "Rack binding uses JSON Site before Rack", command: "task automation rule binding create", scopeSite: "old-site", args: []string{"--data", bindingBody}, wantID: policyID, body: bindingBody, binding: true},
		{name: "Rack binding update preserves revision", command: "task automation rule binding update", scopeSite: "old-site", args: []string{"--data", bindingUpdateBody}, wantID: policyID, body: bindingUpdateBody, binding: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			type request struct {
				method string
				path   string
				query  url.Values
				body   string
			}
			requests := make(chan request, 8)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				body, err := io.ReadAll(r.Body)
				assert.NoError(t, err)
				requests <- request{r.Method, r.URL.Path, r.URL.Query(), string(body)}
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.Path {
				case "/v2/org/acme/nico/site":
					_, _ = fmt.Fprintf(w, `[{"id":%q,"name":"Selected Site"}]`, siteID)
				case "/v2/org/acme/nico/task/automation/rule":
					assert.Equal(t, siteID, r.URL.Query().Get("siteId"))
					name := "Leakage"
					if test.duplicate {
						name = "Shared"
					}
					items := []map[string]any{{"id": policyID, "name": name, "enabled": false, "readOnly": false}}
					if test.duplicate {
						items = append(items, map[string]any{"id": secondID, "name": name, "enabled": true, "readOnly": false})
					}
					assert.NoError(t, json.NewEncoder(w).Encode(items))
				case "/v2/org/acme/nico/rack":
					assert.Equal(t, siteID, r.URL.Query().Get("siteId"))
					_, _ = io.WriteString(w, `[{"id":"rack-one","name":"Rack One"}]`)
				case "/v2/org/acme/nico/task/automation/rule/" + policyID, "/v2/org/acme/nico/task/automation/rule/" + secondID:
					_, _ = fmt.Fprintf(w, `{"id":%q,"name":"Leakage","enabled":true}`, test.wantID)
				case "/v2/org/acme/nico/task/automation/rule/binding":
					_, _ = fmt.Fprintf(w, `{"ruleId":%q,"trigger":"HardwareLeak","scopeType":"Rack","rackId":"rack-one"}`, policyID)
				default:
					t.Errorf("unexpected request: %s %s", r.Method, r.URL)
					http.NotFound(w, r)
				}
			}))
			defer server.Close()
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = test.scopeSite
			session.Cache.Set("automation-rule", []NamedItem{{ID: "stale-policy", Name: "Leakage"}})
			session.Cache.Set("rack", []NamedItem{{ID: "stale-rack", Name: "Rack One"}})
			if test.scopeSite != "" {
				session.Cache.Set("site", []NamedItem{{ID: siteID, Name: "Selected Site"}, {ID: "old-site", Name: "Old Site"}})
			}
			_, err := runSpecializedCommandWithInput(t, "y\n", func() error {
				return requireTUICommand(t, test.command).Run(session, test.args)
			})
			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
			} else {
				require.NoError(t, err)
			}
			if test.binding {
				assert.Equal(t, test.scopeSite, session.Scope.SiteID)
			} else {
				assert.Equal(t, siteID, session.Scope.SiteID)
			}
			var recorded []request
			for len(requests) > 0 {
				recorded = append(recorded, <-requests)
			}
			if test.wantError != "" {
				require.Len(t, recorded, 1)
				assert.Equal(t, "/v2/org/acme/nico/task/automation/rule", recorded[0].path)
				return
			}
			if test.binding {
				require.Len(t, recorded, 1)
			} else if test.scopeSite == "" {
				require.Len(t, recorded, 3)
				assert.Equal(t, "/v2/org/acme/nico/site", recorded[0].path)
			} else {
				require.Len(t, recorded, 2)
			}
			last := recorded[len(recorded)-1]
			if test.binding {
				method := http.MethodPost
				if strings.HasSuffix(test.command, " update") {
					method = http.MethodPatch
				}
				assert.Equal(t, method, last.method)
				assert.Equal(t, "/v2/org/acme/nico/task/automation/rule/binding", last.path)
			} else {
				assert.Equal(t, "/v2/org/acme/nico/task/automation/rule/"+test.wantID, last.path)
			}
			if test.body != "" {
				if !test.binding {
					assert.Equal(t, http.MethodPatch, last.method)
				}
				assert.JSONEq(t, test.body, last.body)
				assert.False(t, last.query.Has("siteId"))
			} else {
				assert.Equal(t, http.MethodGet, last.method)
				assert.Equal(t, siteID, last.query.Get("siteId"))
			}
		})
	}
}
