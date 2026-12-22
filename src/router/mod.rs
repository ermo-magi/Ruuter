use crate::config::AppConfig;
use crate::context::ExecutionContext;
use crate::dsl::loader::{GuardDsls, SharedGuards, SharedHttpDsls};
use crate::dsl::Dsl;
use crate::http_client::{HttpResponse, SelfCallHandler};
use crate::logging::{error_chain, sanitize_log_value, trace_id_from_traceparent};
use crate::state::StateStore;
use crate::steps::engine::{DslExecutionResult, StepEngine};
use crate::ws::{random_client_id, Outbound, WsRegistry};
use crate::{Result, RuuterError};

pub mod proxy;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use axum::{
    extract::{
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
        ConnectInfo, FromRequestParts, Request, State,
    },
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{any, get},
    Json, Router,
};
use futures::{SinkExt, StreamExt};
use rand::Rng;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{error, info, warn};

pub struct DslRouter {
    dsls: SharedHttpDsls,
    guards: SharedGuards,
    config: AppConfig,
    engine: StepEngine,
    state: StateStore,
    ws_registry: WsRegistry,
    openapi_spec: Arc<ArcSwap<Value>>,
    /// Issue #134 — pass-through proxy client. Separate reqwest client
    /// pool from the one `http.*` steps use, so a saturated proxy
    /// workload cannot starve the DSL step budget. Shared across
    /// requests; the per-route Semaphore registry inside it bounds
    /// concurrency per `declaration.proxy.max_in_flight`.
    proxy_client: proxy::ProxyClient,
}

impl DslRouter {
    pub fn new(
        dsls: HashMap<String, HashMap<String, HashMap<String, Dsl>>>,
        guards: GuardDsls,
        config: AppConfig,
        state: StateStore,
        ws_registry: WsRegistry,
        engine: StepEngine,
    ) -> Self {
        Self::from_shared(
            Arc::new(ArcSwap::from_pointee(dsls)),
            Arc::new(ArcSwap::from_pointee(guards)),
            config,
            state,
            ws_registry,
            engine,
        )
    }

    /// Back-compat shim for the pre-hot-reload signature. Wraps the
    /// input `Arc<HttpDsls>` and `GuardDsls` in fresh `ArcSwap`s.
    /// Callers that need hot-reload — i.e. a shared `ArcSwap` used by
    /// both the engine and the router — should use `from_shared`.
    pub fn from_arc(
        dsls: Arc<crate::dsl::loader::HttpDsls>,
        guards: GuardDsls,
        config: AppConfig,
        state: StateStore,
        ws_registry: WsRegistry,
        engine: StepEngine,
    ) -> Self {
        Self::from_shared(
            Arc::new(ArcSwap::from(dsls)),
            Arc::new(ArcSwap::from_pointee(guards)),
            config,
            state,
            ws_registry,
            engine,
        )
    }

    /// Construct from shared, atomically-swappable handles to the HTTP
    /// DSL tree and guard tree. Preferred when the same handles are
    /// also handed to the StepEngine (`with_dsls_shared`) so template
    /// steps and HTTP routing operate on the same in-memory view
    /// without duplicating the tree — and so the hot-reload watcher
    /// can swap both at once by storing into the shared `ArcSwap`s.
    pub fn from_shared(
        dsls: SharedHttpDsls,
        guards: SharedGuards,
        config: AppConfig,
        state: StateStore,
        ws_registry: WsRegistry,
        engine: StepEngine,
    ) -> Self {
        let openapi_spec = Arc::new(ArcSwap::from_pointee(crate::openapi::build_spec_from_http(
            &dsls.load(),
            env!("CARGO_PKG_VERSION"),
        )));
        // Issue #134 — build the dedicated proxy client at router
        // construction time so a config error (invalid reqwest pool
        // params) surfaces at boot, not at the first proxied request.
        // A failed build is unreachable in practice but we fail loudly
        // if it happens so an operator sees the misconfiguration
        // immediately.
        let proxy_client = proxy::ProxyClient::new(&config, engine.http_client().clone())
            .expect("pass_through_proxy config is invalid");
        Self {
            dsls,
            guards,
            engine,
            state,
            config,
            ws_registry,
            openapi_spec,
            proxy_client,
        }
    }

    /// Hot-reload entry point. Publishes a freshly-loaded DSL tree +
    /// guard tree, atomically. Also rebuilds the OpenAPI cache. Called
    /// from the file-watcher task when `dsl.allow_dsl_reloading` is on.
    ///
    /// The `StepEngine`'s handles point at the same `ArcSwap`s, so a
    /// single swap here is visible to both HTTP routing and any
    /// in-flight `template:` step lookups.
    pub fn publish_dsls(&self, new_dsls: crate::dsl::loader::HttpDsls, new_guards: GuardDsls) {
        let new_spec = crate::openapi::build_spec_from_http(&new_dsls, env!("CARGO_PKG_VERSION"));
        self.dsls.store(Arc::new(new_dsls));
        self.guards.store(Arc::new(new_guards));
        self.openapi_spec.store(Arc::new(new_spec));
        info!("DSL tree hot-reloaded (HTTP + guards + OpenAPI cache)");
    }

    /// Shared-handle accessor for the hot-reload watcher.
    pub fn dsls_handle(&self) -> SharedHttpDsls {
        self.dsls.clone()
    }
    /// Shared-handle accessor for the hot-reload watcher.
    pub fn guards_handle(&self) -> SharedGuards {
        self.guards.clone()
    }

    /// Java-parity DSL lookup: try the exact key, then progressively
    /// strip trailing path segments. Each stripped segment is
    /// prepended to `path_params` so the final vector matches URL
    /// order. Returns `(matched_dsl, matched_key, path_params)` on
    /// success; `None` if no shortened key resolves. The matched key
    /// is what guards prefix-match against.
    pub(crate) fn resolve_dsl_with_path_params(
        &self,
        project: &str,
        method: &str,
        path: &str,
    ) -> Option<(Dsl, String, Vec<String>)> {
        let snapshot = self.dsls.load();
        let by_method = snapshot.get(project)?.get(method)?;
        let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let mut stripped: Vec<String> = Vec::new();

        loop {
            if segments.is_empty() {
                return None;
            }
            let candidate = format!("{}/{}", method, segments.join("/"));
            if let Some(dsl) = by_method.get(&candidate) {
                // Clone the Dsl out — the snapshot's arc guard would
                // otherwise need to outlive this borrow, which the
                // hot-reload path (swap out from under us) makes
                // awkward. Dsl clones are cheap enough for this hot
                // path.
                return Some((dsl.clone(), candidate, stripped));
            }
            // Strip the trailing segment; prepend to keep URL order.
            let last = segments.pop()?;
            stripped.insert(0, last.to_string());
        }
    }

    /// h2ck.me v1 T-15 — return the sorted list of HTTP methods
    /// that DO resolve for `(project, path)`. Used to produce the
    /// `Allow:` header on a 405 Method Not Allowed response when
    /// the requested method doesn't match but the path exists for
    /// some other method. RFC 7231 §7.4.1: 405 must include Allow.
    ///
    /// Empty return = the path is not routed at all → 404, not 405.
    pub fn methods_allowed_for_path(&self, project: &str, path: &str) -> Vec<String> {
        let snapshot = self.dsls.load();
        let Some(by_method) = snapshot.get(project) else {
            return Vec::new();
        };
        let mut allowed: Vec<String> = by_method
            .keys()
            .filter(|method| {
                // Try each method's resolver against the path. Same
                // stripping-suffix loop as `resolve_dsl_with_path_params`
                // but only checks existence — no Dsl clone.
                let m: &str = method.as_str();
                let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
                while !segments.is_empty() {
                    let candidate = format!("{}/{}", m, segments.join("/"));
                    if let Some(map) = by_method.get(m) {
                        if map.contains_key(&candidate) {
                            return true;
                        }
                    }
                    segments.pop();
                }
                false
            })
            .cloned()
            .collect();
        allowed.sort();
        allowed
    }

    /// Return the list of guard DSLs that protect `dsl_key`, ordered
    /// outermost-first. A guard at key `<METHOD>/path/<stem>` applies
    /// to every DSL whose key starts with `<METHOD>/path/<stem>/`.
    ///
    /// Task 020 — if ANY matching guard has
    /// `declaration.override_ancestors: true`, ancestor guards are
    /// skipped and only the closest-match (longest key) override guard
    /// runs. Non-override guards stack normally when no override is
    /// present anywhere on the path.
    pub(crate) fn applicable_guards(&self, project: &str, dsl_key: &str) -> Vec<(String, Dsl)> {
        // Delegate the matching rules to the shared audit helper
        // (issue #45) so this hot-path resolver, `dsl-lint
        // --require-guard`, and `GET /_/unguarded` all agree on which
        // guards apply. If the rules ever change (fourth convention,
        // new precedence, override tweak), edit ONE function.
        //
        // Issue #79 — returns `(key, dsl)` pairs so the guard-loop
        // caller can push the key onto the execution stack before
        // running the guard (recursion detection for the H1 template
        // path).
        let snapshot = self.guards.load();
        let keys = crate::dsl::guard_audit::guard_keys_for_dsl(
            project,
            dsl_key,
            &snapshot,
            self.config.guards.mode,
        );
        let Some(project_guards) = snapshot.get(project) else {
            return Vec::new();
        };
        // Look up each matched key back to its Dsl body for execution.
        // Guard maps are small (per-project, one entry per file) and
        // the average request has 1-3 applicable guards — HashMap
        // reads are negligible next to the guard's own DSL run.
        keys.into_iter()
            .filter_map(|k| project_guards.get(&k).cloned().map(|dsl| (k, dsl)))
            .collect()
    }

    pub fn build_axum_router(self) -> Router {
        Arc::new(self).build_axum_router_from_arc()
    }

    /// Issue #45 + h2ck.me M1 — admin-scoped audit + spec endpoints.
    /// Mounts:
    ///
    /// - `GET /_/unguarded` (issue #45) — runtime overview of guarded
    ///   vs unguarded routes across the loaded tree.
    /// - `GET /_/openapi.json` (h2ck.me M1) — auto-generated OpenAPI
    ///   3.1 spec. Previously mounted on the public router; moved
    ///   here so it stops enumerating the DSL surface (methods, paths,
    ///   declared request/response schemas) to unauthenticated
    ///   callers by default. Operators who intentionally want a
    ///   public spec keep it accessible by setting
    ///   `RUUTER_ADMIN_ENABLED=true` alongside their own reverse-
    ///   proxy auth in front of `/_/*`, or by proxying the endpoint
    ///   themselves.
    ///
    /// Caller decides whether to mount admin routes (config-gated in
    /// `main.rs` via `supervisor::admin_enabled`) — mirrors the
    /// pattern `SourceSupervisor::admin_router` uses for `/_/sources`.
    pub fn admin_router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/_/unguarded", get(handle_unguarded))
            .route("/_/openapi.json", get(openapi_handler))
            // h2ck.me v1 T-5 — per-project state-store footprint.
            // Cap-diagnostic. Only meaningful once the operator has
            // set `state.max_entries_per_project`; the endpoint
            // works with the cap-off store too but the response
            // notes `cap: null` and scans the map to count.
            .route("/_/state-stats", get(handle_state_stats))
            // Issue #146 — self-audit of production-readiness gaps
            // (declaration drift, missing fields, posture gaps).
            // Runs the shared `dsl::audit::audit_tree` helper against
            // the currently loaded tree so hot-reload is reflected.
            .route("/_/audit/dsl", get(handle_audit_dsl))
            .with_state(self)
    }

    /// Task 044 wiring: build the axum router from a pre-existing
    /// `Arc<Self>` so `main.rs` can share the same handle with
    /// `HttpClient` (for self-call short-circuit) BEFORE consuming
    /// the router into axum's state. Without this, HttpClient would
    /// have no live reference to the router by the time it needs to
    /// dispatch a self-call.
    pub fn build_axum_router_from_arc(self: Arc<Self>) -> Router {
        let cors = build_cors_layer(&self.config.cors);
        // h2ck.me v1 T-7 — inbound request wall-clock deadline via
        // tower_http::timeout::TimeoutLayer. Snapshot the config
        // value before consuming `self` into the router state.
        let request_timeout = self.config.incoming_requests.request_timeout_ms;
        let state = self;

        // h2ck.me M1 — `/_/openapi.json` moved to admin_router. The
        // public surface here is only `/health` (a load-balancer
        // liveness probe) plus the DSL-routed fallback.
        let mut router = Router::new()
            .route("/health", get(health_check))
            .fallback(any(handle_request))
            .with_state(state);
        if let Some(layer) = cors {
            router = router.layer(layer);
        }
        // h2ck.me v1 T-7 — layered AFTER CORS so pre-flight OPTIONS
        // still responds fast even under heavy load. `None` opts
        // out of the timeout (matches pre-T-7 behaviour); a numeric
        // value produces a `504 Gateway Timeout` on breach with
        // tower_http's default body. See
        // `book/src/ops/incoming-request-timeout.md` for the
        // full contract.
        if let Some(ms) = request_timeout {
            router = router.layer(tower_http::timeout::TimeoutLayer::new(
                std::time::Duration::from_millis(ms),
            ));
        }
        router
    }

    // Arguments mirror the raw request shape (project/method/path plus
    // body/query/headers/origin); grouping them into a struct would just
    // shuffle plumbing without simplifying handle_request's single call
    // site — each value is already in scope there.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_dsl(
        &self,
        project: &str,
        method: &str,
        path: &str,
        body: HashMap<String, Value>,
        query: HashMap<String, Value>,
        headers: HashMap<String, String>,
        origin: String,
    ) -> Result<DslExecutionResult> {
        // Java-parity path-param lookup (task 018). Try the exact DSL
        // key first; on miss, strip trailing path segments one at a
        // time and prepend each stripped value to `pathParams`. This
        // lets a single `GET/things.yml` serve `/things`,
        // `/things/{id}`, `/things/{id}/legs`, …
        let uppercase_method = method.to_uppercase();
        let (dsl, matched_key, path_params) = self
            .resolve_dsl_with_path_params(project, &uppercase_method, path)
            .ok_or_else(|| {
                RuuterError::FileNotFound(format!("DSL not found: {}/{}", uppercase_method, path))
            })?;

        // Expose the stripped segments to the DSL under
        // `incoming.params.pathParams`. Empty array when the exact key
        // matched — DSLs can check `pathParams.length` to branch.
        let mut query = query;
        query.insert(
            "pathParams".to_string(),
            Value::Array(path_params.into_iter().map(Value::String).collect()),
        );

        // Adopt or generate traceparent. Either way ExecutionContext holds
        // it and the http step forwards it to downstream calls.
        let traceparent = headers
            .get("traceparent")
            .cloned()
            .unwrap_or_else(generate_traceparent);
        let mut new_headers = headers;
        new_headers.insert("traceparent".to_string(), traceparent.clone());

        // Issue #75 — guards run on the RAW request. `apply_declaration`
        // (filter, strict-key rejection, missing-required check) runs
        // AFTER the guard chain succeeds. Rationale: a route's
        // `allowlist.headers` used to strip credential / correlation
        // headers before the guard ran, breaking guards that depended
        // on them (e.g. the X-Road-Id case in issue #75 example A).
        // Post-fix, guards always see the wire request; only the
        // terminal DSL sees the declaration-filtered view.
        let mut context = ExecutionContext::with_state(
            body,
            query,
            new_headers,
            origin,
            project.to_string(),
            self.state.clone(),
        )
        .with_traceparent(traceparent.clone())
        .with_expr_registry(self.engine.expr_registry().clone());

        // Run any guards that protect this route, outermost first.
        // A guard returning a >= 400 status short-circuits — its
        // response (status, body) becomes the response, the main DSL
        // does not run. The same `ExecutionContext` flows through, so
        // a guard can `assign` variables (e.g. a parsed token) for
        // the main DSL to consume.
        //
        // Issue #75 — before each guard runs its steps, enforce its
        // own `declaration:` contract (required fields, required_one_of
        // groups, body types) against the RAW request. Guards can
        // now declare their credential/input contract for OpenAPI
        // consumers without having to hand-write the check in the
        // DSL. Filtering / strict-key rejection do NOT apply to
        // guards — guards check, they don't reshape the request for
        // downstream.
        //
        // Issue #79 — push each guard's key onto the execution stack
        // before running it. Nested `template:` steps consult the
        // stack to break `guard → template → same-guard` recursion.
        // RAII pop via `_guard_frame` covers both the success path
        // and the `>= 400` short-circuit / step-error path.
        for (guard_key, guard) in self.applicable_guards(project, &matched_key) {
            if let Some(decl) = &guard.declaration {
                enforce_guard_declaration(
                    decl,
                    context.request_body(),
                    context.request_query(),
                    context.request_headers(),
                    &uppercase_method,
                )?;
            }
            let _guard_frame = context.push_guard(guard_key)?;
            let guard_result = self.engine.run(&guard, &context).await?;
            if guard_result.status >= 400 {
                return Ok(guard_result);
            }
        }

        // Issue #75 — enforce the terminal DSL's declaration block.
        // Runs after guards (see comment above the context builder)
        // and rewrites the context's `incoming.body / .params / .headers`
        // to the filtered view before the main DSL sees them.
        if let Some(decl) = &dsl.declaration {
            let filtered = apply_declaration(
                decl,
                context.request_body().clone(),
                context.request_query().clone(),
                context.request_headers().clone(),
                &uppercase_method,
                &traceparent,
            )?;
            context.replace_request_view(filtered.0, filtered.1, filtered.2);
        }

        self.engine.run(&dsl, &context).await
    }
}

/// Task 044 — DslRouter implements SelfCallHandler so HttpClient can
/// short-circuit `http.<verb>` calls that target Ruuter's own listener
/// back into the router without the round trip through reqwest and
/// the framework's own accept loop.
#[async_trait]
impl SelfCallHandler for DslRouter {
    async fn execute_by_url(
        &self,
        method: &str,
        url_path: &str,
        query: HashMap<String, Value>,
        headers: HashMap<String, String>,
        body: HashMap<String, Value>,
    ) -> Result<HttpResponse> {
        // Split off the leading project segment. `/samples/basic/hello`
        // → project="samples", path="basic/hello". Matches how
        // `handle_request` parses inbound URIs before calling execute_dsl.
        let trimmed = url_path.trim_start_matches('/');
        let (project, path) = match trimmed.find('/') {
            Some(idx) => (&trimmed[..idx], &trimmed[idx + 1..]),
            None => (trimmed, ""),
        };
        let result = self
            .execute_dsl(
                project,
                method,
                path,
                body,
                query,
                headers,
                "self-call".to_string(),
            )
            .await?;
        Ok(HttpResponse {
            status: result.status,
            body: result.value,
            headers: result.headers,
            error: None,
        })
    }
}

async fn health_check() -> impl IntoResponse {
    // h2ck.me S7 — return only what a load-balancer needs. The
    // framework name and version used to be surfaced here, which is
    // enough to fingerprint the Ruuter build for downstream
    // advisory-matching. Operators who want that info should ship it
    // through their own gated admin endpoint.
    Json(json!({ "status": "ok" }))
}

/// Serve the OpenAPI 3.1 spec generated from the loaded DSL tree at
/// boot. Cheap — served straight from the `Arc<Value>` cache; no
/// per-request work.
async fn openapi_handler(State(router): State<Arc<DslRouter>>) -> impl IntoResponse {
    Json((**router.openapi_spec.load()).clone())
}

/// Issue #45 — full audit of guarded vs unguarded HTTP routes across
/// every loaded project. Admin-gated (mounted only when
/// `RUUTER_ADMIN_ENABLED=true`, same as `/_/sources`). Groups by
/// project → { unguarded, guarded }. Each guarded entry names the
/// applicable guard keys in outer-first execution order. Totals at
/// the top so a dashboard panel can key on a single number.
async fn handle_unguarded(State(router): State<Arc<DslRouter>>) -> impl IntoResponse {
    let http = router.dsls.load();
    let guards = router.guards.load();
    let audit =
        crate::dsl::guard_audit::audit_all_routes(&http, &guards, router.config.guards.mode);

    // Issue #143 — look up each audited route's effective `internal`
    // classification so operators can tell "externally reachable
    // without a guard" (the actual risk) from "internal and not
    // reachable at all" (declared private). Resolution is the same
    // three-level fallback the dispatcher uses.
    let dsls_snapshot = router.dsls.load();
    let default_internal = router.config.declarations.default_internal;
    let internal_for = |project: &str, method: &str, path: &str| -> bool {
        let Some(by_method) = dsls_snapshot.get(project) else {
            return false;
        };
        let Some(by_key) = by_method.get(method) else {
            return false;
        };
        let key = format!("{}/{}", method, path);
        by_key
            .get(&key)
            .map(|dsl| dsl.effective_internal(default_internal))
            .unwrap_or(false)
    };

    let mut projects: std::collections::BTreeMap<String, serde_json::Value> =
        std::collections::BTreeMap::new();
    let mut total_unguarded = 0usize;
    let mut total_guarded = 0usize;
    for route in &audit {
        let entry = projects
            .entry(route.project.clone())
            .or_insert_with(|| json!({ "unguarded": [], "guarded": [] }));
        let internal = internal_for(&route.project, &route.method, &route.path);
        if route.is_unguarded() {
            total_unguarded += 1;
            entry["unguarded"].as_array_mut().unwrap().push(json!({
                "method": route.method,
                "path": route.path,
                "internal": internal,
            }));
        } else {
            total_guarded += 1;
            entry["guarded"].as_array_mut().unwrap().push(json!({
                "method": route.method,
                "path": route.path,
                "guards": route.guards,
                "internal": internal,
            }));
        }
    }

    Json(json!({
        "totals": {
            "guarded": total_guarded,
            "unguarded": total_unguarded,
            "routes": total_guarded + total_unguarded,
        },
        "projects": projects,
    }))
}

/// h2ck.me v1 T-5 — per-project state-store footprint for operator
/// diagnostics. Admin-gated (`RUUTER_ADMIN_ENABLED=true` and mounted
/// via `admin_router`). Body shape:
/// ```json
/// {
///   "cap": 100000,
///   "totals": { "projects": 3, "entries": 42 },
///   "projects": [
///     { "project": "orders", "entries": 12, "cap": 100000, "used_pct": 0.012 },
///     ...
///   ]
/// }
/// ```
/// `cap: null` at the top and per-project when the operator opted
/// out of the cap (`state.max_entries_per_project: null`). Sorted
/// alphabetically by project so dashboards can key on order.
async fn handle_state_stats(State(router): State<Arc<DslRouter>>) -> impl IntoResponse {
    let cap = router.state.max_entries_per_project();
    let mut stats = router.state.project_stats();
    stats.sort_by(|a, b| a.project.cmp(&b.project));

    let total_entries: usize = stats.iter().map(|s| s.entries).sum();
    let projects: Vec<serde_json::Value> = stats
        .iter()
        .map(|s| {
            let used_pct = s.cap.and_then(|c| {
                if c == 0 {
                    None
                } else {
                    Some(s.entries as f64 / c as f64)
                }
            });
            let mut obj = json!({
                "project": s.project,
                "entries": s.entries,
            });
            if let Some(c) = s.cap {
                obj["cap"] = json!(c);
            } else {
                obj["cap"] = serde_json::Value::Null;
            }
            if let Some(p) = used_pct {
                obj["used_pct"] = json!(p);
            }
            obj
        })
        .collect();

    Json(json!({
        "cap": cap,
        "totals": {
            "projects": stats.len(),
            "entries": total_entries,
        },
        "projects": projects,
    }))
}

/// Issue #146 — admin-gated self-audit of the loaded DSL tree.
/// Returns a flat findings list (not nested by project) so dashboards
/// can `group_by` on any field. Severity split: `error` = unambiguously
/// broken; `warning` = drift / posture gap; `info` = soft signal.
/// See `book/src/framework/endpoints.md` for the stable contract.
async fn handle_audit_dsl(State(router): State<Arc<DslRouter>>) -> impl IntoResponse {
    let snapshot = router.dsls.load();
    let findings = crate::dsl::audit::audit_tree(&snapshot);

    // Count DSLs for the totals block. Walks the snapshot once; cheap
    // even on large trees.
    let dsl_count: usize = snapshot
        .values()
        .flat_map(|methods| methods.values())
        .map(|dsls| dsls.len())
        .sum();
    let project_count = snapshot.len();

    let mut errors = 0usize;
    let mut warnings = 0usize;
    let mut info = 0usize;
    for f in &findings {
        match f.severity {
            crate::dsl::audit::Severity::Error => errors += 1,
            crate::dsl::audit::Severity::Warning => warnings += 1,
            crate::dsl::audit::Severity::Info => info += 1,
        }
    }

    Json(json!({
        "totals": {
            "projects": project_count,
            "dsls": dsl_count,
            "errors": errors,
            "warnings": warnings,
            "info": info,
        },
        "findings": findings,
    }))
}

async fn handle_request(State(router): State<Arc<DslRouter>>, mut request: Request) -> Response {
    use tracing::Instrument;
    let start = std::time::Instant::now();
    let method_str = request.method().as_str().to_string();
    let uri_path = request.uri().path().to_string();
    // h2ck.me v1 T-16 — if the URL's first path segment doesn't
    // match a known project, don't echo it as `dsl.project` in
    // the trace span or access log. Pre-fix, an attacker probing
    // `POST /candidate-name/foo` for every candidate name saw
    // their guess reflected back in the logs — a mild
    // enumeration channel for operators who consumed the
    // structured logs.
    //
    // Post-fix, unknown projects surface as `<unknown>` in the
    // span/log field. The full URL path is still available (as
    // `http.route`) so debugging isn't impaired; what changes is
    // the SEMANTIC `project` field no longer carries
    // attacker-controlled bytes.
    let raw_first_segment = uri_path
        .split('/')
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();
    let project_for_span = {
        let snapshot = router.dsls.load();
        if snapshot.contains_key(&raw_first_segment) {
            raw_first_segment.clone()
        } else {
            "<unknown>".to_string()
        }
    };
    // Adopt the inbound traceparent verbatim if present, else
    // generate one now so every request-scoped log line carries a
    // stable `trace_id` (and matches the `X-Trace-Id` returned to
    // the client). Injected into the request headers so the DSL
    // execution context reads the same value downstream — one
    // trace id per request, no reallocation later.
    let inbound_traceparent = request
        .headers()
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let peer_ip_str = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().to_string())
        .unwrap_or_default();
    let otel_active = crate::observability::otel_active();
    // Request-scoped span. Every downstream `info!`/`warn!`/`error!`
    // fired during this request inherits these fields when the JSON
    // formatter (or an OTLP exporter) is active. Fields follow the
    // OpenTelemetry HTTP semantic conventions where they exist.
    //
    // `trace_id` is recorded right after creation (still before any event)
    // so the OTLP branch below can derive it from the span's own context.
    // The `otel.*` / status fields stay empty unless OTLP export is wired,
    // so log output is unchanged when it is not.
    let request_span = tracing::info_span!(
        "http_request",
        otel.name = %format!("HTTP {} /{}", method_str, sanitize_log_value(&uri_path).trim_start_matches('/')),
        otel.kind = tracing::field::Empty,
        otel.status_code = tracing::field::Empty,
        http.request.method = %method_str,
        http.route = %sanitize_log_value(&uri_path),
        http.response.status_code = tracing::field::Empty,
        dsl.project = %project_for_span,
        client.address = %peer_ip_str,
        trace_id = tracing::field::Empty,
    );
    // Adopt the inbound traceparent verbatim if present, else
    // generate one now so every request-scoped log line carries a
    // stable `trace_id` (and matches the `X-Trace-Id` returned to
    // the client). Injected into the request headers so the DSL
    // execution context reads the same value downstream — one
    // trace id per request, no reallocation later.
    //
    // With OTLP export on, the request span is parented on the inbound
    // context and the propagated traceparent becomes the span's own
    // (same trace id, this span as parent), so exported spans, logs,
    // `X-Trace-Id` and downstream services share one trace.
    let traceparent_value = if otel_active {
        request_span.record("otel.kind", "server");
        if let Some(tp) = inbound_traceparent.as_deref() {
            crate::observability::set_parent_from_traceparent(&request_span, tp);
        }
        crate::observability::traceparent_of(&request_span)
            .or_else(|| inbound_traceparent.clone())
            .unwrap_or_else(generate_traceparent)
    } else {
        inbound_traceparent
            .clone()
            .unwrap_or_else(generate_traceparent)
    };
    if inbound_traceparent.as_deref() != Some(traceparent_value.as_str()) {
        if let Ok(hv) = HeaderValue::try_from(traceparent_value.as_str()) {
            request
                .headers_mut()
                .insert(HeaderName::from_static("traceparent"), hv);
        }
    }
    let trace_id_str = trace_id_from_traceparent(&traceparent_value)
        .unwrap_or("")
        .to_string();
    request_span.record("trace_id", trace_id_str.as_str());
    let span_for_log = request_span.clone();

    let router_for_log = router.clone();
    let response = handle_request_inner(router, request)
        .instrument(request_span)
        .await;
    if otel_active {
        let status = response.status().as_u16();
        // i64, not u16: tracing-opentelemetry has no `record_u64`, so an
        // unsigned value is exported as its Debug string ("200").
        span_for_log.record("http.response.status_code", i64::from(status));
        if status >= 500 {
            span_for_log.record("otel.status_code", "ERROR");
        }
    }

    if router_for_log.config.logging.access_log {
        let status = response.status().as_u16();
        let duration_ms = crate::logging::duration_ms(start.elapsed());
        let _guard = span_for_log.enter();
        tracing::info!(
            http.request.method = %method_str,
            http.route = %sanitize_log_value(&uri_path),
            http.response.status_code = status,
            duration_ms,
            dsl.project = %project_for_span,
            client.address = %peer_ip_str,
            trace_id = %trace_id_str,
            "http request completed"
        );
    }

    response
}

async fn handle_request_inner(router: Arc<DslRouter>, request: Request) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let headers = request.headers().clone();
    // h2ck.me S4 — pull the socket peer out of the request's
    // extensions if present. `into_make_service_with_connect_info`
    // installs it on real TCP serves. Tests using `Router::oneshot`
    // (no socket) leave it unset — those callers get `None` and
    // XFF adoption is refused (safe default).
    let peer_addr: Option<SocketAddr> = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);

    // Detect WebSocket upgrade up front so we never try to read a body
    // off a hijacked connection. Same path namespace as HTTP — the
    // lookup just resolves to `WS/<path>.yml` instead of `<METHOD>/...`.
    let is_ws_upgrade = headers
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);

    if is_ws_upgrade && method == Method::GET {
        let (mut parts, _body) = request.into_parts();
        return match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
            Ok(upgrade) => router.handle_ws_upgrade(upgrade, uri, headers).await,
            Err(rej) => rej.into_response(),
        };
    }

    // Method allow-list — operator can lock the surface to a subset. Default
    // is all standard REST verbs (see IncomingRequestsConfig default).
    let allowed = &router.config.incoming_requests.allowed_method_types;
    if !allowed
        .iter()
        .any(|m| m.eq_ignore_ascii_case(method.as_str()))
    {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({"error": "Method Not Allowed"})),
        )
            .into_response();
    }

    // CSRF: on state-changing methods, require Origin (or fall back to
    // Referer) matching the configured allow-list. Bypassed when
    // csrf.allowed_origins is empty — same-origin admin surfaces behind
    // reverse proxies can rely on SameSite=Strict cookies alone.
    if !router.config.csrf.allowed_origins.is_empty()
        && router
            .config
            .csrf
            .enforce_on_methods
            .iter()
            .any(|m| m.eq_ignore_ascii_case(method.as_str()))
        && !origin_allowed(&headers, &router.config.csrf.allowed_origins)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "CSRF: origin not allowed"})),
        )
            .into_response();
    }

    // Optimistic-concurrency: reject state-changing calls without If-Match
    // when the operator has opted in. Actual token validation is a Resql
    // concern executed by the DSL body.
    if router.config.optimistic_concurrency.require_if_match
        && router
            .config
            .optimistic_concurrency
            .enforce_on_methods
            .iter()
            .any(|m| m.eq_ignore_ascii_case(method.as_str()))
        && !headers.contains_key(axum::http::header::IF_MATCH)
    {
        return (
            StatusCode::PRECONDITION_REQUIRED,
            Json(json!({"error": "If-Match header is required for this method"})),
        )
            .into_response();
    }

    let path_parts: Vec<&str> = uri.path().split('/').filter(|s| !s.is_empty()).collect();

    if path_parts.is_empty() {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }

    let project = path_parts[0].to_string();
    let endpoint_path = path_parts[1..].join("/");

    let query_params: HashMap<String, String> = uri
        .query()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();

    let query: HashMap<String, Value> = query_params
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();

    let mut headers_map: HashMap<String, String> = headers
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();

    // Audit finding 07 (Java parity):
    // ApplicationProperties.incomingRequests.headers is injected into
    // every request's header map. Java has script-eval on the values
    // (`Map<String, Object>`); Rust's config is `HashMap<String,
    // String>` which is a strict subset — no eval needed. Later
    // wins: the config-declared headers OVERWRITE any client-sent
    // header of the same name (matches Java's `.putAll`).
    //
    // axum lower-cases HTTP header names when it exposes them; the
    // context ships headers verbatim into `${incoming.headers.*}`
    // as a JS object, and JS object keys are case-sensitive. We
    // lower-case config keys here so operators can write
    // `X-Canary` in ruuter.yaml but DSLs still read via
    // `incoming.headers['x-canary']` (consistent with client-sent
    // headers).
    for (k, v) in &router.config.incoming_requests.headers {
        headers_map.insert(k.to_ascii_lowercase(), v.clone());
    }

    // Issue #134 — pass-through proxy early-dispatch. Runs BEFORE the
    // 16 MiB global Content-Length preflight: proxy routes have their
    // own per-route `max_body_bytes` cap (declared on the route) that
    // the proxy handler enforces. Guards still run against a header-
    // only `ExecutionContext` (empty `incoming.body`) before any
    // upstream connection is opened.
    let upper_method = method.as_str().to_uppercase();
    if let Some((proxy_dsl, matched_key, path_params)) =
        router.resolve_dsl_with_path_params(&project, &upper_method, &endpoint_path)
    {
        if let Some(decl_block) = proxy_dsl.declaration.as_ref() {
            if let Some(proxy_decl) = decl_block.proxy.clone() {
                let origin = resolve_origin(&headers_map, peer_addr, &router.config.proxy.trusted);
                let traceparent = headers_map
                    .get("traceparent")
                    .cloned()
                    .unwrap_or_else(generate_traceparent);
                let route_key = format!("{}|{}", project, matched_key);

                // Header-only guard execution. Same semantics as the
                // normal path (declaration enforcement, guard-stack
                // recursion check, outer-first ordering) except that
                // the ExecutionContext has an empty body map and the
                // terminal DSL's own `apply_declaration` filter is
                // skipped (proxy routes don't present a body view the
                // declaration could filter).
                let mut query_with_params = query.clone();
                query_with_params.insert(
                    "pathParams".to_string(),
                    Value::Array(path_params.into_iter().map(Value::String).collect()),
                );
                let mut headers_with_tp = headers_map.clone();
                headers_with_tp.insert("traceparent".to_string(), traceparent.clone());

                let context = ExecutionContext::with_state(
                    HashMap::new(),
                    query_with_params,
                    headers_with_tp,
                    origin,
                    project.to_string(),
                    router.state.clone(),
                )
                .with_traceparent(traceparent.clone())
                .with_expr_registry(router.engine.expr_registry().clone());

                for (guard_key, guard) in router.applicable_guards(&project, &matched_key) {
                    if let Some(decl) = &guard.declaration {
                        if let Err(e) = enforce_guard_declaration(
                            decl,
                            context.request_body(),
                            context.request_query(),
                            context.request_headers(),
                            &upper_method,
                        ) {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({"error": e.to_string()})),
                            )
                                .into_response();
                        }
                    }
                    let _guard_frame = match context.push_guard(guard_key) {
                        Ok(frame) => frame,
                        Err(e) => {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({"error": e.to_string()})),
                            )
                                .into_response();
                        }
                    };
                    let guard_result = match router.engine.run(&guard, &context).await {
                        Ok(r) => r,
                        Err(e) => {
                            tracing::warn!(error = %error_chain(&e), "proxy guard execution failed");
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({"error": "guard execution failed"})),
                            )
                                .into_response();
                        }
                    };
                    if guard_result.status >= 400 {
                        return build_guard_short_circuit(guard_result);
                    }
                }

                return router
                    .proxy_client
                    .forward(&proxy_decl, &route_key, &traceparent, request)
                    .await;
            }
        }
    }

    // Issue #143 — internal-DSL gate. A DSL whose effective internal
    // classification is `true` is NOT reachable via external HTTP: the
    // dispatcher returns 404 (not 403, to avoid leaking that the route
    // exists). `template:` sub-calls and self-call-shortcircuited
    // `http.*` reach the DSL via `DslRouter::execute_dsl` directly
    // (either through the StepEngine's template step or through
    // `SelfCallHandler::execute_by_url`), so they bypass this handler
    // and are never gated. The effective classification follows the
    // three-level fallback chain: per-DSL `declaration.internal` →
    // `AppConfig.declarations.default_internal` → framework default
    // `false`. Resolved via `Dsl::effective_internal`.
    if let Some((target_dsl, _, _)) =
        router.resolve_dsl_with_path_params(&project, &upper_method, &endpoint_path)
    {
        if target_dsl.effective_internal(router.config.declarations.default_internal) {
            return (StatusCode::NOT_FOUND, Json(json!({ "error": "Not Found" }))).into_response();
        }
    }

    // h2ck.me v1 T-8 — Content-Length preflight. `axum::body::to_bytes`
    // uses `http_body_util::Limited` internally and DOES reject
    // mid-stream on the first over-limit frame — user-space
    // accumulation is bounded at ~16 MiB. But when the client
    // declares a Content-Length above the cap, we can reject the
    // request BEFORE reading any body bytes off the socket, cutting
    // out the hyper socket-buffer accumulation the RUNTIME audit
    // observed as a 100 → 117 MB RSS spike on a 100 MB POST. The
    // response body shape mirrors the mid-stream body_too_large the
    // Limited path already produces so #92-style callers see the
    // same structured error either way.
    const MAX_INBOUND_BODY_BYTES: usize = 16 * 1024 * 1024;
    if let Some(cl_str) = request
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(declared) = cl_str.parse::<usize>() {
            if declared > MAX_INBOUND_BODY_BYTES {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Json(json!({
                        "error": "body_too_large",
                        "declared": declared,
                        "cap": MAX_INBOUND_BODY_BYTES,
                        "message": format!(
                            "declared Content-Length {} exceeds inbound body cap {} (h2ck.me v1 T-8)",
                            declared, MAX_INBOUND_BODY_BYTES
                        ),
                    })),
                )
                    .into_response();
            }
        }
    }

    // Read body bytes (up to 16 MiB) then parse as JSON object. The
    // Limited body in `to_bytes` catches over-cap chunked / unknown-
    // length payloads mid-stream; the preflight above handles the
    // declared-CL case before any body reads.
    let body_bytes = match axum::body::to_bytes(request.into_body(), MAX_INBOUND_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("body read error: {}", e) })),
            )
                .into_response();
        }
    };
    // Only try to parse a JSON body when the client declared one. This lets
    // form-encoded / multipart / plain-text callers reach the DSL with an
    // empty `incoming.body` map, while a client that says
    // `Content-Type: application/json` and sends malformed JSON gets a 400
    // instead of silently losing its body.
    let content_type = headers_map
        .get("content-type")
        .map(String::as_str)
        .unwrap_or("");
    let looks_json = content_type
        .split(';')
        .next()
        .map(str::trim)
        .map(|mime| mime.eq_ignore_ascii_case("application/json") || mime.ends_with("+json"))
        .unwrap_or(false);

    let mime = content_type.split(';').next().map(str::trim).unwrap_or("");

    // Audit finding 11 — Java-parity inbound content-type dispatch.
    // Pre-fix, only application/json was parsed; everything else
    // dropped the body silently. Now:
    //   application/json (+ *+json)                  → parsed map (existing)
    //   application/x-www-form-urlencoded            → key/value map (new)
    //   multipart/form-data                          → filename→string map (new)
    //   text/<subtype>                               → { <subtype>: <body> } (new)
    //   anything else                                → empty (unchanged)
    let body_map: HashMap<String, Value> = if body_bytes.is_empty() {
        HashMap::new()
    } else if looks_json {
        match serde_json::from_slice::<Value>(&body_bytes) {
            Ok(Value::Object(map)) => map.into_iter().collect(),
            Ok(other) => {
                let mut wrapper = HashMap::new();
                wrapper.insert("value".to_string(), other);
                wrapper
            }
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("invalid JSON body: {}", e) })),
                )
                    .into_response();
            }
        }
    } else if mime.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
        url::form_urlencoded::parse(&body_bytes)
            .into_owned()
            .map(|(k, v)| (k, Value::String(v)))
            .collect()
    } else if mime.eq_ignore_ascii_case("multipart/form-data") {
        // Extract boundary from full content-type header (may include ;charset=…)
        let boundary = match content_type
            .split(';')
            .map(str::trim)
            .find_map(|s| s.strip_prefix("boundary="))
        {
            Some(b) => b.trim_matches('"').to_string(),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "multipart/form-data missing boundary" })),
                )
                    .into_response();
            }
        };
        // h2ck.me v1 T-28 — cap the number of parts + per-part size
        // BEFORE the excess bytes are buffered, so an attacker
        // sending a 10 000-part body doesn't allocate 10 000 HashMap
        // entries just to have the last 9 900 discarded.
        let max_parts = router.config.incoming_requests.multipart_max_parts;
        let max_part_size = router.config.incoming_requests.multipart_max_part_size;
        match parse_multipart_body(&body_bytes, &boundary, max_parts, max_part_size).await {
            Ok(m) => m,
            Err(MultipartError::TooManyParts { limit }) => {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Json(json!({
                        "error": "multipart_too_many_parts",
                        "limit": limit,
                    })),
                )
                    .into_response();
            }
            Err(MultipartError::PartTooLarge { limit }) => {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Json(json!({
                        "error": "multipart_part_too_large",
                        "limit": limit,
                    })),
                )
                    .into_response();
            }
            Err(MultipartError::Parse(msg)) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("multipart parse: {}", msg) })),
                )
                    .into_response();
            }
        }
    } else if let Some(subtype) = mime.strip_prefix("text/") {
        // Java: `Map.of(subType, requestBody)` — the whole body under
        // its text/<subtype> key. UTF-8 lossy so binary-in-text (rare
        // but possible) doesn't 500 the request.
        let mut wrapper = HashMap::new();
        wrapper.insert(
            subtype.to_string(),
            Value::String(String::from_utf8_lossy(&body_bytes).into_owned()),
        );
        wrapper
    } else {
        HashMap::new()
    };

    // h2ck.me S4 — X-Forwarded-For / X-Real-IP are ONLY adopted as
    // `incoming.origin` when the direct TCP peer is in
    // `config.proxy.trusted`. From an untrusted peer those headers
    // are still passed through in `incoming.headers` (a DSL can look
    // if it wants) but the framework's own `origin` field — used by
    // audit logs, rate-limit keys, and self-call bookkeeping —
    // reflects the socket peer instead. Without this, any direct
    // caller could spoof arbitrary origin values (S4).
    let peer_addr: Option<SocketAddr> = peer_addr;
    let origin = resolve_origin(&headers_map, peer_addr, &router.config.proxy.trusted);

    // v0.7.0: framework-level Idempotency-Key handling was removed
    // (h2ck.me findings S1 + S5). DSL authors implement idempotency
    // via `state.get`/`state.set` with their own identity + body-
    // hash keys — see `book/src/dsl/idempotency-pattern.md`. This
    // gives consumers control over what "same request" means (body
    // canonicalisation, caller identity, tenant scope) instead of
    // the framework guessing.

    let dsl_outcome = router
        .execute_dsl(
            &project,
            method.as_str(),
            &endpoint_path,
            body_map,
            query,
            headers_map,
            origin,
        )
        .await;

    // `raw_body`, when Some, bypasses axum::Json and emits the string
    // as raw bytes — see issue #24. Only set when `wrapper: false`
    // AND the DSL value is a JSON string; every other shape stays on
    // the JSON path.
    let (status_code, body_value, extra_headers, raw_body): (
        StatusCode,
        Value,
        HashMap<String, String>,
        Option<String>,
    ) = match &dsl_outcome {
        Ok(result) => {
            // Audit finding 13 — finalResponse status defaults. When
            // the DSL didn't set an explicit `status:` on its
            // return step, the engine reports `status = 200`. If
            // the operator configured `response.dsl_with_response_status`
            // (value emitted) or `response.dsl_without_response_status`
            // (no value emitted), that overrides — matches Java's
            // `finalResponse.dslWithResponseHttpStatusCode`.
            let status = if result.status == 200 {
                if result.value.is_some() {
                    router
                        .config
                        .response
                        .dsl_with_response_status
                        .unwrap_or(result.status)
                } else {
                    router
                        .config
                        .response
                        .dsl_without_response_status
                        .unwrap_or(result.status)
                }
            } else {
                result.status
            };

            // Audit finding 12 — apply wrapper. Order of precedence:
            //   1. ReturnStep's explicit `wrapper: X` (Some(true|false))
            //   2. AppConfig `response.default_wrapper` when the step
            //      didn't specify (default `true` — Java parity)
            let wrap = result
                .wrapper
                .unwrap_or(router.config.response.default_wrapper);

            // Issue #24 — raw non-JSON emission. When ALL of:
            //   1. `wrapper: false` (or config default_wrapper: false), AND
            //   2. return value is a String, AND
            //   3. DSL supplied a Content-Type header that isn't JSON
            // then bypass axum::Json so the body isn't JSON-encoded
            // (no surrounding quotes, no escape of `<`, `&`, etc).
            // The Content-Type gate is deliberate: it means DSLs
            // that simply used `wrapper: false` without setting a
            // Content-Type (a common pattern before this fix — the
            // wrapper flag was interpreted as "no envelope, still
            // JSON") keep their existing shape. Only DSLs that
            // opted into a non-JSON contract by declaring it via
            // Content-Type get the raw emission path.
            let dsl_content_type = result.headers.iter().find_map(|(k, v)| {
                if k.eq_ignore_ascii_case("content-type") {
                    Some(v.as_str())
                } else {
                    None
                }
            });
            let dsl_wants_non_json = dsl_content_type
                .map(|ct| {
                    let mime = ct.split(';').next().unwrap_or("").trim();
                    !mime.eq_ignore_ascii_case("application/json") && !mime.ends_with("+json")
                })
                .unwrap_or(false);
            let raw_string: Option<String> = if !wrap && dsl_wants_non_json {
                result
                    .value
                    .as_ref()
                    .and_then(|v| v.as_str().map(String::from))
            } else {
                None
            };

            let raw = result.value.clone().unwrap_or(json!({}));
            let body = if wrap {
                json!({ "response": raw })
            } else {
                raw
            };
            (
                StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
                body,
                result.headers.clone(),
                raw_string,
            )
        }
        Err(RuuterError::FileNotFound(_)) => {
            // h2ck.me v1 T-15 — if the path exists for at least one
            // OTHER method, return 405 with an `Allow:` header
            // listing the registered methods (RFC 7231 §7.4.1).
            // 404 stays reserved for "no such path at all".
            let allowed = router.methods_allowed_for_path(&project, &endpoint_path);
            if allowed.is_empty() {
                (
                    StatusCode::NOT_FOUND,
                    json!({"error": "Not Found"}),
                    HashMap::new(),
                    None,
                )
            } else {
                let allow_header = allowed.join(", ");
                let mut hdrs = HashMap::new();
                hdrs.insert("Allow".to_string(), allow_header.clone());
                (
                    StatusCode::METHOD_NOT_ALLOWED,
                    json!({
                        "error": "Method Not Allowed",
                        "allow": allowed,
                    }),
                    hdrs,
                    None,
                )
            }
        }
        Err(RuuterError::BadRequest(msg)) => (
            StatusCode::BAD_REQUEST,
            json!({ "error": msg }),
            HashMap::new(),
            None,
        ),
        Err(e) => {
            // Issues #28 + #29 — the caller-facing error body used
            // to be just `e.to_string()` (top-level Display only),
            // which discarded:
            //   * The step + project context (StepContext wraps
            //     every step error since #28's fix; see engine.rs).
            //   * The source() chain (reqwest / hyper / io errors
            //     chain their real cause — DNS failure, connection
            //     refused, TLS handshake — as .source(), invisible
            //     to Display).
            // Now we always render the full chain via error_chain()
            // so a client debugging "why did my http.<verb> step
            // fail" sees the actual cause instead of a generic
            // "error sending request for url (...)".
            //
            // `logging.print_stack_trace` still gates whether the
            // LOG line carries the chain — response body is always
            // enriched (the trade-off: response is one line, easier
            // for the caller than sifting logs; logs get the
            // controlled verbosity knob).
            let chain = error_chain(e);
            let response_msg = format!("{}{}", e, chain);
            let log_chain = if router.config.logging.print_stack_trace {
                chain.clone()
            } else {
                String::new()
            };
            error!(
                error = %e,
                cause_chain = %log_chain,
                "DSL execution failed"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": response_msg }),
                HashMap::new(),
                None,
            )
        }
    };

    // RFC 7230 §3.3.2: a 1xx / 204 / 304 response MUST NOT carry a
    // message body and MUST NOT send Content-Length. DSL authors write
    // `return: ""` (which the Json layer would serialise to `""` → 2
    // bytes with `content-length: 2`) and clients that respect the
    // header (Postman / Newman) stall waiting for the 2 bytes.
    // Strip the body and Content-Length for all three branches when the
    // status forbids a body, regardless of what the DSL emitted.
    let is_bodyless = status_code == StatusCode::NO_CONTENT
        || status_code == StatusCode::NOT_MODIFIED
        || status_code.is_informational();
    let mut response = match (&dsl_outcome, raw_body, is_bodyless) {
        (_, _, true) => {
            let mut resp = status_code.into_response();
            *resp.body_mut() = axum::body::Body::empty();
            resp.headers_mut()
                .remove(axum::http::header::CONTENT_LENGTH);
            resp.headers_mut().remove(axum::http::header::CONTENT_TYPE);
            for (k, v) in extra_headers {
                if let (Ok(name), Ok(value)) = (
                    HeaderName::try_from(k.as_str()),
                    HeaderValue::try_from(v.as_str()),
                ) {
                    resp.headers_mut().insert(name, value);
                }
            }
            resp
        }
        // Issue #24 — raw-string emission path. axum::Json is
        // bypassed. The DSL declared its Content-Type (that's what
        // opted them into this branch — see the gate above); we
        // seed a text/plain default first and let the DSL header
        // in `extra_headers` override so the merge order stays
        // uniform with the JSON path.
        (Ok(_), Some(s), false) => {
            let mut resp = (status_code, s).into_response();
            resp.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            for (k, v) in extra_headers {
                if let (Ok(name), Ok(value)) = (
                    HeaderName::try_from(k.as_str()),
                    HeaderValue::try_from(v.as_str()),
                ) {
                    resp.headers_mut().insert(name, value);
                }
            }
            resp
        }
        (Ok(_), None, false) => {
            let mut resp = (status_code, Json(body_value)).into_response();
            for (k, v) in extra_headers {
                if let (Ok(name), Ok(value)) = (
                    HeaderName::try_from(k.as_str()),
                    HeaderValue::try_from(v.as_str()),
                ) {
                    resp.headers_mut().insert(name, value);
                }
            }
            resp
        }
        (Err(_), _, false) => {
            // h2ck.me v1 T-15 — error branches produce `extra_headers`
            // too (405 carries `Allow: <methods>`). Apply them here
            // so the response goes out with the same header shape
            // as the Ok branches. Pre-T-15 this branch dropped
            // extra_headers on the floor, so the 405 status code
            // shipped without the Allow header even after the
            // FileNotFound handler had built one.
            let mut resp = (status_code, Json(body_value)).into_response();
            for (k, v) in extra_headers {
                if let (Ok(name), Ok(value)) = (
                    HeaderName::try_from(k.as_str()),
                    HeaderValue::try_from(v.as_str()),
                ) {
                    resp.headers_mut().insert(name, value);
                }
            }
            resp
        }
    };

    // Echo traceparent + X-Trace-Id so ops can correlate a client-side
    // request id with server-side traces. `handle_request` already
    // injected the traceparent (either the caller's or a fresh one)
    // into the request headers before dispatching, so the same id
    // that's in every log line inside this request is echoed back.
    let response_traceparent = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(generate_traceparent);
    if let Ok(v) = HeaderValue::try_from(response_traceparent.as_str()) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("traceparent"), v);
    }
    if let Some(tid) = trace_id_from(&response_traceparent) {
        if let Ok(v) = HeaderValue::try_from(tid) {
            response
                .headers_mut()
                .insert(HeaderName::from_static("x-trace-id"), v);
        }
    }

    apply_default_response_headers(&mut response, &router.config.response_default_headers);
    response
}

/// Issue #134 — render a guard-rejected `DslExecutionResult` as an
/// axum Response for the proxy-dispatch path. Guards short-circuit
/// with status >= 400; this helper reuses the status, body value, and
/// headers directly (no wrapper, no raw_body — guards traditionally
/// emit a terminal response shape).
fn build_guard_short_circuit(result: DslExecutionResult) -> Response {
    let status = StatusCode::from_u16(result.status).unwrap_or(StatusCode::FORBIDDEN);
    let body = result.value.unwrap_or_else(|| json!({}));
    let mut response = (status, Json(body)).into_response();
    for (k, v) in &result.headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

fn apply_default_response_headers(response: &mut Response, defaults: &HashMap<String, String>) {
    if defaults.is_empty() {
        return;
    }
    let headers = response.headers_mut();
    for (k, v) in defaults {
        let name = match HeaderName::try_from(k.as_str()) {
            Ok(n) => n,
            Err(_) => continue,
        };
        // Don't clobber a header a DSL explicitly set — defaults are, well,
        // defaults.
        if headers.contains_key(&name) {
            continue;
        }
        if let Ok(value) = HeaderValue::try_from(v.as_str()) {
            headers.insert(name, value);
        }
    }
}

impl DslRouter {
    /// Resolve a WS DSL by `(project, path)` and, on hit, accept the
    /// upgrade and spawn the per-connection task.
    async fn handle_ws_upgrade(
        self: Arc<Self>,
        upgrade: WebSocketUpgrade,
        uri: Uri,
        headers: HeaderMap,
    ) -> Response {
        let path_parts: Vec<&str> = uri.path().split('/').filter(|s| !s.is_empty()).collect();
        if path_parts.len() < 2 {
            return (StatusCode::NOT_FOUND, "Not found").into_response();
        }
        let project = path_parts[0].to_string();
        let endpoint_path = path_parts[1..].join("/");
        let dsl_key = format!("WS/{}", endpoint_path);

        let dsl = {
            let snapshot = self.dsls.load();
            match snapshot
                .get(&project)
                .and_then(|methods| methods.get("WS"))
                .and_then(|dsls| dsls.get(&dsl_key))
            {
                Some(d) => d.clone(),
                None => {
                    return (StatusCode::NOT_FOUND, Json(json!({"error": "Not Found"})))
                        .into_response();
                }
            }
        };

        // Snapshot inbound headers + query so a guard or the WS DSL
        // can read them on connect (e.g. token check). They do NOT
        // change per frame — each frame run sees the same handshake
        // headers in `incoming.headers`.
        let query_params: HashMap<String, String> = uri
            .query()
            .map(|q| {
                url::form_urlencoded::parse(q.as_bytes())
                    .into_owned()
                    .collect()
            })
            .unwrap_or_default();
        let headers_map: HashMap<String, String> = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();

        // h2ck.me H2b — run the guard chain BEFORE accepting the WS
        // upgrade. Without this, a guard configured for the
        // project-level `*` key (or a WS-scoped `WS/<prefix>`)
        // silently didn't apply, so any client could open a socket
        // to `WS/<path>.yml` and start firing frames past the guard.
        // A guard returning `>= 400` rejects the upgrade with that
        // status; the client sees an HTTP-level failure and never
        // gets a WebSocket. Guards see the handshake headers +
        // query params in a synthesized `ExecutionContext` — the
        // same view the frame-dispatch context uses, just without
        // a connection id (there is no connection yet).
        let query_values: HashMap<String, Value> = query_params
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        let guard_ctx = crate::context::ExecutionContext::with_state(
            HashMap::new(),
            query_values,
            headers_map.clone(),
            "ws-upgrade".to_string(),
            project.clone(),
            self.state.clone(),
        )
        .with_expr_registry(self.engine.expr_registry().clone());
        for (guard_key, guard) in self.applicable_guards(&project, &dsl_key) {
            // Issue #79 — same recursion-guard as the HTTP path; a WS
            // upgrade guard whose DSL runs a `template:` step to a
            // route under the same guard would otherwise loop.
            let _guard_frame = match guard_ctx.push_guard(guard_key) {
                Ok(g) => g,
                Err(e) => {
                    error!(
                        project = %project,
                        dsl_key = %dsl_key,
                        error = %e,
                        "WS upgrade guard stack error"
                    );
                    return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
                }
            };
            match self.engine.run(&guard, &guard_ctx).await {
                Ok(res) if res.status >= 400 => {
                    let status = StatusCode::from_u16(res.status).unwrap_or(StatusCode::FORBIDDEN);
                    let body = res
                        .value
                        .clone()
                        .unwrap_or_else(|| json!({"error":"WS guard denied"}));
                    return (status, Json(body)).into_response();
                }
                Ok(_) => {}
                Err(e) => {
                    error!(
                        project = %project,
                        dsl_key = %dsl_key,
                        error = %e,
                        "WS upgrade guard failed"
                    );
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": format!("WS guard error: {}", e)})),
                    )
                        .into_response();
                }
            }
        }

        let router = self.clone();
        upgrade.on_upgrade(move |socket| async move {
            router
                .run_ws_connection(socket, project, dsl, query_params, headers_map)
                .await;
        })
    }

    async fn run_ws_connection(
        self: Arc<Self>,
        socket: WebSocket,
        project: String,
        dsl: Dsl,
        query_params: HashMap<String, String>,
        headers_map: HashMap<String, String>,
    ) {
        let connection_id = random_client_id();
        // h2ck.me M3 — bounded per-connection outbound queue. Prevents
        // a slow WS client combined with a `broadcast_where` fan-out
        // from growing the sender queue without limit.
        let (out_tx, mut out_rx) =
            crate::ws::bounded_sender(crate::ws::DEFAULT_OUTBOUND_QUEUE_CAPACITY);
        self.ws_registry.register(connection_id.clone(), out_tx);

        let (mut sink, mut stream) = socket.split();

        // Writer task — drains the registry channel and writes to the
        // socket. Kept separate so the reader can dispatch frames
        // through the engine without blocking on socket back-pressure.
        let writer = tokio::spawn(async move {
            while let Some(Outbound::Json(value)) = out_rx.recv().await {
                let text = match serde_json::to_string(&value) {
                    Ok(t) => t,
                    Err(e) => {
                        warn!(error = %e, "ws server writer: bad JSON");
                        continue;
                    }
                };
                if sink.send(WsMessage::Text(text)).await.is_err() {
                    break;
                }
            }
        });

        let query: HashMap<String, Value> = query_params
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();

        while let Some(frame) = stream.next().await {
            let frame = match frame {
                Ok(f) => f,
                Err(e) => {
                    warn!(connection_id, error = %e, "ws stream error");
                    break;
                }
            };
            match frame {
                WsMessage::Text(text) => {
                    let payload = parse_payload(&text);
                    self.dispatch_ws_frame(
                        &project,
                        &connection_id,
                        payload,
                        &dsl,
                        &query,
                        &headers_map,
                    )
                    .await;
                }
                WsMessage::Binary(bytes) => {
                    if let Ok(text) = std::str::from_utf8(&bytes) {
                        let payload = parse_payload(text);
                        self.dispatch_ws_frame(
                            &project,
                            &connection_id,
                            payload,
                            &dsl,
                            &query,
                            &headers_map,
                        )
                        .await;
                    }
                }
                WsMessage::Close(_) => break,
                _ => {}
            }
        }

        self.ws_registry.unregister(&connection_id);
        writer.abort();
    }

    async fn dispatch_ws_frame(
        &self,
        project: &str,
        connection_id: &str,
        payload: Value,
        dsl: &Dsl,
        query: &HashMap<String, Value>,
        headers: &HashMap<String, String>,
    ) {
        let body = match payload {
            Value::Object(map) => map.into_iter().collect::<HashMap<_, _>>(),
            other => {
                let mut wrapper = HashMap::new();
                wrapper.insert("value".to_string(), other);
                wrapper
            }
        };

        let context = ExecutionContext::with_state(
            body,
            query.clone(),
            headers.clone(),
            "ws".to_string(),
            project.to_string(),
            self.state.clone(),
        )
        .with_connection_id(connection_id.to_string())
        .with_expr_registry(self.engine.expr_registry().clone());

        if let Err(e) = self.engine.run(dsl, &context).await {
            warn!(project, connection_id, error = %e, "WS DSL failed");
        }
    }
}

/// h2ck.me v1 T-28 — typed error from `parse_multipart_body` so the
/// caller can map cap violations to 413 and shape-level parse
/// errors to 400. The pre-T-28 code returned `Result<_, String>`
/// and hard-coded a 400 for every failure, which conflated "body
/// too large" (a policy cap breach the caller should see with a
/// distinct status) with "malformed multipart frame".
pub(crate) enum MultipartError {
    /// The multipart body carries more parts than
    /// `multipart_max_parts` allows. `limit` is the operator-
    /// configured cap for the diagnostic body.
    TooManyParts { limit: usize },
    /// A single part's byte count exceeded
    /// `multipart_max_part_size`. Detected mid-stream so the parser
    /// aborts before buffering the entire oversized part.
    PartTooLarge { limit: usize },
    /// Parser-level failure (malformed boundary, truncated frame,
    /// unexpected EOF). Maps to `400 Bad Request` at the call site.
    Parse(String),
}

/// Audit finding 11 — parse a `multipart/form-data` body into a
/// `HashMap<String, Value>`. Each part with `filename="…"` becomes
/// `<filename> → <utf-8 lossy contents>` (matches Java's
/// `Arrays.stream(file).collect(toMap(f -> f.getOriginalFilename(),
/// f -> new String(f.getBytes(), UTF_8)))` in DslController). Non-
/// file parts (`name="…"` without a filename) become `<name> →
/// <utf-8 lossy contents>`.
///
/// Deliberately minimal parser — depends on `multer` (a lightweight
/// multipart crate). We only need the "extract every part into the
/// map" contract; boundary detection is delegated.
///
/// h2ck.me v1 T-28 — the `max_parts` and `max_part_size` args (both
/// `Option<usize>`, `None` = unbounded) let the caller enforce
/// operator-configured caps. Cap breaches surface as
/// `MultipartError::TooManyParts` / `PartTooLarge` for the caller
/// to map to `413 Payload Too Large`.
async fn parse_multipart_body(
    body_bytes: &[u8],
    boundary: &str,
    max_parts: Option<usize>,
    max_part_size: Option<usize>,
) -> std::result::Result<HashMap<String, Value>, MultipartError> {
    use futures::stream;
    let stream_body: bytes::Bytes = body_bytes.to_vec().into();
    let stream = stream::iter(vec![Ok::<_, std::io::Error>(stream_body)]);
    let mut multipart = multer::Multipart::new(stream, boundary.to_string());
    let mut out = HashMap::new();
    let mut part_count: usize = 0;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| MultipartError::Parse(e.to_string()))?
    {
        // T-28 — reject the (n+1)-th part before we buffer its
        // bytes. `>` (not `>=`) so a body with exactly `cap` parts
        // is admitted; the check fires only on the first part that
        // would push the count past the cap.
        part_count += 1;
        if let Some(cap) = max_parts {
            if part_count > cap {
                return Err(MultipartError::TooManyParts { limit: cap });
            }
        }
        let filename = field.file_name().map(|s| s.to_string());
        let name = field.name().map(|s| s.to_string());
        let mut bytes = Vec::new();
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| MultipartError::Parse(e.to_string()))?
        {
            bytes.extend_from_slice(&chunk);
            // T-28 — bound per-part accumulation so a single 500 MB
            // part can't OOM the process even under a low
            // max_parts cap.
            if let Some(psize) = max_part_size {
                if bytes.len() > psize {
                    return Err(MultipartError::PartTooLarge { limit: psize });
                }
            }
        }
        let content = String::from_utf8_lossy(&bytes).into_owned();
        // h2ck.me v1 T-10 — prefer the FIELD NAME as the map key
        // over the filename. Pre-fix, `filename.or(name)` meant an
        // attacker-controlled filename (path-traversal shape,
        // Unicode homoglyph, etc.) became the map key that
        // downstream DSLs read via `${incoming.body.<key>}`. In-
        // framework the key is just a JSON-map key — no fs code
        // touches it — but a DSL that hands the key to a trusted
        // system (path building, log line, cache key) inherits
        // whatever nastiness the filename carried. Post-fix, the
        // stable field name wins; the filename is used as a
        // fallback only when the field has no name (`part` is the
        // final fallback for truly-anonymous fields).
        let key = name.or(filename).unwrap_or_else(|| "part".to_string());
        out.insert(key, Value::String(content));
    }
    Ok(out)
}

/// Audit finding 10 helper — restrict `map` to keys in `allowed`.
/// Generic over the value type so we can filter body/query/headers
/// with one implementation. Java's `DslService.filterFields`.
fn filter_str_keyed<V>(map: &mut HashMap<String, V>, allowed: &[String]) {
    let allowed_set: std::collections::HashSet<&str> = allowed.iter().map(String::as_str).collect();
    map.retain(|k, _| allowed_set.contains(k.as_str()));
}

/// Task 070 helper — strict-unknown-keys posture: return an error
/// naming the first unknown key found in `map`. Called only when
/// the DSL opted in via `declaration.strict: true`. `section` names
/// which surface (body / params / headers) the rejection came from,
/// so the DSL author's 400 message points at the right field bucket.
fn reject_unknown_str_keyed<V>(
    map: &HashMap<String, V>,
    allowed: &[String],
    section: &str,
) -> Result<()> {
    let allowed_set: std::collections::HashSet<&str> = allowed.iter().map(String::as_str).collect();
    for k in map.keys() {
        if !allowed_set.contains(k.as_str()) {
            return Err(RuuterError::BadRequest(format!(
                "Unexpected field in {}: {}",
                section, k
            )));
        }
    }
    Ok(())
}

/// Issue #75 — the (body, query, headers) tuple returned by
/// `apply_declaration`. Named to keep the signature readable and
/// silence `clippy::type_complexity`.
type RequestView = (
    HashMap<String, Value>,
    HashMap<String, Value>,
    HashMap<String, String>,
);

/// Issue #75 — the terminal DSL's declaration enforcement pass. Runs
/// AFTER the guard chain (see `execute_dsl`) so guards see the raw
/// request. Applies, in this order:
///
/// 1. Body / params / headers filtering (silent strip or 400 under
///    `strict: true`).
/// 2. Missing-required check. Structured `allowlist.body:` entries
///    honour the per-field `required:` flag (default false); legacy
///    flat `allowed_body: [name, ...]` presence-enforces every
///    listed field, matching pre-#75 semantics.
///
/// A missing required field now returns `RuuterError::BadRequest`
/// (400) instead of `DslExecution` (500). The declaration is a
/// client-input contract; violations are client errors, not server
/// errors.
///
/// `traceparent` is threaded in so the header-strip path can keep
/// the framework-injected value regardless of the DSL's allowlist.
fn apply_declaration(
    decl: &crate::dsl::DeclarationStep,
    mut body: HashMap<String, Value>,
    mut query: HashMap<String, Value>,
    mut headers: HashMap<String, String>,
    method: &str,
    traceparent: &str,
) -> Result<RequestView> {
    let strict = decl.is_strict();
    let additive = decl.is_additive();

    if let Some(allow) = decl.effective_allowed_body() {
        // Issue #75 — additive posture skips the filter/reject step but
        // still fires the required-field check. Strict and additive are
        // mutually exclusive (validated at parse time).
        if strict {
            reject_unknown_str_keyed(&body, &allow, "body")?;
        } else if !additive {
            filter_str_keyed(&mut body, &allow);
        }
        if method == "POST" {
            for name in required_body_field_names(decl, &allow) {
                if !body.contains_key(&name) {
                    return Err(RuuterError::BadRequest(format!("Field missing: {}", name)));
                }
            }
        }
        // Issue #75 — enforce declared `type:` on body fields.
        // No-op when the DSL uses the legacy flat `allowed_body:`
        // form (no metadata slot) or when a field's declaration omits
        // `type:`. Params/headers are always string-typed at the wire;
        // enforcing them requires a coercion story we're not shipping
        // here.
        if let Some(structured) = decl.structured_body() {
            check_field_types(&body, structured, "body")?;
        }
    }

    // Issue #75 — `required_one_of` (per-section). Runs whether or not
    // the section has an allowlist (someone can write "at least one
    // of x-api-key / x-internal-service-token" without declaring the
    // full allowlist). Checked against the current view of the map —
    // additive posture keeps unknown keys visible, so the check sees
    // the same data the DSL will.
    enforce_required_one_of(decl, &body, &query, &headers)?;

    if let Some(allow) = decl.effective_allowed_params() {
        // Preserve the framework-injected `pathParams` key so path-
        // param DSLs keep working regardless of the declared allowlist.
        let path_params_saved = query.remove("pathParams");
        if strict {
            reject_unknown_str_keyed(&query, &allow, "params")?;
        } else if !additive {
            filter_str_keyed(&mut query, &allow);
        }
        if let Some(pp) = path_params_saved {
            query.insert("pathParams".to_string(), pp);
        }
        if method == "GET" {
            if let Some(allow_body) = decl.effective_allowed_body() {
                for name in required_body_field_names(decl, &allow_body) {
                    if !query.contains_key(&name) {
                        return Err(RuuterError::BadRequest(format!("Field missing: {}", name)));
                    }
                }
            }
        }
    }

    if let Some(allow) = decl.effective_allowed_header() {
        // Strict posture on headers is measured against a filtered
        // view that keeps framework-injected headers (traceparent)
        // out of the "unknown" bucket. Otherwise every request with
        // a traceparent (i.e. every request) would 400 under strict.
        if strict {
            let allow_with_tp: Vec<String> = allow
                .iter()
                .cloned()
                .chain(std::iter::once("traceparent".to_string()))
                .collect();
            reject_unknown_str_keyed(&headers, &allow_with_tp, "headers")?;
        } else if !additive {
            filter_str_keyed(&mut headers, &allow);
        }
        // Keep traceparent regardless — framework-injected.
        headers
            .entry("traceparent".to_string())
            .or_insert_with(|| traceparent.to_string());
    }

    Ok((body, query, headers))
}

/// Issue #75 — guard-declaration enforcement. Runs BEFORE each
/// guard's steps against the raw request. Applies the presence
/// checks — required, required_one_of, body types — but NOT the
/// filter / strict-rejection path. Guards check auth and short-
/// circuit; they don't reshape the request for downstream. If the
/// filter fired here, the terminal DSL's `apply_declaration` would
/// then see an already-mangled view and its own contract wouldn't
/// compose.
fn enforce_guard_declaration(
    decl: &crate::dsl::DeclarationStep,
    body: &HashMap<String, Value>,
    query: &HashMap<String, Value>,
    headers: &HashMap<String, String>,
    method: &str,
) -> Result<()> {
    // Missing-required (only when there's an allowlist to draw the
    // required set from). Legacy flat allowed_body → all required;
    // structured → only entries with required:true.
    if let Some(allow) = decl.effective_allowed_body() {
        if method == "POST" {
            for name in required_body_field_names(decl, &allow) {
                if !body.contains_key(&name) {
                    return Err(RuuterError::BadRequest(format!("Field missing: {}", name)));
                }
            }
        }
        if let Some(structured) = decl.structured_body() {
            check_field_types(body, structured, "body")?;
        }
    }
    if let Some(allow) = decl.effective_allowed_params() {
        if method == "GET" {
            if let Some(allow_body) = decl.effective_allowed_body() {
                for name in required_body_field_names(decl, &allow_body) {
                    if !query.contains_key(&name) {
                        return Err(RuuterError::BadRequest(format!("Field missing: {}", name)));
                    }
                }
            }
        }
        // Reference `allow` so clippy doesn't flag it — the presence
        // of a param allowlist is what gates the GET missing check
        // above; the list of names itself is only used by structured
        // metadata callers (see terminal-DSL apply_declaration).
        let _ = allow;
    }
    enforce_required_one_of(decl, body, query, headers)?;
    Ok(())
}

/// Issue #75 — check every `required_one_of` group in the declaration
/// against the current request maps. A group is satisfied when the
/// section's map contains at least one of the group's field names.
/// Diagnostic names the section and the group members so the caller
/// can see which alternative satisfies the contract.
fn enforce_required_one_of(
    decl: &crate::dsl::DeclarationStep,
    body: &HashMap<String, Value>,
    query: &HashMap<String, Value>,
    headers: &HashMap<String, String>,
) -> Result<()> {
    let Some(allowlist) = decl.allowlist.as_ref() else {
        return Ok(());
    };
    let Some(one_of) = allowlist.required_one_of.as_ref() else {
        return Ok(());
    };
    let body_present = |k: &str| body.contains_key(k);
    let query_present = |k: &str| query.contains_key(k);
    let headers_present = |k: &str| headers.contains_key(k);

    check_one_of_groups(one_of.body.as_deref(), "body", &body_present)?;
    check_one_of_groups(one_of.params.as_deref(), "params", &query_present)?;
    check_one_of_groups(one_of.headers.as_deref(), "headers", &headers_present)?;
    Ok(())
}

/// Issue #75 — per-section helper for `enforce_required_one_of`.
/// `present` returns true when the section carries a given field name.
/// Emits one 400 per unsatisfied group, naming the section and every
/// alternative so a client debugging the rejection sees the OR-choices.
fn check_one_of_groups(
    groups: Option<&[Vec<String>]>,
    section: &str,
    present: &dyn Fn(&str) -> bool,
) -> Result<()> {
    let Some(groups) = groups else { return Ok(()) };
    for group in groups {
        if !group.iter().any(|name| present(name)) {
            return Err(RuuterError::BadRequest(format!(
                "Missing required_one_of in {}: at least one of [{}] must be present",
                section,
                group.join(", ")
            )));
        }
    }
    Ok(())
}

/// Issue #75 — enforce declared `type:` on body fields present in
/// the request. Skips fields whose declaration omits `type:`, skips
/// null values (treated as absence), skips unknown type names (forward-
/// compat with OpenAPI type additions). Only called for the structured
/// allowlist form — legacy flat `allowed_body: [name]` carries no
/// per-field metadata.
///
/// Type map (mirrors `openapi.rs` and the Task 070 vocabulary):
/// - `string` → JSON string
/// - `integer` → JSON number with no fractional part
/// - `number` → any JSON number
/// - `boolean` → JSON true/false
/// - `array` → JSON array
/// - `object` → JSON object
fn check_field_types(
    body: &HashMap<String, Value>,
    fields: &[crate::dsl::DslField],
    section: &str,
) -> Result<()> {
    for field in fields {
        let Some(declared_type) = field.field_type.as_deref() else {
            continue;
        };
        let Some(value) = body.get(&field.field) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let ok = match declared_type {
            "string" => value.is_string(),
            "integer" => {
                value.is_i64()
                    || value.is_u64()
                    || value
                        .as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            }
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "array" => value.is_array(),
            "object" => value.is_object(),
            _ => true,
        };
        if !ok {
            return Err(RuuterError::BadRequest(format!(
                "Field type mismatch in {}: {} expected {}, got {}",
                section,
                field.field,
                declared_type,
                json_type_name(value),
            )));
        }
    }
    Ok(())
}

/// Issue #75 — friendly JSON-type name for `check_field_types`
/// error diagnostics. Not a Display impl on Value because we only
/// need it in one place and Value doesn't expose one.
fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Issue #75 — return the subset of `allow` (the effective flat field-
/// name list) whose entries are missing-checked. Legacy flat form
/// (`allowed_body: [name, ...]`) has no per-field metadata, so every
/// listed field is required (pre-#75 behaviour, matches Java Ruuter).
/// Structured form (`allowlist.body: [{field: X, required: true}]`)
/// honours the flag — default false, so a field is only required when
/// `required: true` is explicit. Same rule the OpenAPI generator
/// applies when emitting the schema's `required: [...]` array
/// (`src/openapi.rs`).
fn required_body_field_names(decl: &crate::dsl::DeclarationStep, allow: &[String]) -> Vec<String> {
    // Legacy flat form wins over structured (matches
    // `effective_allowed_body`'s precedence). When the legacy flat
    // field is set, ALL listed names are required.
    if decl.allowed_body.is_some() {
        return allow.to_vec();
    }
    match decl.structured_body() {
        Some(fields) => fields
            .iter()
            .filter(|f| f.required.unwrap_or(false))
            .map(|f| f.field.clone())
            .collect(),
        None => allow.to_vec(),
    }
}

fn parse_payload(text: &str) -> Value {
    match serde_json::from_str::<Value>(text) {
        Ok(v) => v,
        Err(_) => Value::String(text.to_string()),
    }
}

/// Generate a W3C traceparent when the incoming request didn't carry one.
/// Format: `00-<32 hex trace_id>-<16 hex span_id>-01` (sampled).
fn generate_traceparent() -> String {
    let mut rng = rand::thread_rng();
    let trace_id: u128 = rng.gen();
    let span_id: u64 = rng.gen();
    format!("00-{:032x}-{:016x}-01", trace_id, span_id)
}

fn trace_id_from(traceparent: &str) -> Option<&str> {
    let parts: Vec<&str> = traceparent.splitn(4, '-').collect();
    if parts.len() == 4 && parts[1].len() == 32 {
        Some(parts[1])
    } else {
        None
    }
}

/// Return true if the request's Origin (preferred) or Referer's origin is
/// on the allow-list. A request with neither header is rejected — CORS-
/// preflighted browsers always send Origin; a caller without it is either
/// non-browser (which should authenticate with a Bearer token, not a cookie)
/// or a stripped proxy (which is exactly what the CSRF check catches).
/// h2ck.me S4 — compute the `origin` string handed to the DSL
/// execution context. Adopts `X-Forwarded-For` (or `X-Real-IP` as a
/// fallback) only when the direct TCP peer's IP is in the
/// operator-configured `proxy.trusted` list; otherwise uses the peer
/// socket address so a spoofed header never becomes the "origin"
/// downstream code keys off. When there is no peer info at all
/// (test harness `oneshot`, UDS connections), returns `"unknown"` —
/// XFF is deliberately NOT trusted in that case.
fn resolve_origin(
    headers_map: &HashMap<String, String>,
    peer_addr: Option<SocketAddr>,
    trusted_proxies: &[String],
) -> String {
    // h2ck.me N3 — parse both the peer IP and the operator-configured
    // trust list as `IpAddr` and canonicalise IPv4-mapped-IPv6 so the
    // dual-stack accept path doesn't silently drop trust. An operator
    // writing `trusted: ["127.0.0.1"]` continues to work whether the
    // peer arrives as `127.0.0.1` or `::ffff:127.0.0.1`.
    let peer_ip_canon: Option<IpAddr> = peer_addr.map(|p| canonicalise_ip(p.ip()));
    let trusted_parsed: Vec<IpAddr> = trusted_proxies
        .iter()
        .filter_map(|t| t.parse::<IpAddr>().ok().map(canonicalise_ip))
        .collect();
    let peer_is_trusted = match &peer_ip_canon {
        Some(ip) => trusted_parsed.iter().any(|t| t == ip),
        None => false,
    };
    if peer_is_trusted {
        // h2ck.me N2 — pick the leftmost value from the
        // comma-separated `X-Forwarded-For` chain (RFC 7239 semantics:
        // leftmost is the original client). Fall back to `X-Real-IP`
        // when XFF is absent. Only accept a header value that parses
        // as an `IpAddr` — anything else is a misconfigured proxy or a
        // spoof attempt, and the safe move is to fall through to the
        // socket peer.
        let candidate = headers_map
            .get("x-forwarded-for")
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                headers_map
                    .get("x-real-ip")
                    .map(String::as_str)
                    .map(str::trim)
            })
            .and_then(|s| s.parse::<IpAddr>().ok())
            .map(canonicalise_ip);
        if let Some(ip) = candidate {
            return ip.to_string();
        }
    }
    peer_ip_canon
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Canonicalise an `IpAddr` — collapse IPv4-mapped-IPv6 (`::ffff:a.b.c.d`)
/// back to plain IPv4 so comparisons on a dual-stack listener don't
/// silently disagree.
fn canonicalise_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

fn origin_allowed(headers: &HeaderMap, allowed: &[String]) -> bool {
    let origin_hdr = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Some(o) = origin_hdr {
        return allowed.iter().any(|a| a == &o);
    }
    let referer_origin = headers
        .get(axum::http::header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| url::Url::parse(r).ok())
        .map(|u| {
            format!(
                "{}://{}{}",
                u.scheme(),
                u.host_str().unwrap_or(""),
                u.port().map(|p| format!(":{}", p)).unwrap_or_default(),
            )
        });
    if let Some(o) = referer_origin {
        return allowed.iter().any(|a| a == &o);
    }
    false
}

/// Build a CORS layer from `cors.allowed_origins`. Returns `None` when no
/// origins are configured — a Ruuter fronted only by a same-origin admin
/// UI does not need CORS at all, so we don't attach a layer that would
/// otherwise send `Access-Control-Allow-Origin: *`.
fn build_cors_layer(cfg: &crate::config::CorsConfig) -> Option<CorsLayer> {
    if cfg.allowed_origins.is_empty() {
        return None;
    }
    let origins: Vec<HeaderValue> = cfg
        .allowed_origins
        .iter()
        .filter_map(|s| HeaderValue::from_str(s).ok())
        .collect();
    if origins.is_empty() {
        warn!("cors.allowed_origins configured but no entry parsed as a valid HeaderValue");
        return None;
    }
    let mut layer = CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            HeaderName::from_static("content-type"),
            HeaderName::from_static("authorization"),
            HeaderName::from_static("if-match"),
            HeaderName::from_static("traceparent"),
        ]);
    if cfg.allow_credentials {
        layer = layer.allow_credentials(true);
    }
    Some(layer)
}
