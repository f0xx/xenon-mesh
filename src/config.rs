use anyhow::{bail, Context, Result};
use figment::{
    providers::{Env, Format, Yaml},
    Figment,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeMode {
    Master,
    Node,
}

/// Config schema. `1` and `"v1"` are the same. A missing key is v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaVersion(pub u32);

impl Default for SchemaVersion {
    fn default() -> Self {
        SchemaVersion(1)
    }
}

impl Serialize for SchemaVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(self.0)
    }
}

impl<'de> Deserialize<'de> for SchemaVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = SchemaVersion;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("1 or \"v1\"")
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<SchemaVersion, E> {
                Ok(SchemaVersion(value as u32))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<SchemaVersion, E> {
                if value < 0 {
                    return Err(E::custom("schema version is negative"));
                }
                Ok(SchemaVersion(value as u32))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<SchemaVersion, E> {
                let number = value.trim().trim_start_matches(['v', 'V']);
                number
                    .parse::<u32>()
                    .map(SchemaVersion)
                    .map_err(|_| E::custom(format!("unknown schema {value}")))
            }
        }
        deserializer.deserialize_any(Visit)
    }
}

fn default_schema() -> SchemaVersion {
    SchemaVersion(1)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Schema of this file. This build reads v1. Omitted means v1.
    #[serde(default = "default_schema")]
    pub schema: SchemaVersion,
    pub node: NodeSection,
    pub storage: StorageSection,
    pub git: GitSection,
    #[serde(default)]
    pub gemini: GeminiSection,
    #[serde(default)]
    pub models: ModelsSection,
    #[serde(default)]
    pub deploy_pipelines: HashMap<String, DeployPipeline>,
    /// Read-only iCalendar feed. Empty disables it.
    #[serde(default)]
    pub calendar: CalendarSection,
    /// Optional SearxNG base URL. Empty keeps the DuckDuckGo HTML search.
    #[serde(default)]
    pub browse: BrowseSection,
    /// Learned-note decay. Omitted means notes do not age out.
    #[serde(default)]
    pub adapt: AdaptSection,
    /// Optional code-RAG MCP endpoint. Empty leaves ```rag unused.
    #[serde(default)]
    pub mcp: McpSection,
    /// Hub idle timer. Off until `enabled` is true.
    #[serde(default)]
    pub idle_jobs: IdleJobsSection,
    /// Optional token rates and budgets. Omitted means cost 0 and no gating.
    #[serde(default)]
    pub pricing: PricingSection,
    /// Optional DR-87 knowledge root. Unset `repo_dir` leaves DR-87 inactive.
    #[serde(default)]
    pub knowledge: KnowledgeSection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeSection {
    pub repo_dir: String,
    pub enabled: Option<bool>,
    pub sync_mode: String,
    pub sync_interval_secs: u32,
    pub remote_name: String,
    pub auto_commit_approved: bool,
    pub max_injected_cards: u32,
    pub max_injected_chars: u32,
}

impl Default for KnowledgeSection {
    fn default() -> Self {
        Self {
            repo_dir: String::new(),
            enabled: None,
            sync_mode: "manual".into(),
            sync_interval_secs: 0,
            remote_name: "origin".into(),
            auto_commit_approved: true,
            max_injected_cards: 4,
            max_injected_chars: 2400,
        }
    }
}

impl KnowledgeSection {
    pub fn active(&self) -> bool {
        !self.repo_dir.trim().is_empty() && self.enabled != Some(false)
    }

    pub fn effective_sync_mode(&self) -> &str {
        if !self.auto_commit_approved {
            "manual"
        } else {
            self.sync_mode.trim()
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PricingSection {
    pub rates: Vec<PriceRate>,
    pub budgets: Vec<BudgetRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriceRate {
    pub pattern: String,
    #[serde(default)]
    pub input_per_1m_usd: f64,
    #[serde(default)]
    pub cached_prefill_per_1m_usd: f64,
    #[serde(default)]
    pub output_per_1m_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BudgetRule {
    pub scope: String,
    #[serde(default = "default_budget_window")]
    pub window: String,
    #[serde(default)]
    pub limit_usd: f64,
    #[serde(default = "default_overlimit")]
    pub on_overlimit: String,
    #[serde(default)]
    pub fallback_model: String,
}

fn default_budget_window() -> String {
    "daily".into()
}

fn default_overlimit() -> String {
    "warn".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IdleJobsSection {
    pub enabled: bool,
    pub idle_threshold_secs: u64,
    pub waking_hours: String,
    pub poke_min_secs: u64,
    pub poke_max_secs: u64,
    pub red_blue_repos: Vec<String>,
}

impl Default for IdleJobsSection {
    fn default() -> Self {
        Self {
            enabled: false,
            idle_threshold_secs: 1800,
            waking_hours: "08:00-23:00".into(),
            poke_min_secs: 14400,
            poke_max_secs: 36000,
            red_blue_repos: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpSection {
    /// Streamable HTTP MCP URL, including the path. Empty disables the client.
    #[serde(default)]
    pub code_rag_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AdaptSection {
    /// Days for a learned note's utility to fall by half. `0` disables decay.
    pub learned_half_life_days: f32,
}

impl Default for AdaptSection {
    fn default() -> Self {
        Self {
            learned_half_life_days: 0.0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BrowseSection {
    /// `http://host:8088` with no path. The daemon calls `/search?format=json`.
    #[serde(default)]
    pub searx_url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CalendarSection {
    /// HTTPS URL of an `.ics` feed.
    #[serde(default)]
    pub ics_url: String,
    /// Environment variable that holds a bearer token. The value is not stored here.
    #[serde(default)]
    pub token_env: String,
}

fn default_http_addr() -> String {
    "127.0.0.1:8080".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeSection {
    pub id: String,
    pub mode: NodeMode,
    pub listen_addr: String,
    #[serde(default = "default_http_addr")]
    pub http_addr: String,
    /// Optional second listener for the same UI over TLS.
    /// Self-signed certificates are enough for a browser secure context
    /// after the operator allows the certificate.
    #[serde(default)]
    pub https_addr: Option<String>,
    #[serde(default)]
    pub tls_cert_path: Option<String>,
    #[serde(default)]
    pub tls_key_path: Option<String>,
    pub master_url: Option<String>,
    /// Hub HTTP UI, used by a node to list models and to run a completion.
    /// Inference is a separate request per chat, not a process-wide queue.
    #[serde(default)]
    pub master_http: Option<String>,
    pub hmac_secret_path: String,
    /// This node's own identity key. The hub checks it on mutating calls.
    #[serde(default)]
    pub node_key_path: Option<String>,
    /// Hub only. Directory of `<node-id>.key` files, one per peer.
    #[serde(default)]
    pub peer_keys_dir: Option<String>,
    /// CA that signs node certificates. Together with the cert and key,
    /// this turns on mutual TLS for gRPC and for `mesh_tls_addr`.
    #[serde(default)]
    pub mtls_ca_path: Option<String>,
    #[serde(default)]
    pub mtls_cert_path: Option<String>,
    #[serde(default)]
    pub mtls_key_path: Option<String>,
    /// Listener that requires a client certificate and serves `/api/mesh/*`.
    #[serde(default)]
    pub mesh_tls_addr: Option<String>,
    /// Where this node calls another node's mesh API. Use the mutual-TLS URL.
    /// Empty falls back to `master_http`, which only accepts mesh from localhost.
    #[serde(default)]
    pub master_mesh: Option<String>,
    /// Advertise this daemon on the local network and list neighbours.
    #[serde(default = "default_true")]
    pub discover: bool,
    /// This machine's share of each lab role, 1–100. A node may hold
    /// several. The heaviest weight is preferred when that role is assigned.
    #[serde(default)]
    pub roles: Vec<crate::roles::RoleWeight>,
    /// 0–100. Unset means 100 on a hub and 10 on a node. Zero never coordinates.
    #[serde(default)]
    pub coordinator_priority: Option<u8>,
    #[serde(default)]
    pub allowed_workspaces: Vec<String>,
}

impl NodeSection {
    pub fn coordinator_priority(&self) -> u8 {
        match self.coordinator_priority {
            Some(value) => value.min(100),
            None if matches!(self.mode, NodeMode::Master) => 100,
            None => 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageSection {
    pub primary_url: Option<String>,
    pub fallback_sqlite: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitSection {
    pub bare_repos_root: Option<String>,
    #[serde(default)]
    pub watched_repos: Vec<WatchedRepo>,
    /// Working trees to show as channels and to read during chat.
    /// Each immediate child directory is one project.
    #[serde(default)]
    pub project_roots: Vec<ProjectRoot>,
    /// inotify watch of project roots and bare repos. On by default.
    /// Turn it off when a tree is too noisy to rescan on every save.
    #[serde(default = "default_true")]
    pub watch_changes: bool,
    /// Optional argv. The unified diff is written to its stdin.
    /// Findings are appended to the built-in diff inspection.
    /// `scripts/inspect-diff.sh` prints one lint finding per line.
    #[serde(default)]
    pub inspect_command: Vec<String>,
    /// Optional argv. Read-only coverage or CI status. The diff is written
    /// to stdin. Stdout lines are findings. They do not block approve.
    #[serde(default)]
    pub status_command: Vec<String>,
    /// Optional argv. The project path is the last argument. Stdout replaces
    /// the built-in project outline in chat context.
    #[serde(default)]
    pub harvest_command: Vec<String>,
    /// Directory for per-chat git worktrees. Must be a disk path.
    /// Empty uses `/var/lib/xmeshd/sandboxes`. A path on tmpfs is refused.
    #[serde(default)]
    pub sandbox_root: String,
    #[serde(default)]
    pub auto_apply: bool,
    #[serde(default)]
    pub verify_command: Vec<String>,
    /// DR-80 `check` timeout. Default 180. `0` or above 300 fails startup.
    #[serde(default = "default_sandbox_timeout")]
    pub verify_timeout_secs: u32,
    /// DR-80 `exec` and DR-82 `run_script` timeout. Default 180. `0` or above 300 fails startup.
    #[serde(default = "default_sandbox_timeout")]
    pub exec_timeout_secs: u32,
    #[serde(default = "default_auto_steps")]
    pub auto_max_steps: u32,
}

fn default_true() -> bool {
    true
}

fn default_auto_steps() -> u32 {
    6
}

fn default_sandbox_timeout() -> u32 {
    180
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRoot {
    pub path: String,
    /// `public` publishes the chat to the hub. `private` keeps it on this node.
    #[serde(default = "default_project_visibility")]
    pub visibility: String,
}

fn default_project_visibility() -> String {
    "private".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchedRepo {
    pub namespace: String,
    pub local_path: String,
    pub base_branch: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployPipeline {
    pub workdir: String,
    pub command: Vec<String>,
    pub use_bwrap: bool,
    pub allow_network: bool,
    /// Declared destination ref when this pipeline pushes. Recorded in the hub audit.
    #[serde(default)]
    pub git_ref: String,
    /// The operator marked this pipeline as rewriting remote history.
    #[serde(default)]
    pub git_force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeminiSection {
    pub chat_model: String,
    pub embed_model: String,
    pub api_key_env: String,
    pub available_models: Vec<String>,
}

impl Default for GeminiSection {
    fn default() -> Self {
        Self {
            chat_model: "gemini-2.5-flash".into(),
            embed_model: "gemini-embedding-001".into(),
            api_key_env: "GEMINI_API_KEY".into(),
            available_models: vec!["gemini-2.5-flash".into(), "gemini-2.5-pro".into()],
        }
    }
}

/// Sampling knobs sent with a chat request.
///
/// An unset field is left to the provider. OpenAI-compatible and Gemini calls
/// already use temperature 0.2 when this is empty. Ollama uses the model file
/// when `temperature` is unset, and that file is often 0.8.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Sampling {
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub repeat_penalty: Option<f32>,
    /// How many recent tokens the repeat penalty looks at. Ollama `repeat_last_n`.
    pub repeat_last_n: Option<i32>,
    /// OpenAI-compatible frequency penalty.
    pub frequency_penalty: Option<f32>,
    /// OpenAI-compatible presence penalty.
    pub presence_penalty: Option<f32>,
    pub max_tokens: Option<u32>,
    pub num_ctx: Option<u32>,
    pub think: Option<bool>,
    /// `none`, `minimal`, `low`, `medium`, `high`, or `xhigh`.
    /// Sent as OpenAI `reasoning_effort`. Hermes also reads it in `model_options`.
    pub reasoning_effort: Option<ReasoningEffort>,
    pub ir_char_budget: Option<u32>,
    /// `false` drops model-emitted tool fences. Unset means true.
    pub allow_tools: Option<bool>,
    /// Sandbox `check`, `exec`, and `run_script`. Unset means on for a local
    /// or mesh-peer model and off for a cloud provider. `true` turns those
    /// tools on for a cloud provider. `false` turns them off.
    pub sandbox_tools: Option<bool>,
    pub tool_protocol: Option<String>,
    pub tool_probe_ttl_s: Option<u64>,
    pub turn_char_budget: Option<u32>,
    pub read_max_chars: Option<u32>,
    pub tool_rounds_max: Option<u32>,
    pub tool_calls_per_round: Option<u32>,
    pub tool_local_timeout_s: Option<u64>,
    pub tool_remote_timeout_s: Option<u64>,
    pub lift_thought_fences: Option<bool>,
    pub status_poll_path: Option<String>,
    /// Runtime only. Not read from YAML.
    #[serde(skip)]
    pub offer_tools: bool,
    /// Runtime tool list for this seat. Relayed with an internal complete.
    #[serde(default)]
    pub session_tools: Option<serde_json::Value>,
}

/// How hard a reasoning model should think. Unset leaves the provider default.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

impl ReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            _ => None,
        }
    }
}

impl Sampling {
    pub fn overlay(self, over: Self) -> Self {
        Self {
            temperature: over.temperature.or(self.temperature),
            top_p: over.top_p.or(self.top_p),
            repeat_penalty: over.repeat_penalty.or(self.repeat_penalty),
            repeat_last_n: over.repeat_last_n.or(self.repeat_last_n),
            frequency_penalty: over.frequency_penalty.or(self.frequency_penalty),
            presence_penalty: over.presence_penalty.or(self.presence_penalty),
            max_tokens: over.max_tokens.or(self.max_tokens),
            num_ctx: over.num_ctx.or(self.num_ctx),
            think: over.think.or(self.think),
            reasoning_effort: over.reasoning_effort.or(self.reasoning_effort),
            ir_char_budget: over.ir_char_budget.or(self.ir_char_budget),
            allow_tools: over.allow_tools.or(self.allow_tools),
            sandbox_tools: over.sandbox_tools.or(self.sandbox_tools),
            tool_protocol: over.tool_protocol.or(self.tool_protocol),
            tool_probe_ttl_s: over.tool_probe_ttl_s.or(self.tool_probe_ttl_s),
            turn_char_budget: over.turn_char_budget.or(self.turn_char_budget),
            read_max_chars: over.read_max_chars.or(self.read_max_chars),
            tool_rounds_max: over.tool_rounds_max.or(self.tool_rounds_max),
            tool_calls_per_round: over.tool_calls_per_round.or(self.tool_calls_per_round),
            tool_local_timeout_s: over.tool_local_timeout_s.or(self.tool_local_timeout_s),
            tool_remote_timeout_s: over.tool_remote_timeout_s.or(self.tool_remote_timeout_s),
            lift_thought_fences: over.lift_thought_fences.or(self.lift_thought_fences),
            status_poll_path: over.status_poll_path.or(self.status_poll_path),
            offer_tools: over.offer_tools || self.offer_tools,
            session_tools: over.session_tools.or(self.session_tools),
        }
    }
}

/// One remote model endpoint.
///
/// `kind` is `openai` (OpenAI-compatible HTTP, including Ollama `/v1`),
/// `ollama` (native `/api/chat`), `gemini`, or `auto` (probe an OpenAPI
/// document, then well-known routes).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub id: String,
    /// Shown after the model name when two hosts serve the same name.
    /// Empty uses `id`.
    #[serde(default)]
    pub host: String,
    pub kind: String,
    pub base_url: String,
    pub api_key_env: String,
    /// Inline key from an external providers file. Prefer `api_key_env`.
    /// Empty, or a value that starts with `PASTE_`, is ignored.
    #[serde(default)]
    pub api_key: String,
    pub chat_model: String,
    pub embed_model: String,
    pub models: Vec<String>,
    pub discover: bool,
    pub coding_bias: bool,
    pub timeout_secs: u64,
    pub openapi_url: String,
    /// Argv of the web-search script. The query is written to its stdin.
    #[serde(default)]
    pub command: Vec<String>,
    /// When set, this provider is omitted unless that program is on `PATH`
    /// or in `/usr/local/bin`, `/usr/bin`, or `/bin`.
    #[serde(default)]
    pub require_bin: String,
    /// Browser identity for the web-search script. Empty uses the script default.
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub max_tokens: u32,
    #[serde(default)]
    pub sampling: Sampling,
    #[serde(default = "default_tool_protocol")]
    pub tool_protocol: String,
    #[serde(default = "default_probe_ttl")]
    pub tool_probe_ttl_s: u64,
    #[serde(default)]
    pub turn_char_budget: u32,
    #[serde(default = "default_read_max")]
    pub read_max_chars: u32,
    #[serde(default = "default_rounds")]
    pub tool_rounds_max: u32,
    #[serde(default = "default_calls")]
    pub tool_calls_per_round: u32,
    #[serde(default = "default_local_timeout")]
    pub tool_local_timeout_s: u64,
    #[serde(default = "default_remote_timeout")]
    pub tool_remote_timeout_s: u64,
    #[serde(default = "default_true")]
    pub lift_thought_fences: bool,
    #[serde(default)]
    pub status_poll_path: String,
    /// Advertise this provider through the owning node's daemon. Other nodes
    /// call that daemon. Use it when `base_url` is reachable only on loopback.
    #[serde(default)]
    pub exported: bool,
}

fn default_tool_protocol() -> String {
    "auto".into()
}
fn default_probe_ttl() -> u64 {
    300
}
fn default_read_max() -> u32 {
    12_000
}
fn default_rounds() -> u32 {
    8
}
fn default_calls() -> u32 {
    6
}
fn default_local_timeout() -> u64 {
    5
}
fn default_remote_timeout() -> u64 {
    60
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            host: String::new(),
            kind: "openai".into(),
            base_url: String::new(),
            api_key_env: String::new(),
            chat_model: String::new(),
            embed_model: String::new(),
            models: Vec::new(),
            discover: true,
            coding_bias: true,
            timeout_secs: 300,
            openapi_url: String::new(),
            command: Vec::new(),
            require_bin: String::new(),
            user_agent: String::new(),
            api_key: String::new(),
            max_tokens: 0,
            sampling: Sampling::default(),
            tool_protocol: default_tool_protocol(),
            tool_probe_ttl_s: default_probe_ttl(),
            turn_char_budget: 0,
            read_max_chars: default_read_max(),
            tool_rounds_max: default_rounds(),
            tool_calls_per_round: default_calls(),
            tool_local_timeout_s: default_local_timeout(),
            tool_remote_timeout_s: default_remote_timeout(),
            lift_thought_fences: true,
            status_poll_path: String::new(),
            exported: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsSection {
    /// `provider/model`. Empty means the coding-biased default after discovery.
    pub default: String,
    pub embed_provider: String,
    pub system_prompt: String,
    pub providers: Vec<ProviderConfig>,
    /// Optional JSON file of extra providers. Same shape as
    /// `configs/providers.example.json`. Missing file adds nothing.
    #[serde(default)]
    pub providers_file: String,
    /// Applied to every provider. A provider's own `sampling` wins per field.
    /// A `model_sampling` entry wins over the provider. The chat checkbox wins over that.
    #[serde(default)]
    pub sampling: Sampling,
    /// Keys are a full `provider/model` id or the model name. Longer exact id wins.
    #[serde(default)]
    pub model_sampling: HashMap<String, Sampling>,
    /// Max follow-up critique rounds when multi-model debate is enabled. 0 disables debates.
    #[serde(default)]
    pub debate_max_rounds: u32,
    /// A model may ask another model to do a subtask. The scheduler can refuse.
    #[serde(default = "default_true")]
    pub sub_agents: bool,
    /// How many agent replies this daemon will run at once, including sub-agents.
    #[serde(default = "default_capacity")]
    pub max_inflight: u32,
    /// Seconds a graph seat waits for a selected model before `[WORKER_UNAVAILABLE]`.
    #[serde(default = "default_seat_wait")]
    pub seat_wait_timeout_secs: u64,
    /// `provider/model` for ghost-text completion. Empty stays on the index.
    #[serde(default)]
    pub autocomplete_model: String,
    /// Bound for that completion. A chat in flight skips the model entirely.
    #[serde(default = "default_autocomplete_timeout_ms")]
    pub autocomplete_timeout_ms: u64,
    /// Autodetect a local Hermes API. Unset or true probes loopback.
    /// `false` leaves Hermes out even when the daemon is listening.
    #[serde(default)]
    pub hermes: Option<bool>,
    /// Hermes origin. Empty uses `http://127.0.0.1:8642`.
    #[serde(default)]
    pub hermes_url: String,
    /// Env file that holds `API_SERVER_KEY`. Empty uses `~/.hermes/.env`.
    #[serde(default)]
    pub hermes_key_file: String,
    /// Role and debate templates. Empty uses `/etc/xmeshd/roles`.
    #[serde(default)]
    pub roles_dir: String,
    /// IR templates. Empty uses `/etc/xmeshd/patterns`.
    #[serde(default)]
    pub patterns_dir: String,
}

fn default_autocomplete_timeout_ms() -> u64 {
    800
}

fn default_capacity() -> u32 {
    4
}

fn default_seat_wait() -> u64 {
    45
}

impl Default for ModelsSection {
    fn default() -> Self {
        Self {
            default: String::new(),
            embed_provider: String::new(),
            system_prompt: String::new(),
            providers: Vec::new(),
            providers_file: String::new(),
            sampling: Sampling::default(),
            model_sampling: HashMap::new(),
            debate_max_rounds: 0,
            sub_agents: true,
            max_inflight: default_capacity(),
            seat_wait_timeout_secs: default_seat_wait(),
            autocomplete_model: String::new(),
            autocomplete_timeout_ms: default_autocomplete_timeout_ms(),
            hermes: None,
            hermes_url: String::new(),
            hermes_key_file: String::new(),
            roles_dir: String::new(),
            patterns_dir: String::new(),
        }
    }
}

impl AppConfig {
    pub fn load(cluster_path: &str, local_path: &str) -> Result<Self> {
        let mut figment = Figment::new();

        if Path::new(cluster_path).exists() {
            figment = figment.merge(Yaml::file(cluster_path));
        }
        if Path::new(local_path).exists() {
            figment = figment.merge(Yaml::file(local_path));
        }

        let mut cfg: Self = figment
            .merge(Env::prefixed("XMESHD_").split("__"))
            .extract()
            .context("Failed to parse merged configuration")?;
        cfg.normalize()?;
        Ok(cfg)
    }

    fn normalize(&mut self) -> Result<()> {
        if self.schema != SchemaVersion(1) {
            bail!(
                "config schema is v{}, and this build reads v1",
                self.schema.0
            );
        }
        self.node.id = self.node.id.trim().to_string();
        if self.node.id.is_empty() {
            bail!("node.id is required and must not be empty");
        }
        self.merge_providers_file()?;
        for provider in &self.models.providers {
            let kind = provider.kind.trim().to_ascii_lowercase();
            if !matches!(
                provider.tool_protocol.as_str(),
                "auto" | "native" | "fence" | "off"
            ) {
                bail!(
                    "provider {} tool_protocol must be auto, native, fence, or off",
                    provider.id
                );
            }
            if provider.tool_protocol == "native" && (kind == "gemini" || kind == "script") {
                bail!("provider {} cannot use tool_protocol native", provider.id);
            }
        }
        Self::check_sandbox_timeout("git.verify_timeout_secs", self.git.verify_timeout_secs)?;
        Self::check_sandbox_timeout("git.exec_timeout_secs", self.git.exec_timeout_secs)?;
        let mode = self.knowledge.sync_mode.trim();
        if !mode.is_empty() && !matches!(mode, "manual" | "pull_only" | "pull_rebase_push") {
            bail!("knowledge.sync_mode must be manual, pull_only, or pull_rebase_push");
        }
        if self.knowledge.sync_mode.trim().is_empty() {
            self.knowledge.sync_mode = "manual".into();
        }
        if self.knowledge.remote_name.trim().is_empty() {
            self.knowledge.remote_name = "origin".into();
        }
        if self.knowledge.max_injected_cards == 0 {
            self.knowledge.max_injected_cards = 4;
        }
        if self.knowledge.max_injected_chars == 0 {
            self.knowledge.max_injected_chars = 2400;
        }
        Ok(())
    }

    fn check_sandbox_timeout(name: &str, value: u32) -> Result<()> {
        if value == 0 || value > 300 {
            bail!("{name} must be between 1 and 300 seconds");
        }
        Ok(())
    }

    pub fn ir_char_budget_for(&self, model: &str) -> u32 {
        let trimmed = model.trim();
        let mut effective = self.models.sampling.clone();
        if let Some((provider_id, bare_model)) = trimmed.split_once('/') {
            if let Some(provider) = self.models.providers.iter().find(|p| p.id == provider_id) {
                effective = effective.overlay(provider.sampling.clone());
            }
            if let Some(exact) = self.models.model_sampling.get(bare_model) {
                effective = effective.overlay(exact.clone());
            }
        } else if let Some(provider) = self
            .models
            .providers
            .iter()
            .find(|p| p.chat_model == trimmed || p.models.iter().any(|m| m == trimmed))
        {
            effective = effective.overlay(provider.sampling.clone());
        }
        if let Some(exact) = self.models.model_sampling.get(trimmed) {
            effective = effective.overlay(exact.clone());
        }
        if let Some(budget) = effective.ir_char_budget.filter(|&b| b > 0) {
            return budget;
        }
        let base = crate::ir::char_budget(trimmed);
        if base < 64_000 {
            if let Some(ctx) = effective.num_ctx {
                if ctx >= 65_536 {
                    return 32_000;
                }
            }
        }
        base
    }

    /// Model-emitted tool fences run unless this model sets `allow_tools: false`.
    pub fn allow_tools_for(&self, model: &str) -> bool {
        let trimmed = model.trim();
        let mut effective = self.models.sampling.clone();
        if let Some((provider_id, bare_model)) = trimmed.split_once('/') {
            if let Some(provider) = self.models.providers.iter().find(|p| p.id == provider_id) {
                effective = effective.overlay(provider.sampling.clone());
            }
            if let Some(exact) = self.models.model_sampling.get(bare_model) {
                effective = effective.overlay(exact.clone());
            }
        } else if let Some(provider) = self
            .models
            .providers
            .iter()
            .find(|p| p.chat_model == trimmed || p.models.iter().any(|m| m == trimmed))
        {
            effective = effective.overlay(provider.sampling.clone());
        }
        if let Some(exact) = self.models.model_sampling.get(trimmed) {
            effective = effective.overlay(exact.clone());
        }
        effective.allow_tools.unwrap_or(true)
    }

    /// Explicit `sandbox_tools` for this model, if the config set one.
    /// Unset leaves the provider-class default: on for local and mesh-peer,
    /// off for cloud.
    pub fn sandbox_tools_for(&self, model: &str) -> Option<bool> {
        let trimmed = model.trim();
        let mut effective = self.models.sampling.clone();
        if let Some((provider_id, bare_model)) = trimmed.split_once('/') {
            if let Some(provider) = self.models.providers.iter().find(|p| p.id == provider_id) {
                effective = effective.overlay(provider.sampling.clone());
            }
            if let Some(exact) = self.models.model_sampling.get(bare_model) {
                effective = effective.overlay(exact.clone());
            }
        } else if let Some(provider) = self
            .models
            .providers
            .iter()
            .find(|p| p.chat_model == trimmed || p.models.iter().any(|m| m == trimmed))
        {
            effective = effective.overlay(provider.sampling.clone());
        }
        if let Some(exact) = self.models.model_sampling.get(trimmed) {
            effective = effective.overlay(exact.clone());
        }
        effective.sandbox_tools
    }

    fn merge_providers_file(&mut self) -> Result<()> {
        let path = self.models.providers_file.trim();
        if path.is_empty() {
            return Ok(());
        }
        if !Path::new(path).exists() {
            return Ok(());
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading providers file {path}"))?;
        for extra in providers_from_json(&text)? {
            if !self.models.providers.iter().any(|p| p.id == extra.id) {
                self.models.providers.push(extra);
            }
        }
        Ok(())
    }
}

/// Parse the external providers JSON used by other lab tools.
///
/// A provider with an empty key, or a key that still says `PASTE_`, is left
/// out unless `auth_optional` is true. The file can sit on disk before the
/// key exists.
pub fn providers_from_json(text: &str) -> Result<Vec<ProviderConfig>> {
    let raw: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(text).context("providers file is not a JSON object")?;
    let mut out = Vec::new();
    for (id, value) in raw {
        let Some(obj) = value.as_object() else {
            continue;
        };
        let auth_optional = obj
            .get("auth_optional")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let inline = usable_key(obj.get("api_key").and_then(|v| v.as_str()).unwrap_or(""));
        let api_key_env = obj
            .get("api_key_env")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let env_set = !api_key_env.is_empty()
            && std::env::var(&api_key_env)
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
        if !auth_optional && inline.is_empty() && !env_set {
            continue;
        }
        let models = obj
            .get("models")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let kind = match obj
            .get("type")
            .or_else(|| obj.get("kind"))
            .and_then(|v| v.as_str())
            .unwrap_or("openai_chat")
        {
            "ollama" => "ollama",
            "gemini" => "gemini",
            "google" | "web" => "google",
            "script" => "script",
            _ => "openai",
        };
        let command = obj
            .get("command")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let require_bin = obj
            .get("require_bin")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if !require_bin.is_empty() && !command_available(&require_bin) {
            continue;
        }
        let label = obj
            .get("label")
            .or_else(|| obj.get("host"))
            .and_then(|v| v.as_str())
            .unwrap_or(&id)
            .to_string();
        let discover = obj
            .get("discover")
            .and_then(|v| v.as_bool())
            .unwrap_or(models.is_empty());
        let mut sampling = Sampling::default();
        if let Some(n) = obj.get("temperature").and_then(|v| v.as_f64()) {
            sampling.temperature = Some(n as f32);
        }
        if let Some(n) = obj.get("top_p").and_then(|v| v.as_f64()) {
            sampling.top_p = Some(n as f32);
        }
        if let Some(n) = obj.get("repeat_penalty").and_then(|v| v.as_f64()) {
            sampling.repeat_penalty = Some(n as f32);
        }
        if let Some(n) = obj.get("repeat_last_n").and_then(|v| v.as_i64()) {
            sampling.repeat_last_n = Some(n as i32);
        }
        if let Some(n) = obj.get("frequency_penalty").and_then(|v| v.as_f64()) {
            sampling.frequency_penalty = Some(n as f32);
        }
        if let Some(n) = obj.get("presence_penalty").and_then(|v| v.as_f64()) {
            sampling.presence_penalty = Some(n as f32);
        }
        let max_tokens = obj.get("max_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        if max_tokens > 0 {
            sampling.max_tokens = Some(max_tokens);
        }
        if let Some(n) = obj
            .get("num_ctx")
            .and_then(|v| v.as_u64())
            .filter(|&n| n > 0)
        {
            sampling.num_ctx = Some(n as u32);
        }
        if let Some(n) = obj
            .get("ir_char_budget")
            .and_then(|v| v.as_u64())
            .filter(|&n| n > 0)
        {
            sampling.ir_char_budget = Some(n as u32);
        }
        if let Some(think) = obj.get("think").and_then(|v| v.as_bool()) {
            sampling.think = Some(think);
        }
        out.push(ProviderConfig {
            id,
            host: label,
            kind: kind.into(),
            base_url: obj
                .get("base_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim_end_matches('/')
                .to_string(),
            api_key_env,
            api_key: inline,
            chat_model: models.first().cloned().unwrap_or_default(),
            models,
            discover,
            coding_bias: obj
                .get("coding_bias")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            timeout_secs: obj
                .get("timeout_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(180),
            max_tokens,
            sampling,
            command,
            require_bin,
            ..ProviderConfig::default()
        });
    }
    Ok(out)
}

fn command_available(name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() || name.contains('/') || name.contains('\0') {
        return false;
    }
    let mut dirs = Vec::new();
    if let Ok(path) = std::env::var("PATH") {
        dirs.extend(
            path.split(':')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
        );
    }
    for extra in ["/usr/local/bin", "/usr/bin", "/bin"] {
        if !dirs.iter().any(|dir| dir == extra) {
            dirs.push(extra.to_string());
        }
    }
    dirs.iter().any(|dir| Path::new(dir).join(name).is_file())
}

fn usable_key(raw: &str) -> String {
    let key = raw.trim();
    if key.is_empty() || key.starts_with("PASTE_") {
        String::new()
    } else {
        key.to_string()
    }
}

/// Hide userinfo passwords in database URLs before they reach logs or stdout.
pub fn redact_url(url: &str) -> String {
    let Some(scheme_at) = url.find("://") else {
        return url.to_string();
    };
    let rest = crate::text::from(url, scheme_at + 3);
    let Some(at) = rest.find('@') else {
        return url.to_string();
    };
    let userinfo = crate::text::until(rest, at);
    let host = crate::text::from(rest, at);
    let user = userinfo.split_once(':').map(|(u, _)| u).unwrap_or(userinfo);
    format!("{}://{user}:***{host}", crate::text::until(url, scheme_at))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_only_the_password() {
        assert_eq!(
            redact_url("postgres://app:s3cret@127.0.0.1:5432/mesh"),
            "postgres://app:***@127.0.0.1:5432/mesh"
        );
        assert_eq!(redact_url("sqlite:///tmp/mesh.db"), "sqlite:///tmp/mesh.db");
    }

    #[test]
    fn sandbox_timeouts_fail_fast_outside_one_to_three_hundred() {
        let dir = std::env::temp_dir().join(format!("xmesh-timeout-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cluster = dir.join("cluster.yaml");
        let write = |timeout: &str| {
            std::fs::write(
                &cluster,
                format!(
                    "node:\n  id: node-a\n  mode: node\n  listen_addr: \"127.0.0.1:8443\"\n  hmac_secret_path: \"/tmp/hmac.key\"\nstorage:\n  primary_url: null\n  fallback_sqlite: \"/tmp/mesh.db\"\ngit:\n  bare_repos_root: null\n  verify_timeout_secs: {timeout}\n  exec_timeout_secs: 180\n"
                ),
            )
            .unwrap();
        };
        write("180");
        let cfg = AppConfig::load(cluster.to_str().unwrap(), "/no/such/local.yaml").unwrap();
        assert_eq!(cfg.git.verify_timeout_secs, 180);
        assert_eq!(cfg.git.exec_timeout_secs, 180);
        write("0");
        let err = AppConfig::load(cluster.to_str().unwrap(), "/no/such/local.yaml").unwrap_err();
        assert!(err.to_string().contains("git.verify_timeout_secs"));
        write("301");
        let err = AppConfig::load(cluster.to_str().unwrap(), "/no/such/local.yaml").unwrap_err();
        assert!(err.to_string().contains("git.verify_timeout_secs"));
        std::fs::write(
            &cluster,
            "node:\n  id: node-a\n  mode: node\n  listen_addr: \"127.0.0.1:8443\"\n  hmac_secret_path: \"/tmp/hmac.key\"\nstorage:\n  primary_url: null\n  fallback_sqlite: \"/tmp/mesh.db\"\ngit:\n  bare_repos_root: null\n  verify_timeout_secs: 180\n  exec_timeout_secs: 301\n",
        )
        .unwrap();
        let err = AppConfig::load(cluster.to_str().unwrap(), "/no/such/local.yaml").unwrap_err();
        assert!(err.to_string().contains("git.exec_timeout_secs"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn providers_json_keeps_open_hosts_and_skips_placeholders() {
        let parsed = providers_from_json(
            r#"{
              "atria": {"type":"openai_chat","base_url":"https://api.example/v1","api_key":"PASTE_ATRIA_API_KEY_HERE","models":["Dawn"]},
              "open": {"label":"Open","type":"openai_chat","base_url":"https://open.example/v1","api_key":"","auth_optional":true,"models":["auto"],"max_tokens":1000,"temperature":0.2}
            }"#,
        )
        .unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "open");
        assert_eq!(parsed[0].host, "Open");
        assert!(!parsed[0].discover);
        assert_eq!(parsed[0].sampling.temperature, Some(0.2));
        assert_eq!(parsed[0].sampling.max_tokens, Some(1000));
        assert!(parsed[0].coding_bias);
        let quiet = providers_from_json(
            r#"{"side":{"type":"openai_chat","base_url":"https://side.example/v1","auth_optional":true,"models":["auto"],"coding_bias":false}}"#,
        )
        .unwrap();
        assert!(!quiet[0].coding_bias);
        let script = providers_from_json(
            r#"{"copilot":{"type":"script","auth_optional":true,"models":["copilot"],"coding_bias":false,"command":["/usr/local/libexec/xmeshd/copilot.sh"]}}"#,
        )
        .unwrap();
        assert_eq!(script[0].kind, "script");
        assert_eq!(
            script[0].command,
            vec!["/usr/local/libexec/xmeshd/copilot.sh"]
        );
        let hidden = providers_from_json(
            r#"{"codex":{"type":"script","auth_optional":true,"models":["codex"],"require_bin":"xmesh-missing-cli","command":["/bin/false"]}}"#,
        )
        .unwrap();
        assert!(hidden.is_empty());
        let present = providers_from_json(
            r#"{"sh":{"type":"script","auth_optional":true,"models":["sh"],"require_bin":"sh","command":["/bin/sh"]}}"#,
        )
        .unwrap();
        assert_eq!(present.len(), 1);
        assert!(!script[0].coding_bias);
    }

    #[test]
    fn loads_provider_overlay_and_keeps_legacy_gemini() {
        let dir = std::env::temp_dir().join(format!("xmesh-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cluster = dir.join("cluster.yaml");
        let local = dir.join("local.yaml");
        std::fs::write(
            &cluster,
            r#"
node:
  id: node-a
  mode: node
  listen_addr: "127.0.0.1:8443"
  hmac_secret_path: "/tmp/hmac.key"
storage:
  primary_url: null
  fallback_sqlite: "/tmp/mesh.db"
git:
  bare_repos_root: null
gemini:
  chat_model: "gemini-2.5-pro"
  api_key_env: "GEMINI_API_KEY"
"#,
        )
        .unwrap();
        std::fs::write(
            &local,
            r#"
models:
  default: "local/coder"
  providers:
    - id: local
      kind: auto
      base_url: "http://127.0.0.1:11434/v1"
      discover: true
      coding_bias: true
"#,
        )
        .unwrap();

        let cfg = AppConfig::load(cluster.to_str().unwrap(), local.to_str().unwrap()).unwrap();
        assert!(matches!(cfg.node.mode, NodeMode::Node));
        assert_eq!(cfg.node.http_addr, "127.0.0.1:8080");
        assert_eq!(cfg.models.default, "local/coder");
        assert_eq!(cfg.models.providers.len(), 1);
        assert_eq!(cfg.models.providers[0].kind, "auto");
        assert_eq!(cfg.models.providers[0].timeout_secs, 300);
        assert_eq!(cfg.gemini.chat_model, "gemini-2.5-pro");
        assert_eq!(cfg.schema, SchemaVersion(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_v1_is_accepted_and_empty_node_id_is_rejected() {
        let dir = std::env::temp_dir().join(format!("xmesh-schema-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cluster = dir.join("cluster.yaml");
        let local = dir.join("local.yaml");
        std::fs::write(&local, "schema: v1\n").unwrap();
        std::fs::write(
            &cluster,
            r#"
schema: 1
node:
  id: "  node-a  "
  mode: node
  listen_addr: "127.0.0.1:8443"
  hmac_secret_path: "/tmp/hmac.key"
storage:
  primary_url: null
  fallback_sqlite: "/tmp/mesh.db"
git:
  bare_repos_root: null
"#,
        )
        .unwrap();
        let cfg = AppConfig::load(cluster.to_str().unwrap(), local.to_str().unwrap()).unwrap();
        assert_eq!(cfg.schema, SchemaVersion(1));
        assert_eq!(cfg.node.id, "node-a");
        assert_eq!(cfg.node.coordinator_priority(), 10);
        assert!(!cfg.idle_jobs.enabled);
        assert_eq!(cfg.idle_jobs.idle_threshold_secs, 1800);
        assert_eq!(cfg.models.seat_wait_timeout_secs, 45);
        assert!(cfg.allow_tools_for("any/model"));
        assert!(cfg.sandbox_tools_for("any/model").is_none());
        assert!(!cfg.knowledge.active());
        assert_eq!(cfg.knowledge.sync_mode, "manual");
        std::fs::write(
            &cluster,
            r#"
node:
  id: "   "
  mode: node
  listen_addr: "127.0.0.1:8443"
  hmac_secret_path: "/tmp/hmac.key"
storage:
  primary_url: null
  fallback_sqlite: "/tmp/mesh.db"
git:
  bare_repos_root: null
"#,
        )
        .unwrap();
        let err = AppConfig::load(cluster.to_str().unwrap(), local.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("node.id"), "{err}");
        std::fs::write(&local, "schema: 2\n").unwrap();
        std::fs::write(
            &cluster,
            r#"
node:
  id: node-a
  mode: node
  listen_addr: "127.0.0.1:8443"
  hmac_secret_path: "/tmp/hmac.key"
storage:
  primary_url: null
  fallback_sqlite: "/tmp/mesh.db"
git:
  bare_repos_root: null
"#,
        )
        .unwrap();
        let err = AppConfig::load(cluster.to_str().unwrap(), local.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("schema"), "{err}");
        std::fs::write(&local, "schema: v1\n").unwrap();
        std::fs::write(
            &cluster,
            r#"
schema: 1
node:
  id: node-a
  mode: node
  listen_addr: "127.0.0.1:8443"
  hmac_secret_path: "/tmp/hmac.key"
storage:
  primary_url: null
  fallback_sqlite: "/tmp/mesh.db"
git:
  bare_repos_root: null
models:
  providers:
    - id: gemini
      kind: gemini
      tool_protocol: native
"#,
        )
        .unwrap();
        let err = AppConfig::load(cluster.to_str().unwrap(), local.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot use tool_protocol native"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reasoning_effort_overlay_keeps_the_later_choice() {
        let mut under = Sampling::default();
        under.reasoning_effort = Some(ReasoningEffort::Low);
        let mut over = Sampling::default();
        over.reasoning_effort = Some(ReasoningEffort::High);
        assert_eq!(
            under.overlay(over).reasoning_effort,
            Some(ReasoningEffort::High)
        );
        assert_eq!(ReasoningEffort::parse("HIGH"), Some(ReasoningEffort::High));
        assert!(ReasoningEffort::parse("loud").is_none());
    }
}
