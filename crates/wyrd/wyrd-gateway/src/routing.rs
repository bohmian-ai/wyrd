//! Deterministic call planning: the requested target and its fallbacks.
//!
//! Planning is pure. Every candidate is one `<deployment>/<model>` address
//! naming exactly one configured deployment. The requested address comes
//! first, followed by the first defined fallback source — request override,
//! exact `Model` rule, `Operation` rule, then `Global` — without merging
//! rules. Candidates equal to the requested address or already listed are
//! skipped, and a candidate whose deployment is missing, does not serve the
//! operation, or does not permit the model is dropped; a deployment whose
//! adapter cannot represent the request body is dropped later by
//! [`CallPlan::retain_representable`].

use skald_spec::ProviderName;
use wyrd_spec::gateway::{
    FallbackScope, GatewayCallId, GatewayFallbackOverride, GatewayOperation, ModelRef,
};
use wyrd_spec::ids::ProviderDeploymentName;

use crate::adapter::{check, represent};
use crate::protocols::openai::media::MediaRequest;
use crate::protocols::openai::{self, responses};
use crate::protocols::{IngressDialect, UnsupportedRequest, Wire};
use crate::request::RequestJson;
use crate::snapshot::{GatewayTenantSnapshot, PreparedDeployment};

/// One address the call may use and the deployment it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedCandidate {
    /// Exact deployment/model address.
    pub model: ModelRef,
    /// The deployment the address names, as the admitted snapshot prepared it.
    pub deployment: PreparedDeployment,
}

/// Immutable ordered candidates for one admitted call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallPlan {
    /// Logical call identity.
    pub call_id: GatewayCallId,
    /// Requested operation.
    pub operation: GatewayOperation,
    /// Address the caller asked for.
    pub requested: ModelRef,
    /// Candidates in attempt order; the requested address first when its
    /// deployment can serve it.
    pub candidates: Vec<PlannedCandidate>,
}

impl CallPlan {
    /// Plans `requested` plus its fallback candidates over `snapshot`.
    ///
    /// `fallback` is the caller's validated per-request override; when present
    /// it replaces every tenant rule.
    #[must_use]
    pub fn new(
        snapshot: &GatewayTenantSnapshot,
        call_id: GatewayCallId,
        operation: GatewayOperation,
        requested: ModelRef,
        fallback: Option<&GatewayFallbackOverride>,
    ) -> Self {
        let rules = &snapshot.fallback.rules;
        let fallback = match fallback {
            Some(value) => value.candidates.as_slice(),
            None => rules
                .iter()
                .find(|rule| matches!(&rule.scope, FallbackScope::Model { model } if *model == requested))
                .or_else(|| {
                    rules.iter().find(|rule| {
                        matches!(rule.scope, FallbackScope::Operation { operation: op } if op == operation)
                    })
                })
                .or_else(|| {
                    rules
                        .iter()
                        .find(|rule| matches!(rule.scope, FallbackScope::Global))
                })
                .map(|rule| rule.candidates.as_slice())
                .unwrap_or_default(),
        };

        let mut models: Vec<&ModelRef> = vec![&requested];
        for model in fallback {
            if !models.contains(&model) {
                models.push(model);
            }
        }
        let candidates = models
            .into_iter()
            .filter_map(|model| {
                snapshot
                    .deployment(&model.deployment)
                    .filter(|deployment| {
                        deployment.serves(operation) && deployment.permits(&model.model)
                    })
                    .map(|deployment| PlannedCandidate {
                        model: model.clone(),
                        deployment: deployment.clone(),
                    })
            })
            .collect();
        Self {
            call_id,
            operation,
            requested,
            candidates,
        }
    }

    /// Restricts the plan to the requested address on exactly `deployment`.
    ///
    /// A call that continues provider-held state, such as a batch or its files,
    /// must reach the deployment holding that state, so fallback candidates are
    /// dropped. The plan is empty when the requested address no longer names
    /// `deployment` or it no longer serves the operation.
    pub fn pin(&mut self, deployment: &ProviderDeploymentName) {
        let requested = &self.requested;
        self.candidates.retain(|candidate| {
            candidate.model == *requested && candidate.deployment.name == *deployment
        });
    }

    /// Keeps only candidates for which `keep` returns true, preserving order.
    pub fn retain(&mut self, mut keep: impl FnMut(&ModelRef) -> bool) {
        self.candidates.retain(|candidate| keep(&candidate.model));
    }

    /// Refuses an Agent call whose requested deployment's adapter is outside
    /// the initial-target compatibility matrix of its Prompt `provider`.
    ///
    /// `openai` and custom Prompts need an `openai` or `openai_compatible`
    /// adapter, `anthropic` an `anthropic`, `google` a `gemini`, `vertex` a
    /// `vertex`, and `jev` a `jev` adapter. Only the requested address is
    /// bound: fallback candidates keep ordinary conversion, and a plan whose
    /// requested deployment no longer serves the call is left to the
    /// unavailable-model refusal.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedRequest`] naming `model` when the requested
    /// deployment's adapter cannot serve a `provider` Prompt.
    pub fn require_compatible_initial(
        &self,
        provider: &ProviderName,
    ) -> Result<(), UnsupportedRequest> {
        let Some(initial) = self
            .candidates
            .iter()
            .find(|candidate| candidate.model == self.requested)
        else {
            return Ok(());
        };
        if initial.deployment.provider().answers_prompt(provider) {
            Ok(())
        } else {
            Err(UnsupportedRequest::new(
                "model",
                format!(
                    "deployment `{}` uses the {} adapter, which cannot serve a {provider} Prompt",
                    initial.deployment.name,
                    initial.deployment.provider_name()
                ),
            ))
        }
    }

    /// Drops candidates whose adapter cannot represent `body` in `ingress`
    /// with its `media` route and files.
    ///
    /// Runs before admission so an unrepresentable request never reaches a
    /// provider or consumes budget, while a request some candidate can carry
    /// still routes to it. A tool history no provider could follow is not a
    /// matter of representation: it refuses the call as [`Self::check_history`]
    /// describes instead of moving it to a fallback.
    ///
    /// A Responses body that refers to anything its provider holds is first
    /// [pinned](Self::pin) to the requested deployment: no other one has that
    /// state, so a fallback could only fail or answer without it.
    ///
    /// # Errors
    ///
    /// Returns the first [`UnsupportedRequest`] when no candidate can
    /// represent the request, or the malformed history's; the plan is then
    /// empty.
    pub fn retain_representable(
        &mut self,
        ingress: IngressDialect,
        stream: bool,
        body: &RequestJson,
        media: Option<&MediaRequest>,
    ) -> Result<(), UnsupportedRequest> {
        let operation = self.operation;
        // Without another candidate there is nothing to read the body for.
        if operation == GatewayOperation::Responses
            && self.candidates.iter().any(|c| c.model != self.requested)
            && responses::holds_state(body)
        {
            self.pin(&self.requested.deployment.clone());
        }
        // One verdict on the history serves every candidate.
        let represents = match self.check_history(ingress, body) {
            Ok(true) => represent,
            Ok(false) => check,
            Err(error) => {
                self.candidates.clear();
                return Err(error);
            }
        };
        let mut first = None;
        self.candidates.retain(|candidate| {
            match represents(
                ingress,
                operation,
                stream,
                body,
                &candidate.deployment,
                &candidate.model.model,
                media,
            ) {
                Ok(_) => true,
                Err(error) => {
                    first.get_or_insert(error);
                    false
                }
            }
        });
        match first {
            Some(error) if self.candidates.is_empty() => Err(error),
            _ => Ok(()),
        }
    }

    /// Checks the tool history of an `OpenAI` `body` that Anthropic or Google
    /// would translate before any native candidate sees it.
    ///
    /// Without it the translating candidate alone would drop out and the same
    /// malformed history would reach a later candidate. A plan that starts at a
    /// native `OpenAI` candidate is left to that provider's judgement, and one
    /// candidate to its own check, which applies the same rules. A valid
    /// history the translation cannot represent passes, so it still reaches a
    /// provider that can.
    ///
    /// Returns whether the history was checked, so that candidates need not
    /// check it again.
    ///
    /// # Errors
    ///
    /// Returns what [`openai::history`] returns.
    fn check_history(
        &self,
        ingress: IngressDialect,
        body: &RequestJson,
    ) -> Result<bool, UnsupportedRequest> {
        let translated = ingress == IngressDialect::OpenAi
            && self.candidates.len() > 1
            && self
                .candidates
                .iter()
                .map(|candidate| candidate.deployment.provider().protocol(self.operation))
                .take_while(|wire| !matches!(wire, Wire::OpenAi | Wire::OpenAiResponses))
                .any(Wire::translates_history);
        if translated {
            openai::history(self.operation, body)?;
        }
        Ok(translated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use wyrd_spec::gateway::{GatewayCapturePolicy, GatewayFallbackPolicy};

    /// Builds an OpenAI-compatible deployment `name` with optional model and
    /// capability lists.
    ///
    /// # Panics
    /// Panics when the fixture is not a valid deployment.
    fn deployment(
        name: &str,
        models: Option<&[&str]>,
        capabilities: Option<&[&str]>,
    ) -> PreparedDeployment {
        let mut value = json!({
            "name": name,
            "adapter": {"openai_compatible": {"base_url": "https://acme.example/v1"}},
            "auth": "none",
        });
        if let Some(models) = models {
            value["models"] = json!(models);
        }
        if let Some(capabilities) = capabilities {
            value["capabilities"] = json!(capabilities);
        }
        serde_json::from_value(value).expect("deployment decodes")
    }

    /// Builds a snapshot from deployments and a fallback policy document.
    fn snapshot(
        mut deployments: Vec<PreparedDeployment>,
        fallback: serde_json::Value,
    ) -> GatewayTenantSnapshot {
        deployments.sort_by(|a, b| a.name.cmp(&b.name));
        GatewayTenantSnapshot {
            deployments,
            credentials: Vec::new(),
            fallback: serde_json::from_value::<GatewayFallbackPolicy>(fallback).expect("fallback"),
            governance: wyrd_spec::gateway::GatewayGovernancePolicy::default(),
            capture: serde_json::from_value::<GatewayCapturePolicy>(
                json!({"mode": "disabled", "payload_fields": [], "version": 1}),
            )
            .expect("capture"),
            enforcement_prices: None,
        }
    }

    /// Parses an address.
    ///
    /// # Panics
    /// Panics when `value` is not an address.
    fn model(value: &str) -> ModelRef {
        ModelRef::from_projection(value).expect("model")
    }

    /// Candidate addresses of a plan.
    fn models(plan: &CallPlan) -> Vec<String> {
        plan.candidates
            .iter()
            .map(|c| c.model.to_string())
            .collect()
    }

    /// Plans a chat call for `requested` with no override.
    fn chat(snap: &GatewayTenantSnapshot, requested: &str) -> CallPlan {
        CallPlan::new(
            snap,
            GatewayCallId::new_v7(),
            GatewayOperation::ChatCompletions,
            model(requested),
            None,
        )
    }

    /// The deployment prefix selects exactly one target: two same-adapter
    /// deployments stay independent, an unrestricted deployment accepts any
    /// model suffix including slashes, an allowlist and capability set
    /// narrow it, and a missing deployment plans nothing.
    ///
    /// # Panics
    ///
    /// Panics when a plan names another deployment or keeps a target its
    /// deployment does not permit.
    #[test]
    fn named_target_and_allowlist_resolution() {
        let snap = snapshot(
            vec![
                deployment("primary", None, None),
                deployment("dedicated", Some(&["gpt-4o"]), Some(&["chat_completions"])),
            ],
            json!({"rules": []}),
        );
        let primary = chat(&snap, "primary/org/model-v3");
        assert_eq!(models(&primary), ["primary/org/model-v3"]);
        assert_eq!(primary.candidates[0].deployment.name.as_str(), "primary");
        assert_eq!(primary.candidates[0].model.model.as_str(), "org/model-v3");
        let dedicated = chat(&snap, "dedicated/gpt-4o");
        assert_eq!(
            dedicated.candidates[0].deployment.name.as_str(),
            "dedicated"
        );
        assert!(
            chat(&snap, "dedicated/gpt-4.1").candidates.is_empty(),
            "an allowlist refuses an unlisted model"
        );
        assert!(chat(&snap, "missing/gpt-4o").candidates.is_empty());
        assert!(
            CallPlan::new(
                &snap,
                GatewayCallId::new_v7(),
                GatewayOperation::Embeddings,
                model("dedicated/gpt-4o"),
                None,
            )
            .candidates
            .is_empty(),
            "declared capabilities narrow the adapter's operations"
        );
        assert_eq!(
            models(&CallPlan::new(
                &snap,
                GatewayCallId::new_v7(),
                GatewayOperation::Embeddings,
                model("primary/text-embedding-3-small"),
                None,
            )),
            ["primary/text-embedding-3-small"],
            "omitted capabilities permit every adapter operation"
        );
    }

    /// An Agent's requested deployment must use an adapter its Prompt
    /// provider is compatible with, whatever the deployment is named, while
    /// an incompatible fallback candidate and a missing requested deployment
    /// are left to ordinary routing.
    ///
    /// # Panics
    ///
    /// Panics when a compatible pair is refused or an incompatible one is
    /// admitted.
    #[test]
    fn agent_initial_target_follows_the_prompt_provider_matrix() {
        let native = |name: &str, adapter: Value| -> PreparedDeployment {
            serde_json::from_value(json!({"name": name, "adapter": adapter, "auth": "none"}))
                .expect("deployment decodes")
        };
        let snap = snapshot(
            vec![
                native("openai", json!("openai")),
                deployment("compat", None, None),
                native("claude", json!("anthropic")),
                native("vertex", json!("gemini")),
                native(
                    "gcp",
                    json!({"vertex": {"project": "acme", "location": "us-central1"}}),
                ),
                native("judge", json!("jev")),
                native("deepseek", json!("deepseek")),
                native("grok", json!("grok")),
                native("mistral", json!("mistral")),
                native("meta", json!("meta")),
            ],
            json!({"rules": [{"scope": "global", "candidates": [model("claude/m")]}]}),
        );
        let provider = |name: &str| name.parse::<ProviderName>().expect("provider");
        for (prompt, deployment, compatible) in [
            ("openai", "openai", true),
            ("openai", "compat", true),
            ("local", "compat", true),
            ("anthropic", "claude", true),
            ("google", "vertex", true),
            ("vertex", "gcp", true),
            ("jev", "judge", true),
            ("openai", "claude", false),
            ("openai", "gcp", false),
            ("google", "gcp", false),
            ("vertex", "vertex", false),
            ("anthropic", "openai", false),
            ("jev", "openai", false),
            ("openai", "deepseek", false),
            ("deepseek", "deepseek", false),
            ("openai", "grok", false),
            ("grok", "grok", false),
            ("openai", "mistral", false),
            ("mistral", "mistral", false),
            ("openai", "meta", false),
            ("meta", "meta", false),
        ] {
            let requested = format!("{deployment}/m");
            let plan = if deployment == "grok" {
                let (call, operation) = (GatewayCallId::new_v7(), GatewayOperation::Responses);
                CallPlan::new(&snap, call, operation, model(&requested), None)
            } else {
                chat(&snap, &requested)
            };
            let outcome = plan.require_compatible_initial(&provider(prompt));
            assert_eq!(outcome.is_ok(), compatible, "{prompt} -> {deployment}");
            if let Err(error) = outcome {
                assert_eq!(error.field, "model");
            }
        }
        assert!(
            chat(&snap, "missing/m")
                .require_compatible_initial(&provider("openai"))
                .is_ok(),
            "a missing requested deployment is the unavailable-model refusal"
        );
    }

    /// Override, exact model, operation, and global rules apply in that
    /// precedence without merging; the requested address and duplicates are
    /// skipped and incapable candidates are dropped.
    ///
    /// # Panics
    /// Panics when a fixture is invalid or the plan holds other candidates.
    #[test]
    fn fallback_precedence_is_first_defined_without_merging() {
        let chat_only = Some(&["chat_completions"][..]);
        let snap = snapshot(
            vec![
                deployment("dep-a", None, chat_only),
                deployment("dep-b", None, chat_only),
                deployment("dep-c", None, chat_only),
                deployment("dep-d", None, chat_only),
                deployment("dep-e", None, Some(&["embeddings"])),
            ],
            json!({"rules": [
                {"scope": "global", "candidates": [model("dep-a/a"), model("dep-d/d")]},
                {"scope": {"operation": {"operation": "chat_completions"}}, "candidates": [model("dep-c/c"), model("dep-e/e")]},
                {"scope": {"model": {"model": model("dep-a/a")}}, "candidates": [model("dep-b/b")]},
            ]}),
        );
        let call = GatewayCallId::new_v7();
        let chat = GatewayOperation::ChatCompletions;
        let plan = |requested: &str, fallback: Option<GatewayFallbackOverride>| {
            CallPlan::new(&snap, call, chat, model(requested), fallback.as_ref())
        };

        let over: GatewayFallbackOverride =
            serde_json::from_value(json!({"candidates": [model("dep-d/d"), model("dep-c/c")]}))
                .expect("override");
        assert_eq!(
            models(&plan("dep-a/a", Some(over))),
            ["dep-a/a", "dep-d/d", "dep-c/c"]
        );
        assert_eq!(models(&plan("dep-a/a", None)), ["dep-a/a", "dep-b/b"]);
        assert_eq!(
            models(&plan("dep-b/b", None)),
            ["dep-b/b", "dep-c/c"],
            "operation rule wins over global; incapable dep-e is dropped"
        );
        assert!(
            CallPlan::new(
                &snap,
                call,
                GatewayOperation::Embeddings,
                model("dep-d/d"),
                None
            )
            .candidates
            .is_empty(),
            "an incapable requested address and incapable global candidates are dropped"
        );
    }

    /// Pinning keeps only the requested address on the named deployment,
    /// dropping fallback candidates, and empties the plan for another name.
    ///
    /// # Panics
    ///
    /// Panics when a pinned plan keeps another deployment or address.
    #[test]
    fn pin_keeps_only_the_requested_address_on_its_deployment() {
        let snap = snapshot(
            vec![
                deployment("dep-a", None, None),
                deployment("dep-b", None, None),
            ],
            json!({"rules": [{"scope": "global", "candidates": [model("dep-b/m")]}]}),
        );
        let plan = || {
            CallPlan::new(
                &snap,
                GatewayCallId::new_v7(),
                GatewayOperation::Batches,
                model("dep-a/m"),
                None,
            )
        };
        let name = |value: &str| ProviderDeploymentName::new(value).expect("name");
        let mut pinned = plan();
        assert_eq!(models(&pinned), ["dep-a/m", "dep-b/m"]);
        pinned.pin(&name("dep-a"));
        assert_eq!(models(&pinned), ["dep-a/m"]);
        let mut fallback = plan();
        fallback.pin(&name("dep-b"));
        assert!(
            fallback.candidates.is_empty(),
            "a fallback deployment is not the pin"
        );
    }

    /// Fallback stays within the protocol by capability and representability
    /// alone: a `systemone` question keeps only deployments serving that
    /// operation, and an ordinary chat body drops every Jev deployment because
    /// the Jev adapter cannot represent it.
    ///
    /// # Panics
    ///
    /// Panics when a plan keeps a candidate that cannot carry the request.
    #[test]
    fn fallback_keeps_only_capable_and_representable_candidates() {
        let jev = |name: &str| -> PreparedDeployment {
            serde_json::from_value(json!({
                "name": name,
                "adapter": "jev",
                "auth": {"bearer": {"credential": "jev-key"}},
            }))
            .expect("jev deployment decodes")
        };
        let snap = snapshot(
            vec![jev("jev-a"), jev("jev-b"), deployment("chat", None, None)],
            json!({"rules": [{"scope": "global", "candidates": [
                model("jev-a/jev-latest"), model("jev-b/jev-preview"), model("chat/gpt-4o"),
            ]}]}),
        );
        let call = GatewayCallId::new_v7();
        assert_eq!(
            models(&CallPlan::new(
                &snap,
                call,
                GatewayOperation::SystemOne,
                model("jev-b/jev-preview"),
                None
            )),
            ["jev-b/jev-preview", "jev-a/jev-latest"],
            "only systemone-capable deployments answer a Jev question"
        );
        let mut chat = CallPlan::new(
            &snap,
            call,
            GatewayOperation::ChatCompletions,
            model("chat/gpt-4o"),
            None,
        );
        chat.retain_representable(
            IngressDialect::OpenAi,
            false,
            &RequestJson::from(
                json!({"model": "chat/gpt-4o", "messages": [{"role": "user", "content": "hi"}]}),
            ),
            None,
        )
        .expect("ordinary chat is representable");
        assert_eq!(
            models(&chat),
            ["chat/gpt-4o"],
            "an ordinary chat body is not a Jev request"
        );
    }

    /// A schema constraint a translation would weaken excludes that candidate:
    /// the call moves only to one that keeps it, and with none left it is refused
    /// by the constraint. A schema every candidate keeps excludes none.
    ///
    /// # Panics
    ///
    /// Panics when a plan keeps a weaker candidate or drops an exact one.
    #[test]
    fn a_schema_never_moves_to_a_weaker_candidate() {
        let native = |name: &str, adapter: &str| -> PreparedDeployment {
            serde_json::from_value(json!({"name": name, "adapter": adapter, "auth": "none"}))
                .expect("deployment decodes")
        };
        let snap = snapshot(
            vec![
                native("claude", "anthropic"),
                native("gemini", "gemini"),
                native("openai", "openai"),
            ],
            json!({"rules": []}),
        );
        let (claude, sibling, gemini, openai) = (
            "claude/claude-sonnet-4-6",
            "claude/claude-sonnet-5",
            "gemini/gemini-3.5-flash",
            "openai/gpt-5.4",
        );
        let retained = |code: Value, fallbacks: &[&str]| {
            let candidates: Vec<_> = fallbacks.iter().map(|address| model(address)).collect();
            let fallback: GatewayFallbackOverride =
                serde_json::from_value(json!({"candidates": candidates})).expect("override");
            let mut plan = CallPlan::new(
                &snap,
                GatewayCallId::new_v7(),
                GatewayOperation::ChatCompletions,
                model(claude),
                Some(&fallback),
            );
            let body = RequestJson::from(json!({
                "model": "m", "max_completion_tokens": 8,
                "messages": [{"role": "user", "content": "hi"}],
                "response_format": {"type": "json_schema", "json_schema": {"name": "s", "schema": {
                    "type": "object", "properties": {"code": code},
                    "required": ["code"], "additionalProperties": false,
                }}},
            }));
            let kept = plan.retain_representable(IngressDialect::OpenAi, false, &body, None);
            (kept.map_err(|error| error.field), models(&plan))
        };
        let all = [sibling, gemini, openai];
        let plain = json!({"type": "string", "enum": ["a"]});
        assert_eq!(
            retained(plain, &all),
            (
                Ok(()),
                [claude, sibling, gemini, openai]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
        for (keyword, code) in [
            ("minLength", json!({"type": "string", "minLength": 4})),
            ("oneOf", json!({"oneOf": [{"type": "string"}]})),
            (
                "anyOf",
                json!({"type": "string", "anyOf": [{"enum": ["a"]}]}),
            ),
        ] {
            assert_eq!(
                retained(code.clone(), &all),
                (Ok(()), vec![openai.to_owned()])
            );
            let field = format!("response_format.json_schema.schema.properties.code.{keyword}");
            assert_eq!(retained(code, &[sibling, gemini]), (Err(field), Vec::new()));
        }
    }

    /// A Responses call tied to its provider account stays on the
    /// requested deployment: it loses every fallback, and a target that cannot
    /// continue it refuses the call instead of passing it on. A portable
    /// call keeps the fallbacks that can serve it, and a history no provider
    /// could follow refuses the call instead of moving to one.
    ///
    /// # Panics
    ///
    /// Panics when a plan keeps another candidate or refuses otherwise.
    #[test]
    fn provider_held_responses_state_stays_on_its_deployment() {
        let anthropic = serde_json::from_value(json!({
            "name": "claude",
            "adapter": "anthropic",
            "auth": {"api_key_header": {"header": "x-api-key", "credential": "key"}},
        }))
        .expect("anthropic deployment decodes");
        let claude = "claude/claude-sonnet-4-6";
        let snap = snapshot(
            vec![
                anthropic,
                deployment("chat", None, None),
                deployment("other", None, None),
            ],
            json!({"rules": [{"scope": "global", "candidates": [
                model(claude), model("chat/gpt-4o"), model("other/gpt-4o"),
            ]}]}),
        );
        let retained = |requested: &str, extra: Value| {
            let mut body =
                json!({"model": "m", "input": "hi", "max_output_tokens": 8, "store": false});
            body.as_object_mut()
                .expect("object")
                .extend(extra.as_object().expect("object").clone());
            let mut plan = CallPlan::new(
                &snap,
                GatewayCallId::new_v7(),
                GatewayOperation::Responses,
                model(requested),
                None,
            );
            let body = RequestJson::from(body);
            let kept = plan.retain_representable(IngressDialect::OpenAi, false, &body, None);
            (kept.map_err(|error| error.field), models(&plan))
        };
        let native = ["chat/gpt-4o", "other/gpt-4o"].map(str::to_owned);
        for (member, value) in [
            ("previous_response_id", json!("resp_1")),
            ("conversation", json!("conv_1")),
            ("prompt", json!({"id": "pmpt_1"})),
        ] {
            let state = json!({ member: value });
            assert_eq!(
                retained("chat/gpt-4o", state.clone()),
                (Ok(()), vec![native[0].clone()])
            );
            assert_eq!(retained(claude, state), (Err(member.to_owned()), vec![]));
        }
        let (held, free) = referring_bodies();
        for state in held {
            let kept = retained("chat/gpt-4o", state.clone());
            assert_eq!(kept, (Ok(()), vec![native[0].clone()]), "{state}");
            assert_eq!(retained(claude, state.clone()).1, [""; 0], "{state}");
        }
        for held_by_none in free {
            let (_, kept) = retained("chat/gpt-4o", held_by_none.clone());
            assert!(kept.contains(&native[1]), "{held_by_none}: {kept:?}");
        }
        let (kept, candidates) = retained("chat/gpt-4o", json!({"previous_response_id": null}));
        assert_eq!((kept, candidates.len()), (Ok(()), 3));
        assert_eq!(
            retained(claude, json!({"store": true})),
            (Ok(()), native.to_vec()),
            "a stored call never reaches Anthropic"
        );
        let orphan =
            json!({"input": [{"type": "function_call_output", "call_id": "a", "output": ""}]});
        assert_eq!(
            retained(claude, orphan.clone()),
            (Err("input[0].call_id".to_owned()), vec![])
        );
        assert_eq!(retained("chat/gpt-4o", orphan).1, native);
    }

    /// Members of Responses bodies only one account can serve, and of similar
    /// bodies any account can.
    fn referring_bodies() -> (Vec<Value>, Vec<Value>) {
        let file = json!({"type": "input_file", "file_id": "file_1"});
        let output = |parts: Value| json!({"input": [{"type": "function_call", "id": "fc_1", "call_id": "a", "name": "w", "arguments": "{}"}, {"type": "function_call_output", "call_id": "a", "output": parts}]});
        let replay = |item: Value| json!({"input": [item, {"role": "user", "content": "hi"}]});
        let called_by = |caller: Value| json!({"input": [{"type": "function_call", "call_id": "a", "name": "w", "arguments": "{}", "caller": caller}, {"type": "function_call_output", "call_id": "a", "output": "3 C", "caller": caller}]});
        let allowed = |tool: Value| json!({"tool_choice": {"type": "allowed_tools", "mode": "auto", "tools": [tool]}});
        let held_names = json!({"file_id": "a", "vector_store_ids": ["a"], "tunnel_id": "a"});
        let tool = |tool: Value| json!({"tools": [tool]});
        let held = vec![
            json!({"input": [file]}),
            json!({"input": [{"role": "user", "content": [file]}]}),
            json!({"input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "a \"b\""}, file]}]}),
            output(json!([file])),
            replay(json!({"type": "reasoning", "summary": []})),
            replay(json!({"type": "reasoning", "summary": [], "id": "rs_1"})),
            replay(json!({"type": "reasoning", "summary": [], "encrypted_content": "gAAA"})),
            replay(
                json!({"type": "reasoning", "summary": [], "id": "rs_1", "encrypted_content": "gAAA"}),
            ),
            replay(json!({"type": "reasoning", "summary": [], "encrypted_content": ""})),
            replay(json!({"type": "item_reference", "id": "msg_1"})),
            replay(json!({"id": "msg_1"})),
            replay(json!({"type": null, "id": "msg_1"})),
            replay(json!({"type": "compaction", "encrypted_content": "gAAA"})),
            replay(json!({"type": "compaction", "id": "cmp_1", "encrypted_content": "gAAA"})),
            called_by(json!({"type": "program", "caller_id": "prog_1"})),
            allowed(json!({"type": "file_search", "vector_store_ids": ["vs_1"]})),
            allowed(
                json!({"type": "shell", "environment": {"type": "container_reference", "container_id": "cntr_1"}}),
            ),
            allowed(
                json!({"type": "shell", "environment": {"type": "container_auto", "skills": [{"type": "skill_reference", "skill_id": "skill_1"}]}}),
            ),
            tool(json!({"type": "file_search", "vector_store_ids": ["vs_1"]})),
            tool(json!({"type": "code_interpreter", "container": "cntr_1"})),
            tool(
                json!({"type": "code_interpreter", "container": {"type": "auto", "file_ids": ["file_1"]}}),
            ),
            tool(json!({"type": "image_generation", "input_image_mask": {"file_id": "file_1"}})),
            tool(
                json!({"type": "mcp", "server_label": "s", "server_url": "", "tunnel_id": "tunnel_1"}),
            ),
            json!({"input": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "a", "annotations": [{"type": "file_citation", "file_id": "file_1"}]}]}]}),
            json!({"prompt_cache_options": {"comparison_response_id": "resp_1"}}),
        ];
        let free = vec![
            json!({"input": [{"role": "user", "content": "file_id"}]}),
            json!({"input": [{"role": "user", "id": "msg_1", "content": "hi"}]}),
            output(json!([{"type": "input_text", "text": "3 C"}])),
            called_by(json!({"type": "direct"})),
            allowed(json!({"type": "function", "name": "w"})),
            json!({"reasoning": {"effort": "low"}, "include": ["reasoning.encrypted_content"]}),
            json!({"store": true}),
            tool(json!({"type": "file_search", "vector_store_ids": []})),
            tool(
                json!({"type": "code_interpreter", "container": {"type": "auto", "file_ids": []}}),
            ),
            tool(json!({"type": "image_generation", "input_image_mask": {"image_url": "data:"}})),
            tool(
                json!({"type": "function", "name": "w", "parameters": {"properties": held_names}, "output_schema": {"properties": held_names}}),
            ),
            tool(
                json!({"type": "namespace", "name": "n", "description": "d", "tools": [{"type": "function", "name": "w", "parameters": {"properties": held_names}, "output_schema": {"properties": held_names}}]}),
            ),
            tool(
                json!({"type": "mcp", "server_label": "s", "server_url": "", "headers": held_names}),
            ),
            json!({"prompt_cache_options": {"mode": "explicit"}}),
        ];
        (held, free)
    }

    /// Turns no provider could follow, with the message and member at fault
    /// counted from the turn's own start.
    fn malformed_turns() -> Vec<(Vec<Value>, usize, &'static str)> {
        let call = |arguments: &str| json!({"id": "a", "type": "function", "function": {"name": "w", "arguments": arguments}});
        let asked =
            |call: Value| json!({"role": "assistant", "content": null, "tool_calls": [call]});
        let answer =
            |content: Value| json!({"role": "tool", "tool_call_id": "a", "content": content});
        let image = json!({"type": "image_url", "image_url": {"url": "https://x.example/a.png"}});
        let mixed = json!([{"type": "text", "text": "3 C"}, image]);
        let valid = asked(call("{}"));
        let result = answer(json!("3 C"));
        let stray = json!({"role": "user", "content": "go", "tool_call_id": "stray"});
        let positional = json!({"id": "a", "type": "function", "function": ["w", "{}"]});
        let mut pictured = valid.clone();
        pictured["content"] = json!([image]);
        let refusal = json!({"type": "refusal", "refusal": "no"});
        let text = json!({"type": "text", "text": "a"});
        let said = |content: Value| vec![json!({"role": "assistant", "content": content})];
        vec![
            (vec![json!({"role": "assistant"})], 0, "content"),
            (said(Value::Null), 0, "content"),
            (said(json!([text, refusal])), 0, "content[1]"),
            (said(json!([refusal, refusal])), 0, "content[1]"),
            (
                vec![json!({"role": "assistant", "content": "", "tool_calls": []})],
                0,
                "tool_calls",
            ),
            (
                vec![json!({"role": "assistant", "content": [image], "tool_calls": []})],
                0,
                "content[0]",
            ),
            (vec![pictured, result.clone()], 0, "content[0]"),
            (vec![valid.clone(), answer(mixed)], 1, "content[1]"),
            (vec![valid.clone(), answer(Value::Null)], 1, "content"),
            (vec![valid.clone(), answer(json!(42))], 1, "content"),
            (vec![valid.clone()], 0, "tool_calls"),
            (
                vec![valid.clone(), result.clone(), result.clone()],
                2,
                "tool_call_id",
            ),
            (
                vec![valid.clone(), result.clone(), valid.clone(), result.clone()],
                2,
                "tool_calls",
            ),
            (vec![valid, result.clone(), stray], 2, "tool_call_id"),
            (
                vec![asked(call("{\"city\":")), result.clone()],
                0,
                "tool_calls",
            ),
            (vec![asked(positional), result], 0, "tool_calls"),
        ]
    }

    /// A history no provider could follow refuses the whole call when Anthropic
    /// or Google would translate it, whatever valid native-only turn stands before or
    /// after the fault and even for a model it cannot stream tools on. A valid
    /// history Anthropic cannot represent still reaches the native fallback, and
    /// a call that starts at the native provider is left to it.
    ///
    /// # Panics
    ///
    /// Panics when a malformed history keeps a candidate or a valid one loses
    /// the native fallback.
    #[test]
    fn malformed_tool_history_never_moves_to_a_native_fallback() {
        let anthropic: PreparedDeployment = serde_json::from_value(json!({
            "name": "claude",
            "adapter": "anthropic",
            "auth": {"api_key_header": {"header": "x-api-key", "credential": "key"}},
        }))
        .expect("anthropic deployment decodes");
        let gemini: PreparedDeployment = serde_json::from_value(json!({
            "name": "google",
            "adapter": "gemini",
            "auth": {"api_key_header": {"header": "x-goog-api-key", "credential": "key"}},
        }))
        .expect("gemini deployment decodes");
        let snap = snapshot(
            vec![anthropic, gemini, deployment("chat", None, None)],
            json!({"rules": [{"scope": "global", "candidates": [
                model("claude/claude-sonnet-4-6"), model("chat/gpt-4o"),
            ]}]}),
        );
        let retained = |requested: &str, messages: &[Value]| {
            let body = RequestJson::from(json!({
                "model": "m", "max_completion_tokens": 8, "stream": true, "messages": messages,
                "tools": [{"type": "function", "function": {"name": "w"}}],
            }));
            let mut plan = chat(&snap, requested);
            let kept = plan.retain_representable(IngressDialect::OpenAi, true, &body, None);
            (kept.map_err(|error| error.field), models(&plan))
        };
        let (verified, unverified) = ("claude/claude-sonnet-4-6", "claude/claude-sonnet-5");
        let user = json!({"role": "user", "content": "hi"});
        let custom = [
            user.clone(),
            json!({"role": "assistant", "tool_calls": [{"id": "c", "type": "custom", "custom": {"name": "w", "input": "free text"}}]}),
            json!({"role": "tool", "tool_call_id": "c", "content": ""}),
        ];
        for (turn, message, member) in malformed_turns() {
            for (messages, start) in [
                ([&[user.clone()][..], &turn].concat(), 1),
                ([&custom[..], &turn].concat(), 3),
                ([&[user.clone()][..], &turn, &custom].concat(), 1),
            ] {
                let field = format!("messages[{}].{member}", start + message);
                for requested in [verified, unverified, "google/gemini-3.5-flash"] {
                    let refused = (Err(field.clone()), Vec::new());
                    assert_eq!(retained(requested, &messages), refused, "{messages:?}");
                }
                let native = (Ok(()), vec!["chat/gpt-4o".to_owned()]);
                assert_eq!(retained("chat/gpt-4o", &messages), native);
            }
        }
        for requested in [verified, unverified] {
            assert_eq!(
                retained(requested, std::slice::from_ref(&user)).1,
                [verified, "chat/gpt-4o"]
            );
            let text = json!({"type": "text", "text": "a"});
            let spoken = [
                user.clone(),
                json!({"role": "assistant", "content": [text, text]}),
            ];
            assert_eq!(retained(requested, &spoken).1, [verified, "chat/gpt-4o"]);
            let image =
                json!([{"type": "image_url", "image_url": {"url": "https://x.example/a.png"}}]);
            let pictured = [json!({"role": "user", "content": image})];
            let refused = [
                user.clone(),
                json!({"role": "assistant", "content": [{"type": "refusal", "refusal": "no"}]}),
            ];
            for native_only in [&custom[..], &pictured, &refused] {
                assert_eq!(retained(requested, native_only).1, ["chat/gpt-4o"]);
            }
        }
    }
}
