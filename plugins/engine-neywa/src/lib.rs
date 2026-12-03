//! The Neywa Labs engine for tx-core: local MLX models, served by Nativ or `mlx_vlm server`,
//! driven by Claude Code. Neywa ships a model server and no terminal agent of its own; the
//! server speaks the Anthropic Messages API, so the agent is `claude` pointed at it.
//!
//! Everything about the launch is the Claude engine's ([`ClaudeAdapter`]): the command line, the
//! hooks, the conversation, the archive. What `tx harness` reports about Claude Code (its tools,
//! what it carries, its warnings) is left to `engine-claude`, which would say the same twice.
//! This adapter adds what makes it local:
//!
//! - the environment that sends every request of the session to the server
//!   ([`BASE_URL_VARIABLE`], [`AUTH_TOKEN_VARIABLE`], an empty [`API_KEY_VARIABLE`]) and names
//!   the model for every role Claude Code picks one for ([`MODEL_VARIABLES`]), so a background
//!   request never asks the server for a Claude model;
//! - `prepare` asks the server for its models before every launch and refuses one it does not
//!   list: the server answers an unknown model by unloading the one it holds.
//!
//! Engine data, under `ext.neywa` of the record, is the Claude engine's data plus the server:
//!
//! ```json
//! {"conversation_id": "5f0c…", "transcript_path": "/Users/w/.claude/projects/-Users-w-…/5f0c….jsonl",
//!  "model": "mlx-community/Qwen3.5-4B-MLX-4bit", "effort": "high", "base_url": "http://127.0.0.1:8080"}
//! ```
//!
//! `base_url` is a launch option next to the Claude engine's (`model`, `effort`, `command`,
//! `args`): `configure` records it at creation, from the option, else this plugin's `base_url`
//! setting. A respawn and a fork read it from the record, so they reach the same server whatever
//! the setting says by then.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;
use serde_json::Value;
use tx_core::engine::{EngineTools, ToolsRequest};
use tx_core::{
    Agent, EngineError, EngineKind, Input, LaunchPlan, LaunchRequest, LlmEngine, LlmEngineChange,
    LlmEngineHook, LlmEngineState, engine_data,
};
use tx_engine_claude::{ClaudeAdapter, MODEL_KEY};

pub const KIND: EngineKind = EngineKind::NEYWA;
/// The `ext` key this engine owns.
pub const EXT_KEY: &str = "neywa";
/// The key of the engine data, and the launch option, naming the model server.
pub const BASE_URL_KEY: &str = "base_url";
/// Where Nativ serves unless told otherwise.
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8080";
/// The key Nativ writes into the tool configurations it generates; the server asks for none.
pub const DEFAULT_API_KEY: &str = "nativ";
pub const CURL_BIN: &str = "curl";
/// Seconds the server has to list its models before a launch is refused.
pub const SERVER_TIMEOUT_SECONDS: &str = "5";
pub const BASE_URL_VARIABLE: &str = "ANTHROPIC_BASE_URL";
pub const AUTH_TOKEN_VARIABLE: &str = "ANTHROPIC_AUTH_TOKEN";
/// Set empty: an API key of the operator's own would otherwise be sent to the server.
pub const API_KEY_VARIABLE: &str = "ANTHROPIC_API_KEY";
/// Every variable Claude Code reads a model id from: the session's own, and the ones behind its
/// `opus`, `sonnet` and `haiku` names (background requests, subagents).
pub const MODEL_VARIABLES: [&str; 5] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
];

/// This plugin's settings in `config.yaml` (`plugins.engine-neywa.settings`); an unknown key is
/// refused.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    /// The model server of an agent created without `--option base_url=URL`.
    pub base_url: String,
    /// Sent to the server as the bearer token.
    pub api_key: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            api_key: DEFAULT_API_KEY.to_owned(),
        }
    }
}

/// Claude Code against a Neywa model server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NeywaAdapter {
    pub claude: ClaudeAdapter,
    pub settings: Settings,
}

impl NeywaAdapter {
    pub fn new(claude: ClaudeAdapter, settings: Settings) -> Self {
        Self { claude, settings }
    }

    /// `session` as the Claude engine reads it: this engine's data under the Claude engine's
    /// key. The Claude engine keeps the keys it does not know, so `base_url` comes back in
    /// every data object it returns.
    fn as_claude(&self, session: &Agent) -> Agent {
        let mut session = session.clone();
        session.ext.insert(
            self.claude.ext_key().to_owned(),
            engine_data(self, &session).clone(),
        );
        session
    }

    /// `plan` with the environment that keeps the session on the server and model its record
    /// names.
    fn local(&self, session: &Agent, plan: LaunchPlan) -> LaunchPlan {
        let data = engine_data(self, session);
        let plan = plan
            .env(BASE_URL_VARIABLE, recorded(data, BASE_URL_KEY))
            .env(AUTH_TOKEN_VARIABLE, &self.settings.api_key)
            .env(API_KEY_VARIABLE, "");
        MODEL_VARIABLES.into_iter().fold(plan, |plan, variable| {
            plan.env(variable, recorded(data, MODEL_KEY))
        })
    }
}

/// A string `configure` always records.
fn recorded<'a>(data: &'a Value, key: &str) -> &'a str {
    data[key].as_str().expect("configure records it")
}

/// The ids of the models the server at `base_url` lists (`GET /v1/models`), asked through
/// `curl`; the key goes in on stdin, not on the command line.
pub fn served_models(base_url: &str, api_key: &str) -> Result<Vec<String>, EngineError> {
    #[derive(Deserialize)]
    struct Models {
        data: Vec<Model>,
    }
    #[derive(Deserialize)]
    struct Model {
        id: String,
    }

    let url = format!("{}/v1/models", base_url.trim_end_matches('/'));
    let refused = |reason: String| EngineError::Refused(format!("neywa: {reason}"));
    let mut curl = Command::new(CURL_BIN)
        .args(["--silent", "--show-error", "--fail", "--max-time"])
        .arg(SERVER_TIMEOUT_SECONDS)
        .args(["--header", "@-", &url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| refused(format!("{CURL_BIN}: {error}")))?;
    curl.stdin
        .take()
        .expect("stdin is piped")
        .write_all(format!("Authorization: Bearer {api_key}\n").as_bytes())
        .map_err(|error| refused(format!("{CURL_BIN}: {error}")))?;
    let output = curl
        .wait_with_output()
        .map_err(|error| refused(format!("{CURL_BIN}: {error}")))?;
    if !output.status.success() {
        return Err(refused(format!(
            "no model server at {base_url} ({}): start Nativ or `mlx_vlm server`, or name the \
             server with plugins.engine-neywa.settings.base_url or --option base_url=URL",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let models: Models = serde_json::from_slice(&output.stdout)
        .map_err(|error| refused(format!("{url} is not a model list: {error}")))?;
    Ok(models.data.into_iter().map(|model| model.id).collect())
}

impl LlmEngine for NeywaAdapter {
    fn kind(&self) -> EngineKind {
        KIND
    }

    fn ext_key(&self) -> &'static str {
        EXT_KEY
    }

    /// The Claude engine's options and `base_url`. The data always names a server and a model:
    /// the launch reads both, and a session without a model would ask the server for Claude's
    /// default one.
    fn configure(&self, session: &Agent, options: &Value) -> Result<Value, EngineError> {
        let refused = |reason: String| EngineError::Refused(format!("neywa options: {reason}"));
        let mut options = options.clone();
        let base_url = match options
            .as_object_mut()
            .and_then(|options| options.remove(BASE_URL_KEY))
        {
            None => None,
            Some(Value::String(base_url)) if !base_url.is_empty() => Some(base_url),
            Some(other) => {
                return Err(refused(format!(
                    "base_url must be a non-empty string, got {other}"
                )));
            }
        };
        let mut data = self
            .claude
            .configure(&self.as_claude(session), &options)
            .map_err(|error| EngineError::Refused(format!("neywa: {error}")))?;
        if let Some(base_url) = base_url {
            data[BASE_URL_KEY] = base_url.into();
        } else if data.get(BASE_URL_KEY).is_none() {
            data[BASE_URL_KEY] = self.settings.base_url.clone().into();
        }
        if data.get(MODEL_KEY).is_none() {
            return Err(refused(format!(
                "a model is required (--model ID): one the server lists, see `curl {}/v1/models`",
                recorded(&data, BASE_URL_KEY).trim_end_matches('/')
            )));
        }
        Ok(data)
    }

    /// The Claude engine's own preparation, then the server: it must answer, and list the
    /// session's model.
    fn prepare(&self, session: &Agent) -> Result<(), EngineError> {
        self.claude.prepare(&self.as_claude(session))?;
        let data = engine_data(self, session);
        let (base_url, model) = (recorded(data, BASE_URL_KEY), recorded(data, MODEL_KEY));
        let served = served_models(base_url, &self.settings.api_key)?;
        if !served.iter().any(|id| id == model) {
            return Err(EngineError::Refused(format!(
                "neywa: the server at {base_url} does not list the model {model:?}; it lists: {}",
                served.join(", ")
            )));
        }
        Ok(())
    }

    fn start(&self, request: &LaunchRequest<'_>, prompt: &str) -> Result<LaunchPlan, EngineError> {
        let session = self.as_claude(request.session);
        let plan = self.claude.start(
            &LaunchRequest::new(&session, request.profile).hook_command(request.hook_command),
            prompt,
        )?;
        Ok(self.local(request.session, plan))
    }

    fn resume(&self, request: &LaunchRequest<'_>) -> Result<LaunchPlan, EngineError> {
        let session = self.as_claude(request.session);
        let plan = self.claude.resume(
            &LaunchRequest::new(&session, request.profile).hook_command(request.hook_command),
        )?;
        Ok(self.local(request.session, plan))
    }

    fn fork(
        &self,
        request: &LaunchRequest<'_>,
        source: &Agent,
        prompt: &str,
    ) -> Result<LaunchPlan, EngineError> {
        let session = self.as_claude(request.session);
        let plan = self.claude.fork(
            &LaunchRequest::new(&session, request.profile).hook_command(request.hook_command),
            &self.as_claude(source),
            prompt,
        )?;
        Ok(self.local(request.session, plan))
    }

    fn interrupt(&self, session: &Agent) -> Option<(Input, Option<LlmEngineState>)> {
        self.claude.interrupt(session)
    }

    fn on_hook(&self, session: &Agent, hook: &LlmEngineHook) -> LlmEngineChange {
        self.claude.on_hook(&self.as_claude(session), hook)
    }

    fn archive(&self, session: &Agent, archive_directory: &Path) -> Result<(), EngineError> {
        self.claude
            .archive(&self.as_claude(session), archive_directory)
    }

    fn restore(&self, session: &Agent, archive_directory: &Path) -> Result<bool, EngineError> {
        self.claude
            .restore(&self.as_claude(session), archive_directory)
    }

    fn notes(&self) -> Vec<String> {
        [
            "neywa runs Claude Code against a local model server (Nativ, or `mlx_vlm server`), \
             which must be running: its address is plugins.engine-neywa.settings.base_url, or \
             --option base_url=URL for one agent",
            "neywa: --model is required and names a model the server lists (curl \
             <base_url>/v1/models), such as mlx-community/Qwen3.5-4B-MLX-4bit; set it when \
             agent.model names a Claude one",
            "neywa: the server holds one text model at a time, so agents on different models \
             make it reload on every turn",
            "neywa agents are Claude Code agents: `tx harness check --engine claude` says what \
             they add and carry",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    fn efforts(&self) -> Vec<String> {
        self.claude.efforts()
    }

    /// Claude Code's tools, under this engine's name: a neywa agent switches the same ones.
    fn tools(&self, request: &ToolsRequest<'_>) -> Result<EngineTools, EngineError> {
        let mut tools = self.claude.tools(request)?;
        tools.heading = tools.heading.replacen("claude", "neywa", 1);
        Ok(tools)
    }
}

/// The plugin wrapper: registers [`NeywaAdapter`] under the plugin id `engine-neywa`, around a
/// Claude engine set up as `engine-claude` sets its own up.
#[derive(Clone, Copy, Debug, Default)]
pub struct NeywaPlugin;

impl tx_core::Plugin for NeywaPlugin {
    fn id(&self) -> &'static str {
        "engine-neywa"
    }

    fn register(&self, registry: &mut tx_core::Registry) -> Result<(), tx_core::PluginError> {
        let settings: Settings = match registry.settings() {
            Value::Null => Settings::default(),
            value => serde_json::from_value(value.clone()).map_err(|error| {
                tx_core::PluginError::Register {
                    plugin: "engine-neywa".to_owned(),
                    reason: format!("settings: {error}"),
                }
            })?,
        };
        registry.engine(Box::new(NeywaAdapter::new(
            ClaudeAdapter::new(tx_engine_claude::claude_home_from_env())
                .trust_file(tx_engine_claude::claude_config_file_from_env()),
            settings,
        )));
        Ok(())
    }
}
