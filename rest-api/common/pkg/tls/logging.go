// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package tls

import (
	"io"

	"github.com/rs/zerolog"
	"github.com/sirupsen/logrus"
)

// logHook forwards DynTLSCfg's diagnostics to a zerolog logger.
type logHook struct {
	logger zerolog.Logger
}

func (h logHook) Levels() []logrus.Level {
	return []logrus.Level{logrus.InfoLevel, logrus.WarnLevel, logrus.ErrorLevel}
}

func (h logHook) Fire(entry *logrus.Entry) error {
	level := zerolog.InfoLevel
	switch entry.Level {
	case logrus.WarnLevel:
		level = zerolog.WarnLevel
	case logrus.ErrorLevel:
		level = zerolog.ErrorLevel
	}
	h.logger.WithLevel(level).Fields(map[string]any(entry.Data)).Msg(entry.Message)
	return nil
}

// NewLogrusBridge returns the logger to hand NewDynTLSCfg from a service that
// logs with zerolog. It discards its own formatted output and forwards every
// record to logger, so certificate reload diagnostics join the service log
// instead of appearing on stderr in a second format.
func NewLogrusBridge(logger zerolog.Logger) *logrus.Logger {
	bridge := logrus.New()
	bridge.SetOutput(io.Discard)
	bridge.AddHook(logHook{logger: logger})
	return bridge
}
