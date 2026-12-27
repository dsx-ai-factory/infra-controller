// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package service

import (
	"github.com/google/uuid"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/converter/protobuf"
	taskmanager "github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/manager"
	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"
)

// wouldBeTasksTo converts task manager previews to their wire form.
func wouldBeTasksTo(previews []taskmanager.TaskPreview) []*pb.WouldBeTask {
	out := make([]*pb.WouldBeTask, 0, len(previews))
	for _, p := range previews {
		task := &pb.WouldBeTask{
			RackId:            protobuf.UUIDTo(p.RackID),
			RackName:          p.RackName,
			Components:        wouldBeComponentsTo(p.Components),
			SkippedComponents: wouldBeComponentsTo(p.Skipped),
			RuleName:          p.RuleName,
			Admission:         taskAdmissionTo(p.Admission),
			AdmissionReason:   p.AdmissionReason,
		}
		// A built-in default rule has no stored ID.
		if p.RuleID != uuid.Nil {
			task.RuleId = protobuf.UUIDTo(p.RuleID)
		}
		out = append(out, task)
	}
	return out
}

func wouldBeComponentsTo(components []taskmanager.PreviewComponent) []*pb.WouldBeTaskComponent {
	out := make([]*pb.WouldBeTaskComponent, 0, len(components))
	for _, c := range components {
		out = append(out, &pb.WouldBeTaskComponent{
			Type:   protobuf.ComponentTypeTo(c.Type),
			Id:     protobuf.UUIDTo(c.ID),
			Reason: c.Reason,
		})
	}
	return out
}

func taskAdmissionTo(a taskmanager.TaskAdmission) pb.TaskAdmission {
	switch a {
	case taskmanager.TaskAdmissionRun:
		return pb.TaskAdmission_TASK_ADMISSION_RUN
	case taskmanager.TaskAdmissionQueue:
		return pb.TaskAdmission_TASK_ADMISSION_QUEUE
	case taskmanager.TaskAdmissionReject:
		return pb.TaskAdmission_TASK_ADMISSION_REJECT
	default:
		return pb.TaskAdmission_TASK_ADMISSION_UNSPECIFIED
	}
}
