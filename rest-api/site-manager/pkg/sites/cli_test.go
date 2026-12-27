// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package sites

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"os"
	"testing"

	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	cli "github.com/urfave/cli/v2"
	"k8s.io/client-go/rest"

	"github.com/NVIDIA/infra-controller/rest-api/site-manager/internal/authz"
)

// unsetEnv clears names for the duration of the test, so a developer's shell
// cannot change what a flag default resolves to.
func unsetEnv(t *testing.T, names ...string) {
	t.Helper()

	for _, name := range names {
		previous, set := os.LookupEnv(name)
		if !set {
			continue
		}
		require.NoError(t, os.Unsetenv(name))
		t.Cleanup(func() { require.NoError(t, os.Setenv(name, previous)) })
	}
}

// parseAuthzConfig runs the command's flags over an empty argument list and
// returns the authz.Config the real Action would build from them.
func parseAuthzConfig(t *testing.T) authz.Config {
	t.Helper()

	var parsed authz.Config
	cmd := NewCommand()
	app := &cli.App{
		Name:  cmd.Name,
		Flags: cmd.Flags,
		Action: func(c *cli.Context) error {
			// Mirrors how the real Action reads these flags.
			parsed = authz.Config{
				Mode:              authz.Mode(c.String("authorization-mode")),
				AllowedIdentities: c.StringSlice("allowed-identities"),
				ClientCAFile:      c.String("client-ca-file"),
			}
			return nil
		},
	}
	require.NoError(t, app.RunContext(context.Background(), []string{"site-manager"}))
	return parsed
}

func TestNewCommand(t *testing.T) {
	authorizationModes := []struct {
		name string
		// emptyMode sets SITE_AUTH_MODE to nothing rather than leaving it
		// absent, which the flag reads as a supplied empty value.
		emptyMode bool
		wantMode  authz.Mode
		wantError string
	}{
		{
			// The mode a deployment gets when it sets no SITE_AUTH_
			// variables, such as the kustomize base. Every other mode needs a
			// client CA that such a deployment has never configured, so any
			// other default stops Site Manager from starting there.
			name:     "no authorization variables default to disabled",
			wantMode: authz.ModeDisabled,
		},
		{
			// The one way the flag default can be lost. Resolving an empty
			// value to DISABLED would serve the Site routes to anyone, so
			// Site Manager must refuse to start.
			name:      "an empty authorization mode is rejected",
			emptyMode: true,
			wantError: "authorization mode must be",
		},
	}

	for _, tt := range authorizationModes {
		t.Run(tt.name, func(t *testing.T) {
			unsetEnv(t, "SITE_AUTH_MODE", "SITE_AUTH_ALLOWED_IDENTITIES", "SITE_AUTH_CLIENT_CA_FILE")
			if tt.emptyMode {
				t.Setenv("SITE_AUTH_MODE", "")
			}

			parsed := parseAuthzConfig(t)
			require.Equal(t, tt.wantMode, parsed.Mode, "the value the flag resolves to")

			authorizer, err := siteRouteIdentity(parsed)
			if tt.wantError != "" {
				assert.ErrorContains(t, err, tt.wantError)
				return
			}
			require.NoError(t, err, "the default must not stop Site Manager from starting")
			assert.Nil(t, authorizer, "the default must leave the Site routes unauthenticated")
		})
	}

	// Existing invocations with the deprecated --sentry-dsn flag must still
	// start. The flag only logs a warning.
	t.Run("the deprecated sentry dsn flag is accepted", func(t *testing.T) {
		// Outside a cluster the Action fails to build its Site CRD client
		// instead of serving. The warning is logged before that.
		t.Setenv("KUBERNETES_SERVICE_HOST", "")
		t.Setenv("SENTRY_DSN", "")

		var logs bytes.Buffer
		previousLogger := log.Logger
		log.Logger = zerolog.New(&logs)
		t.Cleanup(func() { log.Logger = previousLogger })

		cmd := NewCommand()
		app := &cli.App{Name: cmd.Name, Flags: cmd.Flags, Action: cmd.Action}
		err := app.RunContext(context.Background(), []string{"site-manager", "--sentry-dsn", "https://key@sentry.example/1"})
		require.ErrorIs(t, err, rest.ErrNotInCluster)

		var warnings []string
		lines := bufio.NewScanner(&logs)
		for lines.Scan() {
			entry := map[string]any{}
			require.NoError(t, json.Unmarshal(lines.Bytes(), &entry))
			if entry[zerolog.LevelFieldName] == zerolog.LevelWarnValue {
				warnings = append(warnings, entry[zerolog.MessageFieldName].(string))
			}
		}
		assert.Equal(t, []string{"--sentry-dsn / SENTRY_DSN is deprecated and ignored"}, warnings)
	})
}
