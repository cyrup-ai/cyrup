//! `ACP-306` — a launch's DEFAULT model never replaces the model a reopened session was left on.
//!
//! pi runs the restore before `findInitialModel` (`sdk.ts:213-243`), over a runtime that holds every
//! provider. cyrup's launch puts its default in `SessionConfig::model_pattern` and hands the builder
//! one provider, so a host that opens many sessions from one launch (ACP, `/resume`, `/reload`) used
//! to bring every reopened session back on the default.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cyrup_config::AuthStore;
use cyrup_core::{AssistantMessage, Content, Message, StopReason, Usage};
use cyrup_provider::faux::{FauxConfig, FauxModelDefinition, FauxProvider};
use cyrup_provider::unconfigured::UnconfiguredProvider;
use cyrup_provider::{CreateModelsOptions, Provider};
use cyrup_session::{NewSessionOpts, SessionLayout, SessionManager};
use tempfile::TempDir;

use crate::{AgentSession, ProviderResolver, SessionBuilder, SessionConfig, SessionTarget};

struct Builtins;

impl ProviderResolver for Builtins {
    fn resolve(&self, provider_id: &str) -> Result<Arc<dyn Provider>, String> {
        cyrup_provider::default_models(CreateModelsOptions {
            credentials: None,
            auth_context: None,
            catalog_overlay: None,
        })
        .get_provider(provider_id)
        .ok_or_else(|| format!("no built-in provider '{provider_id}'"))
    }
}

fn faux() -> Arc<dyn Provider> {
    Arc::new(FauxProvider::with_config(FauxConfig {
        models: vec![
            FauxModelDefinition::new("small"),
            FauxModelDefinition::new("large"),
        ],
        ..FauxConfig::default()
    }))
}

/// A real built-in model, and the provider that lists it.
const ELSEWHERE: &str = "anthropic";

fn elsewhere_model() -> String {
    let provider = Builtins.resolve(ELSEWHERE).unwrap();
    provider.models().first().unwrap().id.to_string()
}

struct Fixture {
    tmp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        for dir in ["project", "agent", "sessions"] {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        Self { tmp }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// A stored session whose person chose `provider/model` and got an answer from it.
    fn left_on(&self, provider: &str, model: &str) -> PathBuf {
        let cwd = self.at("project");
        let layout = SessionLayout::literal(self.at("sessions"), cwd.clone());
        let mut manager = SessionManager::create(&cwd, &layout, NewSessionOpts::default()).unwrap();
        manager
            .append_model_change(provider.into(), model.into())
            .unwrap();
        manager
            .append_message(Message::User {
                content: vec![Content::text("hi")],
                timestamp: 0,
            })
            .unwrap();
        manager
            .append_message(Message::Assistant(AssistantMessage {
                content: vec![Content::text("ok")],
                provider: provider.into(),
                model: model.into(),
                api: "openai-completions".into(),
                response_model: None,
                response_id: None,
                provider_thinking_level: None,
                thinking_level: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                deferred: None,
                error_message: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp: 0,
                duration_ms: None,
            }))
            .unwrap();
        manager.session_file().unwrap().to_path_buf()
    }

    /// Open `target` from a launch on `faux/small`; `is_default` says nobody asked for that model.
    async fn open(
        &self,
        target: SessionTarget,
        provider: Arc<dyn Provider>,
        pattern: Option<&str>,
        is_default: bool,
        signed_in: bool,
    ) -> AgentSession {
        let mut cfg = SessionConfig::new(self.at("project"), self.at("agent"));
        cfg.session_dir = Some(self.at("sessions"));
        cfg.trust_override = Some(true);
        cfg.target = target;
        cfg.model_pattern = pattern.map(str::to_string);
        cfg.model_pattern_is_default = is_default;
        let auth = Arc::new(AuthStore::at(self.at("agent").join("auth.json")));
        if signed_in {
            auth.set_runtime_api_key(ELSEWHERE.into(), "sk-test".to_string());
        }
        SessionBuilder::new(provider, cfg)
            .auth(auth)
            .provider_resolver(Arc::new(Builtins))
            .build()
            .await
            .expect("build")
    }
}

fn resume(path: &Path) -> SessionTarget {
    SessionTarget::Resume(path.to_path_buf())
}

fn model_of(session: &AgentSession) -> String {
    let model = session.model().expect("a model");
    format!("{}/{}", model.provider, model.model)
}

#[tokio::test]
async fn a_reopened_session_keeps_its_model_over_the_launch_default() {
    let fx = Fixture::new();
    let path = fx.left_on("faux", "large");
    let session = fx
        .open(resume(&path), faux(), Some("faux/small"), true, false)
        .await;
    assert_eq!(model_of(&session), "faux/large");
    assert_eq!(session.model_fallback_message(), None);
}

#[tokio::test]
async fn a_new_session_starts_on_the_launch_default() {
    let fx = Fixture::new();
    let session = fx
        .open(SessionTarget::New, faux(), Some("faux/large"), true, false)
        .await;
    assert_eq!(model_of(&session), "faux/large");
}

#[tokio::test]
async fn a_model_somebody_asked_for_wins_over_the_saved_one() {
    let fx = Fixture::new();
    let path = fx.left_on("faux", "large");
    let session = fx
        .open(resume(&path), faux(), Some("faux/small"), false, false)
        .await;
    assert_eq!(model_of(&session), "faux/small");
}

#[tokio::test]
async fn a_model_of_another_signed_in_provider_is_restored() {
    let fx = Fixture::new();
    let model = elsewhere_model();
    let path = fx.left_on(ELSEWHERE, &model);
    let session = fx
        .open(resume(&path), faux(), Some("faux/small"), true, true)
        .await;
    assert_eq!(model_of(&session), format!("{ELSEWHERE}/{model}"));
    assert_eq!(session.model_fallback_message(), None);
}

/// `cyrup --continue`: the launch names no model and holds no provider at all.
#[tokio::test]
async fn a_launch_without_a_provider_restores_the_saved_model() {
    let fx = Fixture::new();
    let model = elsewhere_model();
    let path = fx.left_on(ELSEWHERE, &model);
    let session = fx
        .open(
            resume(&path),
            Arc::new(UnconfiguredProvider::new()),
            None,
            false,
            true,
        )
        .await;
    assert_eq!(model_of(&session), format!("{ELSEWHERE}/{model}"));
}

#[tokio::test]
async fn a_saved_model_that_is_gone_falls_back_to_the_default_and_says_so() {
    let fx = Fixture::new();
    let path = fx.left_on("faux", "retired");
    let session = fx
        .open(resume(&path), faux(), Some("faux/large"), true, false)
        .await;
    assert_eq!(model_of(&session), "faux/large");
    assert_eq!(
        session.model_fallback_message(),
        Some("Could not restore model faux/retired. Using faux/large")
    );
}
