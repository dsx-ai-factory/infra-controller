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

//! Logfmt output for structured events and completed spans.

use std::io::{self, Write};

pub use logging_layer::EventField;
use logging_layer::{LogEvent, LogSpan};
use tracing::Subscriber;
use tracing::field::{Field, Visit};
use tracing_subscriber::registry::LookupSpan;

/// A tracing layer that emits logfmt records.
pub type LogFmtLayer<S> = logging_layer::LogLayer<S, Formatter>;

/// Create a logfmt layer writing to stdout.
pub fn layer<S>() -> LogFmtLayer<S>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    logging_layer::layer(Formatter)
}

/// Encodes events and span completions as logfmt key-value pairs.
pub struct Formatter;

impl logging_layer::Formatter for Formatter {
    fn format_event(&self, record: LogEvent<'_>, out: &mut Vec<u8>) -> io::Result<()> {
        let LogEvent {
            event,
            fields: event_fields,
            span_id,
        } = record;
        out.extend_from_slice(b"level=");
        out.extend_from_slice(event.metadata().level().as_str().as_bytes());
        out.push(b' ');

        // Configured event fields (the span's own or inherited value, else a
        // default) are emitted right after `level=`, so every line carries
        // them — including events emitted outside any span.
        for (name, value) in event_fields {
            write!(out, "{} ", kvp(name, value.as_text()))?;
        }

        // span_id correlates the event with the span it was logged in.
        if let Some(span_id) = span_id {
            write!(out, "{} ", kvp("span_id", span_id.as_text()))?;
        }

        let mut visitor = FieldVisitor {
            message: None,
            fields: Vec::with_capacity(event.metadata().fields().len()),
        };
        event.record(&mut visitor);

        if let Some(message) = &visitor.message {
            write!(out, "{} ", kvp("msg", message))?;
        }
        visitor.fields.sort_by(RenderedField::emit_order);
        for field in &visitor.fields {
            if field.key.as_str() == "trace_id"
                && event_fields.iter().any(|(name, _)| name == "trace_id")
            {
                continue;
            }
            // Deliberately raw byte copies rather than the obvious
            // `write!(out, "{key}={value} ")`: this loop is the hottest
            // path in the layer, and routing each field through
            // `core::fmt`'s dispatch costs the line a measurable slice of
            // its win (about -14% per line instead of -25%, per the
            // `logfmt_event_line_10_fields` bench -- re-verify there when
            // touching this). It is safe precisely because both parts are
            // fully rendered at record time: nothing here quotes, escapes,
            // or interprets -- a field emits as three straight copies into
            // the reused buffer.
            out.extend_from_slice(field.key.as_str().as_bytes());
            out.push(b'=');
            out.extend_from_slice(field.value.as_bytes());
            out.push(b' ');
        }
        out.extend_from_slice(b"location=\"");
        out.extend_from_slice(event.metadata().file().unwrap_or_default().as_bytes());
        write!(out, ":{}\"", event.metadata().line().unwrap_or_default())
    }

    fn format_span(&self, span: LogSpan<'_>, out: &mut Vec<u8>) -> io::Result<()> {
        write!(out, "level=SPAN")?;
        for (name, value) in span.fields {
            write!(out, " {}", kvp(name, value.as_text()))?;
        }
        if let Some(value) = span.span_id {
            write!(out, " {}", kvp("span_id", value.as_text()))?;
        }
        write!(out, " {}", kvp("span_name", span.name))?;
        for (key, value) in span.attributes {
            write!(out, " {}", kvp(key, value.as_text()))?;
        }
        Ok(())
    }
}

enum EscapedKeyName<'a> {
    /// The string didn't need escaping. We don't need an extra allocation
    Original(&'a str),
    /// The string needed escaping. We need a copy
    Escaped(String),
}

impl EscapedKeyName<'_> {
    fn as_str(&self) -> &str {
        match self {
            EscapedKeyName::Original(s) => s,
            EscapedKeyName::Escaped(s) => s,
        }
    }
}

impl std::fmt::Display for EscapedKeyName<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_str().fmt(f)
    }
}

/// Escapes key names. Fields with `.` in their name require conversion to `_`
fn escape_key_name(key: &str) -> EscapedKeyName<'_> {
    // TODO: Potentially escape more key characters
    if key.contains('.') {
        EscapedKeyName::Escaped(key.replace('.', "_"))
    } else {
        EscapedKeyName::Original(key)
    }
}

/// A helper to write key-value pairs
///
/// Values are escaped in quotes if required
struct Kvp<K, V> {
    key: K,
    value: V,
}

fn kvp<K, V>(key: K, value: V) -> Kvp<K, V> {
    Kvp { key, value }
}

/// Returns `true` if [`char::escape_debug`] would rewrite `c` into something
/// other than the character itself (e.g. `\`, `"`, `'`, or a control
/// character). Such characters are only safe inside a quoted value: an escaped
/// character emitted in an unquoted token would be read back literally,
/// corrupting the value.
///
/// Constructing the `escape_debug` iterator per character is comparatively
/// expensive, so [`value_needs_quoting`] only consults this for non-ASCII
/// characters; ASCII is classified by [`ascii_needs_quoting`].
fn char_is_escaped(c: char) -> bool {
    let mut escaped = c.escape_debug();
    escaped.next() != Some(c) || escaped.next().is_some()
}

/// Whether an ASCII byte forces the value it appears in to be quoted: space
/// and everything below it (the C0 controls), DEL, `=`, `"`, `'`, and `\` -
/// exactly the ASCII characters matched by the quoting rule: `c <= ' '` and
/// `c == '='` directly, plus those [`char::escape_debug`] rewrites (the
/// escaped quotes/backslash and the non-printable controls).
/// `quoting_classifier_matches_escape_debug_probe_for_every_char` pins this
/// to the `escape_debug`-probe classification for every character.
fn ascii_needs_quoting(byte: u8) -> bool {
    matches!(byte, 0..=b' ' | 0x7F | b'=' | b'"' | b'\'' | b'\\')
}

/// Whether `c` forces the value it appears in to be quoted.
fn char_needs_quoting(c: char) -> bool {
    if c.is_ascii() {
        ascii_needs_quoting(c as u8)
    } else {
        // Non-ASCII is never `<= ' '` or `=`, so only the escape probe applies.
        char_is_escaped(c)
    }
}

/// Returns `true` if the value must be rendered quoted: it contains whitespace
/// or `=` (which would break an unquoted token), or any character that
/// `escape_debug` rewrites. Escaping is only meaningful inside quotes, so a
/// value that needs escaping must also be quoted; a value escaped yet left
/// unquoted (e.g. one containing a backslash but no whitespace) would be
/// corrupted when read back.
///
/// Values are overwhelmingly clean ASCII, so the scan proves the whole value
/// ASCII once (a vectorized check) and then classifies plain bytes; only
/// values with non-ASCII characters take the per-`char` path.
fn value_needs_quoting(value: &str) -> bool {
    if value.is_ascii() {
        value.bytes().any(ascii_needs_quoting)
    } else {
        value.chars().any(char_needs_quoting)
    }
}

impl<K: AsRef<str>, V: AsRef<str>> std::fmt::Display for Kvp<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let escaped_key = escape_key_name(self.key.as_ref());
        let value = self.value.as_ref();

        if value_needs_quoting(value) {
            write!(f, r#"{}="{}""#, escaped_key, value.escape_debug())?;
        } else {
            write!(f, "{}={}", escaped_key, value)?;
        }

        Ok(())
    }
}

/// Hooks for `benches/` only (behind the `bench-hooks` feature): re-exports
/// internals so the benchmarks measure the real code paths. Not part of the
/// crate's API.
#[cfg(feature = "bench-hooks")]
pub mod bench_hooks {
    /// Thin `#[inline]` wrapper over the crate-private quoting scan, so the
    /// benchmark measures the real implementation.
    #[inline]
    pub fn value_needs_quoting(value: &str) -> bool {
        super::value_needs_quoting(value)
    }
}

/// One event field, rendered and ready to emit: the key as it will be written
/// (dots already rewritten to underscores) and the value bytes exactly as they
/// will appear after the `=` (quoted and escaped when required). Rendering at
/// record time keeps the per-field work to a single owned `String` (the value)
/// and lets the sort and the final write run over ready bytes.
struct RenderedField {
    key: EscapedKeyName<'static>,
    value: String,
}

impl RenderedField {
    fn new(field: &Field, value: String) -> Self {
        Self {
            key: escape_key_name(field.name()),
            value,
        }
    }

    /// Byte order of the emitted `key=value` tokens - the order event fields
    /// have always been written in (previously achieved by sorting the fully
    /// formatted token strings). Comparing the parts directly is a pair of
    /// cheap `str` compares in almost every case; only when one key is a
    /// strict prefix of the other does the `=` terminator compete with the
    /// longer key's next byte (e.g. `a1=2` sorts before `a=1` because
    /// '1' < '='). Identifier field names cannot contain `=`, but tracing
    /// also accepts string-literal names that can: that ties the byte
    /// comparison, and the remaining token bytes then decide -- keeping the
    /// order total (a non-total comparator can panic `sort_by`) and equal to
    /// the rendered-token order in every case.
    fn emit_order(&self, other: &Self) -> std::cmp::Ordering {
        let a = self.key.as_str().as_bytes();
        let b = other.key.as_str().as_bytes();
        match a.cmp(b) {
            std::cmp::Ordering::Equal => self.value.cmp(&other.value),
            _ if a.len() < b.len() && b.starts_with(a) => b'='.cmp(&b[a.len()]).then_with(|| {
                self.value.as_bytes().iter().cmp(
                    b[a.len() + 1..]
                        .iter()
                        .chain(std::iter::once(&b'='))
                        .chain(other.value.as_bytes()),
                )
            }),
            _ if b.len() < a.len() && a.starts_with(b) => a[b.len()].cmp(&b'=').then_with(|| {
                a[b.len() + 1..]
                    .iter()
                    .chain(std::iter::once(&b'='))
                    .chain(self.value.as_bytes())
                    .cmp(other.value.as_bytes().iter())
            }),
            ord => ord,
        }
    }
}

/// The quoted-and-`escape_debug`-escaped rendering of a value that needs it:
/// the single source of truth for the quoted form, shared by every render
/// path so they cannot drift apart.
#[inline]
fn render_quoted(value: &str) -> String {
    format!("\"{}\"", value.escape_debug())
}

/// Renders a value the exact way [`Kvp`] emits it after the `=`: quoted and
/// `escape_debug`-escaped when required, verbatim otherwise. Takes the value
/// by `String` so the (typical) clean case reuses the allocation.
fn render_value(value: String) -> String {
    if value_needs_quoting(&value) {
        render_quoted(&value)
    } else {
        value
    }
}

/// A visitor for recording fields in span events
struct FieldVisitor {
    message: Option<String>,
    fields: Vec<RenderedField>,
}

impl FieldVisitor {
    /// Numeric and bool renderings never contain characters that need
    /// quoting, so they are emitted verbatim (as the numeric visitor paths
    /// always have been).
    fn push_unquoted(&mut self, field: &Field, value: impl ToString) {
        self.fields
            .push(RenderedField::new(field, value.to_string()));
    }
}

impl Visit for FieldVisitor {
    // Same decision as `render_value`, taken from `&str` so a value that
    // needs quoting renders straight into its quoted form without first
    // paying an intermediate `String`.
    fn record_str(&mut self, field: &Field, value: &str) {
        let rendered = if value_needs_quoting(value) {
            render_quoted(value)
        } else {
            value.to_string()
        };
        self.fields.push(RenderedField::new(field, rendered));
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
            return;
        }
        // Render the debug value once and requote only when needed, rather
        // than formatting the rendered value a second time.
        let rendered = render_value(format!("{value:?}"));
        self.fields.push(RenderedField::new(field, rendered));
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.push_unquoted(field, value);
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.push_unquoted(field, value);
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.push_unquoted(field, value);
    }
    fn record_i128(&mut self, field: &Field, value: i128) {
        self.push_unquoted(field, value);
    }
    fn record_u128(&mut self, field: &Field, value: u128) {
        self.push_unquoted(field, value);
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.push_unquoted(field, value);
    }
    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        let rendered = render_value(value.to_string());
        self.fields.push(RenderedField::new(field, rendered));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use opentelemetry::trace::{
        SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState, TracerProvider,
    };
    use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
    use tracing::level_filters::LevelFilter;
    use tracing::{Level, field};
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::prelude::*;

    #[tokio::test]
    async fn persisted_trace_id_wins_over_background_trace() {
        use tracing::Instrument;
        use tracing::instrument::WithSubscriber;

        let id = trace_propagation::correlation::TraceId::generate();
        for (filter, otel_enabled) in [
            ("info", false),
            ("info", true),
            ("warn", false),
            ("warn", true),
        ] {
            let writer = TestWriter::new();
            let output = writer.clone();
            let provider = SdkTracerProvider::builder().build();
            let subscriber =
                tracing_subscriber::registry()
                    .with(
                        layer()
                            .with_trace_context(trace_propagation::LogTraceContext::default())
                            .with_event_fields(vec![EventField::new("trace_id")])
                            .with_writer(Arc::new(move || Box::new(output.clone()))),
                    )
                    .with(otel_enabled.then(|| {
                        tracing_opentelemetry::layer().with_tracer(provider.tracer("test"))
                    }))
                    .with(EnvFilter::new(filter));
            async {
                trace_propagation::correlation::resume(Some(id), async {
                    tracing::warn!(trace_id = "incorrect", "restored event");
                    async {
                        tracing::warn!("child event");
                    }
                    .instrument(tracing::warn_span!("child"))
                    .await;
                })
                .await;
                tracing::warn!("outside event");
            }
            .with_subscriber(subscriber)
            .await;
            let text = writer.text();
            for line in text.lines() {
                if line.contains("outside event") {
                    assert!(!line.contains("trace_id="), "{line}");
                } else {
                    assert!(line.contains(&format!("trace_id={id}")), "{line}");
                    assert_eq!(line.matches("trace_id=").count(), 1, "{line}");
                }
            }
            assert_eq!(text.lines().count(), if filter == "info" { 5 } else { 4 });
        }
    }

    use super::*;

    #[derive(Clone)]
    struct TestWriter {
        buf: Arc<Mutex<Vec<u8>>>,
    }

    impl TestWriter {
        fn new() -> Self {
            Self {
                buf: Arc::new(Mutex::new(vec![])),
            }
        }

        fn text(&self) -> String {
            let guard = self.buf.lock().unwrap();
            String::from_utf8_lossy(&guard).into_owned()
        }
    }

    impl std::io::Write for TestWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut guard = self.buf.lock().unwrap();
            guard.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn trace_id_correlates_events_and_span_completions() {
        for (name, sampler, remote) in [
            ("remote sampled", Sampler::AlwaysOn, true),
            ("remote unsampled", Sampler::AlwaysOff, true),
            ("local root", Sampler::AlwaysOn, false),
        ] {
            let provider = SdkTracerProvider::builder().with_sampler(sampler).build();
            let writer = TestWriter::new();
            let output = writer.clone();
            let subscriber = tracing_subscriber::registry()
                .with(
                    layer()
                        .with_trace_context(trace_propagation::LogTraceContext::default())
                        .with_writer(Arc::new(move || Box::new(output.clone()))),
                )
                .with(
                    tracing_opentelemetry::layer()
                        .with_tracer(provider.tracer("test"))
                        .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                            meta.target() != "untraced"
                        })),
                );
            tracing::subscriber::with_default(subscriber, || {
                let request = tracing::info_span!("request", span_id = "local-request");
                if remote {
                    let parent = SpanContext::new(
                        TraceId::from(42),
                        SpanId::from(7),
                        TraceFlags::SAMPLED,
                        true,
                        TraceState::default(),
                    );
                    request
                        .set_parent(opentelemetry::Context::new().with_remote_span_context(parent))
                        .unwrap();
                }
                let trace_id = request.context().span().span_context().trace_id();
                assert_ne!(trace_id, TraceId::INVALID, "{name}");
                if remote {
                    assert_eq!(trace_id, TraceId::from(42), "{name}");
                }
                request.in_scope(|| {
                    tracing::info!(trace_id = "not-the-context", "request event");
                    let child = tracing::info_span!("child", span_id = "local-child");
                    child.in_scope(|| tracing::info!("child event"));
                    let filtered = tracing::info_span!(target: "untraced", "filtered");
                    filtered.in_scope(|| tracing::info!("filtered child event"));
                    // A span can close without ever being entered or logging an event.
                    drop(tracing::info_span!("never entered"));
                });
                // An explicit parent wins even outside the request's entered scope.
                tracing::info!(parent: &request, "explicit parent event");
                request.in_scope(|| tracing::info!(parent: None, "detached event"));
                drop(request);
                tracing::info!("outside event");

                let text = writer.text();
                let expected = format!("trace_id={trace_id}");
                for line in text.lines() {
                    if line.contains("detached event") || line.contains("outside event") {
                        assert!(!line.contains("trace_id="), "{name}: {line}");
                    } else {
                        assert!(line.contains(&expected), "{name}: {line}");
                        assert_eq!(line.matches("trace_id=").count(), 1, "{name}: {line}");
                    }
                }
                assert!(text.contains("span_id=local-request"));
                assert!(text.contains("span_id=local-child"));
                assert_eq!(
                    text.lines()
                        .filter(|line| line.starts_with("level=SPAN"))
                        .count(),
                    4
                );
            });
        }
    }

    #[test]
    fn untraced_logs_keep_local_span_id_without_inventing_trace_id() {
        let writer = TestWriter::new();
        let output = writer.clone();
        let subscriber = tracing_subscriber::registry().with(
            layer()
                .with_trace_context(trace_propagation::LogTraceContext::default())
                .with_writer(Arc::new(move || Box::new(output.clone()))),
        );
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("request", span_id = "local");
            span.in_scope(|| tracing::info!("event"));
        });
        let text = writer.text();
        assert_eq!(text.lines().count(), 2);
        for line in text.lines() {
            assert!(line.contains("span_id=local"), "{line}");
            assert!(!line.contains("trace_id="), "{line}");
        }
    }

    #[test]
    fn test_logfmt_layer() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer().with_writer(Arc::new(move || Box::new(cloned_writer.clone())));

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        let span = tracing::span!(tracing::Level::WARN,
            "test_span",
            span_id = "s1234",
            fval.initial = 1.00,
            fval.unset = tracing::field::Empty,
            fval.updated = 1.00,
            ival.initial = 0,
            ival.unset = tracing::field::Empty,
            ival.updated = 0,
            sval.inital = "a",
            sval.unset = tracing::field::Empty,
            sval.updated = "b",
            bval.inital = false,
            bval.unset = tracing::field::Empty,
            bval.updated = false,
            dval.initial = ?std::time::Duration::from_secs(1),
            dval.unset = tracing::field::Empty,
            dval.updated = ?std::time::Duration::from_secs(1),
            eval.initial = &std::io::Error::new(std::io::ErrorKind::Unsupported, "ab") as &dyn std::error::Error,
            eval.unset = tracing::field::Empty,
            eval.updated = &std::io::Error::new(std::io::ErrorKind::Unsupported, "ad") as &dyn std::error::Error,
        );

        let _entered = span.enter();
        tracing::event!(
            name: "asdf",
            target: "logfmt::layer",
            Level::INFO,
            summary = "Summary1",
            bool.value = false,
            i64.value = -3,
            f64.value = "-2.0",
            str.value = "Hello",
            str.escaped_value = "Hello World",
            debug.value = ?std::time::Duration::from_secs(111),
            error.value = &std::io::Error::new(std::io::ErrorKind::Unsupported, "abc") as &dyn std::error::Error);
        tracing::error!("as expected");

        span.record("bval.unset", true);
        span.record("bval.updated", true);
        span.record("fval.unset", 2.2);
        span.record("fval.updated", 3.3);
        span.record("ival.unset", 9);
        span.record("ival.updated", 3);
        span.record("sval.unset", "c");
        span.record("sval.updated", "d e");
        span.record(
            "dval.unset",
            field::debug(std::time::Duration::from_secs(2)),
        );
        span.record(
            "dval.updated",
            field::debug(std::time::Duration::from_secs(3)),
        );
        span.record(
            "eval.unset",
            &std::io::Error::new(std::io::ErrorKind::Unsupported, "bb") as &dyn std::error::Error,
        );
        span.record(
            "eval.updated",
            &std::io::Error::new(std::io::ErrorKind::Unsupported, "cc") as &dyn std::error::Error,
        );

        // Wait a bit before exiting the span. The busy time should be logged as part of timing_elapsed_us
        std::thread::sleep(std::time::Duration::from_millis(100));
        drop(_entered);

        // Before closing the span, wait a bit more. This time should not be logged.
        // It purely exists because something else still holds a reference to the span - even in case it might not be useful
        std::thread::sleep(std::time::Duration::from_millis(500));
        drop(span);

        // Check the written data
        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        assert_eq!(
            lines.len(),
            3,
            "Expected 3 lines, got {}: {:?}",
            lines.len(),
            lines
        );
        assert!(lines[0].starts_with(r#"level=INFO span_id=s1234 bool_value=false debug_value=111s error_value=abc f64_value=-2.0 i64_value=-3 str_escaped_value="Hello World" str_value=Hello summary=Summary1 location=""#), "Line is: {}", lines[0]);
        assert!(
            lines[1].starts_with(r#"level=ERROR span_id=s1234 msg="as expected" location=""#),
            "Line is: {}",
            lines[1]
        );
        assert!(lines[2].starts_with(r#"level=SPAN span_id=s1234 span_name=test_span bval_inital=false bval_unset=true bval_updated=true dval_initial=1s dval_unset=2s dval_updated=3s eval_initial=ab eval_unset=bb eval_updated=cc fval_initial=1 fval_unset=2.2 fval_updated=3.3 ival_initial=0 ival_unset=9 ival_updated=3 sval_inital=a sval_unset=c sval_updated="d e" timing_"#), "Line is: {}", lines[2]);
        let elapsed_str_idx = lines[2].find("timing_elapsed_us=").unwrap();
        let elapsed_str = lines[2][elapsed_str_idx..].trim_start_matches("timing_elapsed_us=");
        let elapsed_str_end_idx = elapsed_str.find(' ').unwrap();
        let elapsed_str = &elapsed_str[..elapsed_str_end_idx];
        let elapsed_us: u64 = elapsed_str.parse().unwrap();
        assert!(
            (100_000..400_000).contains(&elapsed_us),
            "Elapsed duration is {elapsed_us}us"
        );
    }

    #[test]
    fn test_span_logs_are_emitted_according_to_log_level() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer().with_writer(Arc::new(move || Box::new(cloned_writer.clone())));

        let env_filter = EnvFilter::builder()
            .with_default_directive(LevelFilter::INFO.into())
            .parse_lossy("warn"); // Equals `RUST_LOG=warn`
        let _subscriber = tracing_subscriber::registry()
            .with(layer.with_filter(env_filter))
            .set_default();

        let span = tracing::span!(tracing::Level::INFO, "info_span", span_id = "s1234",);
        let _entered = span.enter();
        tracing::info!("info_event");
        drop(_entered);
        drop(span);

        let span = tracing::span!(tracing::Level::WARN, "warn_span", span_id = "s1234",);
        let _entered = span.enter();
        tracing::warn!("warn_event");
        drop(_entered);
        drop(span);

        // Check the written data
        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        assert_eq!(
            lines.len(),
            2,
            "Expected 2 lines, got {}: {:?}",
            lines.len(),
            lines
        );
        assert!(
            lines[0].starts_with(r#"level=WARN span_id=s1234 msg=warn_event location="#),
            "Line is: {}",
            lines[0]
        );
        assert!(
            lines[1].starts_with(r#"level=SPAN span_id=s1234 span_name=warn_span timing_"#),
            "Line is: {}",
            lines[1]
        );
    }

    #[test]
    fn test_suppress_span_logs() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer().with_writer(Arc::new(move || Box::new(cloned_writer.clone())));

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        let span = tracing::span!(tracing::Level::WARN, "a", logfmt.suppress = true,);
        drop(span);

        let span = tracing::span!(tracing::Level::WARN, "b", logfmt.suppress = false,);
        drop(span);

        let span = tracing::span!(
            tracing::Level::WARN,
            "c",
            logfmt.suppress = tracing::field::Empty,
        );
        span.record("logfmt.suppress", true);
        drop(span);

        let span = tracing::span!(
            tracing::Level::WARN,
            "d",
            logfmt.suppress = tracing::field::Empty,
        );
        span.record("logfmt.suppress", true);
        span.record("logfmt.suppress", false);
        drop(span);

        let span = tracing::span!(
            tracing::Level::WARN,
            "e",
            logfmt.suppress = tracing::field::Empty,
        );
        span.record("logfmt.suppress", false);
        drop(span);

        // Check the written data
        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        assert_eq!(
            lines.len(),
            3,
            "Expected 3 lines, got {}: {:?}",
            lines.len(),
            lines
        );
        assert!(
            lines[0].starts_with(r#"level=SPAN span_name=b"#),
            "Line is: {}",
            lines[0]
        );
        assert!(
            lines[1].starts_with(r#"level=SPAN span_name=d"#),
            "Line is: {}",
            lines[1]
        );
        assert!(
            lines[2].starts_with(r#"level=SPAN span_name=e"#),
            "Line is: {}",
            lines[2]
        );
    }

    #[test]
    fn test_disable_span_logs() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer()
            .with_writer(Arc::new(move || Box::new(cloned_writer.clone())))
            .with_span_logs(false);

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        let span = tracing::span!(tracing::Level::WARN, "test_span", span_id = "s1234",);

        let _entered = span.enter();
        tracing::info!("abc");
        // Write the span event
        drop(_entered);
        drop(span);

        // Check the written data
        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        assert_eq!(
            lines.len(),
            1,
            "Expected 1 lines, got {}: {:?}",
            lines.len(),
            lines
        );
        assert!(
            lines[0].starts_with(r#"level=INFO span_id=s1234 msg=abc location=""#),
            "Line is: {}",
            lines[0]
        );
    }

    #[test]
    fn test_event_outside_of_span() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer().with_writer(Arc::new(move || Box::new(cloned_writer.clone())));

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        tracing::warn!(a = 100, "outside_event!");

        // Check the written data
        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        assert_eq!(
            lines.len(),
            1,
            "Expected 1 lines, got {}: {:?}",
            lines.len(),
            lines
        );
        assert!(
            lines[0].starts_with(r#"level=WARN msg=outside_event! a=100 location=""#),
            "Line is: {}",
            lines[0]
        );
    }

    #[test]
    fn test_default_field_on_event_and_span() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer()
            .with_writer(Arc::new(move || Box::new(cloned_writer.clone())))
            .with_event_fields([EventField::with_default("service", "service-a")]);

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        let span = tracing::span!(tracing::Level::INFO, "test_span", span_id = "s1234",);
        let _entered = span.enter();
        tracing::info!("inside");
        drop(_entered);
        drop(span);

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        assert_eq!(lines.len(), 2, "got {}: {:?}", lines.len(), lines);
        // The default is emitted right after `level=` on both lines.
        assert!(
            lines[0].starts_with(r#"level=INFO service=service-a span_id=s1234 msg=inside "#),
            "Line is: {}",
            lines[0]
        );
        assert!(
            lines[1]
                .starts_with(r#"level=SPAN service=service-a span_id=s1234 span_name=test_span "#),
            "Line is: {}",
            lines[1]
        );
    }

    #[test]
    fn test_span_value_overrides_default_once() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer()
            .with_writer(Arc::new(move || Box::new(cloned_writer.clone())))
            .with_event_fields([EventField::with_default("service", "service-a")]);

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        let span = tracing::span!(
            tracing::Level::INFO,
            "outer",
            span_id = "s1",
            service = "service-b",
        );
        let _entered = span.enter();
        tracing::info!("inside");
        drop(_entered);
        drop(span);

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        assert_eq!(lines.len(), 2, "got {}: {:?}", lines.len(), lines);
        // The span value overrides the default, and `service` appears once.
        assert!(
            lines[0].starts_with(r#"level=INFO service=service-b span_id=s1 msg=inside "#),
            "Line is: {}",
            lines[0]
        );
        assert!(
            !lines[0].contains("service-a"),
            "default leaked: {}",
            lines[0]
        );
        assert_eq!(
            lines[0].matches("service=").count(),
            1,
            "duplicate service key: {}",
            lines[0]
        );
        assert!(
            lines[1].starts_with(r#"level=SPAN service=service-b span_id=s1 span_name=outer "#),
            "Line is: {}",
            lines[1]
        );
        assert_eq!(
            lines[1].matches("service=").count(),
            1,
            "duplicate service key: {}",
            lines[1]
        );
    }

    #[test]
    fn test_default_field_inherited_by_nested_span() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer()
            .with_writer(Arc::new(move || Box::new(cloned_writer.clone())))
            .with_event_fields([EventField::with_default("service", "service-a")]);

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        // Root span sets `service`; the nested child span does not.
        let root = tracing::span!(
            tracing::Level::INFO,
            "outer",
            span_id = "root",
            service = "service-b",
        );
        let _root_entered = root.enter();
        let child = tracing::span!(tracing::Level::INFO, "inner", span_id = "child");
        let _child_entered = child.enter();
        tracing::warn!("inner_event");

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        // The event fires in the child span, which set no `service`; it must
        // inherit `service-b` from the root span.
        let event_line = lines
            .iter()
            .find(|l| l.contains("msg=inner_event"))
            .expect("event line not found");
        assert!(
            event_line.contains("service=service-b"),
            "nested event did not inherit service: {event_line}"
        );
        assert!(
            !event_line.contains("service=service-a"),
            "nested event fell back to default: {event_line}"
        );
    }

    #[test]
    fn test_no_field_when_unset() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer().with_writer(Arc::new(move || Box::new(cloned_writer.clone())));

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        tracing::warn!("e");

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        // With no default and no span override, no `service` field is emitted,
        // guaranteeing byte-identical output for the existing snapshot tests.
        assert!(
            lines[0].starts_with(r#"level=WARN msg=e "#),
            "Line is: {}",
            lines[0]
        );
        assert!(
            !lines[0].contains("service="),
            "unexpected service: {}",
            lines[0]
        );
    }

    #[test]
    fn test_extra_field_on_event_line() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer()
            .with_writer(Arc::new(move || Box::new(cloned_writer.clone())))
            .with_event_fields([EventField::new("request_id")]);

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        let span = tracing::span!(
            tracing::Level::INFO,
            "test_span",
            span_id = "s1234",
            request_id = "req-abc-123",
        );

        let _entered = span.enter();
        tracing::info!("event inside span with request_id");
        drop(_entered);
        drop(span);

        // Check the written data
        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        assert_eq!(
            lines.len(),
            2,
            "Expected 2 lines, got {}: {:?}",
            lines.len(),
            lines
        );
        // Event should include both span_id and request_id
        assert!(
            lines[0].starts_with(r#"level=INFO request_id=req-abc-123 span_id=s1234 msg="event inside span with request_id" location=""#),
            "Line is: {}",
            lines[0]
        );
    }

    #[test]
    fn test_extra_field_inherited_from_parent_span() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer()
            .with_writer(Arc::new(move || Box::new(cloned_writer.clone())))
            .with_event_fields([EventField::new("request_id")]);

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        // Parent sets `request_id`; the nested child does not -> the child's event
        // inherits it from the parent span.
        let root = tracing::span!(
            tracing::Level::INFO,
            "outer",
            span_id = "root",
            request_id = "req-1",
        );
        let _root = root.enter();
        let child = tracing::span!(tracing::Level::INFO, "inner", span_id = "child");
        let _child = child.enter();
        tracing::info!("inner_event");

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        let event_line = lines
            .iter()
            .find(|l| l.contains("msg=inner_event"))
            .expect("event line not found");
        assert!(
            event_line.contains("request_id=req-1"),
            "nested event did not inherit request_id: {event_line}"
        );
    }

    #[test]
    fn test_extra_field_child_value_overrides_parent() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer()
            .with_writer(Arc::new(move || Box::new(cloned_writer.clone())))
            .with_event_fields([EventField::new("request_id")]);

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        // Both parent and child set `request_id` -> the child's own value wins
        // over the inherited parent value; a parent never replaces a child's value.
        let root = tracing::span!(
            tracing::Level::INFO,
            "outer",
            span_id = "root",
            request_id = "req-parent",
        );
        let _root = root.enter();
        let child = tracing::span!(
            tracing::Level::INFO,
            "inner",
            span_id = "child",
            request_id = "req-child",
        );
        let _child = child.enter();
        tracing::info!("inner_event");

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        let event_line = lines
            .iter()
            .find(|l| l.contains("msg=inner_event"))
            .expect("event line not found");
        assert!(
            event_line.contains("request_id=req-child"),
            "child's own request_id should win: {event_line}"
        );
        assert!(
            !event_line.contains("req-parent"),
            "parent value leaked: {event_line}"
        );
    }

    #[test]
    fn test_extra_field_on_span_line() {
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer()
            .with_writer(Arc::new(move || Box::new(cloned_writer.clone())))
            .with_event_fields([EventField::new("request_id")]);

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        // A plain extra field is emitted on span-close lines too (not just event
        // lines): the span that sets it carries it on its own close line, and a
        // nested span that doesn't set it inherits it onto its close line.
        let root = tracing::span!(
            tracing::Level::INFO,
            "outer",
            span_id = "root",
            request_id = "req-1",
        );
        let _root = root.enter();
        let child = tracing::span!(tracing::Level::INFO, "inner", span_id = "child");
        drop(child); // child's SPAN line
        drop(_root);
        drop(root); // outer's SPAN line

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        let child_span = lines
            .iter()
            .find(|l| l.contains("span_name=inner"))
            .expect("child span line not found");
        let outer_span = lines
            .iter()
            .find(|l| l.contains("span_name=outer"))
            .expect("outer span line not found");
        // Inherited onto the child's close line, present on the outer's, once each.
        assert!(
            child_span.contains("request_id=req-1"),
            "child span line missing inherited request_id: {child_span}"
        );
        assert_eq!(
            child_span.matches("request_id=").count(),
            1,
            "duplicate request_id on child span line: {child_span}"
        );
        assert!(
            outer_span.contains("request_id=req-1"),
            "outer span line missing request_id: {outer_span}"
        );
        assert_eq!(
            outer_span.matches("request_id=").count(),
            1,
            "duplicate request_id on outer span line: {outer_span}"
        );
    }

    // --- event-field inheritance edge cases ---

    #[test]
    fn test_explicit_parent_inheritance() {
        // Inheritance must follow an explicit `parent:` link, not just the
        // contextual current span. Here the child is created with an explicit
        // parent that is NOT entered, so contextual lookup would miss it.
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer()
            .with_writer(Arc::new(move || Box::new(cloned_writer.clone())))
            .with_event_fields([EventField::with_default("service", "service-a")]);

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        let parent = tracing::span!(
            tracing::Level::INFO,
            "parent",
            span_id = "p",
            service = "service-b",
        );
        // Note: parent is never entered. The child names it explicitly.
        let child = tracing::span!(parent: &parent, tracing::Level::INFO, "child", span_id = "c");
        let _entered = child.enter();
        tracing::info!("explicit_parent_event");

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        let event_line = lines
            .iter()
            .find(|l| l.contains("msg=explicit_parent_event"))
            .expect("event line not found");
        assert!(
            event_line.contains("service=service-b"),
            "explicit parent value not inherited: {event_line}"
        );
        assert!(
            !event_line.contains("service-a"),
            "fell back to default instead of inheriting explicit parent: {event_line}"
        );
    }

    #[test]
    fn test_empty_field_recorded_after_creation_overrides_inherited() {
        // A child declares the field as `Empty` (so it has no own value at
        // creation and inherits the parent's resolved value), then fills it in
        // via `span.record`. `on_record` must refresh the resolved value so the
        // span's own value wins over the inherited one.
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer()
            .with_writer(Arc::new(move || Box::new(cloned_writer.clone())))
            .with_event_fields([EventField::with_default("service", "service-a")]);

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        let root = tracing::span!(
            tracing::Level::INFO,
            "root",
            span_id = "root",
            service = "parent-comp",
        );
        let _root = root.enter();
        let child = tracing::span!(
            tracing::Level::INFO,
            "child",
            span_id = "child",
            service = tracing::field::Empty,
        );
        let _child = child.enter();
        // Before record: should inherit `parent-comp`.
        tracing::info!("before_record");
        child.record("service", "child-comp");
        // After record: the span's own value wins.
        tracing::info!("after_record");

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        let before = lines
            .iter()
            .find(|l| l.contains("msg=before_record"))
            .expect("before line not found");
        let after = lines
            .iter()
            .find(|l| l.contains("msg=after_record"))
            .expect("after line not found");
        assert!(
            before.contains("service=parent-comp"),
            "child with Empty field did not inherit parent before record: {before}"
        );
        assert!(
            after.contains("service=child-comp"),
            "on_record did not refresh resolved value: {after}"
        );
    }

    #[test]
    fn test_deeply_nested_inheritance() {
        // Only the outermost span sets the field; deeply nested descendants must
        // still see it. Each level copies its parent's already-resolved value, so
        // the value propagates down through every nested span.
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer()
            .with_writer(Arc::new(move || Box::new(cloned_writer.clone())))
            .with_event_fields([EventField::with_default("service", "service-a")]);

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        let s1 = tracing::span!(tracing::Level::INFO, "s1", service = "deep-comp");
        let _e1 = s1.enter();
        let s2 = tracing::span!(tracing::Level::INFO, "s2");
        let _e2 = s2.enter();
        let s3 = tracing::span!(tracing::Level::INFO, "s3");
        let _e3 = s3.enter();
        let s4 = tracing::span!(tracing::Level::INFO, "s4");
        let _e4 = s4.enter();
        tracing::info!("deep_event");

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        let event_line = lines
            .iter()
            .find(|l| l.contains("msg=deep_event"))
            .expect("event line not found");
        assert!(
            event_line.contains("service=deep-comp"),
            "deeply nested span did not inherit service: {event_line}"
        );
    }

    #[test]
    fn quoting_classifier_matches_escape_debug_probe_for_every_char() {
        // The previous classifier: probe `char::escape_debug` per character.
        // Kept here verbatim as the reference the table-based classifier must
        // match for every Unicode scalar value (which subsumes all ASCII, the
        // controls, DEL, `\` `"` `'`, accented letters, and emoji).
        fn old_needs_quoting(c: char) -> bool {
            let mut escaped = c.escape_debug();
            let is_escaped = escaped.next() != Some(c) || escaped.next().is_some();
            c <= ' ' || c == '=' || is_escaped
        }

        for c in (0..=char::MAX as u32).filter_map(char::from_u32) {
            assert_eq!(
                char_needs_quoting(c),
                old_needs_quoting(c),
                "classifier mismatch for {c:?} (U+{:04X})",
                c as u32
            );
        }

        // And the value-level scan agrees for representative mixed values.
        for value in [
            "plain",
            "café",
            "ok😀",
            r"a\b",
            "O'Brien",
            "a\"b",
            "a b",
            "a=b",
            "tab\there",
            "e\u{301}",
            "\u{301}e",
            "",
        ] {
            assert_eq!(
                value_needs_quoting(value),
                value.chars().any(old_needs_quoting),
                "value scan mismatch for {value:?}"
            );
        }
    }

    #[test]
    fn event_fields_sort_in_rendered_token_order() {
        // Pins the exact field ordering on an event line: byte order of the
        // rendered `key=value` tokens, including the cases where that differs
        // from ordering by (key, value):
        //   * a key extending another key with a digit ('1' < '='), so `a1=2`
        //     sorts before `a=1`;
        //   * dotted keys sort by their emitted (underscore) form, so `aZ=4`
        //     ('Z' < '_') sorts before `a_b=3` despite '.' < 'Z';
        //   * duplicate keys order by rendered value bytes, where a quoted
        //     rendering (`k="a b"`, '"' = 0x22) sorts before an unquoted
        //     `k=#` (0x23).
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer().with_writer(Arc::new(move || Box::new(cloned_writer.clone())));

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        tracing::warn!(
            a = "1",
            a1 = "2",
            a.b = "3",
            aZ = "4",
            k = "#",
            k = "a b",
            "ordering"
        );

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        assert_eq!(lines.len(), 1, "got {}: {:?}", lines.len(), lines);
        assert!(
            lines[0].starts_with(
                r#"level=WARN msg=ordering a1=2 a=1 aZ=4 a_b=3 k="a b" k=# location=""#
            ),
            "Line is: {}",
            lines[0]
        );
    }

    #[test]
    fn literal_key_containing_equals_keeps_the_order_total() {
        // Field names are almost always identifiers, but tracing accepts
        // string-literal names, so a key can contain `=`. The comparator's
        // prefix arm then ties on the `=` byte and falls through to the
        // remaining token bytes -- keeping the comparison total (a non-total
        // comparator can panic `sort_by`) and the output in rendered-token
        // byte order: `k==z` ('=' is 0x3D) sorts before `k=a` and `k=b`.
        let writer = TestWriter::new();
        let cloned_writer = writer.clone();
        let layer = layer().with_writer(Arc::new(move || Box::new(cloned_writer.clone())));

        let _subscriber = tracing_subscriber::registry().with(layer).set_default();

        tracing::warn!(k = "b", "k=" = "z", k = "a", "total-order");

        let lines: Vec<String> = writer.text().lines().map(ToString::to_string).collect();
        assert_eq!(lines.len(), 1, "got {}: {:?}", lines.len(), lines);
        assert!(
            lines[0].starts_with(r#"level=WARN msg=total-order k==z k=a k=b location=""#),
            "Line is: {}",
            lines[0]
        );
    }

    #[test]
    fn grapheme_extended_values_are_quoted_and_escaped() {
        // The quoting probe is per-char (`char::escape_debug`): a combining
        // mark (grapheme-extended) anywhere in the value forces quoting. The
        // rendering is `str::escape_debug`, which escapes a grapheme-extended
        // char.
        assert_eq!(kvp("k", "e\u{301}").to_string(), "k=\"e\\u{301}\"");
        assert_eq!(kvp("k", "\u{301}e").to_string(), r#"k="\u{301}e""#);
        // Printable non-ASCII (emoji) stays unquoted.
        assert_eq!(kvp("k", "ok😀").to_string(), "k=ok😀");
    }

    #[test]
    fn values_needing_escapes_are_quoted() {
        use super::kvp;

        // A backslash (with no whitespace) must be quoted: an escaped value
        // emitted unquoted would be read back literally and corrupted.
        assert_eq!(kvp("path", r"a\b").to_string(), r#"path="a\\b""#);
        // Apostrophes and embedded quotes likewise require quoting.
        assert_eq!(kvp("name", "O'Brien").to_string(), r#"name="O\'Brien""#);
        assert_eq!(kvp("q", "a\"b").to_string(), r#"q="a\"b""#);

        // Clean single-token values stay unquoted and unescaped.
        assert_eq!(kvp("plain", "hello").to_string(), "plain=hello");
        assert_eq!(kvp("unicode", "café").to_string(), "unicode=café");

        // Whitespace and `=` still force quoting.
        assert_eq!(kvp("k", "a b").to_string(), r#"k="a b""#);
        assert_eq!(kvp("k", "a=b").to_string(), r#"k="a=b""#);
    }
}
