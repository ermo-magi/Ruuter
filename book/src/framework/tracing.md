# Traceparent & OpenTelemetry

W3C tracecontext propagation is on by default. OTLP span export is opt-in.

## What ships automatically

- **On every response**: `traceparent` header (either echoed from the request or freshly generated) plus `X-Trace-Id` extracted from the trace id.
- **On every outbound `http` step call**: the DSL's `traceparent` is forwarded upstream unless the DSL sets one explicitly in `headers:`.

No configuration required for either.

## Verification

Request:

```bash
curl -sSD - -H 'Traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01' \
     http://localhost:8080/samples/basic/hello -o /dev/null | grep -iE 'trace'
```

Response header lines:

```http
traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01
x-trace-id: 4bf92f3577b34da6a3ce929d0e0e4736
```

Request without a `traceparent` → framework generates one; both response headers are populated with the fresh id.

## OTLP export

Enable by setting environment variables:

```bash
OTEL_EXPORTER_OTLP_ENDPOINT=http://otel-collector:4317
OTEL_SERVICE_NAME=ruuter-on-rust                # default; override if you run multiple instances
```

Without `OTEL_EXPORTER_OTLP_ENDPOINT`, no exporter is built — Ruuter still generates traceparent locally, just doesn't ship spans anywhere.

Every variable below is optional and only read when `OTEL_EXPORTER_OTLP_ENDPOINT` is set:

| Variable | Effect |
|---|---|
| `OTEL_SERVICE_NAME` | `service.name` of the exported spans (default `ruuter-on-rust`) |
| `OTEL_RESOURCE_ATTRIBUTES` | Extra resource attributes, e.g. `deployment.environment=staging,service.namespace=my-system`; `service.name` and `service.version` from Ruuter win |
| `OTEL_EXPORTER_OTLP_PROTOCOL` | `grpc` (default, port 4317) or `http/protobuf` (port 4318, POST `<endpoint>/v1/traces`); `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL` wins |
| `OTEL_EXPORTER_OTLP_HEADERS` | `key=value,key2=value2` (values URL-encoded) sent on every export, e.g. `authorization=Bearer%20<token>`; never logged |
| `OTEL_EXPORTER_OTLP_TIMEOUT` | Export timeout in seconds |
| `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` | Standard sampler selection (default `parentbased_always_on`) |

TLS (`https://`) is supported when the OTLP/HTTP transport is selected (`OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf`); it reuses the existing `reqwest` client with its default native-TLS stack and system root certificates. The gRPC transport is plaintext only (tonic is built without TLS); an `https://` endpoint with gRPC logs a startup warning on stderr and will fail to export.

### What gets exported

One SERVER span per request, named `HTTP <METHOD> /<path>`:

- parent: the inbound `traceparent`, or none (new root);
- attributes: `http.request.method`, `http.route`, `http.response.status_code`, `dsl.project`, `client.address`, `trace_id`;
- status: Error for 5xx responses; 4xx is not an error;
- log events emitted during the request become span events with the same fields as the log line.

One CLIENT span per outbound call: every `http.*` step and every `parallel_http` peer.

- parent: the request span (also for calls made from `detach:` work, which runs after the request);
- name: `<METHOD> <url.template>` for `http.*` steps, e.g. `POST [#RESQL]/ljvis/get-user`; `<METHOD> <host>:<port>` for `parallel_http` peers and for an `http.*` step whose URL has no symbolic form (see Privacy);
- attributes: `http.request.method`, `server.address`, `server.port`, `url.scheme`, `url.full`, `url.template` (`http.*` only), `http.response.status_code`, `error.type`;
- status: Error for 4xx and 5xx responses and for transport failures (`error.type` is the status code or the failure kind, such as `connect` or `timeout`);
- duration: the upstream call only. For `parallel_http` it starts when the peer gets its concurrency permit.

Privacy: `url.full` carries only scheme, host and port, because the path and query of a DSL URL can hold runtime values. `url.template` is the URL as written in the DSL, without `user:pass@` and without its query string: `[#CONST]` and `${expr}` stay unexpanded, so neither constant values nor runtime values are exported. A URL is exported as a template only when Ruuter knows it is the author's text. That is not the case for `parallel_http` URLs, for steps nested in an `iterate`, `detach` or `single_flight` body, or for an `http.*` URL written without quotes (`url: [#CONST]/x`, which Ruuter cannot read before constants are substituted): those spans are named after the destination and have no `url.template`. Quote DSL URLs. Path segments you type literally are exported as typed: keep tokens in constants.

Log lines written during a call keep the request span as their current span: `trace_id` and `dsl.project` in text and JSON logs are the same with and without export.

A DSL run that has no request, such as a [trigger DSL fed by a source](../ws/sources.md), has no request span. Each of its calls is exported as a root CLIENT span in a trace of its own.

With export on, the `traceparent` Ruuter propagates on the response and in the DSL context is the request span's own context: the trace id is the same as the inbound one, the span id is Ruuter's. An outbound call forwards its CLIENT span's context instead, so the callee nests under the call and an APM service map can draw the edge from Ruuter to the callee. `X-Trace-Id`, the log `trace_id` and the exported trace id stay equal. A `traceparent` the DSL sets in `headers:` is still sent unchanged. Without export, no CLIENT span exists and the inbound `traceparent` is propagated and echoed verbatim, as before.

## Traceparent format

W3C standard: `<version>-<trace_id>-<span_id>-<flags>`. Ruuter generates `01` (sampled) for the flags on new traces.

```
00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01
   └── 32-hex trace id ───────────┘ └─ 16-hex span ─┘ └─ flags
```

The 32-hex trace id is what shows up as `X-Trace-Id`.

## Replay and trace correlation

Framework-level `Idempotency-Key` handling was removed in v0.7.0.
When a DSL implements the [DSL idempotency pattern](../dsl/idempotency-pattern.md)
and short-circuits to a cached response, a fresh traceparent still
fires — correlate the original and replay via whichever dedup key
the DSL wrote into state, not the trace id.
