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

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::marker::PhantomData;
use std::sync::Arc;

use tracing::span::{self, Attributes};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

use crate::span::SpanData;
use crate::{FieldValue, Formatter, LogEvent, LogSpan, TraceContext};

/// Create a layer that writes formatted events and span completions to stdout.
pub fn layer<S, F>(formatter: F) -> LogLayer<S, F>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
    F: Formatter,
{
    LogLayer {
        formatter,
        _registry: PhantomData,
        make_writer: Arc::new(|| Box::new(std::io::stdout())),
        emit_span_logs: true,
        write_end_time: false,
        event_fields: Vec::new(),
        trace_context: None,
    }
}

/// A span attribute surfaced on event and `level=SPAN` lines.
///
/// On each line the rendered value is, in precedence order: the value the line's
/// own span set for `name`; else the value inherited from a parent span; else the
/// configured default, if any; else the field is omitted. So a field built with
/// [`EventField::with_default`] renders on every line, and one built with
/// [`EventField::new`] renders only where a span set or inherited it.
pub struct EventField {
    name: String,
    default: Option<String>,
}

impl EventField {
    /// Surfaced only when a span sets or inherits it (no fallback).
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            default: None,
        }
    }

    /// Surfaced on every line, falling back to `default` when no span set it.
    pub fn with_default(name: impl Into<String>, default: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            default: Some(default.into()),
        }
    }
}

/// Tracks span state and writes events and completed spans through a formatter.
/// A span can suppress its completion record by setting `logfmt.suppress = true`.
pub struct LogLayer<S, F> {
    formatter: F,
    _registry: PhantomData<fn() -> S>,
    make_writer: Arc<dyn Fn() -> Box<dyn Write> + Send + Sync>,
    emit_span_logs: bool,
    write_end_time: bool,
    /// Span attributes surfaced on event and span lines, each with an optional
    /// fallback. See [`EventField`]. Set via `with_event_fields`.
    event_fields: Vec<EventField>,
    trace_context: Option<Box<dyn TraceContext>>,
}

impl<S, F: Formatter> LogLayer<S, F>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    /// Include the originating task-local or enclosing span's OTel `trace_id`,
    /// retaining the local `span_id`. Task-local correlation takes precedence
    /// even when its INFO span is filtered out. Configured span fields take
    /// precedence over the OTel fallback.
    ///
    /// Without a configured value, omits the field when no valid context exists,
    /// including when no OTel layer is installed. Install this layer before the OpenTelemetry layer so span
    /// completions can read the context before it is removed. Disabled by default.
    pub fn with_trace_context(self, context: impl TraceContext + 'static) -> Self {
        Self {
            trace_context: Some(Box::new(context)),
            ..self
        }
    }

    /// Sets a custom writer for events
    pub fn with_writer(self, make_writer: Arc<dyn Fn() -> Box<dyn Write> + Send + Sync>) -> Self {
        Self {
            make_writer,
            ..self
        }
    }

    /// Whether log events for the Span should be enabled
    pub fn with_span_logs(self, emit_span_logs: bool) -> Self {
        Self {
            emit_span_logs,
            ..self
        }
    }

    /// Whether to write a timing_end_time field in spans
    pub fn with_end_time(self, write_end_time: bool) -> Self {
        Self {
            write_end_time,
            ..self
        }
    }

    /// Surface span attributes on event and `level=SPAN` lines. Each [`EventField`]
    /// renders with its span's own value, else an inherited parent value, else its
    /// default (if any). Calling this replaces the field set (it assigns, it does
    /// not append); duplicate names are dropped (the first wins) so a name is never
    /// emitted twice.
    pub fn with_event_fields(self, fields: impl IntoIterator<Item = EventField>) -> Self {
        let mut seen = std::collections::HashSet::new();
        Self {
            event_fields: fields
                .into_iter()
                .filter(|field| seen.insert(field.name.clone()))
                .collect(),
            ..self
        }
    }

    fn write_line(&self, format: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) {
        // Reuse the allocation and write a complete line under a single stdout lock.
        FORMAT_BUFFER.with_borrow_mut(|buffer| {
            if format(buffer).is_ok() {
                buffer.push(b'\n');
                // Logging remains best effort when the output closes.
                (self.make_writer)().write_all(buffer).ok();
            }
            clear_format_buffer(buffer);
        });
    }

    fn add_trace_id(&self, fields: &mut Vec<(String, FieldValue)>, span_trace_id: Option<String>) {
        let Some(context) = &self.trace_context else {
            return;
        };
        if let Some(id) = context.task_trace_id() {
            fields.retain(|(name, _)| name != "trace_id");
            fields.push(("trace_id".to_string(), FieldValue::Text(id)));
        } else if let Some(id) = span_trace_id
            && !fields.iter().any(|(name, _)| name == "trace_id")
        {
            fields.push(("trace_id".to_string(), FieldValue::Text(id)));
        }
    }

    /// Iterate the names of every configured event field. Used to decide which of
    /// a span's attributes are inherited by its child spans.
    fn configured_field_names(&self) -> impl Iterator<Item = &str> {
        self.event_fields.iter().map(|field| field.name.as_str())
    }

    /// Resolve every configured event field for a line from a span's
    /// `resolved_event_fields` (its own or inherited value), applying each field's
    /// fallback. A field with a default always yields a value; one without is
    /// included only when the span set or inherited it.
    fn resolve_event_fields(
        &self,
        resolved: Option<&BTreeMap<String, FieldValue>>,
    ) -> Vec<(String, FieldValue)> {
        self.event_fields
            .iter()
            .filter_map(|field| {
                let value = resolved
                    .and_then(|fields| fields.get(&field.name))
                    .cloned()
                    .or_else(|| field.default.clone().map(FieldValue::Text));
                value.map(|value| (field.name.clone(), value))
            })
            .collect()
    }
}

impl<S, F: Formatter> Layer<S> for LogLayer<S, F>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    fn on_register_dispatch(&self, dispatch: &tracing::Dispatch) {
        if let Some(trace_context) = &self.trace_context {
            trace_context.register_dispatch(dispatch);
        }
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let mut data = SpanData::<F>::new();
        attrs.record(&mut data);

        // Resolve every configured field's value now, when the span is
        // created, so log lines can read it directly.
        //
        // Resolve the parent span before locking the new span's extensions.
        // `attrs.parent()` gives an explicit parent (`span!(parent: ..)`); when
        // absent and the span is not a root, the parent is the contextual current
        // span. Copying the parent's already-resolved `resolved_event_fields` (a
        // small map — only the configured fields) is what lets a field set on a
        // parent span be inherited here.
        let parent = if let Some(parent_id) = attrs.parent() {
            ctx.span(parent_id)
        } else if attrs.is_root() {
            None
        } else {
            ctx.lookup_current()
        };
        let parent_resolved = parent.as_ref().map(|p| {
            p.extensions()
                .get::<SpanData<F>>()
                .map(|d| d.resolved_event_fields.clone())
                .unwrap_or_default()
        });

        for name in self.configured_field_names() {
            if let Some(value) = data.attributes.get(name) {
                // This span set the field itself -> its own value wins.
                data.resolved_event_fields
                    .insert(name.to_string(), value.clone());
            } else if let Some(value) = parent_resolved.as_ref().and_then(|fields| fields.get(name))
            {
                // Inherit the parent's already-resolved value.
                data.resolved_event_fields
                    .insert(name.to_string(), value.clone());
            }
            // Otherwise leave it unset; the default (or omission) is applied at
            // write time.
        }

        let span = ctx.span(id).expect("Span not found, this is a bug");
        let mut extensions = span.extensions_mut();
        extensions.insert(data);
    }

    fn on_enter(&self, id: &span::Id, ctx: Context<'_, S>) {
        let span = ctx.span(id).expect("Span not found, this is a bug");
        let mut extensions = span.extensions_mut();

        if let Some(data) = extensions.get_mut::<SpanData<F>>() {
            data.enter();
        }
    }

    fn on_exit(&self, id: &span::Id, ctx: Context<'_, S>) {
        let span = ctx.span(id).expect("Span not found, this is a bug");
        let mut extensions = span.extensions_mut();

        if let Some(data) = extensions.get_mut::<SpanData<F>>() {
            data.exit();
        }
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        let span = ctx.span(id).expect("Span not found, this is a bug");
        let mut extensions = span.extensions_mut();
        if let Some(data) = extensions.get_mut::<SpanData<F>>() {
            values.record(data);

            // A value recorded after span creation (e.g. a field declared
            // `tracing::field::Empty` and filled in via `span.record`) must update
            // the span's resolved value. A span's own value always wins over an
            // inherited one, so re-sync each configured field that now has a
            // concrete attribute value.
            for name in self.configured_field_names() {
                if let Some(value) = data.attributes.get(name).cloned() {
                    data.resolved_event_fields.insert(name.to_string(), value);
                }
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let current_span = ctx.event_span(event);
        // Read the OTel context before borrowing extensions: obtaining the
        // context may start a span and requires its extension lock.
        let trace_id = current_span.as_ref().and_then(|span| {
            let trace_context = self.trace_context.as_ref()?;
            span.scope()
                .find_map(|span| trace_context.span_trace_id(&span.id()))
        });

        // Resolve the event fields and read `span_id` under a single extensions
        // borrow (no extra clone of the span's resolved map). Outside any span the
        // fields fall back to their defaults (or are omitted) and there is no
        // `span_id`.
        let (mut event_fields, span_id) = match current_span.as_ref() {
            Some(span) => {
                let ext = span.extensions();
                let data = ext.get::<SpanData<F>>().expect("missing logging span data");
                let fields = self.resolve_event_fields(Some(&data.resolved_event_fields));
                let span_id = data.attributes.get("span_id").cloned();
                (fields, span_id)
            }
            None => (self.resolve_event_fields(None), None),
        };
        self.add_trace_id(&mut event_fields, trace_id);

        self.write_line(|out| {
            self.formatter.format_event(
                LogEvent {
                    event,
                    fields: &event_fields,
                    span_id: span_id.as_ref(),
                },
                out,
            )
        });
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        let span = ctx.span(&id).expect("Span not found, this is a bug");

        let mut extensions = span.extensions_mut();

        let Some(mut data) = extensions.remove::<SpanData<F>>() else {
            return;
        };

        if !self.emit_span_logs {
            // Only return after the extension data is removed. We still need the
            // data around in order to carry the span_id around
            return;
        }

        // Release the extension lock
        drop(extensions);

        if data.suppressed {
            return;
        }

        let trace_id = self.trace_context.as_ref().and_then(|trace_context| {
            span.scope()
                .find_map(|span| trace_context.span_trace_id(&span.id()))
        });

        // Resolve from this span's own resolved values.
        let mut event_fields = self.resolve_event_fields(Some(&data.resolved_event_fields));
        self.add_trace_id(&mut event_fields, trace_id);

        data.finish_timing(self.write_end_time);
        // Configured fields have already been resolved, including any overrides.
        for (name, _) in &event_fields {
            data.attributes.remove(name);
        }
        let span_id = data.attributes.remove("span_id");
        self.write_line(|out| {
            self.formatter.format_span(
                LogSpan {
                    name: span.metadata().name(),
                    fields: &event_fields,
                    span_id: span_id.as_ref(),
                    attributes: &data.attributes,
                },
                out,
            )
        });
    }
}

thread_local! {
    static FORMAT_BUFFER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn clear_format_buffer(buf: &mut Vec<u8>) {
    const MAX_FORMAT_BUFFER_CAPACITY: usize = 1024;
    buf.clear();
    if buf.capacity() > MAX_FORMAT_BUFFER_CAPACITY {
        buf.shrink_to_fit();
    }
}
