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

use std::error::Error;
use std::fs::File;
use std::io::{self, Write};
use std::sync::Arc;

use machine_a_tron::LogFormat;
use tracing_subscriber::filter::{EnvFilter, LevelFilter};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{Layer, Registry, fmt, registry};

#[derive(Clone)]
enum LogWriter {
    Stdout,
    File(Arc<File>),
}

impl LogWriter {
    fn new(filename: Option<&str>) -> io::Result<Self> {
        match filename {
            Some(filename) => Ok(Self::File(Arc::new(File::create(filename)?))),
            None => Ok(Self::Stdout),
        }
    }
}

impl Write for LogWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Stdout => io::stdout().write(buffer),
            Self::File(file) => {
                let mut file = file.as_ref();
                file.write(buffer)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Stdout => io::stdout().flush(),
            Self::File(file) => {
                let mut file = file.as_ref();
                file.flush()
            }
        }
    }
}

pub(super) fn init_logging(
    format: LogFormat,
    filename: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    let writer = LogWriter::new(filename)?;
    registry()
        .with(log_layer(format, writer))
        .with(env_filter())
        .try_init()?;
    Ok(())
}

fn log_layer(format: LogFormat, writer: LogWriter) -> impl Layer<Registry> {
    let fields = [logfmt::EventField::with_default(
        "component",
        "nico-machine-a-tron",
    )];
    match format {
        LogFormat::Compact => fmt::layer()
            .compact()
            .with_writer(move || writer.clone())
            .boxed(),
        LogFormat::Logfmt => logfmt::layer()
            .with_event_fields(fields)
            .with_writer(Arc::new(move || Box::new(writer.clone())))
            .boxed(),
        LogFormat::Json => logjson::layer()
            .with_event_fields(fields)
            .with_writer(Arc::new(move || Box::new(writer.clone())))
            .boxed(),
    }
}

fn env_filter() -> EnvFilter {
    EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy()
        .add_directive("tower=warn".parse().unwrap())
        .add_directive("rustls=warn".parse().unwrap())
        .add_directive("hyper=warn".parse().unwrap())
        .add_directive("hickory_proto=warn".parse().unwrap())
        .add_directive("hickory_resolver=warn".parse().unwrap())
        .add_directive("h2=warn".parse().unwrap())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::NamedTempFile;

    use super::*;

    fn capture_event(format: LogFormat) -> String {
        let output = NamedTempFile::new().unwrap();
        let writer = LogWriter::new(Some(output.path().to_str().unwrap())).unwrap();
        let subscriber = registry().with(log_layer(format, writer));

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(answer = 42, "hello from machine-a-tron");
        });

        fs::read_to_string(output.path()).unwrap()
    }

    #[test]
    fn logfmt_output_contains_structured_fields() {
        let output = capture_event(LogFormat::Logfmt);
        assert!(output.starts_with(
            "level=INFO component=nico-machine-a-tron msg=\"hello from machine-a-tron\" answer=42"
        ));
    }

    #[test]
    fn json_output_contains_structured_fields() {
        let output = capture_event(LogFormat::Json);
        let event: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(event["level"], "INFO");
        assert_eq!(event["component"], "nico-machine-a-tron");
        assert_eq!(event["msg"], "hello from machine-a-tron");
        assert_eq!(event["answer"], 42);
    }
}
