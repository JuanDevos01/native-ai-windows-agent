//! Configuration schema — typed replacements for nanobot's Pydantic models.
//!
//! Hierarchy: `Config` → `AgentsConfig`, `ProvidersConfig`, `ChannelsConfig`,
//! `ToolsConfig`, `GatewayConfig`, `HttpServerConfig`.
//!
//! JSON on disk uses **camelCase** keys; Rust uses snake_case.
//! We use `#[serde(rename_all = "camelCase")]` to handle the conversion.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ─────────────────────────────────────────────
// Root Config
// ─────────────────────────────────────────────

/// Root configuration — loaded from `~/.metis/config.json` + env vars.
///
/// Replaces nanobot's `Config(BaseSettings)`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    pub agents: AgentsConfig,
    pub providers: ProvidersConfig,
    pub channels: ChannelsConfig,
    pub tools: ToolsConfig,
    pub gateway: GatewayConfig,
    #[serde(default)]
    pub transcription: TranscriptionConfig,
    /// Local HTTP API for the agent (`metis serve`).
    #[serde(default)]
    pub http_server: HttpServerConfig,
    /// Periodic background heartbeat (reads HEARTBEAT.md).
    #[serde(default)]
    pub heartbeat: HeartbeatConfig,
    /// Semantic long-term memory (SQLite store, session compaction, recall).
    #[serde(default)]
    pub memory: MemoryConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            agents: AgentsConfig::default(),
            providers: ProvidersConfig::default(),
            channels: ChannelsConfig::default(),
            tools: ToolsConfig::default(),
            gateway: GatewayConfig::default(),
            transcription: TranscriptionConfig::default(),
            http_server: HttpServerConfig::default(),
            heartbeat: HeartbeatConfig::default(),
            memory: MemoryConfig::default(),
        }
    }
}

/// Semantic long-term memory configuration.
///
/// Memory entries live in `~/.metis/memory.db`. When a session grows past
/// `compactionThreshold` messages, the oldest messages are summarized by the
/// LLM (one call, only when the threshold is crossed — no scheduled token
/// spend), stored as a searchable memory, and replaced in the session by the
/// summary. The `topK` most relevant memories are recalled into context on
/// each message.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MemoryConfig {
    /// Whether semantic memory (store, recall, compaction) is active.
    pub enabled: bool,
    /// Embedding model for vector search, e.g. `"text-embedding-3-small"`
    /// (OpenAI) or `"ollama/nomic-embed-text"` (free, local). Empty (default)
    /// = keyword-only search; everything still works, just less fuzzy.
    pub embedding_model: String,
    /// Compact a session once it exceeds this many messages. Must stay below
    /// the 50-message context window or old messages fall off before being
    /// summarized. 0 disables compaction.
    pub compaction_threshold: u32,
    /// How many recent messages survive compaction verbatim.
    pub keep_recent: u32,
    /// How many recalled memories to inject into context per message.
    pub top_k: u32,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            embedding_model: String::new(),
            compaction_threshold: 40,
            keep_recent: 20,
            top_k: 5,
        }
    }
}

/// Background heartbeat configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HeartbeatConfig {
    /// Whether the periodic heartbeat runs at all.
    pub enabled: bool,
    /// Minutes between heartbeat ticks (clamped to a minimum of 1).
    pub interval_minutes: u64,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_minutes: 30,
        }
    }
}

impl HeartbeatConfig {
    /// Effective interval in seconds (minimum 60s to avoid hammering the model).
    pub fn interval_seconds(&self) -> u64 {
        self.interval_minutes.max(1) * 60
    }
}

// ─────────────────────────────────────────────
// Agents
// ─────────────────────────────────────────────

/// Agent configuration container.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentsConfig {
    pub defaults: AgentDefaults,
    /// Additional named agents, each with its own model.
    ///
    /// ```json
    /// "roster": {
    ///   "planner": { "model": "claude-opus-5", "description": "plans and reviews" },
    ///   "worker":  { "model": "ollama/qwen2.5-coder", "description": "local file work" }
    /// }
    /// ```
    ///
    /// The primary agent is always `main` and uses `defaults.model`.
    #[serde(default)]
    pub roster: std::collections::BTreeMap<String, RosterAgent>,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            defaults: AgentDefaults::default(),
            roster: std::collections::BTreeMap::new(),
        }
    }
}

/// One named agent in the roster.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct RosterAgent {
    /// Model id, in the same form as `defaults.model` - a cloud model
    /// (`claude-opus-5`, `minimax/MiniMax-M2.7`) or a local one
    /// (`ollama/llama3.1`).
    pub model: String,
    /// This agent's job. It is told to the agent as its role, and offered to
    /// the main agent so it knows what to hand over.
    pub description: String,
    /// Whether the agent gets tools. Turn off for text-only models (a small
    /// local model that cannot call tools reliably), which then only receive
    /// text jobs: summarise, translate, rewrite.
    pub tools: bool,
}

impl Default for RosterAgent {
    fn default() -> Self {
        Self {
            model: String::new(),
            description: String::new(),
            tools: true,
        }
    }
}

/// An agent as the rest of the system sees it, main included.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentSpec {
    pub name: String,
    pub model: String,
    pub description: String,
    pub tools: bool,
}

/// The name of the primary agent. Reserved: a roster entry cannot use it.
pub const MAIN_AGENT: &str = "main";

impl AgentsConfig {
    /// Every agent, `main` first, then the roster in name order.
    pub fn all_agents(&self) -> Vec<AgentSpec> {
        let mut out = vec![AgentSpec {
            name: MAIN_AGENT.to_string(),
            model: self.defaults.model.clone(),
            description: "Primary agent: talks to you on every channel.".to_string(),
            tools: true,
        }];
        for (name, a) in &self.roster {
            if name == MAIN_AGENT {
                continue; // reported by `roster_problems`, never silently merged
            }
            out.push(AgentSpec {
                name: name.clone(),
                model: a.model.clone(),
                description: a.description.clone(),
                tools: a.tools,
            });
        }
        out
    }

    /// Look an agent up by name.
    pub fn agent(&self, name: &str) -> Option<AgentSpec> {
        self.all_agents().into_iter().find(|a| a.name == name)
    }

    /// Configuration mistakes in the roster, as human-readable lines.
    ///
    /// Returned rather than silently tolerated: a misnamed agent that quietly
    /// does nothing is exactly the kind of failure this harness keeps hiding.
    pub fn roster_problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (name, a) in &self.roster {
            if name == MAIN_AGENT {
                out.push(format!(
                    "roster entry \"{MAIN_AGENT}\" is reserved for the primary agent; set \
                     agents.defaults.model instead"
                ));
                continue;
            }
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
            {
                out.push(format!(
                    "agent name \"{name}\" must be lowercase letters, digits, '-' or '_'"
                ));
            }
            if a.model.trim().is_empty() {
                out.push(format!("agent \"{name}\" has no model"));
            }
            if a.description.trim().is_empty() {
                out.push(format!(
                    "agent \"{name}\" has no description - without a job the main agent \
                     cannot tell when to hand it work"
                ));
            }
        }
        out
    }
}

/// Default agent settings.
///
/// Replaces nanobot's `AgentDefaults`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentDefaults {
    /// Default workspace directory.
    pub workspace: String,
    /// Default LLM model identifier.
    pub model: String,
    /// Optional model for spawned subagents. Empty = use the same model as `model`.
    /// Lets you run cheaper/faster subagents (or a different provider) than the main agent.
    #[serde(default)]
    pub subagent_model: String,
    /// Maximum tokens to generate per response.
    pub max_tokens: u32,
    /// Sampling temperature (0.0 – 2.0).
    pub temperature: f64,
    /// Maximum tool-calling loop iterations before forcing a response.
    pub max_tool_iterations: u32,
    /// When true, each LLM turn that includes `reasoning_content` is logged as JSON at DEBUG
    /// with tracing target `metis_thinking` (enable with `metis gateway --logs` or `RUST_LOG=metis_thinking=debug`).
    #[serde(default = "default_true")]
    pub log_thinking_json: bool,
    /// When true, assistant replies sent to Telegram, Discord, or WhatsApp may include fenced
    /// markdown code blocks (``` ... ```). When false (default), those blocks are replaced with
    /// a short placeholder in outbound messages only; session history still stores the full text.
    #[serde(default = "default_false")]
    pub include_fenced_code_in_chat_apps: bool,
    /// When false (default), Telegram/Discord/WhatsApp outbound messages replace `<<<EXEC_RESULT>>>`
    /// blocks with a one-line summary instead of full command output.
    #[serde(default = "default_false")]
    pub include_exec_output_in_chat_apps: bool,
    /// When true (default), replies get a small footer with the turn's token usage
    /// (input/output tokens and LLM call count). Wire-only; not stored in session history.
    #[serde(default = "default_true")]
    pub show_token_usage: bool,
    /// Context window (num_ctx) requested from Ollama in direct chat mode
    /// (chat-only local models, e.g. gemma3). Match this to the Ollama app's
    /// "Context length" setting so switching between Metis and the app does
    /// not reload the model. `0` = built-in default (8192). Larger values use
    /// more RAM and slow down cold prompt evaluation on CPU-only machines.
    #[serde(default = "default_chat_context_length")]
    pub chat_context_length: u32,
}

fn default_chat_context_length() -> u32 {
    8192
}

fn default_true() -> bool {
    true
}

fn default_false() -> bool {
    false
}

impl Default for AgentDefaults {
    fn default() -> Self {
        Self {
            workspace: "~/.metis/workspace".to_string(),
            model: "anthropic/claude-sonnet-5-5".to_string(),
            subagent_model: String::new(),
            max_tokens: 8192,
            temperature: 0.7,
            max_tool_iterations: 20,
            log_thinking_json: true,
            include_fenced_code_in_chat_apps: false,
            include_exec_output_in_chat_apps: true,
            show_token_usage: true,
            chat_context_length: default_chat_context_length(),
        }
    }
}

// ─────────────────────────────────────────────
// Providers
// ─────────────────────────────────────────────

/// Configuration for a single LLM provider (API key, base URL, headers).
///
/// Replaces nanobot's `ProviderConfig`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderConfig {
    /// API key for authentication.
    #[serde(default)]
    pub api_key: String,
    /// Custom API base URL (overrides provider default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    /// Extra HTTP headers to send with each request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_headers: Option<HashMap<String, String>>,
}

impl ProviderConfig {
    /// Whether this provider has a configured API key.
    pub fn is_configured(&self) -> bool {
        !self.api_key.is_empty()
    }
}

/// All provider configurations.
///
/// One `ProviderConfig` per supported LLM backend.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProvidersConfig {
    #[serde(default)]
    pub anthropic: ProviderConfig,
    #[serde(default)]
    pub openai: ProviderConfig,
    #[serde(default)]
    pub openrouter: ProviderConfig,
    #[serde(default)]
    pub deepseek: ProviderConfig,
    #[serde(default)]
    pub groq: ProviderConfig,
    #[serde(default)]
    pub zhipu: ProviderConfig,
    #[serde(default)]
    pub dashscope: ProviderConfig,
    #[serde(default)]
    pub vllm: ProviderConfig,
    #[serde(default)]
    pub gemini: ProviderConfig,
    #[serde(default)]
    pub moonshot: ProviderConfig,
    #[serde(default)]
    pub minimax: ProviderConfig,
    #[serde(default)]
    pub aihubmix: ProviderConfig,
    /// Local Ollama server (OpenAI-compatible). No API key required;
    /// defaults to http://localhost:11434/v1.
    #[serde(default)]
    pub ollama: ProviderConfig,
    /// Local LM Studio server (OpenAI-compatible). No API key required;
    /// defaults to http://localhost:1234/v1.
    #[serde(default)]
    pub lmstudio: ProviderConfig,
    /// Local llama.cpp `llama-server` (OpenAI-compatible). No API key required;
    /// defaults to http://localhost:8080/v1.
    #[serde(default)]
    pub llamacpp: ProviderConfig,
    /// Local Jan server (OpenAI-compatible). Defaults to http://localhost:1337/v1.
    #[serde(default)]
    pub jan: ProviderConfig,
}

impl ProvidersConfig {
    /// Get a provider config by name (e.g. `"anthropic"`).
    pub fn get_by_name(&self, name: &str) -> Option<&ProviderConfig> {
        match name {
            "anthropic" => Some(&self.anthropic),
            "openai" => Some(&self.openai),
            "openrouter" => Some(&self.openrouter),
            "deepseek" => Some(&self.deepseek),
            "groq" => Some(&self.groq),
            "zhipu" => Some(&self.zhipu),
            "dashscope" => Some(&self.dashscope),
            "vllm" => Some(&self.vllm),
            "gemini" => Some(&self.gemini),
            "moonshot" => Some(&self.moonshot),
            "minimax" => Some(&self.minimax),
            "aihubmix" => Some(&self.aihubmix),
            "ollama" => Some(&self.ollama),
            "lmstudio" => Some(&self.lmstudio),
            "llamacpp" => Some(&self.llamacpp),
            "jan" => Some(&self.jan),
            _ => None,
        }
    }

    /// Convert to a HashMap<String, ProviderConfig> for use with the provider registry.
    pub fn to_map(&self) -> HashMap<String, ProviderConfig> {
        let mut map = HashMap::new();
        let entries: &[(&str, &ProviderConfig)] = &[
            ("anthropic", &self.anthropic),
            ("openai", &self.openai),
            ("openrouter", &self.openrouter),
            ("deepseek", &self.deepseek),
            ("groq", &self.groq),
            ("zhipu", &self.zhipu),
            ("dashscope", &self.dashscope),
            ("vllm", &self.vllm),
            ("gemini", &self.gemini),
            ("moonshot", &self.moonshot),
            ("minimax", &self.minimax),
            ("aihubmix", &self.aihubmix),
            ("ollama", &self.ollama),
            ("lmstudio", &self.lmstudio),
            ("llamacpp", &self.llamacpp),
            ("jan", &self.jan),
        ];
        for (name, config) in entries {
            map.insert(name.to_string(), (*config).clone());
        }
        map
    }
}

// ─────────────────────────────────────────────
// Channels
// ─────────────────────────────────────────────

/// All channel configurations.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChannelsConfig {
    #[serde(default)]
    pub telegram: TelegramConfig,
    #[serde(default)]
    pub discord: DiscordConfig,
    #[serde(default)]
    pub whatsapp: WhatsAppConfig,
    #[serde(default)]
    pub feishu: FeishuConfig,
    #[serde(default)]
    pub dingtalk: DingTalkConfig,
    #[serde(default)]
    pub slack: SlackConfig,
    #[serde(default)]
    pub email: EmailConfig,
    #[serde(default)]
    pub qq: QQConfig,
    #[serde(default)]
    pub mochat: MochatConfig,
}

/// Telegram channel config.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TelegramConfig {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub allowed_users: Vec<String>,
}

/// Discord channel config.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DiscordConfig {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub allowed_users: Vec<String>,
}

/// WhatsApp channel config.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WhatsAppConfig {
    #[serde(default)]
    pub bridge_url: String,
    #[serde(default)]
    pub allowed_users: Vec<String>,
}

/// Feishu/Lark channel config.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FeishuConfig {
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub app_secret: String,
    #[serde(default)]
    pub allowed_users: Vec<String>,
}

/// DingTalk channel config.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DingTalkConfig {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub allowed_users: Vec<String>,
}

/// Slack channel config.
///
/// Supports two-tiered access control:
/// - DMs: controlled by `dm.enabled` + `dm.policy` + `dm.allow_from`
/// - Channels/groups: controlled by `group_policy` + `group_allow_from`
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SlackConfig {
    /// Bot token (`xoxb-...`) — required.
    #[serde(default)]
    pub bot_token: String,
    /// App-level token (`xapp-...`) — required for Socket Mode.
    #[serde(default)]
    pub app_token: String,
    /// Flat allowed-users list (user IDs). Empty = allow everyone.
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// Group/channel response policy: `"mention"` (default), `"open"`, or `"allowlist"`.
    #[serde(default = "default_group_policy")]
    pub group_policy: String,
    /// Channel IDs allowed when `group_policy = "allowlist"`.
    #[serde(default)]
    pub group_allow_from: Vec<String>,
    /// DM-specific settings.
    #[serde(default)]
    pub dm: SlackDMConfig,
}

fn default_group_policy() -> String {
    "mention".to_string()
}

/// Slack DM-specific settings.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SlackDMConfig {
    /// Whether DMs are enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// DM access policy: `"open"` (default) or `"allowlist"`.
    #[serde(default = "default_dm_policy")]
    pub policy: String,
    /// User IDs allowed when `policy = "allowlist"`.
    #[serde(default)]
    pub allow_from: Vec<String>,
}

fn default_dm_policy() -> String {
    "open".to_string()
}

impl Default for SlackDMConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            policy: "open".to_string(),
            allow_from: Vec::new(),
        }
    }
}

/// Email channel config.
///
/// Supports IMAP polling for inbound + SMTP for outbound.
/// Thread tracking via subject prefix + In-Reply-To headers.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EmailConfig {
    // ── IMAP settings ──
    /// IMAP server hostname.
    #[serde(default)]
    pub imap_host: String,
    /// IMAP server port (default 993 for IMAPS).
    #[serde(default = "default_imap_port")]
    pub imap_port: u16,
    /// IMAP login username.
    #[serde(default)]
    pub imap_username: String,
    /// IMAP login password.
    #[serde(default)]
    pub imap_password: String,
    /// IMAP folder to poll (default "INBOX").
    #[serde(default = "default_imap_mailbox")]
    pub imap_mailbox: String,
    /// Use IMAPS (TLS from the start). Default true.
    #[serde(default = "default_true")]
    pub imap_use_ssl: bool,

    /// What to do with mail from senders NOT in `allowed_users`:
    ///
    /// - `"allowlist_only"` (default) — ignore them entirely.
    /// - `"approval"` — the agent answers, but the reply is held in
    ///   `~/.metis/pending_replies.json` until a human approves it in the
    ///   desktop app. Nothing is sent unseen.
    /// - `"all"` — reply to anyone. Not advisable on a real mailbox: it
    ///   answers newsletters and spam too.
    ///
    /// Allow-listed senders are always answered automatically.
    #[serde(default = "default_reply_policy")]
    pub reply_policy: String,

    // ── Microsoft Graph settings (Office 365) ──
    /// Backend used for mail: "imap" (default) or "graph".
    ///
    /// Office 365 requires "graph": Microsoft disabled Basic authentication
    /// for IMAP/POP/SMTP in Exchange Online on 2022-10-01, so the IMAP
    /// backend cannot authenticate against it at all (the server answers
    /// `NO AUTHENTICATE failed`). App passwords do not help — they are
    /// themselves Basic auth. Other providers still work fine over IMAP.
    #[serde(default = "default_email_provider")]
    pub provider: String,
    /// Azure AD directory (tenant) ID.
    #[serde(default)]
    pub graph_tenant_id: String,
    /// Azure AD application (client) ID.
    #[serde(default)]
    pub graph_client_id: String,
    /// Azure AD client secret value.
    #[serde(default)]
    pub graph_client_secret: String,
    /// Mailbox to read, as UPN or object id (e.g. "info@contoso.com").
    #[serde(default)]
    pub graph_user_id: String,

    // ── SMTP settings ──
    /// SMTP server hostname.
    #[serde(default)]
    pub smtp_host: String,
    /// SMTP server port (default 587 for STARTTLS).
    #[serde(default = "default_smtp_port")]
    pub smtp_port: u16,
    /// SMTP login username.
    #[serde(default)]
    pub smtp_username: String,
    /// SMTP login password.
    #[serde(default)]
    pub smtp_password: String,
    /// Use STARTTLS for SMTP (default true).
    #[serde(default = "default_true")]
    pub smtp_use_tls: bool,
    /// Use implicit TLS/SMTPS (default false, for port 465).
    #[serde(default)]
    pub smtp_use_ssl: bool,
    /// Sender address for outbound; falls back to smtp_username.
    #[serde(default)]
    pub from_address: String,

    // ── Behavior ──
    /// Poll interval in seconds (minimum 5, default 30).
    #[serde(default = "default_poll_interval")]
    pub poll_interval_seconds: u32,
    /// Mark fetched emails as \\Seen (default true).
    #[serde(default = "default_true")]
    pub mark_seen: bool,
    /// Truncate email body to this many characters (default 12000).
    #[serde(default = "default_max_body_chars")]
    pub max_body_chars: u32,
    /// Subject prefix for replies (default "Re: ").
    #[serde(default = "default_subject_prefix")]
    pub subject_prefix: String,
    /// Allowed sender emails (empty = allow everyone).
    #[serde(default)]
    pub allowed_users: Vec<String>,
}

fn default_reply_policy() -> String {
    "allowlist_only".to_string()
}

fn default_email_provider() -> String {
    "imap".to_string()
}

fn default_imap_port() -> u16 { 993 }
fn default_smtp_port() -> u16 { 587 }
fn default_imap_mailbox() -> String { "INBOX".to_string() }
fn default_poll_interval() -> u32 { 30 }
fn default_max_body_chars() -> u32 { 12000 }
fn default_subject_prefix() -> String { "Re: ".to_string() }

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            imap_host: String::new(),
            imap_port: 993,
            imap_username: String::new(),
            imap_password: String::new(),
            imap_mailbox: "INBOX".to_string(),
            imap_use_ssl: true,
            provider: default_email_provider(),
            reply_policy: default_reply_policy(),
            graph_tenant_id: String::new(),
            graph_client_id: String::new(),
            graph_client_secret: String::new(),
            graph_user_id: String::new(),
            smtp_host: String::new(),
            smtp_port: 587,
            smtp_username: String::new(),
            smtp_password: String::new(),
            smtp_use_tls: true,
            smtp_use_ssl: false,
            from_address: String::new(),
            poll_interval_seconds: 30,
            mark_seen: true,
            max_body_chars: 12000,
            subject_prefix: "Re: ".to_string(),
            allowed_users: Vec::new(),
        }
    }
}

/// QQ channel config.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QQConfig {
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub app_secret: String,
    #[serde(default)]
    pub allowed_users: Vec<String>,
}

/// Mochat channel config.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MochatConfig {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub allowed_users: Vec<String>,
    #[serde(default)]
    pub mention: MochatMentionConfig,
    #[serde(default)]
    pub groups: HashMap<String, MochatGroupRule>,
}

/// Mochat mention settings.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MochatMentionConfig {
    #[serde(default)]
    pub enabled: bool,
}

/// Mochat group rule.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MochatGroupRule {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub mention_only: bool,
}

// ─────────────────────────────────────────────
// Tools
// ─────────────────────────────────────────────

/// Tool configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ToolsConfig {
    /// Web tools configuration (search, fetch).
    #[serde(default)]
    pub web: WebToolsConfig,
    /// Shell exec tool configuration.
    #[serde(default)]
    pub exec: ExecToolConfig,
    /// Whether to restrict file/exec operations to the workspace directory.
    #[serde(default)]
    pub restrict_to_workspace: bool,
    /// SharePoint document access via Microsoft Graph.
    #[serde(default)]
    pub sharepoint: SharePointConfig,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            web: WebToolsConfig::default(),
            exec: ExecToolConfig::default(),
            restrict_to_workspace: false,
            sharepoint: SharePointConfig::default(),
        }
    }
}

/// SharePoint document access via Microsoft Graph.
///
/// Deliberately opt-in and site-scoped. The `Sites.Selected` application
/// permission grants nothing until an administrator authorizes each named
/// site, which is the SharePoint equivalent of the mailbox scoping applied
/// to email — unlike `Sites.Read.All`, which would expose every site in the
/// tenant.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SharePointConfig {
    /// Register the SharePoint tools at all.
    pub enabled: bool,
    /// Sites the app may read, as `host:/sites/Name`, e.g.
    /// `contoso.sharepoint.com:/sites/Finance`. The first entry is the
    /// default when a tool call does not name a site.
    pub sites: Vec<String>,
    /// Optional credential overrides. When empty the Graph app already
    /// configured for email is reused, so the secret lives in one place.
    pub tenant_id: String,
    pub client_id: String,
    pub client_secret: String,
}

/// Web tools configuration.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WebToolsConfig {
    #[serde(default)]
    pub search: WebSearchConfig,
}

/// Web search configuration (Brave API).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WebSearchConfig {
    /// Brave Search API key.
    #[serde(default)]
    pub api_key: String,
    /// Maximum number of search results to return.
    pub max_results: u32,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            max_results: 5,
        }
    }
}

/// Shell exec tool configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExecToolConfig {
    /// Timeout in seconds for shell commands.
    pub timeout: u64,
    /// Shell backend selection (e.g. "powershell", "cmd", "sh").
    #[serde(default = "default_exec_shell")]
    pub shell: String,
    /// Permission policy: "unsafe_only" (default), "always", or "poweruser".
    #[serde(default = "default_exec_permission_mode")]
    pub permission_mode: String,
}

impl Default for ExecToolConfig {
    fn default() -> Self {
        Self {
            timeout: 180,
            shell: default_exec_shell(),
            permission_mode: default_exec_permission_mode(),
        }
    }
}

fn default_exec_shell() -> String {
    if cfg!(target_os = "windows") {
        "powershell".to_string()
    } else {
        "sh".to_string()
    }
}

fn default_exec_permission_mode() -> String {
    "unsafe_only".to_string()
}

// ─────────────────────────────────────────────
// Gateway
// ─────────────────────────────────────────────

/// Voice transcription configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TranscriptionConfig {
    /// Whether voice transcription is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Transcription provider:
    /// - **`groq`**: Groq-hosted Whisper (`whisper-large-v3`), uses `providers.groq.apiKey` / `GROQ_API_KEY` / `apiKey`.
    /// - **`local`**, **`openai_compatible`**, **`custom`**: local or self-hosted Whisper server with an **OpenAI-compatible**
    ///   `POST .../audio/transcriptions` multipart API (many fast-whisper / LocalAI setups).
    /// - **`whisper_cpp`**: run `whisper.cpp` CLI locally (Windows-friendly, no HTTP). Requires `whisperCpp.modelPath`.
    #[serde(default = "default_groq")]
    pub provider: String,
    /// HTTP base ending in **`/v1`** (preferred), e.g. `http://127.0.0.1:8080/v1`, or a full URL that already ends in
    /// **`/audio/transcriptions`**. Required for `provider=local|openai_compatible|custom`; optional for Groq overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    /// API key for the transcription provider.
    /// Falls back to `GROQ_API_KEY` env var if empty **when provider is Groq**.
    #[serde(default)]
    pub api_key: String,
    /// Whisper model name.
    #[serde(default = "default_whisper_model")]
    pub model: String,
    /// whisper.cpp CLI options (used when `provider="whisper_cpp"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whisper_cpp: Option<WhisperCppConfig>,
}

fn default_groq() -> String { "groq".into() }
fn default_whisper_model() -> String { "whisper-large-v3".into() }

impl Default for TranscriptionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: "groq".into(),
            api_base: None,
            api_key: String::new(),
            model: "whisper-large-v3".into(),
            whisper_cpp: None,
        }
    }
}

/// Local whisper.cpp CLI configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WhisperCppConfig {
    /// Path to `whisper-cli.exe` (or `main.exe` depending on your build).
    ///
    /// If omitted, Metis will try to execute `whisper-cli.exe` from `PATH`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
    /// Path to a ggml/gguf model file, e.g. `models/ggml-base.bin`.
    #[serde(default)]
    pub model_path: String,
    /// Extra arguments appended after Metis' required args.
    #[serde(default)]
    pub extra_args: Vec<String>,
}

impl Default for WhisperCppConfig {
    fn default() -> Self {
        Self {
            exe_path: None,
            model_path: String::new(),
            extra_args: Vec::new(),
        }
    }
}

/// HTTP gateway configuration (for incoming webhooks / REST API).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GatewayConfig {
    /// Listen address.
    pub host: String,
    /// Listen port.
    pub port: u16,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".to_string(),
            port: 18790,
        }
    }
}

/// Local HTTP agent API (`metis serve`) — Axum on Windows/Linux/macOS.
///
/// Defaults bind to **loopback** so the agent is not exposed on the LAN unless configured.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HttpServerConfig {
    /// Bind address (e.g. `127.0.0.1` or `0.0.0.0`).
    pub host: String,
    /// TCP port (default does not collide with `gateway.port`).
    pub port: u16,
    /// If non-empty, require `Authorization: Bearer <apiKey>` on `/v1/*`.
    #[serde(default)]
    pub api_key: String,
}

impl Default for HttpServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 18791,
            api_key: String::new(),
        }
    }
}

// ─────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.agents.defaults.max_tokens, 8192);
        assert_eq!(config.agents.defaults.temperature, 0.7);
        assert_eq!(config.agents.defaults.max_tool_iterations, 20);
        assert!(config.agents.defaults.log_thinking_json);
        assert!(!config.agents.defaults.include_fenced_code_in_chat_apps);
        assert!(config.agents.defaults.include_exec_output_in_chat_apps);
        assert_eq!(config.gateway.port, 18790);
        assert_eq!(config.http_server.port, 18791);
        assert_eq!(config.http_server.host, "127.0.0.1");
        assert!(!config.tools.restrict_to_workspace);
    }

    #[test]
    fn test_config_from_json_camel_case() {
        let json = serde_json::json!({
            "agents": {
                "defaults": {
                    "model": "gpt-4o",
                    "maxTokens": 4096,
                    "temperature": 0.5,
                    "maxToolIterations": 10
                }
            },
            "gateway": {
                "host": "127.0.0.1",
                "port": 9090
            }
        });

        let config: Config = serde_json::from_value(json).unwrap();
        assert_eq!(config.agents.defaults.model, "gpt-4o");
        assert_eq!(config.agents.defaults.max_tokens, 4096);
        assert_eq!(config.agents.defaults.temperature, 0.5);
        assert_eq!(config.agents.defaults.max_tool_iterations, 10);
        assert_eq!(config.gateway.host, "127.0.0.1");
        assert_eq!(config.gateway.port, 9090);
        assert!(config.agents.defaults.log_thinking_json);
        assert!(!config.agents.defaults.include_fenced_code_in_chat_apps);
        // Defaults preserved for missing fields
        assert!(!config.tools.restrict_to_workspace);
        assert_eq!(config.tools.exec.timeout, 180);
    }

    #[test]
    fn test_config_serialization_round_trip() {
        let config = Config::default();
        let json_str = serde_json::to_string_pretty(&config).unwrap();
        let deserialized: Config = serde_json::from_str(&json_str).unwrap();
        assert_eq!(deserialized.agents.defaults.model, config.agents.defaults.model);
        assert_eq!(deserialized.gateway.port, config.gateway.port);
    }

    #[test]
    fn test_config_json_uses_camel_case() {
        let config = Config::default();
        let json = serde_json::to_value(&config).unwrap();
        // Should use camelCase keys
        assert!(json["agents"]["defaults"].get("maxTokens").is_some());
        assert!(json["agents"]["defaults"].get("maxToolIterations").is_some());
        assert!(json["agents"]["defaults"].get("logThinkingJson").is_some());
        assert!(json["agents"]["defaults"].get("includeFencedCodeInChatApps").is_some());
        assert!(json["agents"]["defaults"].get("includeExecOutputInChatApps").is_some());
        assert!(json["tools"].get("restrictToWorkspace").is_some());
        // Should NOT have snake_case keys
        assert!(json["agents"]["defaults"].get("max_tokens").is_none());
    }

    #[test]
    fn test_provider_config_is_configured() {
        let empty = ProviderConfig::default();
        assert!(!empty.is_configured());

        let with_key = ProviderConfig {
            api_key: "sk-123".to_string(),
            ..Default::default()
        };
        assert!(with_key.is_configured());
    }

    #[test]
    fn test_providers_get_by_name() {
        let mut providers = ProvidersConfig::default();
        providers.anthropic.api_key = "sk-ant-123".to_string();

        assert!(providers.get_by_name("anthropic").unwrap().is_configured());
        assert!(!providers.get_by_name("openai").unwrap().is_configured());
        assert!(providers.get_by_name("nonexistent").is_none());
    }

    #[test]
    fn test_partial_json_uses_defaults() {
        let json = serde_json::json!({
            "providers": {
                "anthropic": {
                    "apiKey": "sk-ant-test"
                }
            }
        });

        let config: Config = serde_json::from_value(json).unwrap();
        assert_eq!(config.providers.anthropic.api_key, "sk-ant-test");
        // All other providers should have empty defaults
        assert!(!config.providers.openai.is_configured());
        assert!(!config.providers.groq.is_configured());
        // Agent defaults still present
        assert_eq!(config.agents.defaults.max_tokens, 8192);
    }

    #[test]
    fn test_channel_config_from_json() {
        let json = serde_json::json!({
            "channels": {
                "telegram": {
                    "token": "bot123:ABC",
                    "allowedUsers": ["user1", "user2"]
                },
                "slack": {
                    "botToken": "xoxb-123",
                    "appToken": "xapp-456",
                    "dm": {
                        "enabled": true
                    }
                }
            }
        });

        let config: Config = serde_json::from_value(json).unwrap();
        assert_eq!(config.channels.telegram.token, "bot123:ABC");
        assert_eq!(config.channels.telegram.allowed_users, vec!["user1", "user2"]);
        assert_eq!(config.channels.slack.bot_token, "xoxb-123");
        assert!(config.channels.slack.dm.enabled);
    }

    #[test]
    fn test_tools_config_from_json() {
        let json = serde_json::json!({
            "tools": {
                "web": {
                    "search": {
                        "apiKey": "brave-key-123",
                        "maxResults": 10
                    }
                },
                "exec": {
                    "timeout": 120
                },
                "restrictToWorkspace": true
            }
        });

        let config: Config = serde_json::from_value(json).unwrap();
        assert_eq!(config.tools.web.search.api_key, "brave-key-123");
        assert_eq!(config.tools.web.search.max_results, 10);
        assert_eq!(config.tools.exec.timeout, 120);
        assert!(config.tools.restrict_to_workspace);
    }

    #[test]
    fn test_memory_config_defaults_and_json() {
        let config = Config::default();
        assert!(config.memory.enabled);
        assert_eq!(config.memory.compaction_threshold, 40);
        assert_eq!(config.memory.keep_recent, 20);
        assert_eq!(config.memory.top_k, 5);
        assert!(config.memory.embedding_model.is_empty());

        let json = serde_json::json!({
            "memory": {
                "embeddingModel": "ollama/nomic-embed-text",
                "compactionThreshold": 30,
                "enabled": true
            }
        });
        let config: Config = serde_json::from_value(json).unwrap();
        assert_eq!(config.memory.embedding_model, "ollama/nomic-embed-text");
        assert_eq!(config.memory.compaction_threshold, 30);
        // Unspecified fields keep defaults
        assert_eq!(config.memory.keep_recent, 20);
    }

    #[test]
    fn test_empty_json_gives_defaults() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.agents.defaults.model, "anthropic/claude-sonnet-5-5");
        assert_eq!(config.agents.defaults.max_tokens, 8192);
        assert_eq!(config.gateway.port, 18790);
    }
}

#[cfg(test)]
mod roster_tests {
    use super::*;

    fn cfg(json: &str) -> AgentsConfig {
        serde_json::from_str(json).expect("valid agents json")
    }

    #[test]
    fn an_existing_config_without_a_roster_still_loads() {
        // Every config.json written before this existed has no roster.
        let c = cfg(r#"{"defaults": {"model": "minimax/MiniMax-M2.7"}}"#);
        assert!(c.roster.is_empty());
        let all = c.all_agents();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "main");
        assert_eq!(all[0].model, "minimax/MiniMax-M2.7");
    }

    #[test]
    fn roster_agents_each_carry_their_own_model() {
        let c = cfg(r#"{
            "defaults": {"model": "minimax/MiniMax-M2.7"},
            "roster": {
                "worker":  {"model": "ollama/qwen2.5-coder", "description": "local file work"},
                "planner": {"model": "claude-opus-5", "description": "plans"}
            }
        }"#);
        let names: Vec<String> = c.all_agents().into_iter().map(|a| a.name).collect();
        assert_eq!(names, vec!["main", "planner", "worker"], "main first, then by name");
        assert_eq!(c.agent("worker").unwrap().model, "ollama/qwen2.5-coder");
        assert_eq!(c.agent("planner").unwrap().model, "claude-opus-5");
        assert!(c.roster_problems().is_empty());
        // Tools are on unless switched off.
        assert!(c.agent("worker").unwrap().tools);
        let c2 = cfg(r#"{"defaults":{"model":"x"},"roster":{"writer":{"model":"ollama/gemma3:4b","description":"translate","tools":false}}}"#);
        assert!(!c2.agent("writer").unwrap().tools);
    }

    #[test]
    fn mistakes_are_reported_not_swallowed() {
        let c = cfg(r#"{
            "defaults": {"model": "x"},
            "roster": {
                "main":    {"model": "y"},
                "Big Bad": {"model": "z", "description": "d"},
                "empty":   {"model": "  ", "description": "d"},
                "nojob":   {"model": "m"}
            }
        }"#);
        let problems = c.roster_problems().join("\n");
        assert!(problems.contains("reserved"), "{problems}");
        assert!(problems.contains("lowercase"), "{problems}");
        assert!(problems.contains("has no model"), "{problems}");
        assert!(problems.contains("has no description"), "{problems}");
        // A roster "main" must never override the real main agent.
        assert_eq!(c.agent("main").unwrap().model, "x");
    }
}
