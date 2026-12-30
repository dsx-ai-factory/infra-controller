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

use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tracing_subscriber::prelude::*;

use super::{EventField, layer};

#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl Output {
    fn writer(&self) -> Arc<dyn Fn() -> Box<dyn Write> + Send + Sync> {
        let output = self.clone();
        Arc::new(move || Box::new(output.clone()))
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    fn records(&self) -> Vec<Value> {
        let text = self.text();
        assert!(text.ends_with('\n'), "{text:?}");
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Write for Output {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn events_use_one_line_and_preserve_field_types() {
    let output = Output::default();
    let subscriber = tracing_subscriber::registry().with(layer().with_writer(output.writer()));
    let payload = "雪\r\n\t\0\"\\";
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(
            response.body = payload,
            response_body = "",
            active = true,
            delta = -3_i64,
            count = u64::MAX,
            ratio = 1.5_f64,
            invalid_ratio = f64::INFINITY,
            "Queued \"work\"\nRetrying"
        );
        tracing::warn!(message = "Second record");
    });

    let records = output.records();
    assert_eq!(records.len(), 2);
    let event = &records[0];
    assert_eq!(event["level"], "INFO");
    assert_eq!(event["msg"], "Queued \"work\"\nRetrying");
    assert_eq!(event["response.body"], payload);
    assert_eq!(event["response_body"], "");
    assert_eq!(event["active"], true);
    assert_eq!(event["delta"], -3);
    assert_eq!(event["count"], u64::MAX);
    assert_eq!(event["ratio"], json!(1.5));
    assert_eq!(event.get("invalid_ratio"), Some(&Value::Null));
    let location = event["location"].as_str().unwrap();
    assert!(location.starts_with(concat!(file!(), ":")), "{location}");
    assert_eq!(records[1]["msg"], "Second record");
}

#[test]
fn span_records_protect_metadata_and_respect_suppression() {
    let output = Output::default();
    let subscriber = tracing_subscriber::registry().with(
        layer()
            .with_writer(output.writer())
            .with_event_fields([EventField::with_default("component", "fallback")]),
    );
    tracing::subscriber::with_default(subscriber, || {
        tracing::info_span!("suppressed", logfmt.suppress = true)
            .in_scope(|| tracing::info!("Kept event"));
        tracing::info_span!("request", component = "context", span_name = "shadow").in_scope(
            || {
                tracing::info!(
                    component = "shadow",
                    level = "shadow",
                    msg = "shadow",
                    "Handled"
                );
            },
        );
    });

    let records = output.records();
    let [kept, event, span] = records.as_slice() else {
        panic!("expected two events and one span: {records:?}");
    };
    assert_eq!(kept["msg"], "Kept event");
    assert_eq!(event["component"], "context");
    assert_eq!(event["level"], "INFO");
    assert_eq!(event["msg"], "Handled");
    assert_eq!(span["level"], "SPAN");
    assert_eq!(span["span_name"], "request");
    assert_eq!(span["msg"], "request");
    for key in ["timing_elapsed_us", "timing_busy_ns", "timing_idle_ns"] {
        assert!(span[key].is_number(), "{key}: {span}");
    }
    assert!(span["timing_start_time"].is_string());
    // Deserializing to Value can hide duplicate keys.
    let text = output.text();
    for name in [r#""component":"#, r#""level":"#, r#""msg":"#] {
        assert_eq!(text.matches(name).count(), records.len(), "{name}");
    }
}

#[test]
fn event_messages_survive_inherited_message_fields() {
    let output = Output::default();
    let subscriber = tracing_subscriber::registry().with(
        layer()
            .with_writer(output.writer())
            .with_event_fields([EventField::new("message"), EventField::new("msg")]),
    );
    tracing::subscriber::with_default(subscriber, || {
        tracing::info_span!("request", message = "context", msg = "fallback")
            .in_scope(|| tracing::info!("Handled"));
        tracing::info!(msg = "shadow", message = "Explicit");
        tracing::info!(msg = "Standalone");
    });

    let records = output.records();
    let [event, span, explicit, standalone] = records.as_slice() else {
        panic!("expected three events and a span: {records:?}");
    };
    assert_eq!(event["msg"], "Handled");
    assert_eq!(event["message"], "context");
    assert_eq!(span["msg"], "request");
    assert_eq!(span["message"], "context");
    assert_eq!(explicit["msg"], "Explicit");
    assert_eq!(standalone["msg"], "Standalone");
}

#[test]
fn json_and_logfmt_inherit_fields_independently() {
    let json = Output::default();
    let logfmt = Output::default();
    let fields = |component| {
        [
            EventField::with_default("component", component),
            EventField::new("tenant"),
        ]
    };
    let json_layer = layer()
        .with_event_fields(fields("json"))
        .with_writer(json.writer());
    let text_layer = logfmt::layer()
        .with_event_fields(fields("text"))
        .with_writer(logfmt.writer());
    let subscriber = tracing_subscriber::registry()
        .with(json_layer)
        .with(text_layer);
    tracing::subscriber::with_default(subscriber, || {
        let parent = tracing::info_span!("parent", tenant = 42_u64);
        tracing::info_span!(parent: &parent, "child").in_scope(|| tracing::info!("Ready"));
    });
    let records = json.records();
    assert_eq!(records.len(), 3);
    assert_eq!(records[0]["msg"], "Ready");
    assert_eq!(records[1]["span_name"], "child");
    for record in &records {
        assert_eq!(record["component"], "json");
        assert_eq!(record["tenant"], 42);
    }
    let text = logfmt.text();
    assert_eq!(text.lines().count(), 3);
    assert!(text.contains("level=INFO component=text tenant=42 msg=Ready"));
    assert!(text.contains("level=SPAN component=text tenant=42 span_name=child"));
}
