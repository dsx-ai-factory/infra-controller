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

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::time::Instant;

use tracing::field::{Field, Visit};

/// An owned span value. Numbers and booleans retain their types until output.
#[derive(Clone, serde::Serialize)]
#[serde(untagged)]
pub enum FieldValue {
    /// String, debug output or error description.
    Text(String),
    /// Signed integer.
    Signed(i128),
    /// Unsigned integer.
    Unsigned(u128),
    /// Floating-point number.
    Float(f64),
    /// Boolean flag.
    Bool(bool),
}

impl FieldValue {
    /// Borrow text directly and render scalars with their standard display format.
    pub fn as_text(&self) -> Cow<'_, str> {
        match self {
            Self::Text(s) => Cow::Borrowed(s),
            Self::Signed(n) => Cow::Owned(n.to_string()),
            Self::Unsigned(n) => Cow::Owned(n.to_string()),
            Self::Float(n) => Cow::Owned(n.to_string()),
            Self::Bool(b) => Cow::Owned(b.to_string()),
        }
    }
}

struct Timing {
    start_time: chrono::DateTime<chrono::Utc>,
    start_time_monotonic: Instant,
    busy_ns: i64,
    idle_ns: i64,
    last: Instant,
}

impl Timing {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            busy_ns: 0,
            idle_ns: 0,
            last: now,
            start_time: chrono::Utc::now(),
            start_time_monotonic: now,
        }
    }
}

// Extensions are keyed by type. Keep separate state when two different
// formatters observe the same span with different field or filter settings.
pub(super) struct SpanData<F> {
    formatter: PhantomData<F>,
    timing: Timing,
    pub(super) suppressed: bool,
    pub(super) attributes: BTreeMap<String, FieldValue>,
    /// The resolved value of each configured event field for this span (one entry
    /// per `EventField` set on the layer that this span or an ancestor set). Kept
    /// separate from `attributes` because it also holds values inherited from
    /// ancestor spans, which the span never recorded itself.
    ///
    /// Computed when the span is created (`on_new_span`): this span's own
    /// attribute if it set one, otherwise the value inherited from its parent
    /// span. Refreshed in `on_record` if the span sets a value later. Event and
    /// span lines read this map directly. A name is absent when neither this span
    /// nor any of its parent spans set it; the configured default (or omission) is
    /// applied at write time.
    ///
    /// Inheritance is captured at child-creation time: a parent that sets a field
    /// (via `record`) after a child span already exists does not propagate to that
    /// child.
    pub(super) resolved_event_fields: BTreeMap<String, FieldValue>,
}

impl<F> SpanData<F> {
    pub(super) fn new() -> Self {
        Self {
            formatter: PhantomData,
            timing: Timing::new(),
            suppressed: false,
            attributes: BTreeMap::new(),
            resolved_event_fields: BTreeMap::new(),
        }
    }

    pub(super) fn enter(&mut self) {
        let now = Instant::now();
        self.timing.idle_ns += now.saturating_duration_since(self.timing.last).as_nanos() as i64;
        self.timing.last = now;
    }

    pub(super) fn exit(&mut self) {
        let now = Instant::now();
        self.timing.busy_ns += now.saturating_duration_since(self.timing.last).as_nanos() as i64;
        self.timing.last = now;
    }

    pub(super) fn finish_timing(&mut self, write_end_time: bool) {
        self.attributes.insert(
            "timing_start_time".into(),
            FieldValue::Text(format!("{:?}", self.timing.start_time)),
        );
        if write_end_time {
            self.attributes.insert(
                "timing_end_time".into(),
                FieldValue::Text(format!("{:?}", chrono::Utc::now())),
            );
        }
        // Detached children can keep the span alive long after it last exited.
        let elapsed = self
            .timing
            .last
            .saturating_duration_since(self.timing.start_time_monotonic);
        self.attributes.insert(
            "timing_elapsed_us".into(),
            FieldValue::Unsigned(elapsed.as_micros()),
        );
        self.attributes.insert(
            "timing_busy_ns".into(),
            FieldValue::Signed(self.timing.busy_ns.into()),
        );
        self.attributes.insert(
            "timing_idle_ns".into(),
            FieldValue::Signed(self.timing.idle_ns.into()),
        );
    }

    fn update_attribute(&mut self, field: &Field, value: FieldValue) {
        // Note that this doesn't use the `.entry()` API to avoid unnecessary
        // allocations for `.to_string()` if the entry does already exist
        match self.attributes.get_mut(field.name()) {
            Some(entry) => {
                *entry = value;
            }
            None => {
                self.attributes.insert(field.name().to_string(), value);
            }
        }
    }
}

impl<F> Visit for SpanData<F> {
    fn record_bool(&mut self, field: &Field, value: bool) {
        if field.name() == "logfmt.suppress" {
            self.suppressed = value;
        } else {
            self.update_attribute(field, FieldValue::Bool(value));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_i128(field, value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_u128(field, value.into());
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.update_attribute(field, FieldValue::Signed(value));
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.update_attribute(field, FieldValue::Unsigned(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.update_attribute(field, FieldValue::Float(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.update_attribute(field, FieldValue::Text(value.to_owned()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.update_attribute(field, FieldValue::Text(format!("{value:?}")));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.update_attribute(field, FieldValue::Text(value.to_string()));
    }
}
