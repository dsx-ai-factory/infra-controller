// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package tls

import (
	"bytes"
	"encoding/json"
	"io"
	"testing"

	"github.com/rs/zerolog"
	"github.com/sirupsen/logrus"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestLogHook_Fire(t *testing.T) {
	tcs := []struct {
		descr     string
		level     logrus.Level
		threshold zerolog.Level
		wantLevel string
	}{
		{descr: "renewal information", level: logrus.InfoLevel, wantLevel: "info"},
		{descr: "CA change warning", level: logrus.WarnLevel, wantLevel: "warn"},
		{descr: "reload error", level: logrus.ErrorLevel, wantLevel: "error"},
		{descr: "service threshold suppresses information", level: logrus.InfoLevel, threshold: zerolog.ErrorLevel},
	}

	for _, tc := range tcs {
		t.Run(tc.descr, func(t *testing.T) {
			var logs bytes.Buffer
			// The component field stands for whatever context the service
			// already put on the logger it hands the bridge.
			logger := zerolog.New(&logs).Level(tc.threshold).With().Str("component", "site-manager").Logger()
			hook := logHook{logger: logger}
			require.Contains(t, hook.Levels(), tc.level)

			entry := &logrus.Entry{Level: tc.level, Message: "TLS diagnostic", Data: logrus.Fields{"path": "ca.crt"}}
			require.NoError(t, hook.Fire(entry))

			if tc.wantLevel == "" {
				assert.Empty(t, logs.String())
				return
			}
			var record map[string]any
			require.NoError(t, json.Unmarshal(logs.Bytes(), &record))
			assert.Equal(t, tc.wantLevel, record[zerolog.LevelFieldName])
			assert.Equal(t, "TLS diagnostic", record[zerolog.MessageFieldName])
			assert.Equal(t, "site-manager", record["component"])
			assert.Equal(t, "ca.crt", record["path"])
		})
	}
}

func TestNewLogrusBridge(t *testing.T) {
	tcs := []struct {
		descr     string
		emit      func(*logrus.Logger)
		wantLevel string
		wantMsg   string
		wantPath  string
	}{
		{
			descr:     "renewal information",
			emit:      func(l *logrus.Logger) { l.Info("Updated certificate") },
			wantLevel: "info",
			wantMsg:   "Updated certificate",
		},
		{
			descr:     "CA change warning",
			emit:      func(l *logrus.Logger) { l.Warn("CA has changed") },
			wantLevel: "warn",
			wantMsg:   "CA has changed",
		},
		{
			// NewDynTLSCfg reports its CA diagnostics through WithField, so
			// the path has to survive the hand off to zerolog.
			descr:     "error carries the field the reloader attached",
			emit:      func(l *logrus.Logger) { l.WithField("path", "ca.crt").Error("bad bundle") },
			wantLevel: "error",
			wantMsg:   "bad bundle",
			wantPath:  "ca.crt",
		},
	}

	for _, tc := range tcs {
		t.Run(tc.descr, func(t *testing.T) {
			var service bytes.Buffer
			logger := zerolog.New(&service).With().Str("component", "site-manager").Logger()
			bridge := NewLogrusBridge(logger)
			// Its own formatted output goes nowhere, so a diagnostic reaches
			// the operator once rather than twice in two formats.
			assert.Equal(t, io.Discard, bridge.Out)

			tc.emit(bridge)

			var record map[string]any
			require.NoError(t, json.Unmarshal(service.Bytes(), &record))
			assert.Equal(t, tc.wantLevel, record[zerolog.LevelFieldName])
			assert.Equal(t, tc.wantMsg, record[zerolog.MessageFieldName])
			assert.Equal(t, "site-manager", record["component"])
			if tc.wantPath != "" {
				assert.Equal(t, tc.wantPath, record["path"])
			}
		})
	}
}
