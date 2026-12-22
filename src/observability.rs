//! Tracing subscriber + OpenTelemetry setup.
//!
//! Two independent axes:
//!
//! 1. **Log output format** — one of three renderers, driven by
//!    `logging.format` in `AppConfig`; the env var
//!    `RUUTER_LOG_FORMAT=text|json|pretty` overrides so an operator
//!    can flip a running container without editing the config file.
//!
//!    - `text` (default): compact one-line-per-event terminal-first
//!      layout, span noise stripped. See `logging::fmt`.
//!    - `pretty`: `text` + ANSI colours + Unicode markers for
//!      interactive local dev.
//!    - `json`: one OTel-log-compatible JSON object per event —
//!      full field set, recommended for production ingest.
//!
//! 2. **Distributed tracing (OTel spans)** — when
//!    `OTEL_EXPORTER_OTLP_ENDPOINT` is set, the subscriber additionally
//!    exports every `tracing::info_span!` as an OTLP span with the
//!    full field set (span noise trimmed from text rendering does NOT
//!    reach spans — OTLP sees everything). W3C tracecontext
//!    propagation is always installed so downstream calls get the
//!    right `traceparent` regardless of whether an exporter is wired.
//!
//! Reference: `book/src/logging/` (operator-facing chapter) and
//! `book/src/framework/tracing.md`.

use crate::config::{AppConfig, LogFormat};
use crate::logging::fmt::{AllowlistSpanCapture, RuuterPrettyFormat, RuuterTextFormat};
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::{TraceContextExt, TracerProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::{propagation::TraceContextPropagator, trace::SdkTracerProvider, Resource};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

const SERVICE_NAME_DEFAULT: &str = "ruuter-on-rust";

/// Resolve the effective log format: env var wins over config.
fn resolve_format(config_format: LogFormat) -> LogFormat {
    match std::env::var("RUUTER_LOG_FORMAT")
        .ok()
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("json") => LogFormat::Json,
        Some("text") => LogFormat::Text,
        Some("pretty") => LogFormat::Pretty,
        _ => config_format,
    }
}

/// Set once `init` has wired an OTLP exporter. Request handling uses it
/// to decide whether to parent the request span on the W3C trace context
/// and to record OTel-only span fields. When export is off nothing reads
/// or writes those fields, so log output is unchanged.
static OTEL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// `true` when spans are exported over OTLP (see `init`).
pub fn otel_active() -> bool {
    OTEL_ACTIVE.load(Ordering::Relaxed)
}

/// Test hook: integration tests install their own subscriber with an
/// in-memory exporter and flip this on, instead of going through `init`.
#[doc(hidden)]
pub fn set_otel_active_for_tests(active: bool) {
    OTEL_ACTIVE.store(active, Ordering::Relaxed);
}

/// OTLP transport selected by `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL` /
/// `OTEL_EXPORTER_OTLP_PROTOCOL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtlpTransport {
    /// OTLP/gRPC (default, port 4317).
    Grpc,
    /// OTLP/HTTP with protobuf payloads (port 4318, `<endpoint>/v1/traces`).
    HttpProtobuf,
}

/// Resolve the OTLP transport from the standard env vars. The per-signal
/// variable wins. Unknown values fall back to gRPC with a warning on stderr
/// (the subscriber is not installed yet when this runs).
pub fn otlp_transport_from_env() -> OtlpTransport {
    let raw = std::env::var("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL")
        .or_else(|_| std::env::var("OTEL_EXPORTER_OTLP_PROTOCOL"))
        .unwrap_or_default();
    match raw.trim() {
        "" | "grpc" => OtlpTransport::Grpc,
        "http/protobuf" => OtlpTransport::HttpProtobuf,
        other => {
            eprintln!(
                "OTEL_EXPORTER_OTLP_PROTOCOL={other:?} is not supported (grpc, http/protobuf); using grpc"
            );
            OtlpTransport::Grpc
        }
    }
}

/// Resource for exported spans: the SDK defaults (which include
/// `OTEL_RESOURCE_ATTRIBUTES` via the env detector) merged with
/// `service.name` / `service.version` from this process, which win.
pub fn otel_resource(service_name: &str) -> Resource {
    Resource::builder()
        .with_attributes(vec![
            KeyValue::new("service.name", service_name.to_string()),
            KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
        ])
        .build()
}

/// OTLP/HTTP transport on the app's own `reqwest` 0.12 (same TLS stack as the
/// DSL HTTP steps), so opentelemetry-otlp's bundled reqwest 0.13 and its extra
/// TLS/root-cert crates stay out of the tree.
///
/// Blocking on purpose: the default batch span processor exports from a plain
/// background thread with no tokio reactor, so an async client cannot be used.
#[derive(Debug)]
struct BlockingReqwestClient(reqwest::blocking::Client);

#[async_trait::async_trait]
impl opentelemetry_http::HttpClient for BlockingReqwestClient {
    async fn send_bytes(
        &self,
        request: http::Request<bytes::Bytes>,
    ) -> Result<http::Response<bytes::Bytes>, opentelemetry_http::HttpError> {
        let mut response = self.0.execute(request.try_into()?)?.error_for_status()?;
        let headers = std::mem::take(response.headers_mut());
        let mut out = http::Response::builder()
            .status(response.status())
            .body(response.bytes()?)?;
        *out.headers_mut() = headers;
        Ok(out)
    }
}

/// Build the blocking client on a plain thread: `reqwest::blocking` must not
/// be created (or dropped) inside an async context.
fn blocking_http_client() -> Result<BlockingReqwestClient, String> {
    std::thread::spawn(|| {
        reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
    })
    .join()
    .map_err(|_| "http client thread panicked".to_string())?
    .map(BlockingReqwestClient)
    .map_err(|e| e.to_string())
}

/// OTLP/HTTP traces URL for a base endpoint (`OTEL_EXPORTER_OTLP_ENDPOINT`
/// semantics): `<endpoint>/v1/traces`. opentelemetry-otlp >= 0.28 uses an
/// endpoint passed to `with_endpoint` verbatim, so the signal path is
/// appended here.
fn http_traces_url(endpoint: &str) -> String {
    format!("{}/v1/traces", endpoint.trim_end_matches('/'))
}

/// Build the OTLP span exporter for `endpoint` with the transport from
/// [`otlp_transport_from_env`].
///
/// TLS is provided by OTLP/HTTP (opentelemetry-otlp's blocking `reqwest`
/// client with rustls; the default batch span processor cannot drive an async
/// client). The gRPC exporter is plaintext (tonic is built without TLS to keep
/// `rustls-pemfile` out of the tree). An `https://` endpoint with gRPC warns
/// and the exporter build then fails; `try_build_otel` falls back to local
/// logging.
pub fn build_span_exporter(endpoint: &str) -> Result<opentelemetry_otlp::SpanExporter, String> {
    // Endpoint, OTEL_EXPORTER_OTLP_HEADERS and OTEL_EXPORTER_OTLP_TIMEOUT are
    // read by opentelemetry-otlp itself; header values are never logged here.
    match otlp_transport_from_env() {
        OtlpTransport::Grpc => {
            if endpoint.starts_with("https://") {
                eprintln!(
                    "OTEL_EXPORTER_OTLP_ENDPOINT is https:// but the gRPC exporter has no TLS; \
                     set OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf for a TLS endpoint"
                );
            }
            opentelemetry_otlp::SpanExporter::builder()
                .with_tonic()
                .with_endpoint(endpoint)
                .build()
                .map_err(|e| e.to_string())
        }
        OtlpTransport::HttpProtobuf => opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_protocol(opentelemetry_otlp::Protocol::HttpBinary)
            .with_endpoint(http_traces_url(endpoint))
            .with_http_client(blocking_http_client()?)
            .build()
            .map_err(|e| e.to_string()),
    }
}

/// Try to build the OTLP exporter and pipeline. Returns `None` on
/// error (falls back to local logging). Kept in its own fn so the
/// two format branches can share it.
fn try_build_otel(endpoint: &str) -> Option<SdkTracerProvider> {
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    let service_name =
        std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| SERVICE_NAME_DEFAULT.to_string());
    let exporter = build_span_exporter(endpoint)
        .map_err(|err| {
            eprintln!(
                "OTel exporter init failed ({}); falling back to local logging only",
                err
            );
        })
        .ok()?;
    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(otel_resource(&service_name))
        .build();
    OTEL_ACTIVE.store(true, Ordering::Relaxed);
    Some(provider)
}

/// Make `span` a child of the remote context carried by a W3C
/// `traceparent` value. Invalid values leave the span as a new root.
pub fn set_parent_from_traceparent(span: &tracing::Span, traceparent: &str) {
    let mut carrier = HashMap::new();
    carrier.insert("traceparent".to_string(), traceparent.to_string());
    let cx = TraceContextPropagator::new().extract(&carrier);
    if cx.span().span_context().is_valid() {
        // Err only means the span is disabled/dropped; it stays a root span.
        let _ = span.set_parent(cx);
    }
}

/// Byte cap for the `url.template` attribute and the CLIENT span name.
const URL_TEMPLATE_MAX_BYTES: usize = 256;

/// Longest host exported in `server.address`, `url.full` and the span
/// name (the DNS limit). A longer host comes from runtime input, not from
/// a real destination, and is not exported.
const HOST_MAX_BYTES: usize = 253;

/// CLIENT span for one outbound DSL call (`http.*` step or one
/// `parallel_http` peer). Returns [`tracing::Span::none`] when OTLP export
/// is off, so log output and the propagated `traceparent` stay exactly as
/// they were.
///
/// - `method`: HTTP method of the call.
/// - `resolved_url`: the URL the request goes to. Only its scheme, host and
///   port are exported (`url.full`, `url.scheme`, `server.address`,
///   `server.port`): the path and query of a DSL URL can carry runtime
///   values such as personal codes or tokens.
/// - `template`: the DSL author's literal URL (`[#CONST]` and `${expr}`
///   unexpanded). Exported without `user:pass@` and query string as
///   `url.template` and used in the span name (`POST [#RESQL]/get-user`).
///   `None` names the span after the destination (`POST resql:8082`).
/// - `parent_traceparent`: the request's W3C `traceparent`. The span is
///   parented on it explicitly, so calls made from detached or spawned
///   work still land in the request's trace.
pub fn http_client_span(
    method: &str,
    resolved_url: &str,
    template: Option<&str>,
    parent_traceparent: Option<&str>,
) -> tracing::Span {
    if !otel_active() {
        return tracing::Span::none();
    }
    let destination = url::Url::parse(resolved_url).ok().and_then(|u| {
        let host = u
            .host_str()
            .filter(|h| !h.is_empty() && h.len() <= HOST_MAX_BYTES)?
            .to_string();
        Some((u.scheme().to_string(), host, u.port_or_known_default()))
    });
    let authority = destination.as_ref().map(|(_, host, port)| match port {
        Some(p) => format!("{host}:{p}"),
        None => host.clone(),
    });
    let template = template.map(url_template);
    let target = template
        .clone()
        .or_else(|| authority.clone())
        .unwrap_or_else(|| "<unparsed-url>".to_string());
    let span = tracing::info_span!(
        "http_client",
        otel.name = %format!("{method} {target}"),
        otel.kind = "client",
        otel.status_code = tracing::field::Empty,
        http.request.method = %method,
        url.full = tracing::field::Empty,
        url.scheme = tracing::field::Empty,
        url.template = tracing::field::Empty,
        server.address = tracing::field::Empty,
        server.port = tracing::field::Empty,
        http.response.status_code = tracing::field::Empty,
        error.type = tracing::field::Empty,
    );
    if let Some(t) = template.as_deref() {
        span.record("url.template", t);
    }
    if let (Some((scheme, host, port)), Some(authority)) = (destination, authority) {
        span.record("url.full", format!("{scheme}://{authority}").as_str());
        span.record("url.scheme", scheme.as_str());
        span.record("server.address", host.as_str());
        if let Some(p) = port {
            span.record("server.port", i64::from(p));
        }
    }
    if let Some(tp) = parent_traceparent {
        set_parent_from_traceparent(&span, tp);
    }
    span
}

/// Record the outcome of an outbound call on a span from
/// [`http_client_span`]. `transport_error` is the short kind the HTTP
/// client reports when no response arrived (`timeout`, `connect`, …); it
/// becomes `error.type`. A 4xx or 5xx status is an error on a CLIENT span.
/// No-op on a disabled span.
pub fn record_http_client_result(span: &tracing::Span, status: u16, transport_error: Option<&str>) {
    if span.is_disabled() {
        return;
    }
    if let Some(kind) = transport_error {
        span.record("error.type", kind);
        span.record("otel.status_code", "ERROR");
        return;
    }
    span.record("http.response.status_code", i64::from(status));
    if status >= 400 {
        span.record("error.type", status.to_string().as_str());
        span.record("otel.status_code", "ERROR");
    }
}

/// `url.template` value: the literal DSL URL up to its query string, without
/// `user:pass@`, CR/LF stripped and capped. A `?` or `@` inside a `${...}`
/// expression is not a separator. `#` is kept: it is part of `[#CONST]` /
/// `#{CONST}`.
pub fn url_template(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut depth = 0usize;
    let mut end = raw.len();
    // Literal authority (`scheme://authority/`) and the end of its userinfo.
    let mut authority_start: Option<usize> = None;
    let mut in_authority = false;
    let mut userinfo_end: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                depth += 1;
                i += 1;
            }
            b'{' if depth > 0 => depth += 1,
            b'}' if depth > 0 => depth -= 1,
            b'?' if depth == 0 => {
                end = i;
                break;
            }
            b':' if depth == 0 && authority_start.is_none() && bytes[i..].starts_with(b"://") => {
                authority_start = Some(i + 3);
                in_authority = true;
                i += 2;
            }
            b'/' if depth == 0 && in_authority => in_authority = false,
            b'@' if depth == 0 && in_authority => userinfo_end = Some(i + 1),
            _ => {}
        }
        i += 1;
    }
    let literal = match (authority_start, userinfo_end) {
        (Some(start), Some(after_at)) => format!("{}{}", &raw[..start], &raw[after_at..end]),
        _ => raw[..end].to_string(),
    };
    crate::logging::cap_and_sanitize(&literal, URL_TEMPLATE_MAX_BYTES)
}

/// The `traceparent` of `span` itself (`00-<trace>-<span>-<flags>`), or
/// `None` when no OTel layer is installed for it.
pub fn traceparent_of(span: &tracing::Span) -> Option<String> {
    let cx = span.context();
    let sc = cx.span().span_context().clone();
    if !sc.is_valid() {
        return None;
    }
    Some(format!(
        "00-{}-{}-{:02x}",
        sc.trace_id(),
        sc.span_id(),
        sc.trace_flags().to_u8()
    ))
}

/// Build the fmt layer for the compact terminal formatter (text or
/// pretty variant). Both need the same span-field capture layer
/// installed alongside so span fields survive into event rendering.
fn compact_fmt_layer<S>(
    ansi: bool,
) -> tracing_subscriber::fmt::Layer<
    S,
    tracing_subscriber::fmt::format::DefaultFields,
    RuuterTextFormat,
>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    tracing_subscriber::fmt::layer().event_format(RuuterTextFormat { ansi })
}

fn pretty_fmt_layer<S>() -> tracing_subscriber::fmt::Layer<
    S,
    tracing_subscriber::fmt::format::DefaultFields,
    RuuterPrettyFormat,
>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    tracing_subscriber::fmt::layer().event_format(RuuterPrettyFormat::new())
}

/// Initialize tracing. Called from main.rs AFTER config load so the
/// format toggle is honoured. Returns `Some(SdkTracerProvider)` if OTLP
/// export was wired (caller keeps it alive and shuts it down on exit);
/// `None` if only the local subscriber was installed.
pub fn init(config: &AppConfig) -> Option<SdkTracerProvider> {
    let format = resolve_format(config.logging.format);
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .filter(|s| !s.is_empty());

    // Concrete type per branch avoids `Box<dyn Layer>` which needs a
    // trait bound the current tracing-subscriber release doesn't
    // provide. Small code duplication is cheaper than a downstream
    // helper trait.
    let provider: Option<SdkTracerProvider> = match (&format, endpoint.as_deref()) {
        (LogFormat::Text, Some(url)) => {
            let provider = try_build_otel(url);
            if let Some(ref p) = provider {
                let service = std::env::var("OTEL_SERVICE_NAME")
                    .unwrap_or_else(|_| SERVICE_NAME_DEFAULT.to_string());
                let tracer = p.tracer(service);
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(AllowlistSpanCapture)
                    .with(compact_fmt_layer(false))
                    .with(tracing_opentelemetry::layer().with_tracer(tracer))
                    .init();
            } else {
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(AllowlistSpanCapture)
                    .with(compact_fmt_layer(false))
                    .init();
            }
            provider
        }
        (LogFormat::Text, None) => {
            tracing_subscriber::registry()
                .with(env_filter)
                .with(AllowlistSpanCapture)
                .with(compact_fmt_layer(false))
                .init();
            None
        }
        (LogFormat::Pretty, Some(url)) => {
            let provider = try_build_otel(url);
            if let Some(ref p) = provider {
                let service = std::env::var("OTEL_SERVICE_NAME")
                    .unwrap_or_else(|_| SERVICE_NAME_DEFAULT.to_string());
                let tracer = p.tracer(service);
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(AllowlistSpanCapture)
                    .with(pretty_fmt_layer())
                    .with(tracing_opentelemetry::layer().with_tracer(tracer))
                    .init();
            } else {
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(AllowlistSpanCapture)
                    .with(pretty_fmt_layer())
                    .init();
            }
            provider
        }
        (LogFormat::Pretty, None) => {
            tracing_subscriber::registry()
                .with(env_filter)
                .with(AllowlistSpanCapture)
                .with(pretty_fmt_layer())
                .init();
            None
        }
        (LogFormat::Json, Some(url)) => {
            let provider = try_build_otel(url);
            if let Some(ref p) = provider {
                let service = std::env::var("OTEL_SERVICE_NAME")
                    .unwrap_or_else(|_| SERVICE_NAME_DEFAULT.to_string());
                let tracer = p.tracer(service);
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(
                        tracing_subscriber::fmt::layer()
                            .json()
                            .with_current_span(true)
                            .with_span_list(false),
                    )
                    .with(tracing_opentelemetry::layer().with_tracer(tracer))
                    .init();
            } else {
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(
                        tracing_subscriber::fmt::layer()
                            .json()
                            .with_current_span(true)
                            .with_span_list(false),
                    )
                    .init();
            }
            provider
        }
        (LogFormat::Json, None) => {
            tracing_subscriber::registry()
                .with(env_filter)
                .with(
                    tracing_subscriber::fmt::layer()
                        .json()
                        .with_current_span(true)
                        .with_span_list(false),
                )
                .init();
            None
        }
    };

    provider
}

/// Best-effort tracer shutdown. Flush pending spans before exit.
pub fn shutdown(provider: Option<SdkTracerProvider>) {
    if let Some(p) = provider {
        let _ = p.shutdown();
    }
}
