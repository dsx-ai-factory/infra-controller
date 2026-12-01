// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	validation "github.com/go-ozzo/ozzo-validation/v4"
)

// APIMachineValidationPlugin is the container plugin that runs a Machine validation test revision.
type APIMachineValidationPlugin struct {
	Image          string                 `json:"image"`
	Entrypoint     []string               `json:"entrypoint"`
	Parameters     map[string]interface{} `json:"parameters"`
	Privileged     bool                   `json:"privileged"`
	HostAccessFull bool                   `json:"hostAccessFull"`
}

// NewAPIMachineValidationPlugin returns the API plugin for a Core plugin, or nil when there is none.
func NewAPIMachineValidationPlugin(proto *corev1.MachineValidationPlugin) *APIMachineValidationPlugin {
	if proto == nil {
		return nil
	}
	plugin := &APIMachineValidationPlugin{}
	plugin.FromProto(proto)
	return plugin
}

// Validate checks that the plugin names an image and a non-empty entrypoint.
func (p *APIMachineValidationPlugin) Validate() error {
	return validation.ValidateStruct(p,
		validation.Field(&p.Image,
			validation.Required.Error(validationErrorValueRequired)),
		validation.Field(&p.Entrypoint,
			validation.Required.Error(validationErrorValueRequired),
			validation.Each(validation.Required.Error(validationErrorValueRequired))),
	)
}

// ToProto converts the plugin to the Core API model.
func (p *APIMachineValidationPlugin) ToProto() *corev1.MachineValidationPlugin {
	if p == nil {
		return nil
	}
	parametersJSON := ""
	if p.Parameters != nil {
		encoded, _ := json.Marshal(p.Parameters)
		parametersJSON = string(encoded)
	}
	return &corev1.MachineValidationPlugin{
		Image:          p.Image,
		Entrypoint:     p.Entrypoint,
		ParametersJson: parametersJSON,
		Privileged:     p.Privileged,
		HostAccessFull: p.HostAccessFull,
	}
}

// FromProto sets the plugin from the Core API model.
func (p *APIMachineValidationPlugin) FromProto(proto *corev1.MachineValidationPlugin) {
	*p = APIMachineValidationPlugin{
		Image:          proto.GetImage(),
		Entrypoint:     proto.GetEntrypoint(),
		Privileged:     proto.GetPrivileged(),
		HostAccessFull: proto.GetHostAccessFull(),
	}
	parametersJSON := proto.GetParametersJson()
	if parametersJSON == "" {
		return
	}
	var parameters map[string]interface{}
	err := json.Unmarshal([]byte(parametersJSON), &parameters)
	if err != nil {
		return
	}
	p.Parameters = parameters
}
