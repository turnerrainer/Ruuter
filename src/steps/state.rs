use crate::config::LoggingConfig;
use crate::context::ExecutionContext;
use crate::logging::preview_body_for_log;
use crate::scripting::ScriptEngine;
use crate::steps::{StateOp, StateStep, StepExecutor, StepLogExtras, StepResult};
use crate::Result;
use serde_json::Value;
use std::sync::Arc;

pub struct StateStepExecutor {
    step: StateStep,
    script_engine: ScriptEngine,
    /// Threaded through so `state.value` on set ops honours the
    /// framework-configured `redact_body_fields` — a project that
    /// adds project-specific PII / secret names must see them
    /// redacted here too. Falls back to defaults when unset.
    logging: Arc<LoggingConfig>,
}

impl StateStepExecutor {
    pub fn new(step: StateStep) -> Self {
        Self::with_logging(step, Arc::new(LoggingConfig::default()))
    }

    pub fn with_logging(step: StateStep, logging: Arc<LoggingConfig>) -> Self {
        Self {
            step,
            script_engine: ScriptEngine::new(),
            logging,
        }
    }
}

impl StepExecutor for StateStepExecutor {
    async fn execute(&self, context: &ExecutionContext) -> Result<StepResult> {
        let project = context.project();
        let store = context.state();

        // Issue #37 — extras captured so the engine's "Executed" INFO
        // line records the op + key. `hit` reports whether a Get
        // resolved to a present key (`true`) or fell back to null
        // (`false`) — the single most-asked question when a DSL
        // reading state produces "unexpected null". On sets we also
        // surface a redacted preview of the value written, so the
        // log line answers "what did I actually store?" without a
        // second trip through the state store.
        //
        // Issue #160 — the store op uses the post-substitution
        // `*_resolved` forms when the parser overlay saw a `[#CONST]`
        // / `#{CONST}` reference; the log extras receive the RAW
        // symbolic form (fallback to the resolved form only when the
        // raw form fails JS parse, mirroring `log:` step handling).
        // `${runtime}` interpolations in the raw form still evaluate
        // normally — JS treats `[#NAME]` / `#{NAME}` as plain
        // character sequences.
        let (op, log_key, hit, set_preview) = match &self.step.state {
            StateOp::Get {
                key,
                key_resolved,
                into,
            } => {
                let eval_key =
                    self.evaluate_string(key_resolved.as_deref().unwrap_or(key.as_str()), context)?;
                let log_key = self.log_string(key, &eval_key, context);
                let value = store.get(project, &eval_key);
                let hit = value.is_some();
                context.set_variable(into.clone(), value.unwrap_or(Value::Null));
                ("get", log_key, Some(hit), None)
            }
            StateOp::Set {
                key,
                key_resolved,
                value,
                value_resolved,
            } => {
                let eval_key =
                    self.evaluate_string(key_resolved.as_deref().unwrap_or(key.as_str()), context)?;
                let log_key = self.log_string(key, &eval_key, context);
                let eval_src = value_resolved.as_ref().unwrap_or(value);
                let evaluated = self.script_engine.evaluate(eval_src, context)?;
                let log_eval = match self.script_engine.evaluate(value, context) {
                    Ok(v) => v,
                    Err(_) => evaluated.clone(),
                };
                let preview = preview_body_for_log(Some(&log_eval), &self.logging);
                // h2ck.me v1 T-5 — the cap check runs here. A
                // project that has already reached
                // `state.max_entries_per_project` fails the whole
                // step cleanly instead of silently growing the map.
                store.set(project, &eval_key, evaluated)?;
                ("set", log_key, None, preview)
            }
            StateOp::Delete { key, key_resolved } => {
                let eval_key =
                    self.evaluate_string(key_resolved.as_deref().unwrap_or(key.as_str()), context)?;
                let log_key = self.log_string(key, &eval_key, context);
                store.delete(project, &eval_key);
                ("delete", log_key, None, None)
            }
        };

        let mut extras = StepLogExtras::new().push("op", op).push("key", log_key);
        if let Some(hit) = hit {
            extras = extras.push("hit", hit);
        }
        if let Some(preview) = set_preview {
            extras = extras.push_preformatted("value", preview);
        }
        Ok(StepResult {
            next_step: self.step.next.clone(),
            log_extras: extras,
            ..StepResult::new()
        })
    }
}

impl StateStepExecutor {
    fn evaluate_string(&self, raw: &str, context: &ExecutionContext) -> Result<String> {
        let value = self
            .script_engine
            .evaluate(&Value::String(raw.to_string()), context)?;
        Ok(match value {
            Value::String(s) => s,
            other => other.to_string(),
        })
    }

    /// Issue #160 — render the log form of a key by evaluating `raw`
    /// through the script engine. JS template-literal evaluation keeps
    /// `[#NAME]` / `#{NAME}` as plain character sequences while
    /// `${runtime}` interpolations still resolve. Falls back to the
    /// already-computed `eval_fallback` when the raw form fails JS
    /// parse (e.g. a constant in a JS-identifier position).
    fn log_string(&self, raw: &str, eval_fallback: &str, context: &ExecutionContext) -> String {
        match self
            .script_engine
            .evaluate(&Value::String(raw.to_string()), context)
        {
            Ok(Value::String(s)) => s,
            Ok(other) => other.to_string(),
            Err(_) => eval_fallback.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::steps::{DslStep, StateOp};
    use serde_yaml_ng::Value as YamlValue;

    // Mirrors the loader path in src/dsl/parser.rs: raw YAML → YamlValue
    // → from_value into DslStep. The DslStep untagged enum wrapper is
    // what lets serde_yaml_ng accept single-key-map external tags for
    // StateOp; parsing directly into StateStep hits Value::Tagged
    // machinery and rejects plain maps.
    fn parse_state_op(yaml: &str) -> StateOp {
        let value: YamlValue = serde_yaml_ng::from_str(yaml).expect("parse YAML");
        let step: DslStep = serde_yaml_ng::from_value(value).expect("DslStep from_value");
        match step {
            DslStep::State(s) => s.state,
            other => panic!("expected DslStep::State, got {:?}", other),
        }
    }

    /// The canonical `delete:` YAML key deserializes into `StateOp::Delete`.
    #[test]
    fn state_delete_yaml_deserializes() {
        let op = parse_state_op("state:\n  delete:\n    key: k\n");
        assert!(matches!(op, StateOp::Delete { .. }));
    }

    /// The `remove:` alias deserializes into the same `StateOp::Delete`
    /// variant. Guards against a Serde behaviour change silently
    /// dropping the alias.
    #[test]
    fn state_remove_yaml_deserializes_as_delete_alias() {
        let op = parse_state_op("state:\n  remove:\n    key: k\n");
        assert!(
            matches!(op, StateOp::Delete { .. }),
            "`remove:` must be an alias for `delete:`; got a different variant"
        );
    }
}
