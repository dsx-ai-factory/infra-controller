// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package workflow

import "time"

// inventoryActivityStartToCloseTimeout bounds one attempt of an inventory discovery
// activity, which collects one inventory type from Core and publishes its pages to Cloud
// one at a time. The workflows retry the attempt once from the start.
//
// The activities do not heartbeat, so a lost worker is detected only when this expires.
// With the 5 minute maximum inventory schedule, the retry starts about one minute before
// Cloud's SiteInventoryReceiptThreshold of 15 minutes sets the Site to Error.
const inventoryActivityStartToCloseTimeout = 9 * time.Minute
