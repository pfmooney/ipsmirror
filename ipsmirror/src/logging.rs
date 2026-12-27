// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Logs to stderr, and traces for Perfetto.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::process;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::Context;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context as LayerContext, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Registry, fmt as text, reload};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Text,
    Logfmt,
    Json,
}

/// Completes the trace when dropped.
pub struct Logging {
    trace: reload::Handle<Option<TraceLayer>, Registry>,
}

impl Logging {
    /// From now on, also writes a Chrome Trace Event JSON file, which can be
    /// loaded directly into Perfetto UI.
    pub fn trace_to(&self, path: &Path) -> anyhow::Result<()> {
        let layer = TraceLayer {
            writer: Mutex::new(TraceWriter::create(path)?),
            start: Instant::now(),
            pid: process::id(),
        };
        self.trace.modify(|trace| *trace = Some(layer))?;
        Ok(())
    }
}

impl Drop for Logging {
    fn drop(&mut self) {
        let _ = self.trace.modify(|trace| *trace = None);
    }
}

/// Validates a tracing filter directive (as accepted by `RUST_LOG`).
pub fn validate_filter(directive: &str) -> anyhow::Result<()> {
    EnvFilter::try_new(directive)
        .map(|_| ())
        .with_context(|| format!("invalid log_filter {directive:?}"))
}

/// Initializes global tracing with `RUST_LOG` (falling back to `default_filter`)
/// and the chosen stderr format.
pub fn init(format: LogFormat, default_filter: &str) -> anyhow::Result<Logging> {
    let filter = match std::env::var("RUST_LOG") {
        Ok(_) => EnvFilter::try_from_default_env().context("invalid RUST_LOG filter")?,
        Err(_) => EnvFilter::try_new(default_filter)
            .with_context(|| format!("invalid log_filter {default_filter:?}"))?,
    };

    let (trace_layer, trace) = reload::Layer::new(None);
    let stderr = text::layer().with_writer(io::stderr);
    let log_layer = match format {
        LogFormat::Text => stderr.boxed(),
        LogFormat::Logfmt => tracing_logfmt::builder()
            .layer()
            .with_writer(io::stderr)
            .boxed(),
        LogFormat::Json => stderr
            .json()
            .flatten_event(true)
            .with_current_span(false)
            .boxed(),
    };
    tracing_subscriber::registry()
        .with(trace_layer)
        .with(log_layer)
        .with(filter)
        .try_init()
        .context("cannot initialize logging")?;

    Ok(Logging { trace })
}

/// The fields of a span or event.
#[derive(Default)]
struct FieldMap(BTreeMap<&'static str, Value>);

impl Visit for FieldMap {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name(), json!(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name(), json!(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name(), json!(value));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.insert(field.name(), json!(format!("{value:?}")));
    }
}

/// Writes Chrome Trace Event Format JSON, which is complete when this is dropped.
/// Errors are ignored, as a full disk must not stop the server. This is why the
/// `tracing-chrome` crate is not used, which panics.
struct TraceWriter {
    out: BufWriter<File>,
    first: bool,
}

impl TraceWriter {
    fn create(path: &Path) -> anyhow::Result<Self> {
        let file = File::create(path)
            .with_context(|| format!("cannot create trace file {}", path.display()))?;
        let mut out = BufWriter::new(file);
        out.write_all(b"[\n")
            .with_context(|| format!("cannot write trace file {}", path.display()))?;
        Ok(Self { out, first: true })
    }

    fn write_entry(&mut self, entry: &Value) {
        let prefix: &[u8] = if self.first {
            self.first = false;
            b""
        } else {
            b",\n"
        };
        if self.out.write_all(prefix).is_ok() {
            let _ = serde_json::to_writer(&mut self.out, entry);
        }
    }
}

impl Drop for TraceWriter {
    fn drop(&mut self) {
        let _ = self.out.write_all(b"\n]\n");
    }
}

struct TraceLayer {
    writer: Mutex<TraceWriter>,
    start: Instant,
    pid: u32,
}

impl TraceLayer {
    fn now_us(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1_000_000.0
    }

    fn emit(&self, entry: Value) {
        self.writer
            .lock()
            .expect("no panics while locked")
            .write_entry(&entry);
    }
}

fn thread_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static TID: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    TID.with(|id| *id)
}

impl<S> Layer<S> for TraceLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, _ctx: LayerContext<'_, S>) {
        let meta = attrs.metadata();
        let mut fields = FieldMap::default();
        attrs.record(&mut fields);
        self.emit(json!({
            "ph": "b",
            "cat": meta.target(),
            "name": meta.name(),
            "id": id.into_u64(),
            "pid": self.pid,
            "tid": thread_id(),
            "ts": self.now_us(),
            "args": fields.0,
        }));
    }

    fn on_close(&self, id: Id, ctx: LayerContext<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        let meta = span.metadata();
        self.emit(json!({
            "ph": "e",
            "cat": meta.target(),
            "name": meta.name(),
            "id": id.into_u64(),
            "pid": self.pid,
            "tid": thread_id(),
            "ts": self.now_us(),
        }));
    }

    fn on_event(&self, event: &Event<'_>, _ctx: LayerContext<'_, S>) {
        let meta = event.metadata();
        let mut fields = FieldMap::default();
        event.record(&mut fields);
        let name = fields
            .0
            .remove("message")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| meta.name().to_owned());
        self.emit(json!({
            "ph": "i",
            "s": "t",
            "cat": meta.target(),
            "name": name,
            "pid": self.pid,
            "tid": thread_id(),
            "ts": self.now_us(),
            "args": fields.0,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_writer_produces_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.json");
        let mut writer = TraceWriter::create(&path).unwrap();
        writer.write_entry(&json!({"ph": "b", "name": "req", "id": 1, "ts": 10.0}));
        writer.write_entry(&json!({"ph": "e", "name": "req", "id": 1, "ts": 25.0}));
        drop(writer);
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed: Vec<Value> = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["ph"], "b");
        assert_eq!(parsed[1]["ph"], "e");
    }

    #[test]
    fn validates_filter_directives() {
        assert!(validate_filter("info").is_ok());
        assert!(validate_filter("ipsmirror=debug,warn").is_ok());
        assert!(validate_filter("[invalid").is_err());
    }
}
