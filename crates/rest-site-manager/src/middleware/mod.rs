// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Site Manager's request logging and request metrics.
//!
//! Both are installed as route layers, so a request that matched no route is
//! neither logged nor counted. [`logger`] is wrapped around the Site routes
//! only; probes and scrapes are counted but not logged, because they arrive
//! several times a minute and say nothing.

pub(crate) mod logger;
pub(crate) mod metrics;
