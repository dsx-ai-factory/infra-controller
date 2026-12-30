/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! A tracing layer that shares span tracking and event context across output formats.
//!
//! Install one layer per formatter type. If a tracing backend removes its context
//! on span close, install the logging layer first.

mod layer;
mod span;

use std::collections::BTreeMap;
use std::io;

pub use layer::{EventField, LogLayer, layer};
pub use span::FieldValue;

/// Encodes one record into a reusable buffer. The layer adds the trailing newline.
pub trait Formatter: Send + Sync + 'static {
    /// Write an event and its resolved fields without a line terminator.
    fn format_event(&self, event: LogEvent<'_>, out: &mut Vec<u8>) -> io::Result<()>;

    /// Write a completed span without a line terminator.
    fn format_span(&self, span: LogSpan<'_>, out: &mut Vec<u8>) -> io::Result<()>;
}

/// Event data borrowed for the duration of a single write.
pub struct LogEvent<'a> {
    /// Original event, so a formatter can visit typed fields directly.
    pub event: &'a tracing::Event<'a>,
    /// Configured, inherited and trace correlation fields in emission order.
    pub fields: &'a [(String, FieldValue)],
    /// Local span identifier, independent of the distributed trace ID.
    pub span_id: Option<&'a FieldValue>,
}

/// Final span data after suppression, field resolution and timing calculations.
pub struct LogSpan<'a> {
    /// Name from the span's tracing metadata.
    pub name: &'a str,
    /// Configured, inherited and trace correlation fields in emission order.
    pub fields: &'a [(String, FieldValue)],
    /// Local identifier unless already included in the configured fields.
    pub span_id: Option<&'a FieldValue>,
    /// Remaining recorded fields and timings, ordered by key.
    pub attributes: &'a BTreeMap<String, FieldValue>,
}

/// Supplies correlation IDs without requiring a particular tracing backend.
///
/// The layer prefers the task's ID, then an explicitly configured `trace_id`,
/// then the nearest enclosing span with a trace ID.
pub trait TraceContext: Send + Sync {
    /// Remember the owning subscriber without retaining a strong reference to it.
    fn register_dispatch(&self, dispatch: &tracing::Dispatch);

    /// Return the originating task's ID, even if its span was filtered out.
    fn task_trace_id(&self) -> Option<String>;

    /// Read the ID of one span. Called outside the span's extension lock.
    fn span_trace_id(&self, id: &tracing::span::Id) -> Option<String>;
}
