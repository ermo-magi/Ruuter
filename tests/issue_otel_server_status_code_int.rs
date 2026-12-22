//! OTLP export: the SERVER span's `http.response.status_code` is an
//! integer attribute.
//!
//! Pre-fix the router recorded the status as a `u16`. tracing-opentelemetry
//! 0.28 has no `record_u64` on its span-attribute visitor, so the value went
//! through `record_debug` and was exported as the string `"200"`. OTel HTTP
//! semantic conventions define the attribute as an int; numeric queries and
//! type-checking consumers saw a string.
//!
//! Post-fix the router records `i64::from(status)`, which tracing-opentelemetry
//! exports as `Value::I64`. With export OFF the field is never recorded, so
//! nothing changes there.
#![allow(clippy::field_reassign_with_default)]
use axum::body::Body;
use axum::http::Request;
use futures::future::BoxFuture;
use opentelemetry::trace::{SpanKind, TracerProvider as _};
use opentelemetry_sdk::export::trace::{ExportResult, SpanData, SpanExporter};
use opentelemetry_sdk::trace::TracerProvider;
use ruuter_on_rust::observability;
use ruuter_on_rust::testkit::harness::Harness;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;

#[derive(Debug, Clone, Default)]
struct Captured(Arc<Mutex<Vec<SpanData>>>);

impl SpanExporter for Captured {
    fn export(&mut self, batch: Vec<SpanData>) -> BoxFuture<'static, ExportResult> {
        self.0.lock().unwrap().extend(batch);
        Box::pin(async { Ok(()) })
    }
}

fn status_value(span: &SpanData) -> Option<opentelemetry::Value> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == "http.response.status_code")
        .map(|kv| kv.value.clone())
}

#[tokio::test]
async fn server_span_status_code_is_an_integer() {
    observability::set_otel_active_for_tests(true);
    let captured = Captured::default();
    let provider = TracerProvider::builder()
        .with_simple_exporter(captured.clone())
        .build();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new("info"))
        .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
    let guard = tracing::subscriber::set_default(subscriber);

    let tmp: TempDir = tempfile::tempdir().expect("tempdir");
    for (rel, body) in [
        (
            "svc/GET/ok.yml",
            "respond:\n  return:\n    ok: true\n  status: 200\n  next: end\n",
        ),
        (
            "svc/GET/fail.yml",
            "respond:\n  return:\n    ok: false\n  status: 503\n  next: end\n",
        ),
    ] {
        let p = tmp.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
    }
    let harness = Harness::build(tmp.path(), HashMap::new()).expect("harness");
    for uri in ["/svc/ok", "/svc/fail", "/svc/missing"] {
        harness
            .app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .expect("send");
    }
    drop(guard);
    provider.force_flush();

    let mut got: Vec<opentelemetry::Value> = captured
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.span_kind == SpanKind::Server)
        .filter_map(status_value)
        .collect();
    got.sort_by_key(|v| v.to_string());
    assert_eq!(
        got,
        vec![
            opentelemetry::Value::I64(200),
            opentelemetry::Value::I64(404),
            opentelemetry::Value::I64(503),
        ],
        "status codes exported as OTel integers"
    );
}
