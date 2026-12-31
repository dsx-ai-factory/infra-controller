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

//! Flat JSON Lines for structured events and span completions.
//!
//! An event's `message` becomes `msg`. A span uses its name as `msg` and retains
//! any `message` attribute. Metadata and the event message take precedence
//! over resolved span fields, then remaining event attributes. Numeric
//! and boolean values stay typed. Non-finite floats serialize as JSON null.

use std::io;

pub use logging_layer::EventField;
use logging_layer::{LogEvent, LogSpan};
use serde::ser::{Serialize, SerializeMap, Serializer};
use tracing::Subscriber;
use tracing::field::{Field, Visit};
use tracing_subscriber::registry::LookupSpan;

#[cfg(test)]
mod tests;

/// Create a logging layer that writes one JSON object per line to stdout.
pub fn layer<S>() -> logging_layer::LogLayer<S, Formatter>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    logging_layer::layer(Formatter)
}

/// Serializes directly into the logging layer's reusable output buffer.
pub struct Formatter;

impl logging_layer::Formatter for Formatter {
    fn format_event(&self, event: LogEvent<'_>, out: &mut Vec<u8>) -> io::Result<()> {
        let meta = event.event.metadata();
        let mut json = serde_json::Serializer::new(out);
        let mut line = Line::new(
            json.serialize_map(None)?,
            meta.fields().len() + event.fields.len() + 3,
        );
        line.event_fields = Some(meta.fields());
        line.field("level", meta.level().as_str());
        line.field(
            "location",
            format_args!(
                "{}:{}",
                meta.file().unwrap_or_default(),
                meta.line().unwrap_or_default()
            ),
        );
        if let Some(id) = event.span_id {
            line.field("span_id", id);
        }
        for (name, value) in event.fields {
            line.field(name, value);
        }
        event.event.record(&mut line);
        line.finish()
    }

    fn format_span(&self, span: LogSpan<'_>, out: &mut Vec<u8>) -> io::Result<()> {
        let mut json = serde_json::Serializer::new(out);
        let mut line = Line::new(
            json.serialize_map(None)?,
            span.attributes.len() + span.fields.len() + 4,
        );
        line.field("level", "SPAN");
        line.field("span_name", span.name);
        line.field("msg", span.name);
        if let Some(id) = span.span_id {
            line.field("span_id", id);
        }
        for (name, value) in span.fields {
            line.field(name, value);
        }
        for (name, value) in span.attributes {
            line.field(name, value);
        }
        line.finish()
    }
}

// Remember only borrowed keys for duplicate detection. Visit cannot return an
// error, so keep the first serialization failure until the record is complete.
struct Line<'a, M> {
    map: M,
    keys: Vec<&'a str>,
    event_fields: Option<&'a tracing::field::FieldSet>,
    result: serde_json::Result<()>,
}

impl<'a, M: SerializeMap<Ok = (), Error = serde_json::Error>> Line<'a, M> {
    fn new(map: M, capacity: usize) -> Self {
        Self {
            map,
            keys: Vec::with_capacity(capacity),
            event_fields: None,
            result: Ok(()),
        }
    }

    fn event_field(&mut self, field: &Field, value: impl Serialize) {
        if field.name() == "message" {
            self.insert("msg", value);
        } else {
            self.field(field.name(), value);
        }
    }

    fn field(&mut self, name: &'a str, value: impl Serialize) {
        // Reserve msg for the tracing message regardless of field visitation order.
        if name == "msg"
            && self
                .event_fields
                .is_some_and(|fields| fields.field("message").is_some())
        {
            return;
        }
        self.insert(name, value);
    }

    fn insert(&mut self, name: &'a str, value: impl Serialize) {
        if self.result.is_err() || self.keys.contains(&name) {
            return;
        }
        self.keys.push(name);
        self.result = self.map.serialize_entry(name, &value);
    }

    fn finish(self) -> io::Result<()> {
        self.result?;
        self.map.end()?;
        Ok(())
    }
}

impl<M: SerializeMap<Ok = (), Error = serde_json::Error>> Visit for Line<'_, M> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.event_field(field, value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.event_field(field, format_args!("{value:?}"));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.event_field(field, format_args!("{value}"));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.event_field(field, value);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.event_field(field, value);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.event_field(field, value);
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.event_field(field, value);
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.event_field(field, value);
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.event_field(field, value);
    }
}
