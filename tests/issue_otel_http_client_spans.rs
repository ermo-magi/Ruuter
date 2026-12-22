//! OTLP export: one CLIENT span per outbound DSL call (`http.*` steps and
//! every `parallel_http` peer).
//!
//! Pre-fix, with `OTEL_EXPORTER_OTLP_ENDPOINT` set, Ruuter exported only the
//! SERVER span of the inbound request. Outbound DSL calls had no span, and
//! the forwarded `traceparent` named the request span, so a callee's span
//! hung directly under Ruuter's request: the trace waterfall showed the
//! callee, but an APM service map had no edge (edges come from CLIENT
//! spans) and the call's own latency, status and failures were invisible.
//!
//! Post-fix every call gets a CLIENT span parented on the request, the
//! forwarded `traceparent` is the CLIENT span's context, and the span
//! carries the HTTP client semantic-convention attributes. Privacy rules
//! pinned here: `url.full` is scheme + host + port only, `url.template` is
//! the author's literal URL without query string (`[#CONST]` and `${expr}`
//! unexpanded), and neither constant values, runtime values nor the query
//! string appear in any attribute or span name. With export OFF nothing
//! changes; that path stays covered by
//! `issue_135_parallel_http.rs::traceparent_forwarded_per_peer` and
//! `security.rs`.
#![allow(clippy::field_reassign_with_default)]
use axum::body::{to_bytes, Body};
use axum::extract::Path as AxPath;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::get;
use futures::future::BoxFuture;
use opentelemetry::trace::{SpanKind, Status, TracerProvider as _};
use opentelemetry_sdk::export::trace::{ExportResult, SpanData, SpanExporter};
use opentelemetry_sdk::trace::TracerProvider;
use ruuter_on_rust::config::AppConfig;
use ruuter_on_rust::observability;
use ruuter_on_rust::testkit::harness::Harness;
use serde_json::{json, Value};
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

impl Captured {
    fn by_kind(&self, kind: SpanKind) -> Vec<SpanData> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.span_kind == kind)
            .cloned()
            .collect()
    }
}

fn attr(span: &SpanData, key: &str) -> Option<String> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .map(|kv| kv.value.to_string())
}

/// Every attribute value and the span name, for "must not leak" checks.
fn exported_text(span: &SpanData) -> String {
    let mut out = span.name.to_string();
    for kv in &span.attributes {
        out.push('\n');
        out.push_str(&kv.value.to_string());
    }
    out
}

fn otel_capture() -> (Captured, TracerProvider, tracing::subscriber::DefaultGuard) {
    observability::set_otel_active_for_tests(true);
    let captured = Captured::default();
    let provider = TracerProvider::builder()
        .with_simple_exporter(captured.clone())
        .build();
    let tracer = provider.tracer("test");
    let subscriber = tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new("info"))
        .with(tracing_opentelemetry::layer().with_tracer(tracer));
    let guard = tracing::subscriber::set_default(subscriber);
    (captured, provider, guard)
}

/// Upstream that echoes the `traceparent` it received.
async fn upstream() -> String {
    async fn echo(headers: HeaderMap) -> axum::Json<Value> {
        let tp = headers
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        axum::Json(json!({ "traceparent": tp }))
    }
    async fn echo_code(AxPath(_code): AxPath<String>, headers: HeaderMap) -> axum::Json<Value> {
        echo(headers).await
    }
    let app = axum::Router::new()
        .route("/echo", get(echo))
        .route("/echo/:code", get(echo_code))
        .route("/fail", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
        .route("/missing", get(|| async { StatusCode::NOT_FOUND }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn build_harness(files: &[(&str, String)], constants: &[(&str, &str)]) -> (Harness, TempDir) {
    let tmp = tempfile::tempdir().expect("tempdir");
    for (rel, body) in files {
        let p = tmp.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
    }
    let mut config = AppConfig::default();
    config.config_path = tmp.path().to_path_buf();
    // The upstream binds on 127.0.0.1.
    config.internal_requests.block_private_networks = false;
    let constants = constants
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect::<HashMap<_, _>>();
    let harness = Harness::build_with_config(config, constants).expect("harness");
    (harness, tmp)
}

async fn send(harness: &Harness, uri: &str, traceparent: Option<&str>) -> (u16, Value) {
    let mut req = Request::builder().method("GET").uri(uri);
    if let Some(tp) = traceparent {
        req = req.header("traceparent", tp);
    }
    let resp = harness
        .app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .expect("send");
    let status = resp.status().as_u16();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

/// All `traceparent` strings anywhere in a JSON value, in document order.
fn echoed_traceparents(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, val) in m {
                    if k == "traceparent" {
                        if let Some(s) = val.as_str() {
                            out.push(s.to_string());
                        }
                    } else {
                        walk(val, out);
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    walk(v, &mut out);
    out
}

fn traceparent_of(span: &SpanData) -> String {
    format!(
        "00-{}-{}-01",
        span.span_context.trace_id(),
        span.span_context.span_id()
    )
}

const INBOUND: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const SECRET: &str = "s3cr3t-constant-value";

fn single_call(url: &str) -> String {
    format!(
        "call_up:\n  call: http.get\n  args:\n    url: \"{url}\"\n  result: res\n  next: reply\n\
         reply:\n  return: \"${{res.response.body}}\"\n  wrapper: false\n"
    )
}

#[tokio::test]
async fn http_step_exports_a_client_span_and_forwards_its_context() {
    let base = upstream().await;
    let (captured, provider, guard) = otel_capture();
    let (harness, _tmp) = build_harness(
        &[(
            "svc/GET/call.yml",
            single_call("[#UPSTREAM]/echo?token=[#SECRET]"),
        )],
        &[("UPSTREAM", base.as_str()), ("SECRET", SECRET)],
    );
    let (status, body) = send(&harness, "/svc/call", Some(INBOUND)).await;
    drop(guard);
    provider.force_flush();
    assert_eq!(status, 200, "{body}");

    let servers = captured.by_kind(SpanKind::Server);
    let clients = captured.by_kind(SpanKind::Client);
    assert_eq!(servers.len(), 1, "{servers:?}");
    assert_eq!(clients.len(), 1, "{clients:?}");
    let (server, client) = (&servers[0], &clients[0]);

    // Same trace, client nested under the request span.
    assert_eq!(
        client.span_context.trace_id().to_string(),
        "4bf92f3577b34da6a3ce929d0e0e4736"
    );
    assert_eq!(client.parent_span_id, server.span_context.span_id());

    // The callee received the CLIENT span's context, not the request's.
    assert_eq!(echoed_traceparents(&body), vec![traceparent_of(client)]);

    // Semantic-convention attributes; url.full stops at the authority.
    let port = base.rsplit(':').next().unwrap();
    assert_eq!(client.name, "GET [#UPSTREAM]/echo");
    assert_eq!(attr(client, "http.request.method").as_deref(), Some("GET"));
    assert_eq!(attr(client, "server.address").as_deref(), Some("127.0.0.1"));
    assert_eq!(attr(client, "server.port").as_deref(), Some(port));
    assert_eq!(attr(client, "url.scheme").as_deref(), Some("http"));
    assert_eq!(attr(client, "url.full").as_deref(), Some(base.as_str()));
    assert_eq!(
        attr(client, "url.template").as_deref(),
        Some("[#UPSTREAM]/echo")
    );
    assert_eq!(
        attr(client, "http.response.status_code").as_deref(),
        Some("200")
    );
    assert!(!matches!(client.status, Status::Error { .. }));

    // Neither the constant's value nor the query string is exported.
    let text = exported_text(client);
    assert!(!text.contains(SECRET), "{text}");
    assert!(!text.contains("token"), "{text}");
}

#[tokio::test]
async fn runtime_values_in_the_path_stay_out_of_the_span() {
    let base = upstream().await;
    let (captured, provider, guard) = otel_capture();
    let (harness, _tmp) = build_harness(
        &[(
            "svc/GET/lookup.yml",
            single_call("[#UPSTREAM]/echo/${incoming.params.code}"),
        )],
        &[("UPSTREAM", base.as_str())],
    );
    let (status, body) = send(&harness, "/svc/lookup?code=38001010000", None).await;
    drop(guard);
    provider.force_flush();
    assert_eq!(status, 200, "{body}");

    let clients = captured.by_kind(SpanKind::Client);
    assert_eq!(clients.len(), 1);
    let client = &clients[0];
    assert_eq!(
        attr(client, "url.template").as_deref(),
        Some("[#UPSTREAM]/echo/${incoming.params.code}")
    );
    let text = exported_text(client);
    assert!(!text.contains("38001010000"), "{text}");
    assert_eq!(echoed_traceparents(&body), vec![traceparent_of(client)]);
}

#[tokio::test]
async fn upstream_errors_and_transport_failures_mark_the_client_span() {
    let base = upstream().await;
    let (captured, provider, guard) = otel_capture();
    // `error:` routes keep the DSL from raising, so every call completes.
    let routed = |path: &str| {
        format!(
            "call_up:\n  call: http.get\n  args:\n    url: \"{path}\"\n  result: res\n  \
             error: reply\n  next: reply\n\
             reply:\n  return:\n    done: true\n  status: 200\n  next: end\n"
        )
    };
    let (harness, _tmp) = build_harness(
        &[
            ("svc/GET/fail.yml", routed(&format!("{base}/fail"))),
            ("svc/GET/missing.yml", routed(&format!("{base}/missing"))),
            // Nothing listens on port 1.
            ("svc/GET/down.yml", routed("http://127.0.0.1:1/x")),
        ],
        &[],
    );
    for uri in ["/svc/fail", "/svc/missing", "/svc/down"] {
        let (status, body) = send(&harness, uri, None).await;
        assert_eq!(status, 200, "{uri}: {body}");
    }
    drop(guard);
    provider.force_flush();

    let clients = captured.by_kind(SpanKind::Client);
    assert_eq!(clients.len(), 3, "{clients:?}");
    let find = |needle: &str| {
        clients
            .iter()
            .find(|s| attr(s, "url.template").is_some_and(|t| t.ends_with(needle)))
            .unwrap_or_else(|| panic!("span for {needle}"))
    };

    let failed = find("/fail");
    assert_eq!(
        attr(failed, "http.response.status_code").as_deref(),
        Some("500")
    );
    assert_eq!(attr(failed, "error.type").as_deref(), Some("500"));
    assert!(matches!(failed.status, Status::Error { .. }));

    // 4xx is an error on a CLIENT span (unlike on the SERVER span).
    let missing = find("/missing");
    assert_eq!(attr(missing, "error.type").as_deref(), Some("404"));
    assert!(matches!(missing.status, Status::Error { .. }));

    let down = find("/x");
    assert!(attr(down, "http.response.status_code").is_none());
    assert!(attr(down, "error.type").is_some(), "{down:?}");
    assert!(matches!(down.status, Status::Error { .. }));
}

#[tokio::test]
async fn an_explicit_dsl_traceparent_is_forwarded_unchanged() {
    let base = upstream().await;
    let (captured, provider, guard) = otel_capture();
    let own = "00-11111111111111111111111111111111-2222222222222222-01";
    let dsl = format!(
        "call_up:\n  call: http.get\n  args:\n    url: \"{base}/echo\"\n    headers:\n      \
         traceparent: \"{own}\"\n  result: res\n  next: reply\n\
         reply:\n  return: \"${{res.response.body}}\"\n  wrapper: false\n"
    );
    let (harness, _tmp) = build_harness(&[("svc/GET/own.yml", dsl)], &[]);
    let (status, body) = send(&harness, "/svc/own", Some(INBOUND)).await;
    drop(guard);
    provider.force_flush();
    assert_eq!(status, 200, "{body}");
    assert_eq!(echoed_traceparents(&body), vec![own.to_string()]);
    assert_eq!(captured.by_kind(SpanKind::Client).len(), 1);
}

#[tokio::test]
async fn parallel_http_exports_one_client_span_per_peer() {
    let base = upstream().await;
    let (captured, provider, guard) = otel_capture();
    let dsl = format!(
        r#"
init:
  assign:
    peers:
      - {{ id: "A", url: "{base}/echo" }}
      - {{ id: "B", url: "{base}/echo" }}
  next: fan

fan:
  parallel_http:
    peers: "${{peers}}"
    args:
      url: "${{peer.url}}"
    aggregate: collect_all
    timeout: 3000
    result: results
  next: reply
reply:
  return: "${{results}}"
  wrapper: false
"#
    );
    let (harness, _tmp) = build_harness(&[("svc/GET/fanout.yml", dsl)], &[]);
    let (status, body) = send(&harness, "/svc/fanout", Some(INBOUND)).await;
    drop(guard);
    provider.force_flush();
    assert_eq!(status, 200, "{body}");

    let server = &captured.by_kind(SpanKind::Server)[0];
    let clients = captured.by_kind(SpanKind::Client);
    assert_eq!(clients.len(), 2, "{clients:?}");
    let authority = base.trim_start_matches("http://");
    for c in &clients {
        assert_eq!(c.parent_span_id, server.span_context.span_id());
        assert_eq!(c.name, format!("GET {authority}"));
        // parallel_http URLs are not kept in symbolic form: no template.
        assert!(attr(c, "url.template").is_none());
        assert_eq!(attr(c, "http.response.status_code").as_deref(), Some("200"));
    }
    let mut got = echoed_traceparents(&body);
    let mut want: Vec<String> = clients.iter().map(traceparent_of).collect();
    got.sort();
    want.sort();
    assert_eq!(got, want, "each peer received its own CLIENT span context");
}

#[tokio::test]
async fn detached_calls_land_in_the_request_trace() {
    let base = upstream().await;
    let (captured, provider, guard) = otel_capture();
    let dsl = format!(
        r#"
accept:
  detach:
    do:
      - call: http.get
        args:
          url: "{base}/echo"
        result: _r
  next: reply

reply:
  return: {{ accepted: true }}
  status: 202
"#
    );
    let (harness, _tmp) = build_harness(&[("svc/GET/accept.yml", dsl)], &[]);
    let (status, _) = send(&harness, "/svc/accept", Some(INBOUND)).await;
    assert_eq!(status, 202);
    // The detached call finishes after the response.
    for _ in 0..50 {
        provider.force_flush();
        if !captured.by_kind(SpanKind::Client).is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    drop(guard);
    provider.force_flush();

    let server = &captured.by_kind(SpanKind::Server)[0];
    let clients = captured.by_kind(SpanKind::Client);
    assert_eq!(clients.len(), 1, "{clients:?}");
    assert_eq!(
        clients[0].span_context.trace_id(),
        server.span_context.trace_id()
    );
    assert_eq!(clients[0].parent_span_id, server.span_context.span_id());
}

#[test]
fn url_template_cuts_the_query_but_keeps_constants_and_expressions() {
    use observability::url_template;
    assert_eq!(url_template("[#A]/x?k=[#B]"), "[#A]/x");
    assert_eq!(url_template("#{A}/x"), "#{A}/x");
    assert_eq!(
        url_template("${flag ? '[#A]' : '[#B]'}/x?y=1"),
        "${flag ? '[#A]' : '[#B]'}/x"
    );
    assert_eq!(url_template("http://h/p\r\nX: y"), "http://h/p  X: y");
    assert!(url_template(&"a".repeat(1000)).len() <= 256 + 3);
}
