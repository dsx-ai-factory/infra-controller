// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"context"
	"database/sql"
	"errors"
	"strings"

	"github.com/google/uuid"
	"go.opentelemetry.io/otel/attribute"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"

	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// ErrSubnetCreationConflict means the saved claim no longer matches the expected identity or status.
var ErrSubnetCreationConflict = errors.New("subnet claim identity or status does not match")

// GetByIDForUpdate locks an active subnet until the caller commits its decision.
func (ssd SubnetSQLDAO) GetByIDForUpdate(ctx context.Context, tx *db.Tx, id uuid.UUID) (_ *Subnet, retErr error) {
	if tx == nil {
		return nil, db.ErrInvalidParams
	}
	ctx, span := cotel.StartSpan(ctx, "SubnetDAO.GetByIDForUpdate")
	defer func() { cotel.EndSpan(span, retErr) }()
	cotel.SetAttribute(span, attribute.String("id", id.String()))

	subnet := &Subnet{}
	err := tx.GetBunTx().NewSelect().Model(subnet).Where("su.id = ?", id).For("UPDATE").Scan(ctx)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, db.ErrDoesNotExist
	}
	if err != nil {
		return nil, err
	}
	return subnet, nil
}

// CancelNetworkSegmentCreationRequest builds the Core request from the original
// Site identity and prefix, even after the REST VPC has been removed.
func (s *Subnet) CancelNetworkSegmentCreationRequest() (*corev1.CancelNetworkSegmentCreationRequest, error) {
	prefix := s.GetIPv4CIDR()
	if s.ClaimedVpcID == nil || prefix == nil {
		return nil, ErrSubnetCreationConflict
	}
	return &corev1.CancelNetworkSegmentCreationRequest{
		Id:    &corev1.NetworkSegmentId{Value: s.GetSiteID().String()},
		VpcId: &corev1.VpcId{Value: s.ClaimedVpcID.String()}, Prefix: *prefix,
	}, nil
}

// ValidateSiteSegment checks the identity that REST sent to Core when it claimed the
// prefix. The Site-facing VPC ID belongs to that request even after the parent is deleted.
func (s *Subnet) ValidateSiteSegment(reported *corev1.NetworkSegment) error {
	config := reported.GetConfig()
	prefixes := config.GetPrefixes()
	cidr := s.GetIPv4CIDR()
	if s.ClaimedVpcID == nil || !strings.EqualFold(reported.GetId().GetValue(), s.GetSiteID().String()) ||
		!strings.EqualFold(config.GetVpcId().GetValue(), s.ClaimedVpcID.String()) || config.GetSegmentType() != corev1.NetworkSegmentType_TENANT ||
		cidr == nil || len(prefixes) != 1 || prefixes[0].GetPrefix() != *cidr {
		return ErrSubnetCreationConflict
	}
	return nil
}
