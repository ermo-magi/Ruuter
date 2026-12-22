use crate::dsl::interpolate;
use crate::dsl::Dsl;
use crate::steps::DslStep;
use crate::{Result, RuuterError};
use indexmap::IndexMap;
use serde_yaml_ng::Value as YamlValue;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

pub struct DslParser {
    constants: HashMap<String, String>,
}

impl DslParser {
    pub fn new(constants: HashMap<String, String>) -> Self {
        Self { constants }
    }

    pub fn parse_file(&self, path: &Path) -> Result<Dsl> {
        // Issue #26 — every error bubbling out of parse_file MUST
        // include the file path, otherwise an operator with dozens
        // of DSLs sees `YAML error: did not find expected key at
        // line 55 column 39` with no way to tell which file. Wrap
        // once at the file-boundary; downstream errors (step-level,
        // JSON reserialisation) already name the offending step, so
        // path + step-name together give the operator a full pointer.
        let content = fs::read_to_string(path)
            .map_err(|e| RuuterError::DslParse(format!("{}: {}", path.display(), e)))?;
        self.parse_content(&content)
            .map_err(|e| RuuterError::DslParse(format!("{}: {}", path.display(), e)))
    }

    /// Parse a DSL from an in-memory YAML string. Constants
    /// substitution runs (using the parser's configured constants map)
    /// so tests / linters / IDE plugins that don't have a filesystem
    /// path can drive the parser the same way `parse_file` does.
    pub fn parse_content(&self, content: &str) -> Result<Dsl> {
        let replaced = self.replace_constants(content);
        // IndexMap preserves source order — the entry step is whatever
        // comes first in the YAML, as the Ruuter DSL contract requires.
        let yaml: IndexMap<String, YamlValue> = serde_yaml_ng::from_str(&replaced)?;
        let steps = self.parse_steps(yaml)?;
        let mut dsl = Dsl::new(steps);
        // Issue #160 — the normal parse above read the substituted blob,
        // so every `InterpolatedExpr` on the resulting Dsl currently has
        // `raw == resolved` (both carry the post-substitution text). The
        // step engine's log emitters need the author's symbolic form
        // (constants kept as `[#NAME]` / `#{NAME}`) so that secrets
        // registered in `constants.ini` never land in a log sink.
        //
        // Parse the unsubstituted source a second time and overlay the
        // raw expressions onto the Dsl. The structural shape of the two
        // parses is identical (substitution only replaces token spans in
        // string values, never YAML structure), so a positional walk is
        // enough. Second parse is boot/hot-reload only, not per-request.
        //
        // Fail-soft: if the raw parse itself fails (fringe case where a
        // substituted constant value coincidentally makes YAML parseable
        // where the raw form is not), we skip the overlay and leave
        // `raw == resolved` on every `InterpolatedExpr`. That degrades
        // to pre-fix log output — no crash, no refusal to load.
        if let Ok(raw_yaml) = serde_yaml_ng::from_str::<IndexMap<String, YamlValue>>(content) {
            overlay_raw_expressions(&mut dsl, &raw_yaml);
        } else {
            tracing::debug!(
                "symbolic-logging overlay skipped: raw YAML parse failed where substituted succeeded"
            );
        }
        // Issue #75 — validate declaration posture flags at parse time
        // so a contradictory declaration (both strict:true and additive:true)
        // fails loudly at load rather than silently at request time.
        if let Some(decl) = &dsl.declaration {
            decl.validate_posture()
                .map_err(|msg| RuuterError::DslParse(format!("declaration: {}", msg)))?;
            // Issue #134 — a proxy route may not declare action steps.
            // The body is forwarded by the router before StepEngine
            // runs; any action step on the route would be unreachable
            // and almost certainly a mistake (operator thought the DSL
            // would run post-forward). Fail loudly at parse time.
            if decl.proxy.is_some() {
                let action_steps: Vec<&String> = dsl
                    .steps
                    .iter()
                    .filter_map(|(name, step)| match step {
                        DslStep::Declaration(_) => None,
                        _ => Some(name),
                    })
                    .collect();
                if !action_steps.is_empty() {
                    let joined = action_steps
                        .iter()
                        .map(|s| format!("`{}`", s))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(RuuterError::DslParse(format!(
                        "declaration.proxy routes may not declare action steps \
                         (found {}). The body is forwarded to the upstream before \
                         StepEngine runs; any action step would be unreachable. \
                         Move the forwarding logic to a non-proxy route if you need \
                         a step pipeline.",
                        joined
                    )));
                }
            }
        }
        Ok(dsl)
    }

    fn replace_constants(&self, content: &str) -> String {
        // Both `[#NAME]` and `#{NAME}` are accepted (task 067). Missing
        // keys are preserved as their original literal; the lint tool
        // surfaces them.
        interpolate::substitute(content, |k| self.constants.get(k).cloned())
    }

    fn parse_steps(&self, yaml: IndexMap<String, YamlValue>) -> Result<IndexMap<String, DslStep>> {
        let mut steps = IndexMap::with_capacity(yaml.len());

        for (name, value) in yaml {
            let step = self.parse_step(&name, value)?;
            steps.insert(name, step);
        }

        Ok(steps)
    }

    /// Audit finding 09: explicit discriminator-based dispatch,
    /// matching Java's `DslMappingHelper.convertJsonNodeToDslStep`.
    ///
    /// The pre-fix Rust parser used `#[serde(untagged)]` on `DslStep`,
    /// which relied on serde trying every variant in order and picking
    /// the first that parses. Two failure modes:
    ///
    /// 1. `DeclarationStep` has zero required fields, so any typo'd
    ///    step (`asign:` instead of `assign:`) parsed as an empty
    ///    declaration and ran as a silent no-op.
    /// 2. `call: reflect.mock` had no Rust match, so it also fell
    ///    through to Declaration and silently disappeared.
    ///
    /// This routing looks at the top-level keys of the YAML map and
    /// dispatches to the exact variant. Unknown shapes are a hard
    /// parse error at load time (matches Java's
    /// `throw new IllegalArgumentException("Invalid step type.")`).
    fn parse_step(&self, name: &str, value: YamlValue) -> Result<DslStep> {
        let mapping = match &value {
            YamlValue::Mapping(m) => m,
            _ => {
                return Err(RuuterError::DslParse(format!(
                    "step '{}' must be a YAML mapping, got {:?}",
                    name, value
                )));
            }
        };

        let key_present = |k: &str| mapping.contains_key(YamlValue::String(k.to_string()));
        let str_field = |k: &str| -> Option<String> {
            mapping
                .get(YamlValue::String(k.to_string()))
                .and_then(|v| v.as_str().map(|s| s.to_string()))
        };

        // Issue #56 — one step = one action. The parser used to
        // dispatch by if-ladder priority and let serde silently drop
        // every non-winning key, which meant a YAML step listing both
        // `log:` and `call:` would run the http call and silently
        // discard the log message. Reviewers couldn't tell from the
        // DSL what would actually execute. Reject at parse time
        // instead, naming every offending key, so authors either
        // split the step or fix the typo.
        //
        // Issue #82 — the action-key list moved to
        // `crate::steps::ACTION_STEP_KEYS` so `dsl-lint` and this
        // parser can't drift out of alignment again (PR #80 was
        // exactly that class of bug).
        let present: Vec<&str> = crate::steps::ACTION_STEP_KEYS
            .iter()
            .copied()
            .filter(|k| key_present(k))
            .collect();
        if present.len() > 1 {
            let quoted: Vec<String> = present.iter().map(|k| format!("`{}:`", k)).collect();
            let allowed: Vec<String> = crate::steps::ACTION_STEP_KEYS
                .iter()
                .map(|k| format!("`{}:`", k))
                .collect();
            return Err(RuuterError::DslParse(format!(
                "step '{}' declares {} actions in one step ({}). \
                 A DSL step must declare exactly one action ({}). \
                 Move each action into its own named step and chain them with `next:`.",
                name,
                present.len(),
                quoted.join(" and "),
                allowed.join(", "),
            )));
        }

        let variant_hint: &str = if let Some(call) = str_field("call") {
            match call.as_str() {
                "declare" => "declaration",
                "reflect.mock" => "http_mock",
                s if s.starts_with("http.") => "http",
                other => {
                    return Err(RuuterError::DslParse(format!(
                        "step '{}': unknown call '{}' (expected 'declare', 'reflect.mock', or 'http.<verb>')",
                        name, other
                    )));
                }
            }
        } else if key_present("template") {
            "template"
        } else if key_present("assign") {
            "assign"
        } else if key_present("return") {
            "return"
        } else if key_present("switch") {
            "switch"
        } else if key_present("log") {
            "log"
        } else if key_present("state") {
            "state"
        } else if key_present("iterate") {
            "iterate"
        } else if key_present("parallel_http") {
            "parallel_http"
        } else if key_present("detach") {
            "detach"
        } else if key_present("ws_send") {
            "ws_send"
        } else if key_present("ws_tag") {
            "ws_tag"
        } else if key_present("single_flight") {
            "single_flight"
        } else if
        // Rust-extension implicit declaration: a step whose body
        // is one of the Declaration-only fields. Java uses the
        // explicit `call: declare` form; Rust callers historically
        // wrote `declaration: { override_ancestors: true }` etc.
        // Both work. `method`, `accepts` were dropped in task 070
        // (dead struct fields); `returns` was repurposed as a
        // typed response schema; `strict` is a new task-070 flag.
        [
            "version",
            "description",
            "returns",
            "namespace",
            "allowed_body",
            "allowed_header",
            "allowed_params",
            "override_ancestors",
            "allowlist",
            "strict",
            // Issue #134 — `proxy:` is a declaration field, not an
            // action. Routes with `proxy:` are header-only; the body
            // is forwarded by the router before StepEngine is reached.
            "proxy",
            // Issue #143 — `internal:` is a declaration field. When
            // `true`, the DSL is not reachable via external HTTP
            // (dispatcher returns 404); `template:` / self-call still
            // reach it.
            "internal",
        ]
        .iter()
        .any(|k| key_present(k))
        {
            "declaration"
        } else if mapping.iter().all(|(k, _)| {
            matches!(
                k.as_str(),
                Some("next")
                    | Some("skip")
                    | Some("sleep")
                    | Some("maxRecursions")
                    | Some("max_recursions")
                    | Some("reloadDsl")
                    | Some("reloadDsls")
                    | Some("reload_dsl")
                    | Some("reload_dsls")
            )
        }) {
            // Bare control-flow step — only base fields, no action
            // body. Common shape in Rust tests: `skip: { next: end }`
            // where the step name is a jump target but performs no
            // action. Treat as an implicit Declaration (engine
            // no-op) so it can carry base fields uniformly.
            "declaration"
        } else {
            // No discriminator found. Java throws IllegalArgumentException;
            // we match by returning a hard parse error rather than
            // silently coercing to Declaration.
            return Err(RuuterError::DslParse(format!(
                "step '{}': no recognised step discriminator (expected one of \
                 call:, template:, assign:, return:, switch:, log:, state:, \
                 iterate:, parallel_http:, detach:, ws_send:, ws_tag:, \
                 single_flight:, or a declaration field)",
                name
            )));
        };

        // Route through serde_json::Value rather than serde_yaml's
        // native Value machinery. serde_yaml_ng's `from_value` on a
        // `Value::Mapping` cannot deserialise externally-tagged enums
        // that use the single-key-map form (`state: { get: {...} }`
        // → `StateOp::Get { … }`) — it expects a `Value::Tagged`
        // instead. Round-tripping through serde_json gives us the
        // permissive-external-tag behaviour DSL authors write.
        let json_value: serde_json::Value = serde_json::to_value(&value)
            .map_err(|e| RuuterError::DslParse(format!("step '{}': {}", name, e)))?;
        let step: DslStep = match variant_hint {
            "declaration" => serde_json::from_value::<crate::dsl::DeclarationStep>(json_value)
                .map(DslStep::Declaration)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "http_mock" => serde_json::from_value::<crate::steps::HttpMockStep>(json_value)
                .map(DslStep::HttpMock)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "http" => serde_json::from_value::<crate::steps::HttpStep>(json_value)
                .map(DslStep::Http)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "template" => serde_json::from_value::<crate::steps::TemplateStep>(json_value)
                .map(DslStep::Template)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "assign" => serde_json::from_value::<crate::steps::AssignStep>(json_value)
                .map(DslStep::Assign)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "return" => serde_json::from_value::<crate::steps::ReturnStep>(json_value)
                .map(DslStep::Return)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "switch" => serde_json::from_value::<crate::steps::SwitchStep>(json_value)
                .map(DslStep::Switch)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "log" => serde_json::from_value::<crate::steps::LogStep>(json_value)
                .map(DslStep::Log)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "state" => serde_json::from_value::<crate::steps::StateStep>(json_value)
                .map(DslStep::State)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "iterate" => serde_json::from_value::<crate::steps::IterateStep>(json_value)
                .map(DslStep::Iterate)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "parallel_http" => {
                let step = serde_json::from_value::<crate::steps::ParallelHttpStep>(json_value)
                    .map(DslStep::ParallelHttp)
                    .map_err(|e| Self::parse_err_json(name, e))?;
                // Parse-time validation of aggregate-mode constraints.
                if let DslStep::ParallelHttp(ref p) = step {
                    validate_parallel_http(name, &p.parallel_http)?;
                }
                step
            }
            "detach" => {
                let step = serde_json::from_value::<crate::steps::DetachStep>(json_value)
                    .map(DslStep::Detach)
                    .map_err(|e| Self::parse_err_json(name, e))?;
                if let DslStep::Detach(ref d) = step {
                    validate_detach(name, &d.detach)?;
                }
                step
            }
            "ws_send" => serde_json::from_value::<crate::steps::WsSendStep>(json_value)
                .map(DslStep::WsSend)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "ws_tag" => serde_json::from_value::<crate::steps::WsTagStep>(json_value)
                .map(DslStep::WsTag)
                .map_err(|e| Self::parse_err_json(name, e))?,
            "single_flight" => serde_json::from_value::<crate::steps::SingleFlightStep>(json_value)
                .map(DslStep::SingleFlight)
                .map_err(|e| Self::parse_err_json(name, e))?,
            _ => unreachable!(),
        };

        Ok(step)
    }

    #[allow(dead_code)]
    fn parse_err(name: &str, e: serde_yaml_ng::Error) -> RuuterError {
        RuuterError::DslParse(format!("Failed to parse step '{}': {}", name, e))
    }

    fn parse_err_json(name: &str, e: serde_json::Error) -> RuuterError {
        RuuterError::DslParse(format!("Failed to parse step '{}': {}", name, e))
    }
}

/// Issue #136 — parse-time validation of `parallel_http` aggregate-
/// mode constraints. Catches misconfiguration at DSL load time rather
/// than silently ignoring stray fields at request time:
///
/// - `aggregate: first_n` requires `first_n: <N>` where N >= 1.
/// - `aggregate: first_n` is the only mode permitting `early_exit_on:`
///   and `remaining_peers_after:` — those fields are undefined for
///   `collect_ok` / `collect_all` and almost certainly a mistake.
/// - `first_n` under `collect_ok` / `collect_all` is a mistake —
///   the field is only meaningful for first_n aggregation.
fn validate_parallel_http(step_name: &str, body: &crate::steps::ParallelHttpBody) -> Result<()> {
    use crate::steps::AggregateMode;
    match body.aggregate {
        AggregateMode::FirstN => {
            if body.first_n.is_none() || body.first_n == Some(0) {
                return Err(RuuterError::DslParse(format!(
                    "step '{}': parallel_http.aggregate=first_n requires `first_n: <N>` with N >= 1",
                    step_name
                )));
            }
        }
        AggregateMode::CollectOk | AggregateMode::CollectAll => {
            if body.first_n.is_some() {
                return Err(RuuterError::DslParse(format!(
                    "step '{}': parallel_http.first_n is only valid under aggregate=first_n (saw aggregate={}). \
                     Drop first_n or switch aggregate.",
                    step_name,
                    match body.aggregate {
                        AggregateMode::CollectOk => "collect_ok",
                        AggregateMode::CollectAll => "collect_all",
                        AggregateMode::FirstN => unreachable!(),
                    }
                )));
            }
            if body.early_exit_on.is_some() {
                return Err(RuuterError::DslParse(format!(
                    "step '{}': parallel_http.early_exit_on is only valid under aggregate=first_n",
                    step_name
                )));
            }
            if body.remaining_peers_after.is_some() {
                return Err(RuuterError::DslParse(format!(
                    "step '{}': parallel_http.remaining_peers_after is only valid under aggregate=first_n",
                    step_name
                )));
            }
        }
    }
    // Validate `status_range: [lo, hi]` ordering.
    if let Some(predicate) = &body.early_exit_on {
        if let Some([lo, hi]) = predicate.status_range {
            if lo > hi {
                return Err(RuuterError::DslParse(format!(
                    "step '{}': parallel_http.early_exit_on.status_range [{}, {}] must have lo <= hi",
                    step_name, lo, hi
                )));
            }
        }
    }
    // Validate method early so a typo in `call:` surfaces at load time.
    match body.call.as_str() {
        "http.get" | "http.post" | "http.put" | "http.patch" | "http.delete" => {}
        other => {
            return Err(RuuterError::DslParse(format!(
                "step '{}': parallel_http.call unknown method '{}' (expected http.get / http.post / http.put / http.patch / http.delete)",
                step_name, other
            )));
        }
    }
    Ok(())
}

/// Issue #160 — walk the unsubstituted-YAML tree in lockstep with the
/// parsed Dsl and rewrite each leak-sensitive field to its pre-
/// substitution source form. Called once per `parse_content` (boot /
/// hot reload) so the cost is bounded and never on the request path.
/// Silently skips any position where the raw YAML's shape has
/// diverged from the Dsl — an unexpected shape here just means the
/// symbolic form is unavailable for that slot, which degrades to
/// pre-fix behaviour (logs carry the substituted form) rather than
/// refusing to load the DSL.
///
/// Covered surfaces:
/// - `switch[*].condition` → `Condition.condition.raw` on
///   `InterpolatedExpr`. The step engine evaluates against
///   `.resolved`; log emitters push `.raw`.
/// - `log` (any shape — string, mapping, array) → swap: raw form
///   moves into `LogStep.log`, the previously-held resolved form
///   moves into `LogStep.log_resolved`. The executor evaluates the
///   raw form (so JS `${runtime}` interpolations still resolve
///   while `[#NAME]` stays verbatim); on JS error (e.g. the raw
///   form puts `[#NAME]` in an identifier position) it falls back
///   to `log_resolved`.
/// - `return` (any shape) → swap: raw form moves into
///   `ReturnStep.return_value`, resolved into
///   `ReturnStep.return_value_resolved`. The executor uses the
///   resolved form for the WIRE response body (so DSL semantics
///   are preserved) and the raw form for the `return.body` log
///   preview.
/// - `call: http.*` `args.url` → raw form stays on `HttpArgs.url`,
///   resolved form moves to `HttpArgs.url_resolved`. The executor
///   dispatches against the resolved form; `http_extras` logs the
///   raw form (which JS treats as a template literal, so
///   `${runtime}` interpolations still evaluate while `[#CONST]`
///   stays symbolic).
/// - `state` ops' `key` + `set.value` fields → same pattern:
///   `StateOp::{Get,Set,Delete}::key_resolved` + `Set::value_resolved`
///   side channels. Executor reads resolved for the store; log
///   emits raw (`[#CONST]` intact).
///
/// Swap-vs-overlay choice: for log and return we actually swap the
/// values (raw into the serde-visible primary, resolved into the
/// serde-skipped side channel) so that serialisation emits the
/// symbolic form by default. That means `/_/sources` and any other
/// consumer that round-trips a Dsl through JSON carries author
/// intent, not the resolved secret.
fn overlay_raw_expressions(dsl: &mut Dsl, raw_yaml: &IndexMap<String, YamlValue>) {
    for (step_name, step) in dsl.steps.iter_mut() {
        let Some(step_yaml) = raw_yaml.get(step_name) else {
            continue;
        };
        match step {
            DslStep::Switch(sw) => {
                let Some(conds_yaml) = step_yaml.get("switch").and_then(|v| v.as_sequence()) else {
                    continue;
                };
                for (i, cond_yaml) in conds_yaml.iter().enumerate() {
                    let Some(raw_s) = cond_yaml.get("condition").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if let Some(c) = sw.switch.get_mut(i) {
                        c.condition.raw = raw_s.to_string();
                    }
                }
            }
            DslStep::Log(ls) => {
                let Some(log_yaml) = step_yaml.get("log") else {
                    continue;
                };
                if let Some(raw_value) = yaml_to_json_value(log_yaml) {
                    if raw_value != ls.log {
                        let resolved = std::mem::replace(&mut ls.log, raw_value);
                        ls.log_resolved = Some(resolved);
                    }
                }
            }
            DslStep::Return(rs) => {
                let Some(return_yaml) = step_yaml.get("return") else {
                    continue;
                };
                if let Some(raw_value) = yaml_to_json_value(return_yaml) {
                    if raw_value != rs.return_value {
                        let resolved = std::mem::replace(&mut rs.return_value, raw_value);
                        rs.return_value_resolved = Some(resolved);
                    }
                }
            }
            DslStep::Http(hs) => {
                let Some(raw_url) = step_yaml
                    .get("args")
                    .and_then(|v| v.get("url"))
                    .and_then(|v| v.as_str())
                else {
                    continue;
                };
                // Always set `url_resolved`, also when no constant was
                // substituted: `Some` tells the executor that `url` is the
                // author's text and safe to show in a span name. Steps the
                // overlay does not reach (nested `do:` bodies, raw YAML that
                // does not parse) keep `None`.
                let resolved = std::mem::replace(&mut hs.args.url, raw_url.to_string());
                hs.args.url_resolved = Some(resolved);
            }
            DslStep::State(ss) => {
                let Some(state_yaml) = step_yaml.get("state") else {
                    continue;
                };
                match &mut ss.state {
                    crate::steps::StateOp::Get {
                        key, key_resolved, ..
                    }
                    | crate::steps::StateOp::Delete { key, key_resolved } => {
                        let raw_key = state_yaml
                            .get("get")
                            .or_else(|| state_yaml.get("delete"))
                            .or_else(|| state_yaml.get("remove"))
                            .and_then(|v| v.get("key"))
                            .and_then(|v| v.as_str());
                        if let Some(raw_s) = raw_key {
                            if raw_s != key.as_str() {
                                let resolved = std::mem::replace(key, raw_s.to_string());
                                *key_resolved = Some(resolved);
                            }
                        }
                    }
                    crate::steps::StateOp::Set {
                        key,
                        key_resolved,
                        value,
                        value_resolved,
                    } => {
                        let set_yaml = state_yaml.get("set");
                        if let Some(raw_s) =
                            set_yaml.and_then(|v| v.get("key")).and_then(|v| v.as_str())
                        {
                            if raw_s != key.as_str() {
                                let resolved = std::mem::replace(key, raw_s.to_string());
                                *key_resolved = Some(resolved);
                            }
                        }
                        if let Some(raw_v) = set_yaml
                            .and_then(|v| v.get("value"))
                            .and_then(yaml_to_json_value)
                        {
                            if &raw_v != value {
                                let resolved = std::mem::replace(value, raw_v);
                                *value_resolved = Some(resolved);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Convert a `serde_yaml_ng::Value` into a `serde_json::Value` for
/// use in the raw overlay. Returns `None` on YAML shapes that can't
/// round-trip through JSON (`!!null` with a tag, binary scalars) —
/// those are not expected inside a `log:` / `return:` field in any
/// shipped DSL, and dropping them degrades gracefully.
fn yaml_to_json_value(y: &YamlValue) -> Option<serde_json::Value> {
    serde_json::to_value(y).ok()
}

/// Issue #137 — parse-time validation of a detach step.
///
/// - `do:` must contain at least one sub-step. An empty block is
///   almost certainly a mistake; failing at load time keeps the DSL
///   authoritative.
/// - `return:` inside `do:` is a parse-time error. The parent DSL's
///   response has already been sent by the time the detached task
///   runs; a `return:` would try to render a response that nobody is
///   listening for. Operators who want early exit should wrap in a
///   `switch:` that terminates the block naturally.
/// - `timeout_ms: 0` is a parse-time error. Zero is never a sensible
///   deadline — operators who want "no timeout" leave the field unset.
fn validate_detach(step_name: &str, body: &crate::steps::DetachBody) -> Result<()> {
    if body.body.is_empty() {
        return Err(RuuterError::DslParse(format!(
            "step '{}': detach.do must contain at least one sub-step",
            step_name
        )));
    }
    if let Some(0) = body.timeout_ms {
        return Err(RuuterError::DslParse(format!(
            "step '{}': detach.timeout_ms must be > 0 (unset the field for no timeout)",
            step_name
        )));
    }
    for sub in &body.body {
        if let DslStep::Return(_) = sub {
            return Err(RuuterError::DslParse(format!(
                "step '{}': detach.do may not contain a `return:` sub-step — \
                 the parent response has already been sent by the time the \
                 detached task runs. Use a `switch:` that terminates naturally \
                 if you need early exit.",
                step_name
            )));
        }
    }
    Ok(())
}
