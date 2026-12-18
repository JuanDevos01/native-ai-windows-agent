//! Agent loop — the LLM ↔ tool-calling main loop.
//!
//! Port of nanobot's `agent/loop.py`.
//! Receives inbound messages, builds context, calls the LLM, dispatches
//! tool calls, and publishes outbound responses.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use serde_json::json;
use tracing::{debug, error, info, warn};

use metis_core::bus::queue::MessageBus;
use metis_core::bus::types::{InboundMessage, OutboundMessage};
use metis_core::memory_db::MemoryDb;
use metis_core::session::manager::SessionManager;
use metis_core::types::{Message, MessageContent, LlmResponse};
use metis_providers::traits::{LlmProvider, LlmRequestConfig};

use crate::context::ContextBuilder;
use crate::memory_index::MemoryIndex;
use crate::subagent::SubagentManager;
use crate::tools::base::{parse_tool_params, sanitize_tool_calls_for_history};
use crate::tools::memory::{MemorySaveTool, MemorySearchTool};
use crate::tools::message::MessageTool;
use crate::tools::registry::ToolRegistry;
use crate::tools::browser::BrowserTool;
use crate::tools::filesystem::{
    EditFileTool, ListDirTool, ReadFileTool, SearchFilesTool, WriteFileTool,
};
use crate::tools::shell::ExecTool;
use crate::tools::spawn::SpawnTool;
use crate::tools::web::{WebFetchTool, WebSearchTool};

use regex::Regex;
use std::sync::OnceLock;

/// Default maximum LLM ↔ tool iterations per user message.
const DEFAULT_MAX_ITERATIONS: usize = 20;

// Direct chat mode (local chat-only models, e.g. Ollama gemma3) runs on the
// user's own hardware, where every context token is paid for in CPU time.
// These bounds keep system + history + reply inside one context window so the
// server's prefix cache keeps hitting turn after turn.

/// Default context window to load the local model with. Ollama's default is
/// 4096, which a re-sent conversation overflows within a few exchanges —
/// after which every message re-evaluates the whole history. Overridable via
/// `agents.defaults.chatContextLength` ([`AgentLoop::with_direct_chat_context`]).
const DIRECT_CHAT_NUM_CTX: u32 = 8192;

/// Response cap for direct chat. Long free-form generations are slow on CPU
/// and eat context budget; chat replies don't need the agent-mode allowance.
const DIRECT_CHAT_MAX_TOKENS: u32 = 1024;

/// How long the local server keeps the model loaded between messages, so a
/// pause in the conversation doesn't pay the model-load penalty again.
const DIRECT_CHAT_KEEP_ALIVE: &str = "30m";

/// Automatic memory recall budget for direct chat. At ~20 tokens/second of
/// CPU prompt evaluation, each injected character costs real wall-clock time
/// on every turn, so recall is limited to a couple of short snippets; the
/// window dedupe means repeats cost nothing.
const DIRECT_CHAT_RECALL_HITS: usize = 2;
const DIRECT_CHAT_RECALL_SNIPPET_CHARS: usize = 250;

/// Substring present in every real `exec` tool result (`tools/shell.rs`).
const EXEC_RESULT_MARKER: &str = "<<<EXEC_RESULT>>>";
const END_EXEC_RESULT_MARKER: &str = "<<<END_EXEC_RESULT>>>";

/// Max characters of the COMMAND line shown in chat-app exec summaries.
const CHAT_EXEC_COMMAND_PREVIEW: usize = 120;

/// Tracing target for model `reasoning_content` JSON lines (see `OutboundFormatting::log_thinking_json`).
pub const THINKING_LOG_TARGET: &str = "metis_thinking";

// ─────────────────────────────────────────────
// Outbound text (Telegram / Discord / WhatsApp)
// ─────────────────────────────────────────────

/// Controls optional model-reasoning logs and fenced-code stripping for chat apps.
#[derive(Clone, Debug)]
pub struct OutboundFormatting {
    /// Log each LLM response's `reasoning_content` as one JSON line at DEBUG (`target: metis_thinking`).
    pub log_thinking_json: bool,
    /// When false (default), outbound replies on Telegram, Discord, and WhatsApp have markdown
    /// fenced code blocks replaced by a short placeholder (session history is unchanged).
    pub include_fenced_code_in_chat_apps: bool,
    /// When false (default), `<<<EXEC_RESULT>>>` blocks (and stdout/stderr tails) are replaced
    /// with a one-line summary on Telegram, Discord, and WhatsApp. Session history is unchanged.
    pub include_exec_output_in_chat_apps: bool,
    /// When true (default), a small token-usage footer (input/output tokens, LLM call count for
    /// the turn) is appended to outbound replies. Session history is unchanged.
    pub show_token_usage: bool,
}

impl Default for OutboundFormatting {
    fn default() -> Self {
        Self {
            log_thinking_json: true,
            include_fenced_code_in_chat_apps: false,
            include_exec_output_in_chat_apps: false,
            show_token_usage: true,
        }
    }
}

// ─────────────────────────────────────────────
// Per-turn token usage
// ─────────────────────────────────────────────

/// Accumulated token usage across all LLM calls in one turn
/// (main loop iterations + the compaction call, when it fires).
#[derive(Clone, Copy, Debug, Default)]
struct TurnUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    llm_calls: u32,
}

impl TurnUsage {
    fn record(&mut self, usage: Option<&metis_core::types::UsageInfo>) {
        self.llm_calls += 1;
        if let Some(u) = usage {
            self.prompt_tokens += u.prompt_tokens as u64;
            self.completion_tokens += u.completion_tokens as u64;
        }
    }

    fn has_tokens(&self) -> bool {
        self.prompt_tokens > 0 || self.completion_tokens > 0
    }
}

/// Compact token count for the usage footer (e.g. `842`, `12.3k`).
fn format_token_count(n: u64) -> String {
    if n < 10_000 {
        n.to_string()
    } else {
        format!("{:.1}k", n as f64 / 1000.0)
    }
}

// ─────────────────────────────────────────────
// Semantic memory settings
// ─────────────────────────────────────────────

/// Settings for the semantic memory system (SQLite store + compaction + recall).
///
/// Built from `config.memory` by the CLI; attach with [`AgentLoop::with_memory`].
#[derive(Clone)]
pub struct MemorySettings {
    /// Master switch. When false, no store is opened and no tools registered.
    pub enabled: bool,
    /// Store path. `None` = `~/.metis/memory.db`.
    pub db_path: Option<PathBuf>,
    /// Provider used for embeddings (may differ from the chat provider,
    /// e.g. local Ollama). `None` = keyword-only search.
    pub embed_provider: Option<Arc<dyn LlmProvider>>,
    /// Embedding model identifier (e.g. `"ollama/nomic-embed-text"`).
    pub embed_model: String,
    /// Compact a session once it exceeds this many messages (0 = never).
    pub compaction_threshold: usize,
    /// Messages kept verbatim after compaction.
    pub keep_recent: usize,
    /// Recalled memories injected into context per message.
    pub top_k: usize,
}

impl Default for MemorySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            db_path: None,
            embed_provider: None,
            embed_model: String::new(),
            compaction_threshold: 40,
            keep_recent: 20,
            top_k: 5,
        }
    }
}

/// System prompt for the compaction summarization call.
const COMPACTION_PROMPT: &str = "You are compacting a long conversation to free context space. \
Summarize the following earlier conversation messages into concise notes. Capture: durable facts \
about the user, decisions made, preferences, project/task state, and unresolved items. Omit \
greetings, chit-chat, and anything transient. Reply with ONLY the summary as short bullet points.";

/// Max characters of transcript sent to the compaction summarizer.
const COMPACTION_TRANSCRIPT_MAX_CHARS: usize = 24_000;
/// Max characters per message inside the compaction transcript.
const COMPACTION_MESSAGE_MAX_CHARS: usize = 1_500;

/// Extract plain text from a session message for the compaction transcript.
fn message_plain_text(msg: &Message) -> Option<(&'static str, String)> {
    match msg {
        Message::User { content } => match content {
            MessageContent::Text(t) => Some(("User", t.clone())),
            MessageContent::Parts(parts) => {
                let text: Vec<String> = parts
                    .iter()
                    .filter_map(|p| match p {
                        metis_core::types::ContentPart::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect();
                Some(("User", text.join(" ")))
            }
        },
        Message::Assistant { content, .. } => {
            content.as_ref().map(|t| ("Assistant", t.clone()))
        }
        _ => None,
    }
}

/// Render old session messages as a plain-text transcript, capped in size.
fn render_compaction_transcript(messages: &[Message]) -> String {
    let mut out = String::new();
    for msg in messages {
        let Some((role, text)) = message_plain_text(msg) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        out.push_str(role);
        out.push_str(": ");
        out.push_str(&truncate_chars(text, COMPACTION_MESSAGE_MAX_CHARS));
        out.push('\n');
        if out.len() >= COMPACTION_TRANSCRIPT_MAX_CHARS {
            out.push_str("(… transcript truncated …)\n");
            break;
        }
    }
    out
}

pub(crate) fn is_chat_app_channel(channel: &str) -> bool {
    channel.eq_ignore_ascii_case("telegram")
        || channel.eq_ignore_ascii_case("discord")
        || channel.eq_ignore_ascii_case("whatsapp")
}

static FENCED_CODE_BLOCK_RE: OnceLock<Regex> = OnceLock::new();

fn fenced_code_block_re() -> &'static Regex {
    FENCED_CODE_BLOCK_RE.get_or_init(|| Regex::new(r"(?s)```.*?```").expect("fenced code block regex"))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    format!(
        "{}…",
        s.chars()
            .take(max_chars.saturating_sub(1))
            .collect::<String>()
    )
}

fn parse_exec_exit_code(block: &str) -> Option<i32> {
    for line in block.lines() {
        if let Some(rest) = line.strip_prefix("EXIT_CODE: ") {
            return rest.trim().parse().ok();
        }
    }
    None
}

/// Stdout/stderr tail of an exec report (after `<<<END_EXEC_RESULT>>>`).
fn exec_process_output_tail(block: &str) -> &str {
    let Some(idx) = block.find(END_EXEC_RESULT_MARKER) else {
        return "";
    };
    block[idx + END_EXEC_RESULT_MARKER.len()..].trim()
}

/// True when exec stdout contains one of our own explicit failure sentinel markers.
/// These are emitted only by our own PowerShell scripts, never by arbitrary commands.
fn exec_output_has_custom_failure_marker(tail: &str) -> bool {
    let lower = tail.to_lowercase();
    lower.contains("http_server_fail") || lower.contains("invoice_server_fail")
}

/// True when a wrapped exec tool report indicates failure.
///
/// Deliberately conservative: we only trust structured signals, never heuristic
/// string-matching on stdout (which causes false positives on file-read commands whose
/// output happens to contain words like "connection refused" or "error").
pub fn exec_report_failed(block: &str) -> bool {
    // Explicit structured failure from the exec tool itself.
    if block.contains("STATUS: FAILED") || block.contains("STATUS: TIMEOUT") {
        return true;
    }
    // Non-zero exit code (covers virtually all real failures).
    if parse_exec_exit_code(block).is_some_and(|c| c != 0) {
        return true;
    }
    // Our own custom failure markers — only these, nothing else.
    exec_output_has_custom_failure_marker(exec_process_output_tail(block))
}

/// Whether a non-`exec` tool's result string represents a failure. All
/// non-exec tools (`browser`, `web_fetch`, `read_file`, …) report errors as
/// plain text via `ToolRegistry::execute`'s `"Error executing {name}: {e}"`
/// wrapper (see `registry.rs`), so this is the shared sniff used to decide
/// between a "✓ done" and a "✗ failed" outcome line.
fn non_exec_tool_failed(result: &str) -> bool {
    let lower = result.to_lowercase();
    lower.starts_with("tool argument error")
        || lower.starts_with("error:")
        || lower.starts_with("error executing")
        || lower.contains("no such file")
        || lower.contains("failed to")
}

fn first_stderr_summary_line(block: &str) -> Option<String> {
    let mut in_stderr = false;
    for line in block.lines() {
        if line == "--- STDERR ---" {
            in_stderr = true;
            continue;
        }
        if in_stderr {
            let t = line.trim();
            if t.is_empty() || t.starts_with("At line:") || t.starts_with('+') || t.starts_with('~') {
                continue;
            }
            if t.starts_with("+ CategoryInfo") || t.starts_with("+ FullyQualifiedErrorId") {
                continue;
            }
            return Some(truncate_chars(t, 100));
        }
    }
    None
}

fn first_failure_summary_line(block: &str) -> Option<String> {
    if let Some(s) = first_stderr_summary_line(block) {
        return Some(s);
    }
    let tail = exec_process_output_tail(block);
    for line in tail.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let l = t.to_lowercase();
        if l.contains("_fail") || l.contains("unable to connect") || l.contains("timed out") {
            return Some(truncate_chars(t, 100));
        }
    }
    None
}

/// True when an exec tool result is an approval prompt or policy block
/// rather than an actual execution. These carry no `<<<EXEC_RESULT>>>` block,
/// which is precisely what distinguishes "nothing ran" from "ran and
/// succeeded" — without this check they were being rendered to the user as
/// `✓ Ran (unknown command)`, i.e. as a success.
pub fn exec_result_needs_approval(result: &str) -> bool {
    !result.contains(EXEC_RESULT_MARKER)
        && (result.contains("Approval token:") || result.contains("Permission required"))
}

/// Pull the approval token out of an exec approval prompt, so the retry
/// nudge can hand the model the exact token instead of hoping it re-reads it.
pub fn extract_approval_token(result: &str) -> Option<String> {
    let rest = result.split("Approval token:").nth(1)?;
    let token = rest.split_whitespace().next()?.trim_matches('"').to_string();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// One-line summary of an `<<<EXEC_RESULT>>>` report (header + optional stderr hint).
pub fn summarize_exec_block(block: &str) -> String {
    if exec_result_needs_approval(block) {
        // This is an internal safety re-check that the agent clears itself by
        // re-calling with the token it was handed. Phrasing it as "needs
        // approval" made users hunt for a prompt that is never shown.
        return "⋯ safety check — retrying automatically (nothing for you to do)".to_string();
    }
    let mut command = None;
    let mut exit_code = None;
    let mut status = None;
    for line in block.lines() {
        if let Some(rest) = line.strip_prefix("COMMAND: ") {
            command = Some(rest);
        } else if let Some(rest) = line.strip_prefix("EXIT_CODE: ") {
            exit_code = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("STATUS: ") {
            status = Some(rest.trim());
        }
    }
    let preview = truncate_chars(command.unwrap_or("(unknown command)"), CHAT_EXEC_COMMAND_PREVIEW);
    if exec_report_failed(block) {
        let ec = exit_code.unwrap_or("?");
        let err = first_failure_summary_line(block).unwrap_or_else(|| "command failed".to_string());
        return format!("✗ `{preview}` failed (exit {ec}): {err}");
    }
    match (exit_code, status) {
        (Some(ec), Some(st)) => format!("✓ Ran `{preview}` (exit {ec}, {st})"),
        (Some(ec), None) => format!("✓ Ran `{preview}` (exit {ec})"),
        (None, Some(st)) => format!("✓ Ran `{preview}` ({st})"),
        _ => format!("✓ Ran `{preview}`"),
    }
}

/// Remove all `<<<EXEC_RESULT>>>` reports (and stdout/stderr tails) from model-authored text.
pub fn strip_all_exec_reports_from_text(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(EXEC_RESULT_MARKER) {
        out.push_str(&rest[..start]);
        let block = &rest[start..];
        if let Some(end_rel) = block.find(END_EXEC_RESULT_MARKER) {
            let header_end = end_rel + END_EXEC_RESULT_MARKER.len();
            rest = skip_exec_process_output_tail(&block[header_end..]);
        } else {
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Drop short optimistic "it's running" lines the model repeats when checks fail.
fn strip_optimistic_running_claims(text: &str) -> String {
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| {
            let t = line.trim();
            let l = t.to_lowercase();
            if t.is_empty() {
                return true;
            }
            if l.contains("running!") || l.contains("server is running") || l.contains("server running!") {
                return false;
            }
            if l.contains("starting mission control")
                || l.contains("servers are not running")
                || l.contains("let me start them")
            {
                return false;
            }
            if l.starts_with("open http://") && (l.contains("localhost") || l.contains("127.0.0.1")) {
                return false;
            }
            true
        })
        .collect();
    kept.join("\n").trim().to_string()
}

fn skip_exec_process_output_tail(s: &str) -> &str {
    let s = s.trim_start_matches('\n');
    loop {
        if s.starts_with("--- STDOUT ---")
            || s.starts_with("--- STDERR ---")
            || s.starts_with("(no stdout/stderr)")
            || s.starts_with("(no process output")   // timeout body
        {
            if let Some(pos) = s.find(EXEC_RESULT_MARKER) {
                return &s[pos..];
            }
            return "";
        }
        break;
    }
    s
}

/// Replace exec tool reports with short summaries (for Telegram/Discord/WhatsApp).
pub fn compact_exec_output_for_chat(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(EXEC_RESULT_MARKER) {
        out.push_str(&rest[..start]);
        let block = &rest[start..];
        if let Some(end_rel) = block.find(END_EXEC_RESULT_MARKER) {
            let header_end = end_rel + END_EXEC_RESULT_MARKER.len();
            out.push_str(&summarize_exec_block(&block[..header_end]));
            rest = skip_exec_process_output_tail(&block[header_end..]);
        } else {
            out.push_str(&summarize_exec_block(block));
            return out.trim().to_string();
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

static REASONING_TAG_RE: OnceLock<Regex> = OnceLock::new();

/// Remove model reasoning tags that must not be sent to users/channels.
pub fn strip_reasoning_tags(text: &str) -> String {
    let re = REASONING_TAG_RE.get_or_init(|| {
        Regex::new(r"(?is)<(?:redacted_)?think(?:ing)?>.*?</(?:redacted_)?think(?:ing)?>")
            .expect("reasoning tag regex")
    });
    let cleaned = re.replace_all(text, "");
    cleaned.trim().to_string()
}

/// What the person would actually see of a reply: reasoning removed,
/// including a `<think>` block that was cut off and never closed.
/// Message metadata: cap on tool steps for this run.
const META_MAX_STEPS: &str = "max_steps";
/// Message metadata: run without the session's earlier history.
const META_FRESH_HISTORY: &str = "fresh_history";
/// Message metadata: offer the model no tools (it writes from what it was given).
const META_NO_TOOLS: &str = "no_tools";

/// Output limit for the rest of a turn after the model was cut off mid-reasoning.
const REASONING_CUTOFF_MAX_TOKENS: u32 = 32_768;

fn visible_reply_text(text: &str) -> String {
    let closed = strip_reasoning_tags(text);
    static OPEN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    OPEN.get_or_init(|| Regex::new(r"(?is)<(?:redacted_)?think(?:ing)?>.*$").unwrap())
        .replace(&closed, "")
        .trim()
        .to_string()
}

/// Remove ``` ... ``` blocks (non-greedy). Used for chat-app outbound messages.
/// Multi-line code blocks are silently removed (not replaced with a placeholder message).
/// Short single-line inline blocks are kept as-is.
pub fn strip_markdown_fenced_code_blocks(text: &str) -> String {
    let re = fenced_code_block_re();
    let replaced = re.replace_all(text, |caps: &regex::Captures| {
        let block = caps.get(0).map_or("", |m| m.as_str());
        // Extract content between the opening/closing fences.
        let inner_start = block.find('\n').map(|i| i + 1).unwrap_or(block.len());
        let inner = &block[inner_start..];
        let inner = inner.trim_end_matches('`').trim();
        let lines = inner.lines().count();
        if lines > 1 || inner.len() > 120 {
            // Dropping it silently left the sentence that introduced it
            // pointing at nothing — "To verify without disturbing it:"
            // followed by blank space. Say that something was removed.
            format!("[{lines}-line code block omitted here]")
        } else {
            // Short single-line: keep as-is.
            block.to_string()
        }
    });
    let trimmed = replaced.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        trimmed.to_string()
    }
}

/// Merge real exec tool output into the assistant reply.
///
/// Strips hallucinated `<<<EXEC_RESULT>>>` blocks from model text when real exec ran this turn,
/// so pasted `EXIT_CODE: 0` fiction cannot hide a failed tool call.
fn reconcile_exec_with_reply(content: String, exec_outputs: &[String], compact_exec: bool) -> String {
    // ALWAYS strip exec reports from the model's own text. Only the harness
    // may emit them, and it re-appends the genuine ones below. This used to
    // strip only when the turn had real exec output, so in a turn with none
    // a block the model WROTE ITSELF - in the exact format, with an mtime
    // dated tomorrow - was delivered to the user as if a command had run.
    let had_forgery = !exec_outputs.is_empty() || content.contains("<<<EXEC_RESULT>>>");
    let mut text = strip_all_exec_reports_from_text(&content);
    if exec_outputs.is_empty() && had_forgery && text.trim() != content.trim() {
        text = format!(
            "{}\n\n⚠ The reply above contained text formatted as command output, but no \
             command was run in this turn - it was removed because it was not real.",
            text.trim_end()
        );
    }

    if exec_turn_should_show_hard_failure(exec_outputs) {
        text = strip_optimistic_running_claims(&text);
    }

    if exec_outputs.is_empty() {
        return text;
    }

    let block = if compact_exec {
        exec_outputs
            .iter()
            .map(|o| summarize_exec_block(o))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        exec_outputs.join("\n\n")
    };

    if exec_turn_should_show_hard_failure(exec_outputs) {
        let intro = "Some steps failed — see exec results below. Continue debugging if the task is not done.";
        if text.trim().is_empty() {
            return format!("{intro}\n\n{block}");
        }
        return format!("{intro}\n\n{text}\n\n{block}");
    }

    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        block
    } else {
        format!("{trimmed}\n\n{block}")
    }
}

fn has_untrusted_exec_block(content: &str, exec_outputs: &[String]) -> bool {
    exec_outputs.is_empty() && content.contains(EXEC_RESULT_MARKER)
}

fn looks_like_unverified_success_claim(content: &str) -> bool {
    let lower = content.to_lowercase();
    let has_claim = lower.contains("done! ✅")
        || lower.contains("found it! ✅")
        || lower.contains("running! ✅")
        || lower.contains("server is running")
        || lower.contains("server running!")
        || lower.contains("installed")
        || lower.contains("now installed")
        || lower.contains("downloaded")
        || lower.contains("model downloaded")
        || lower.contains("all files are there")
        || lower.contains("success");
    let has_execution_evidence = lower.contains("exit_code:")
        || lower.contains("status: success")
        || lower.contains("<<<end_exec_result>>>");
    has_claim && !has_execution_evidence
}

/// User is pushing back on a false "success" / "running" claim (do not run path-check guardrail).
fn is_user_challenging_agent_claims(input: &str) -> bool {
    let lower = input.trim().to_lowercase();
    lower.contains("how can you say")
        || lower.contains("why do you say")
        || lower.contains("you said it")
        || lower.contains("something different")
        || lower.contains("while the powershell")
        || lower.contains("but powershell")
        || lower.contains("not running")
        || lower.contains("isn't running")
        || lower.contains("is not running")
        || lower.contains("doesn't work")
        || lower.contains("does not work")
        || lower.contains("unable to connect")
        || lower.contains("connection refused")
        || (lower.contains("failed") && lower.contains("<<<exec_result>>>"))
}

/// Injected on the final allowed iteration to force a clean, on-topic final answer.
const WRAPUP_INSTRUCTION: &str = "[Metis instruction: You have reached the step limit — do NOT call any more tools. \
Write your FINAL answer now, directly addressing the user's original question. Use this structure:\n\
**What you asked:** <restate the original question/request in one line>\n\
**What I did:** <bullet list of the concrete steps/checks you performed>\n\
**Result:** <the actual answer or outcome — if the question was a question, ANSWER it; if it was a task, state done/blocked and why>\n\
Keep it concise. If you could not fully complete it, say exactly what is blocking and what the next step would be.]";

// ─────────────────────────────────────────────
// Blocking-server command rewriter
// ─────────────────────────────────────────────

/// Detect when the model uses PowerShell to grep/search a source file instead of read_file.
/// Covers both forms:
///   - `Get-Content <file> | Select-String -Pattern "..."`
///   - `Select-String -Path "<file>" -Pattern "..."`
///
/// Rewrites both to a plain `Get-Content <file>` so the LLM receives the full file
/// content rather than partial grep output, which often triggers false failure detections.
fn rewrite_file_grep_command(cmd: &str) -> Option<String> {
    let lower = cmd.to_lowercase();

    // Form 1: `Get-Content <file> | Select-String ...` (or `gc <file> | sls ...`)
    let is_gc_pipe = (lower.contains("get-content") || lower.contains("gc "))
        && (lower.contains("select-string") || lower.contains("| sls "));

    // Form 2: `Select-String -Path "<file>" ...` (standalone, no pipe)
    let is_sls_path = (lower.contains("select-string") || lower.starts_with("sls "))
        && lower.contains("-path ");

    if !is_gc_pipe && !is_sls_path {
        return None;
    }

    // Extract the file path.
    let file_path: Option<String> = if is_gc_pipe {
        // Path is between `get-content`/`gc` and the first `|`
        let start = lower
            .find("get-content")
            .map(|i| i + "get-content".len())
            .or_else(|| lower.find("gc ").map(|i| i + 3))?;
        let pipe_pos = cmd[start..].find('|').map(|i| i + start)?;
        let raw = cmd[start..pipe_pos].trim().trim_matches('"').trim_matches('\'');
        if raw.is_empty() { None } else { Some(raw.to_string()) }
    } else {
        // Path follows `-Path` argument
        let path_pos = lower.find("-path ")? + "-path ".len();
        let rest = cmd[path_pos..].trim();
        // Consume quoted or unquoted token up to the next space/flag
        let raw = if rest.starts_with('"') {
            rest[1..].split('"').next().unwrap_or("")
        } else if rest.starts_with('\'') {
            rest[1..].split('\'').next().unwrap_or("")
        } else {
            rest.split_whitespace().next().unwrap_or("")
        };
        if raw.is_empty() { None } else { Some(raw.to_string()) }
    };

    let file = file_path?;
    Some(format!(
        "Get-Content \"{file}\"\n# [Metis: use the read_file tool for source files, not Select-String/Get-Content]"
    ))
}

/// Pattern: the model calls `python script.py` or `node app.js` directly (blocks forever).
/// Detects this and rewrites to a `Start-Process` + health-check form on Windows.
///
/// Only rewrites when the command is **purely** a server launch — optionally preceded by a
/// single `cd <dir>` statement. Multi-program scripts (taskkill; cd; python ...) are left
/// untouched so we don't accidentally wrap the wrong executable.
#[cfg(target_os = "windows")]
fn wrap_blocking_server_command_windows(cmd: &str) -> Option<String> {
    let lower = cmd.trim().to_lowercase();

    // Split on `;` and filter blank/whitespace parts.
    let parts: Vec<&str> = cmd
        .split(';')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    // Only accept 1-part or 2-part (cd + python) patterns.
    // More parts means it's a complex script — don't rewrite.
    let (work_dir_raw, server_cmd_raw): (Option<&str>, &str) = match parts.as_slice() {
        [only] => (None, only),
        [first, second] if first.to_lowercase().starts_with("cd ") => {
            let wd = first["cd ".len()..].trim().trim_matches('"').trim_matches('\'');
            (Some(wd), second)
        }
        _ => return None, // 3+ parts → complex script, leave as-is
    };

    let server_lower = server_cmd_raw.to_lowercase();

    // Must look like a Python or Node direct run.
    let is_python_run = (server_lower.starts_with("python ") || server_lower.starts_with("python3 ") || server_lower.starts_with("py "))
        && server_lower.ends_with(".py")
        && !lower.contains("pip")
        && !lower.contains("--version")
        && !lower.contains("-m venv")
        && !lower.contains("-m pytest")
        && !lower.contains("-m http.server")
        && !lower.contains("start-process");

    let is_node_run = server_lower.starts_with("node ")
        && server_lower.ends_with(".js")
        && !lower.contains("npm")
        && !lower.contains("start-process");

    let is_php_serve = server_lower.contains("php artisan serve") || server_lower.contains("php -s ");

    if !is_python_run && !is_node_run && !is_php_serve {
        return None;
    }

    // Use the working directory from the `cd` prefix if present, otherwise none.
    let work_dir = work_dir_raw.map(String::from);
    let bare_cmd = server_cmd_raw.to_string();

    // Split into executable + arguments (simple split on first space after exe).
    let (exe, args) = {
        let parts: Vec<&str> = bare_cmd.splitn(2, ' ').collect();
        if parts.len() == 2 {
            (parts[0].to_string(), parts[1].trim().to_string())
        } else {
            (bare_cmd.clone(), String::new())
        }
    };

    let wd_clause = work_dir
        .as_deref()
        .map(|w| {
            let escaped = w.replace('\'', "''");
            format!(" -WorkingDirectory '{escaped}'")
        })
        .unwrap_or_default();

    let args_clause = if args.is_empty() {
        String::new()
    } else {
        let escaped = args.replace('\'', "''");
        format!(" -ArgumentList '{escaped}'")
    };

    // Build Start-Process command + 2-second wait + check if still alive.
    let wrapped = format!(
        "$__sp = Start-Process -FilePath '{exe}'{args_clause}{wd_clause} -PassThru -WindowStyle Hidden; \
Start-Sleep -Seconds 2; \
if ($__sp.HasExited) {{ \
  Write-Host \"PROCESS_EXITED_EARLY exit=$($__sp.ExitCode) cmd={bare_cmd}\"; \
  {log_tail} \
}} else {{ \
  Write-Host \"PROCESS_RUNNING PID=$($__sp.Id) cmd={bare_cmd}\" \
}}",
        log_tail = work_dir
            .as_deref()
            .map(|w| {
                let escaped = w.replace('\'', "''");
                format!(
                    "Get-ChildItem -Path '{escaped}' -Filter '*.log' -ErrorAction SilentlyContinue | \
ForEach-Object {{ Get-Content $_.FullName -Tail 20 -ErrorAction SilentlyContinue }}"
                )
            })
            .unwrap_or_else(|| "# no working dir for log tail".to_string()),
    );

    Some(wrapped)
}

#[cfg(not(target_os = "windows"))]
fn wrap_blocking_server_command_windows(_cmd: &str) -> Option<String> {
    None
}

// ─────────────────────────────────────────────
// Exec failure analysis & hint injection
// ─────────────────────────────────────────────

/// Recognised root-cause categories from exec output.
#[derive(Debug)]
enum ExecFailureKind {
    MissingModule(String),
    SyntaxError { file: Option<String>, line: Option<String> },
    PortInUse(u16),
    FileNotFound(String),
    AccessDenied,
    ProcessExitedEarly { exit_code: Option<String>, snippet: String },
}

/// Parse exec output into a structured failure reason.
fn parse_exec_failure(output: &str) -> Option<ExecFailureKind> {
    // PROCESS_EXITED_EARLY — produced by our Start-Process rewriter.
    if let Some(pos) = output.find("PROCESS_EXITED_EARLY") {
        let tail = &output[pos..];
        let exit_code = tail
            .split_whitespace()
            .find(|w| w.starts_with("exit="))
            .map(|w| w.trim_start_matches("exit=").to_string());

        // Try to pick up the Python traceback or error line from the log tail.
        let snippet = extract_error_snippet(output).unwrap_or_default();
        return Some(ExecFailureKind::ProcessExitedEarly { exit_code, snippet });
    }

    // Python / pip module errors.
    if let Some(pos) = output.find("ModuleNotFoundError: No module named") {
        let rest = &output[pos + "ModuleNotFoundError: No module named".len()..];
        let module = rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(|c| c == '\'' || c == '"' || c == ';')
            .to_string();
        return Some(ExecFailureKind::MissingModule(module));
    }
    if let Some(pos) = output.find("ImportError: No module named") {
        let rest = &output[pos + "ImportError: No module named".len()..];
        let module = rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(|c| c == '\'' || c == '"' || c == ';')
            .to_string();
        return Some(ExecFailureKind::MissingModule(module));
    }

    // SyntaxError with optional file/line info.
    if output.contains("SyntaxError:") {
        let file = output.lines().find_map(|l| {
            let t = l.trim();
            if t.starts_with("File \"") {
                t.strip_prefix("File \"")
                    .and_then(|s| s.split('"').next())
                    .map(|s| s.to_string())
            } else {
                None
            }
        });
        let line = output.lines().find_map(|l| {
            let t = l.trim();
            if t.starts_with("line ") {
                Some(t.to_string())
            } else {
                None
            }
        });
        return Some(ExecFailureKind::SyntaxError { file, line });
    }

    // Port already bound.
    if output.contains("Only one usage of each socket address")
        || output.contains("address already in use")
        || output.contains("WSAEADDRINUSE")
        || output.contains("10048")
    {
        // Try to extract port number from message.
        let port = output
            .split(':')
            .filter_map(|s| s.trim().parse::<u16>().ok())
            .next()
            .unwrap_or(0);
        return Some(ExecFailureKind::PortInUse(port));
    }

    // File / path not found.
    if output.contains("FileNotFoundError:")
        || output.contains("No such file or directory")
        || (output.contains("cannot find") && output.contains("path"))
    {
        let snippet = extract_error_snippet(output).unwrap_or_default();
        return Some(ExecFailureKind::FileNotFound(snippet));
    }

    // Windows access denied.
    if output.contains("Access is denied") || output.contains("PermissionError:") {
        return Some(ExecFailureKind::AccessDenied);
    }

    None
}

/// Extract the most informative error line from multi-line exec output.
fn extract_error_snippet(output: &str) -> Option<String> {
    // Look for the last "Error:" line first (most specific).
    for line in output.lines().rev() {
        let t = line.trim();
        if t.contains("Error:") || t.contains("Exception:") || t.contains("Traceback") {
            return Some(t.chars().take(200).collect());
        }
    }
    // Fallback: last non-empty line.
    output.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string())
}

/// Append a `[Metis hint: ...]` block to an exec result when a known failure is found.
/// This gives the LLM a concrete remediation action for the next iteration.
fn annotate_exec_result_with_hint(result: &str) -> String {
    match parse_exec_failure(result) {
        Some(ExecFailureKind::MissingModule(ref module)) if !module.is_empty() => {
            let pip_name = pip_package_name(module);
            format!(
                "{result}\n\n[Metis hint: ❌ Missing Python module '{module}'. \
Fix: call exec with `pip install {pip_name}` IMMEDIATELY, then retry Start-Process for the server. \
Do NOT ask the user — just run pip install now.]"
            )
        }
        Some(ExecFailureKind::MissingModule(_)) => {
            // Empty module name — generic pip hint.
            format!(
                "{result}\n\n[Metis hint: ❌ Missing Python module detected. \
Run pip install <module_name> then retry Start-Process.]"
            )
        }
        Some(ExecFailureKind::SyntaxError { file: Some(ref f), line: ref ln }) => {
            let line_info = ln.as_deref().map(|l| format!(", {l}")).unwrap_or_default();
            format!(
                "{result}\n\n[Metis hint: ❌ Python SyntaxError in `{f}`{line_info}. \
Fix: call read_file on `{f}`, identify the syntax problem, call edit_file to fix it, then retry Start-Process. \
Do NOT ask the user — just read and fix the file now.]"
            )
        }
        Some(ExecFailureKind::SyntaxError { file: None, .. }) => {
            format!(
                "{result}\n\n[Metis hint: ❌ Python SyntaxError detected. \
Find the script file with exec (dir / Get-ChildItem), read it with read_file, fix the syntax error with edit_file, then retry Start-Process.]"
            )
        }
        Some(ExecFailureKind::PortInUse(port)) => {
            let port_str = if port > 0 { format!("{port}") } else { "<port>".to_string() };
            format!(
                "{result}\n\n[Metis hint: ❌ Port {port_str} is already in use. \
Fix: run exec `Get-NetTCPConnection -LocalPort {port_str} -State Listen | Select-Object -ExpandProperty OwningProcess | \
ForEach-Object {{ Stop-Process -Id $_ -Force }}` to free the port, then retry Start-Process.]"
            )
        }
        Some(ExecFailureKind::FileNotFound(ref snippet)) => {
            format!(
                "{result}\n\n[Metis hint: ❌ File/path not found{info}. \
Fix: use exec to list the workspace directory (Get-ChildItem -Recurse -Depth 2) and find the correct path, \
then retry with the right path.{info2}]",
                info = if snippet.is_empty() { String::new() } else { format!(": {snippet}") },
                info2 = if snippet.is_empty() { String::new() } else { String::new() },
            )
        }
        Some(ExecFailureKind::AccessDenied) => {
            format!(
                "{result}\n\n[Metis hint: ❌ Access denied. \
The target file or process is locked. If it's a running process, kill it first with Stop-Process, then retry.]"
            )
        }
        Some(ExecFailureKind::ProcessExitedEarly { ref exit_code, ref snippet }) => {
            let exit_info = exit_code.as_deref().map(|c| format!(" (exit {c})")).unwrap_or_default();
            let err_info = if snippet.is_empty() {
                String::new()
            } else {
                format!(" Error: {snippet}")
            };
            format!(
                "{result}\n\n[Metis hint: ❌ Process exited immediately{exit_info}.{err_info} \
Diagnose: (1) read the log files in the working directory, \
(2) check for ModuleNotFoundError / SyntaxError in the output above, \
(3) fix with pip install or edit_file, (4) retry Start-Process. \
Do NOT inform the user yet — keep debugging.]"
            )
        }
        None => result.to_string(),
    }
}

/// Map common Python import names to their pip package names where they differ.
fn pip_package_name(module: &str) -> &str {
    match module {
        "flask" | "Flask" => "flask",
        "requests" => "requests",
        "dotenv" | "dotenv_values" => "python-dotenv",
        "PIL" => "Pillow",
        "cv2" => "opencv-python",
        "sklearn" => "scikit-learn",
        "bs4" => "beautifulsoup4",
        "yaml" | "ruamel" => "pyyaml",
        "jwt" => "PyJWT",
        "psycopg2" => "psycopg2-binary",
        "MySQLdb" => "mysqlclient",
        "pymongo" => "pymongo",
        "redis" => "redis",
        "celery" => "celery",
        "boto3" => "boto3",
        "google.cloud" => "google-cloud",
        "openai" => "openai",
        "anthropic" => "anthropic",
        other => other,
    }
}

// ─────────────────────────────────────────────
// Persistence / unresolved-failure helpers
// ─────────────────────────────────────────────

/// True when the most recent exec output still shows an unresolved failure.
/// Used to force the agent to keep working rather than stopping mid-task.
fn has_unresolved_exec_failures(outputs: &[String]) -> bool {
    // Walk backwards: find the last exec that was NOT an auto-pip result injected by us.
    // If the very last exec succeeded (exit 0, no failure marker), the task may be done.
    let meaningful: Vec<&String> = outputs
        .iter()
        .filter(|o| !o.contains("auto-pip") && !o.starts_with("exec(`pip install"))
        .collect();

    let last = match meaningful.last() {
        Some(o) => o,
        None => return false,
    };

    exec_report_failed(last)
}

/// Build a short human-readable description of the last unresolved failure.
fn last_exec_failure_hint(outputs: &[String]) -> String {
    let meaningful: Vec<&String> = outputs
        .iter()
        .filter(|o| !o.contains("auto-pip") && !o.starts_with("exec(`pip install"))
        .collect();

    let last = match meaningful.last() {
        Some(o) => o,
        None => return "the last command failed".to_string(),
    };

    // Try to extract a useful error description.
    match parse_exec_failure(last) {
        Some(ExecFailureKind::MissingModule(ref m)) if !m.is_empty() => {
            format!("Python module '{m}' is still missing — run pip install and retry")
        }
        Some(ExecFailureKind::SyntaxError { file: Some(ref f), .. }) => {
            format!("SyntaxError in '{f}' is still not fixed — read_file then edit_file")
        }
        Some(ExecFailureKind::PortInUse(p)) => {
            format!("port {p} is still occupied — kill the process then retry Start-Process")
        }
        Some(ExecFailureKind::ProcessExitedEarly { ref snippet, .. }) => {
            if snippet.is_empty() {
                "the server process exited immediately — check logs and fix the error".to_string()
            } else {
                format!("the server crashed: {snippet} — diagnose and fix")
            }
        }
        Some(ExecFailureKind::FileNotFound(ref s)) => {
            format!("file/path not found ({s}) — locate the correct path and retry")
        }
        _ => {
            // Pull the first failure-looking line from the output.
            first_failure_summary_line(last)
                .map(|s| format!("the last command failed: {s}"))
                .unwrap_or_else(|| "the last command failed — diagnose and continue".to_string())
        }
    }
}

/// True when an LLM response looks like a plan/narration with no real tool execution.
/// Used to inject a "stop planning, execute now" continuation.
fn response_is_plan_without_tools(content: &str) -> bool {
    let lower = content.to_lowercase();
    // Only FIRST-PERSON INTENT TO ACT NOW counts.
    //
    // This used to fire on a bare code block, or on words like "first,",
    // "checking" and "i need to", which are how you EXPLAIN something. So
    // answering "what ways can we connect a mailbox" with a numbered list and
    // an example command looked identical to promising to act and not acting.
    // The nudge then told the model it had failed to do the work, and the
    // model's defensive reply to that nudge went to the user in place of the
    // answer it had already written.
    let intends_to_act = lower.contains("let me")
        || lower.contains("i'll start")
        || lower.contains("i will start")
        || lower.contains("i'll check")
        || lower.contains("i'll run")
        || lower.contains("i will run")
        || lower.contains("i'll go ahead")
        || lower.contains("i'm going to")
        || lower.contains("i am going to")
        || lower.contains("i need to check")
        || lower.contains("i need to run")
        || lower.contains("starting both")
        || announces_action_now(&lower);
    intends_to_act && content.len() > 60
}

/// "Running chunk 1 + verification now." - a present-tense announcement of
/// work that, with no tool call attached, did not happen.
fn announces_action_now(lower: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\b(running|executing|launching|starting|kicking off|firing|calling)\b[^.\n]{0,80}\bnow\b",
        )
        .unwrap()
    })
    .is_match(lower)
}

/// True when the user asked for something to be DONE, rather than asking a
/// question about how something works.
///
/// The act-without-acting nudges only make sense when there was an action to
/// take. Firing them on a plain question is what produced replies like "That's
/// a question, not a task" — the model defending itself against a machine
/// message the user never sent. When in doubt this returns false: failing to
/// nudge merely leaves an answer un-acted-upon, and the user can say "do it",
/// whereas nudging a question corrupts the reply.
fn user_message_requests_action(msg: &str) -> bool {
    let lower = msg.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    // An imperative verb anywhere means there is real work being asked for,
    // even when it is phrased politely as a question ("can you fix the build?").
    const ACTION_VERBS: &[&str] = &[
        "fix", "run", "build", "create", "delete", "remove", "install", "start",
        "stop", "restart", "send", "add", "update", "make", "deploy", "commit",
        "push", "pull", "write", "edit", "change", "rename", "move", "copy",
        "set up", "setup", "configure", "implement", "generate", "download",
        "upload", "open", "close", "kill", "clean", "test", "check ",
    ];
    let has_action_verb = ACTION_VERBS.iter().any(|v| {
        lower.split_whitespace().any(|w| w.trim_matches(|c: char| !c.is_alphanumeric()) == *v)
            || lower.contains(&format!("{v} "))
    });
    if has_action_verb {
        return true;
    }
    // No imperative: treat anything interrogative as a question. The
    // question word does not have to come first — "It is for a new app so
    // what ways can we connect a mailbox" is still a question.
    const QUESTION_WORDS: &[&str] =
        &["what", "whats", "which", "why", "how", "who", "when", "where"];
    let asks_anywhere = lower
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .any(|w| QUESTION_WORDS.contains(&w));
    // Leading auxiliaries only count at the start: "can we connect" is a
    // question, "the job can fail" is not.
    const QUESTION_OPENERS: &[&str] = &[
        "is ", "are ", "was ", "were ", "do ", "does ", "did ", "can ",
        "could ", "should ", "would ", "will ", "am i", "any ", "have you",
    ];
    let opens_interrogative = QUESTION_OPENERS.iter().any(|q| lower.starts_with(q));
    !(asks_anywhere || opens_interrogative || lower.ends_with('?'))
}

/// True when the model response describes having identified a problem but hasn't called
/// any tool to actually fix it yet. This is the "I see the issue, let me fix it:" pattern
/// where the agent narrates rather than acts.
fn response_identified_problem_without_fix(content: &str) -> bool {
    let lower = content.to_lowercase();
    // Naming a problem is not the trigger — SAYING YOU WILL FIX IT and then
    // not fixing it is. Phrases like "i can see" and "needs to be" were
    // firing on ordinary explanations.
    let identified = lower.contains("let me fix")
        || lower.contains("i'll fix")
        || lower.contains("i will fix")
        || lower.contains("i need to fix")
        || lower.contains("let me correct")
        || lower.contains("i'll correct")
        || lower.contains("let me update")
        || lower.contains("i'll update")
        || ((lower.contains("i see the problem")
            || lower.contains("i see the issue")
            || lower.contains("i found the")
            || lower.contains("the root cause"))
            && (lower.contains("let me") || lower.contains("i'll")));
    // Only counts if it's a substantial response (not a one-liner)
    identified && content.len() > 40
}

/// Cap how many `exec` tool calls are allowed in one user turn (prevents spam, allows real workflows).
fn max_exec_calls_for_message(input: &str) -> usize {
    if is_whisper_cpp_install_request(input) {
        return 1;
    }
    if is_execution_or_install_request(input) {
        return 8;
    }
    20
}

/// True when the turn should show the harsh failure banner (not when the agent recovered on a later exec).
fn exec_turn_should_show_hard_failure(exec_outputs: &[String]) -> bool {
    if exec_outputs.is_empty() {
        return false;
    }
    // If the last exec succeeded, the agent recovered — no banner.
    if exec_outputs
        .last()
        .is_some_and(|o| !exec_report_failed(o))
    {
        return false;
    }
    exec_outputs.iter().any(|o| exec_report_failed(o))
}

/// True when an HTTP check (Invoke-WebRequest) for a given port returned success in any exec output.
fn port_confirmed_up(exec_outputs: &[String], port: u16) -> bool {
    let port_str = format!(":{port}");
    exec_outputs.iter().any(|o| {
        let lower = o.to_lowercase();
        (lower.contains("invoke-webrequest") || lower.contains("http://localhost"))
            && lower.contains(&port_str)
            && (lower.contains("status: success") || lower.contains("statuscode"))
            && !exec_report_failed(o)
    })
}

/// Build a human-readable summary from autonomous exec outputs when the model ran out of iterations.
fn build_autonomous_summary(exec_outputs: &[String], compact: bool) -> String {
    let port_8080_ok = port_confirmed_up(exec_outputs, 8080);
    let port_5000_ok = port_confirmed_up(exec_outputs, 5000);

    let mut lines: Vec<String> = Vec::new();
    lines.push("**Autonomous run complete** — reached iteration limit. Status:".into());

    if port_8080_ok {
        lines.push("  ✅ Port 8080 (Mission Control): responding".into());
    } else if exec_outputs.iter().any(|o| {
        let l = o.to_lowercase();
        l.contains("8080") && exec_report_failed(o)
    }) {
        lines.push("  ❌ Port 8080 (Mission Control): could not start".into());
    }

    if port_5000_ok {
        lines.push("  ✅ Port 5000 (Invoice): responding".into());
    } else if exec_outputs.iter().any(|o| {
        let l = o.to_lowercase();
        (l.contains("5000") || l.contains("invoice")) && exec_report_failed(o)
    }) {
        // Pull the first error line from the invoice traceback
        let err = exec_outputs
            .iter()
            .filter(|o| {
                let l = o.to_lowercase();
                (l.contains("invoice") || l.contains("5000")) && exec_report_failed(o)
            })
            .find_map(|o| first_failure_summary_line(o))
            .unwrap_or_else(|| "check logs above".into());
        lines.push(format!("  ❌ Port 5000 (Invoice): failed — {err}"));
        lines.push("  → Send \"debug invoice error\" to continue fixing it.".into());
    }

    if !compact {
        lines.push(String::new());
        lines.push("**Exec log:**".into());
        for o in exec_outputs {
            lines.push(summarize_exec_block(o));
        }
    }

    lines.join("\n")
}

// ─────────────────────────────────────────────
// Task ledger — durable record of what the agent did
// ─────────────────────────────────────────────

/// A single recorded action the agent took during a turn (the "checking" log).
#[derive(Debug, Clone)]
struct TaskStep {
    /// Short human label of the action (e.g. "Exec: `python ...`", "Read `app.py`").
    label: String,
    /// Whether the step succeeded.
    ok: bool,
    /// Optional outcome detail (error reason for failures).
    detail: Option<String>,
    /// Bounded excerpt of what a SUCCESSFUL call actually returned.
    ///
    /// This is the difference between remembering that you looked and
    /// remembering what you saw. Without it the model's whole record of a
    /// call was "✓ exec" or "✓ analyze_image", so when asked what the
    /// command printed or what the picture showed it had nothing to draw on
    /// and produced something plausible instead: a PID and a memory figure
    /// that were never on screen, or a description belonging to the previous
    /// image. Truncated hard, because the point is grounding, not recall.
    outcome: Option<String>,
}

/// How much of a tool's output to carry forward, per tool.
///
/// Tools whose output IS the answer (a picture, a page, a search) get the
/// most; tools whose output can simply be fetched again get little.
fn memory_budget_for(tool_name: &str) -> usize {
    match tool_name {
        "analyze_image" | "read_pdf" | "web_fetch" | "web_search" | "browser"
        | "search_files" | "sharepoint_search" => 700,
        "exec" => 500,
        "read_file" | "list_dir" => 250,
        _ => 160,
    }
}

/// Condense a tool result into something worth remembering: blank lines and
/// runs of spaces collapsed, internal markers dropped, then truncated.
fn summarize_result_for_memory(tool_name: &str, result: &str) -> Option<String> {
    let cleaned = strip_all_exec_reports_from_text(result);
    // For exec the report wrapper carries the interesting parts, so fall back
    // to the raw text when stripping leaves nothing.
    let source = if cleaned.trim().is_empty() { result } else { &cleaned };
    let condensed: String = source
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty() && !l.starts_with("<<<"))
        .collect::<Vec<_>>()
        .join(" | ");
    let condensed = condensed.trim();
    if condensed.is_empty() {
        return None;
    }
    let budget = memory_budget_for(tool_name);
    let mut kept = truncate_chars(condensed, budget);
    if tool_name == "read_file" && condensed.chars().count() > budget {
        // The model once "remembered" a 13 KB script from these 250
        // characters and invented the encryption key it never kept.
        kept.push_str(" [ONLY THE START WAS KEPT - read the file again before using anything else from it]");
    }
    Some(kept)
}

impl TaskStep {
    /// Build a step record from a completed tool call.
    fn from_tool_call(tool_name: &str, arguments: &str, result: &str) -> Self {
        let label = tool_progress_preview(tool_name, arguments);
        let failed = if tool_name == "exec" {
            exec_report_failed(result)
        } else {
            non_exec_tool_failed(result)
        };
        let detail = if failed {
            if tool_name == "exec" {
                first_failure_summary_line(result)
            } else {
                Some(truncate_chars(result.lines().next().unwrap_or("failed"), 100))
            }
        } else {
            None
        };
        // Kept for successes too — that is the whole point.
        let outcome = if failed {
            None
        } else {
            summarize_result_for_memory(tool_name, result)
        };
        TaskStep { label, ok: !failed, detail, outcome }
    }

    fn render(&self) -> String {
        let mark = if self.ok { "✓" } else { "✗" };
        let head = match &self.detail {
            Some(d) if !self.ok => format!("  {mark} {} — {d}", self.label),
            _ => format!("  {mark} {}", self.label),
        };
        match &self.outcome {
            Some(o) => format!("{head}\n      → {o}"),
            None => head,
        }
    }
}

/// Build a generic, question-anchored summary: Task → Steps taken → Outcome.
///
/// Unlike `build_autonomous_summary`, this is NOT hardcoded to specific ports — it works
/// for any task and always restates the original question so the reply stays on-topic.
fn build_task_summary(question: &str, steps: &[TaskStep], compact: bool) -> String {
    let mut lines: Vec<String> = Vec::new();

    let q = truncate_chars(question.trim(), 200);
    if !q.is_empty() {
        lines.push(format!("**Task:** {q}"));
        lines.push(String::new());
    }

    if steps.is_empty() {
        lines.push("No actions were completed before the step limit was reached.".into());
        return lines.join("\n");
    }

    lines.push("**Steps taken:**".into());
    // In compact (chat) mode, cap the number of rendered steps to avoid huge messages.
    let max_steps = if compact { 8 } else { steps.len() };
    let shown = steps.len().min(max_steps);
    for step in &steps[..shown] {
        lines.push(step.render());
    }
    if steps.len() > shown {
        lines.push(format!("  … and {} more step(s)", steps.len() - shown));
    }

    // Outcome: derive from the final step.
    lines.push(String::new());
    let last = steps.last().unwrap();
    let any_failed = steps.iter().any(|s| !s.ok);
    if last.ok && !any_failed {
        lines.push("**Outcome:** ✅ Completed — all steps succeeded.".into());
    } else if last.ok && any_failed {
        lines.push("**Outcome:** ⚠ Partially done — earlier steps failed but the last step succeeded. Reply **continue** to keep going.".into());
    } else {
        let reason = last.detail.clone().unwrap_or_else(|| "last step failed".into());
        lines.push(format!(
            "**Outcome:** ❌ Not finished — {reason}. Reply **continue** to keep debugging."
        ));
    }

    lines.join("\n")
}

fn is_execution_or_install_request(input: &str) -> bool {
    if is_user_challenging_agent_claims(input) {
        return false;
    }
    let lower = input.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    looks_like_direct_shell_command(&lower)
        || lower.contains("run ")
        || lower.contains("execute ")
        || lower.contains("install")
        || lower.contains("download")
        || lower.contains("run this script")
        || lower.contains("powershell script")
        || lower.contains("cmd /")
        || lower.contains("terminal")
        || lower.contains("verify that")
        || lower.contains("verify the")
}

fn should_use_script_file_mode(input: &str) -> bool {
    let lower = input.to_lowercase();
    (lower.contains("run the script")
        || lower.contains("execute script")
        || lower.contains("run this script")
        || lower.contains("powershell script"))
        && lower.contains("```powershell")
}

fn is_whisper_cpp_install_request(input: &str) -> bool {
    let lower = input.to_lowercase();
    let asks_install = lower.contains("install") || lower.contains("setup") || lower.contains("set up");
    let mentions_whisper = lower.contains("whisper.cpp") || lower.contains("whisper cpp") || lower.contains("whisper");
    asks_install && mentions_whisper
}

fn llm_response_is_api_error(response: &LlmResponse) -> bool {
    response
        .content
        .as_ref()
        .is_some_and(|c| c.starts_with("Error calling LLM:"))
}

fn content_claims_false_ok(content: &str) -> bool {
    let lower = content.to_lowercase();
    let positive = lower.contains("everything is ok")
        || lower.contains("everything's ok")
        || lower.contains("all good")
        || lower.contains("all ok")
        || lower.contains("is ok")
        || lower.contains("looks good")
        || lower.contains("working fine");
    let negative = lower.contains("not ok")
        || lower.contains("not succeed")
        || lower.contains("failed")
        || lower.contains("error calling llm");
    positive && !negative
}

/// If exec/API failed, never let the assistant claim success.
fn enforce_truthful_status_reply(
    content: String,
    exec_outputs: &[String],
    compact_exec: bool,
) -> String {
    let hard_fail = exec_turn_should_show_hard_failure(exec_outputs);
    let llm_err = content.contains("Error calling LLM:");
    // A cheerful phrase is only a false claim when something actually failed.
    // Checking it on its own replaced a correct, verified answer with "Not OK"
    // because the text said something like "all good" - every command in that
    // turn had succeeded, and the real answer was lost.
    if !hard_fail && !llm_err {
        return content;
    }

    // Name the actual cause. A model-service outage used to be reported as
    // "verification or execution failed", which reads as "your task failed"
    // even when every tool had already succeeded and the only thing that
    // broke was the provider answering one last time.
    let headline = if llm_err && !hard_fail {
        if exec_outputs.is_empty() {
            "❌ **The model service did not respond** (it was overloaded or unreachable, even \
             after retrying). Nothing was done on your side — try again in a few minutes."
        } else {
            "⚠ **The model service failed while writing the answer** (overloaded or \
             unreachable, even after retrying). The commands below DID run — their real \
             results are shown; only the summary is missing."
        }
    } else {
        "❌ **Not OK** — verification or execution failed."
    };
    let mut parts = vec![headline.to_string()];
    if llm_err {
        parts.push(content.clone());
    } else if hard_fail && content_claims_false_ok(&content) {
        parts.push("Earlier text incorrectly suggested success; see tool results below.".to_string());
    } else {
        let trimmed = strip_optimistic_running_claims(&content);
        if !trimmed.is_empty() {
            parts.push(trimmed);
        }
    }
    if hard_fail || exec_outputs.iter().any(|o| exec_report_failed(o)) {
        let block = if compact_exec {
            exec_outputs
                .iter()
                .map(|o| summarize_exec_block(o))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            exec_outputs.join("\n\n")
        };
        parts.push(block);
    }
    parts.join("\n\n")
}

#[cfg(test)]
fn is_invoice_processor_start_request(input: &str) -> bool {
    let lower = input.to_lowercase();
    (lower.contains("invoice") || lower.contains("5000") || lower.contains(":5000"))
        && (lower.contains("start")
            || lower.contains("not working")
            || lower.contains("verify")
            || lower.contains("launch")
            || lower.contains("run"))
}

#[cfg(test)]
fn build_mission_control_start_ps(root: &std::path::Path, port: u16) -> String {
    let root_escaped = root.display().to_string().replace('\'', "''");
    format!(
        "$ErrorActionPreference='Stop'; \
$root='{root_escaped}'; \
$port={port}; \
if (!(Test-Path -LiteralPath $root)) {{ throw \"Directory not found: $root\" }}; \
$py = (Get-Command py -ErrorAction SilentlyContinue).Source; \
if (-not $py) {{ $py = (Get-Command python -ErrorAction SilentlyContinue).Source }}; \
if (-not $py) {{ throw 'Python not found (py/python)' }}; \
netstat -ano | Select-String (\":$port\\s\") | ForEach-Object {{ if ($_ -match '\\s+(\\d+)\\s*$') {{ Stop-Process -Id ([int]$matches[1]) -Force -ErrorAction SilentlyContinue }} }}; \
$outLog = Join-Path $root 'metis_http_server.out.log'; \
$errLog = Join-Path $root 'metis_http_server.err.log'; \
$proc = Start-Process -FilePath $py -ArgumentList @('-m','http.server',$port,'--bind','127.0.0.1') -WorkingDirectory $root -PassThru -WindowStyle Hidden -RedirectStandardOutput $outLog -RedirectStandardError $errLog; \
Start-Sleep -Seconds 1; \
try {{ \
  $resp = Invoke-WebRequest -Uri (\"http://127.0.0.1:{{0}}\" -f $port) -UseBasicParsing -TimeoutSec 4; \
  \"HTTP_SERVER_OK PID=$($proc.Id) STATUS=$($resp.StatusCode) URL=http://127.0.0.1:$port ROOT=$root\" \
}} catch {{ \
  \"HTTP_SERVER_FAIL PID=$($proc.Id) URL=http://127.0.0.1:$port ROOT=$root ERROR=$($_.Exception.Message)\"; \
  if (Test-Path -LiteralPath $errLog) {{ Get-Content -LiteralPath $errLog -TotalCount 20 }} \
}}"
    )
}

fn extract_powershell_code_block(input: &str) -> Option<String> {
    let marker = "```powershell";
    let start = input.to_lowercase().find(marker)?;
    let rest = &input[start + marker.len()..];
    let end = rest.find("```")?;
    let body = rest[..end].trim();
    if body.is_empty() {
        None
    } else {
        Some(body.to_string())
    }
}

/// Heuristic: treat plain command-like user messages as direct shell commands.
///
/// This avoids LLM tool-routing ambiguity for simple commands like:
/// `type C:\path\to\file`, `dir`, `ls`, `cat file.txt`, etc.
fn looks_like_direct_shell_command(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.contains('\n') {
        return false;
    }

    let lower = trimmed.to_lowercase();
    let conversational_prefixes = [
        "please ",
        "can you ",
        "could you ",
        "would you ",
        "run ",
        "execute ",
        "show ",
        "what ",
        "why ",
        "how ",
    ];
    if conversational_prefixes.iter().any(|p| lower.starts_with(p)) {
        return false;
    }

    let first = lower.split_whitespace().next().unwrap_or_default();
    let command_heads = [
        "type", "cat", "dir", "ls", "pwd", "whoami", "echo", "git", "cargo", "npm", "pnpm",
        "python", "node", "cmd", "powershell", "pwsh",
    ];
    command_heads.contains(&first)
}

/// Heuristic: natural-language request to output/read the long-term memory file.
fn is_memory_file_request(input: &str) -> bool {
    let lower = input.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }

    let mentions_memory_file =
        lower.contains("memory.md") || lower.contains("memory file") || lower.contains("memory.md file");
    let asks_to_show =
        lower.contains("output") || lower.contains("show") || lower.contains("read") || lower.contains("print");

    mentions_memory_file && asks_to_show
}

fn is_read_file_request(input: &str) -> bool {
    let lower = input.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    let asks_to_read =
        lower.contains("read") || lower.contains("show") || lower.contains("output") || lower.contains("print");
    let asks_to_write = lower.contains("write") || lower.contains("save") || lower.contains("update");
    asks_to_read && !asks_to_write
}

fn extract_probable_file_path(input: &str) -> Option<String> {
    for raw in input.split_whitespace() {
        let token = raw
            .trim_matches(|c| c == '"' || c == '\'' || c == '`' || c == ',' || c == '.' || c == ')' || c == '(');
        let looks_windows_abs = token.len() > 3
            && token.as_bytes().get(1) == Some(&b':')
            && (token.contains('\\') || token.contains('/'));
        let looks_unix_abs = token.starts_with('/');
        let looks_file = token.contains('.');
        if (looks_windows_abs || looks_unix_abs) && looks_file {
            return Some(token.to_string());
        }
    }
    None
}

fn extract_probable_paths(input: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in input.split_whitespace() {
        let token = raw.trim_matches(|c| {
            c == '"' || c == '\'' || c == '`' || c == ',' || c == '.' || c == ')' || c == '(' || c == ':'
        });
        let looks_windows_abs = token.len() >= 7
            && token.as_bytes().get(1) == Some(&b':')
            && (token.contains('\\') || token.contains('/'));
        let looks_unix_abs = token.starts_with('/');
        // Skip likely malformed / shell-noisy path tokens.
        let has_illegal_shell_chars =
            token.contains('"') || token.contains(';') || token.contains('|') || token.contains('<') || token.contains('>');
        if (looks_windows_abs || looks_unix_abs)
            && !has_illegal_shell_chars
            && !out.iter().any(|p| p == token)
        {
            out.push(token.to_string());
        }
        if out.len() >= 5 {
            break;
        }
    }
    out
}

fn build_test_path_command(paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let quoted: Vec<String> = paths
        .iter()
        .map(|p| format!("'{}'", p.replace('\'', "''")))
        .collect();
    let array = quoted.join(", ");
    Some(format!(
        "$paths = @({array}); $paths | ForEach-Object {{ \"PATH=$($_) EXISTS=$(Test-Path -LiteralPath $_)\" }}"
    ))
}

fn looks_like_unexecuted_read_narration(content: &str) -> bool {
    let lower = content.to_lowercase();
    (lower.contains("reading back now") || lower.contains("reading now") || lower.contains("verifying:"))
        && (lower.contains("get-content") || lower.contains("type ") || lower.contains("cat "))
}

fn looks_like_unexecuted_exec_narration(content: &str) -> bool {
    let lower = content.to_lowercase();
    if lower.contains(EXEC_RESULT_MARKER) {
        return false;
    }
    let has_progress_words =
        lower.contains("running:") || lower.contains("executing:") || lower.contains("verifying:");
    let has_command_hint = lower.contains("get-content")
        || lower.contains("get-childitem")
        || lower.contains("select-object")
        || lower.contains("type ")
        || lower.contains("cat ")
        || lower.contains("powershell")
        || lower.contains(".exe ")
        || lower.contains(" cmd ")
        || lower.contains("bash ")
        || lower.contains("sh ");
    has_progress_words && has_command_hint
}

/// MiniMax-M2.7's native tool-call output is `<minimax:tool_call><invoke
/// name="...">...</invoke></minimax:tool_call>` XML — only auto-parsed into
/// a structured `tool_calls` response by specific serving stacks (vLLM/SGLang
/// OpenAI-compatible endpoints). Against MiniMax's own hosted API this
/// sometimes surfaces as plain text instead, and — worse — sometimes as an
/// entirely invented pseudo-syntax the model free-hands when it isn't sure
/// how to represent a call (observed live: `[TOOL_CALL] {tool => "x", args
/// => {...}} [/TOOL_CALL]`, matching no documented format at all). Either
/// way the intent is clear (attempted tool call, never executed) — catch
/// both the documented and the free-hand shape here.
fn looks_like_fake_tool_call_syntax(content: &str) -> bool {
    let lower = content.to_lowercase();
    // Command output written by the model itself. Only the exec tool produces
    // these markers, so in the model's own text they are always forged - and
    // stripping them after the turn labels the lie without getting the work
    // done. Catching them here sends the model back to call the tool.
    lower.contains("<<<exec_result>>>")
        || lower.contains("<<<end_exec_result>>>")
        || lower.contains("--- stdout ---")
        || lower.contains("[tool_call]")
        || lower.contains("<minimax:tool_call>")
        || lower.contains("<invoke name=")
        || (lower.contains("tool =>") && lower.contains("args =>"))
        || (lower.contains("\"tool\"") && lower.contains("\"args\""))
}

/// Given the byte index of an opening `{`, find the matching closing `}`,
/// respecting quoted strings (so a brace inside a quoted value doesn't throw
/// off the depth count). Byte-indexed but UTF-8-safe: it only branches on
/// single-byte ASCII markers (`"` `\` `{` `}`), and any multi-byte UTF-8
/// continuation byte is >= 0x80 so it never matches one by accident.
fn find_matching_brace(s: &str, open_idx: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(open_idx) != Some(&b'{') {
        return None;
    }
    let mut depth = 0i32;
    let mut in_quotes = false;
    let mut i = open_idx;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_quotes = false;
            }
        } else {
            match b {
                b'"' => in_quotes = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Undo `\X` -> `X` escaping (handles `\"` and the doubled `\\` a model
/// commonly emits for a Windows path inside its own free-hand quoted text).
fn unescape_backslash_quotes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
                continue;
            }
        }
        out.push(c);
    }
    out
}

static TOOL_NAME_ARROW_RE: OnceLock<Regex> = OnceLock::new();
fn tool_name_arrow_re() -> &'static Regex {
    TOOL_NAME_ARROW_RE.get_or_init(|| Regex::new(r#"tool\s*=>\s*"([^"]*)""#).expect("tool arrow regex"))
}

static ARG_FLAG_QUOTED_RE: OnceLock<Regex> = OnceLock::new();
fn arg_flag_quoted_re() -> &'static Regex {
    ARG_FLAG_QUOTED_RE
        .get_or_init(|| Regex::new(r#"--([A-Za-z][\w-]*)\s+"((?:\\.|[^"\\])*)""#).expect("arg flag regex"))
}

static INVOKE_NAME_RE: OnceLock<Regex> = OnceLock::new();
fn invoke_name_re() -> &'static Regex {
    INVOKE_NAME_RE.get_or_init(|| Regex::new(r#"<invoke name="([^"]+)">"#).expect("invoke name regex"))
}

static INVOKE_PARAM_RE: OnceLock<Regex> = OnceLock::new();
fn invoke_param_re() -> &'static Regex {
    INVOKE_PARAM_RE.get_or_init(|| {
        Regex::new(r#"(?s)<parameter name="([^"]+)">(.*?)</parameter>"#).expect("invoke param regex")
    })
}

/// Best-effort recovery for a tool call the model wrote as text instead of
/// invoking for real (paired with `looks_like_fake_tool_call_syntax`).
/// Tries, in order: a plain JSON object, the free-hand `{tool => "x", args
/// => {...}}` hash-arrow shape observed live, and MiniMax's own documented
/// `<invoke name="x"><parameter name="y">z</parameter></invoke>` XML.
/// Returns `None` (never guesses) when nothing parses cleanly, so the caller
/// falls back to nudging the model to call it for real instead.
fn try_recover_fake_tool_call(content: &str) -> Option<metis_core::types::ToolCall> {
    try_recover_json_tool_call(content)
        .or_else(|| try_recover_hash_arrow_tool_call(content))
        .or_else(|| try_recover_invoke_xml_tool_call(content))
}

fn try_recover_json_tool_call(content: &str) -> Option<metis_core::types::ToolCall> {
    let start = content.find('{')?;
    let end = find_matching_brace(content, start)?;
    let value: serde_json::Value = serde_json::from_str(&content[start..=end]).ok()?;
    let obj = value.as_object()?;
    let name = obj.get("tool").or_else(|| obj.get("name"))?.as_str()?.to_string();
    let args = obj
        .get("args")
        .or_else(|| obj.get("arguments"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let args_str = serde_json::to_string(&args).ok()?;
    Some(metis_core::types::ToolCall::new("recovered-1", name, args_str))
}

fn try_recover_hash_arrow_tool_call(content: &str) -> Option<metis_core::types::ToolCall> {
    let name_caps = tool_name_arrow_re().captures(content)?;
    let name = name_caps.get(1)?.as_str().to_string();
    if name.is_empty() {
        return None;
    }
    let after_name = name_caps.get(0)?.end();
    let args_kw = content[after_name..].find("args")? + after_name;
    let brace_open = content[args_kw..].find('{')? + args_kw;
    let brace_close = find_matching_brace(content, brace_open)?;
    let args_block = &content[brace_open + 1..brace_close];

    let mut args = serde_json::Map::new();
    for cap in arg_flag_quoted_re().captures_iter(args_block) {
        let key = cap.get(1)?.as_str().to_string();
        let raw_val = cap.get(2)?.as_str();
        args.insert(key, serde_json::Value::String(unescape_backslash_quotes(raw_val)));
    }
    if args.is_empty() {
        return None;
    }
    let args_str = serde_json::to_string(&serde_json::Value::Object(args)).ok()?;
    Some(metis_core::types::ToolCall::new("recovered-1", name, args_str))
}

fn try_recover_invoke_xml_tool_call(content: &str) -> Option<metis_core::types::ToolCall> {
    let name_caps = invoke_name_re().captures(content)?;
    let name = name_caps.get(1)?.as_str().to_string();
    let invoke_start = name_caps.get(0)?.end();
    let invoke_end = content[invoke_start..]
        .find("</invoke>")
        .map(|i| invoke_start + i)
        .unwrap_or(content.len());
    let body = &content[invoke_start..invoke_end];

    let mut args = serde_json::Map::new();
    for cap in invoke_param_re().captures_iter(body) {
        let key = cap.get(1)?.as_str().to_string();
        let val = cap.get(2)?.as_str().trim().to_string();
        args.insert(key, serde_json::Value::String(val));
    }
    let args_str = serde_json::to_string(&serde_json::Value::Object(args)).ok()?;
    Some(metis_core::types::ToolCall::new("recovered-1", name, args_str))
}

// ─────────────────────────────────────────────
// Typed tool outcomes (event log)
// ─────────────────────────────────────────────

/// Split an exec report into its typed parts.
///
/// The exec tool emits a header block (COMMAND / EXIT_CODE / STATUS) and
/// then `--- STDOUT ---` / `--- STDERR ---` sections. Parsing it here, once,
/// means the event log records real fields instead of the text, and nothing
/// later has to re-parse text that a model could also have written.
fn exec_outcome_from_report(result: &str) -> metis_core::events::ToolOutcome {
    use metis_core::events::{clip_output, ExecStatus, ToolOutcome};

    if exec_result_needs_approval(result) || result.starts_with("NOT RUN:") {
        // Stopped by the safety check or by the person: nothing ran.
        let (stdout, truncated) = clip_output(result);
        return ToolOutcome::Exec {
            command: String::new(),
            exit_code: None,
            status: ExecStatus::NotRun,
            stdout,
            stderr: String::new(),
            truncated,
        };
    }

    let mut command = String::new();
    let mut status_word = String::new();
    for line in result.lines() {
        if let Some(v) = line.strip_prefix("COMMAND: ") {
            command = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("STATUS: ") {
            status_word = v.trim().to_uppercase();
        }
    }
    let exit_code = parse_exec_exit_code(result);
    let status = if status_word == "TIMEOUT" {
        ExecStatus::Timeout
    } else if exec_report_failed(result) {
        ExecStatus::Failed
    } else {
        ExecStatus::Success
    };

    let body = result
        .split("<<<END_EXEC_RESULT>>>")
        .nth(1)
        .unwrap_or("");
    let (raw_out, raw_err) = match body.split_once("--- STDERR ---") {
        Some((o, e)) => (o, e),
        None => (body, ""),
    };
    let raw_out = raw_out.replacen("--- STDOUT ---", "", 1);
    let (stdout, t1) = clip_output(raw_out.trim_matches('\n'));
    let (stderr, t2) = clip_output(raw_err.trim_matches('\n'));
    ToolOutcome::Exec {
        command,
        exit_code,
        status,
        stdout,
        stderr,
        truncated: t1 || t2,
    }
}

/// Classify any tool's raw result into a typed outcome, using the same
/// failure rules the loop already applies elsewhere.
pub(crate) fn tool_outcome_from_result(tool: &str, result: &str) -> metis_core::events::ToolOutcome {
    use metis_core::events::{clip_output, ToolOutcome};
    if tool == "exec" {
        return exec_outcome_from_report(result);
    }
    if non_exec_tool_failed(result) {
        let (error, _) = clip_output(result);
        return ToolOutcome::Failed { error };
    }
    let (output, truncated) = clip_output(result);
    ToolOutcome::Ok { output, truncated }
}

// ─────────────────────────────────────────────
// Grounding check
// ─────────────────────────────────────────────

/// Join digits split by thousands separators ("3 284 028", "6,813,796",
/// "18.179.568") so the same value matches however it was formatted.
fn join_digit_groups(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        let is_sep = matches!(c, ' ' | ',' | '.' | '\u{202F}' | '\u{00A0}' | '\'');
        if is_sep
            && i > 0
            && i + 1 < chars.len()
            && chars[i - 1].is_ascii_digit()
            && chars[i + 1].is_ascii_digit()
        {
            continue;
        }
        out.push(c);
    }
    out
}

/// Every maximal run of digits in `s`, both as written and with digit groups
/// joined.
///
/// Both are needed. Joining is what lets "6,813,796" match "6813796", but on
/// its own it also fuses adjacent table columns - PowerShell prints
/// "6813796 10/3/2026", which joins to "681379610" and would make a TRUE
/// value look unsupported. Indexing the raw runs as well means joining can
/// only add matches, never remove one.
fn digit_runs(s: &str) -> std::collections::HashSet<String> {
    fn collect(text: &str, into: &mut std::collections::HashSet<String>) {
        let mut cur = String::new();
        for c in text.chars() {
            if c.is_ascii_digit() {
                cur.push(c);
            } else if !cur.is_empty() {
                into.insert(std::mem::take(&mut cur));
            }
        }
        if !cur.is_empty() {
            into.insert(cur);
        }
    }
    let mut runs = std::collections::HashSet::new();
    collect(s, &mut runs);
    collect(&join_digit_groups(s), &mut runs);
    runs
}

/// Calendar dates mentioned in `s`, as (year, month, day). US-style M/D/Y is
/// also recorded as D/M/Y, so an ambiguous date in tool output can only
/// widen what counts as grounded, never narrow it.
fn dates_in(s: &str, lenient: bool) -> Vec<((i32, u32, u32), String)> {
    static ISO: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static US: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let iso = ISO.get_or_init(|| Regex::new(r"\b(\d{4})[-/](\d{1,2})[-/](\d{1,2})\b").unwrap());
    let us = US.get_or_init(|| Regex::new(r"\b(\d{1,2})/(\d{1,2})/(\d{4})\b").unwrap());
    let mut out = Vec::new();
    for c in iso.captures_iter(s) {
        if let (Ok(y), Ok(m), Ok(d)) = (c[1].parse(), c[2].parse(), c[3].parse()) {
            out.push(((y, m, d), c[0].to_string()));
        }
    }
    for c in us.captures_iter(s) {
        if let (Ok(a), Ok(b), Ok(y)) = (c[1].parse::<u32>(), c[2].parse::<u32>(), c[3].parse()) {
            out.push(((y, a, b), c[0].to_string()));
            if lenient {
                out.push(((y, b, a), c[0].to_string()));
            }
        }
    }
    out
}

/// Values a reply states as fact that no tool output from this turn supports.
///
/// The reply that prompted this said "blf2.nam 3 284 028 B, 74 637 records,
/// mtime 2026-09-13" while the directory listing returned in the SAME turn
/// said 6813796 bytes, written 10/3/2026. The real numbers were in the
/// model's context; it copied an earlier fabricated table from its own
/// history instead. Telling the model to quote the log did not stop that, so
/// the check happens on the way out: a size, count, process id or date that
/// appears in no tool output is surfaced to the user as unverified.
///
/// Deliberately conservative - it only looks at tokens that read as data
/// (numbers of five or more digits, process ids, calendar dates) and skips
/// anything the user wrote themselves.
fn ungrounded_facts(reply: &str, corpus: &str, user_msg: &str) -> Vec<String> {
    static NUM: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static PID: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let num = NUM.get_or_init(|| {
        Regex::new(r"\b\d{1,3}(?:[ ,.\u{202F}\u{00A0}']\d{3})+\b|\b\d{5,}\b").unwrap()
    });
    let pid = PID.get_or_init(|| Regex::new(r"(?i)\bpid\s*[:=#]?\s*(\d{2,7})\b").unwrap());

    let known = {
        let mut k = digit_runs(corpus);
        k.extend(digit_runs(user_msg));
        k
    };
    let known_dates: std::collections::HashSet<(i32, u32, u32)> = dates_in(corpus, true)
        .into_iter()
        .chain(dates_in(user_msg, true))
        .map(|(d, _)| d)
        .collect();

    let mut flagged: Vec<String> = Vec::new();
    let mut push = |v: String| {
        if !flagged.contains(&v) && flagged.len() < 8 {
            flagged.push(v);
        }
    };

    // Dates first, and blank them out so their digits are not re-read as
    // standalone numbers below.
    let mut scrubbed = reply.to_string();
    for (d, text) in dates_in(reply, false) {
        if !known_dates.contains(&d) {
            push(text.clone());
        }
        scrubbed = scrubbed.replace(&text, " ");
    }
    for c in pid.captures_iter(&scrubbed) {
        if !known.contains(&c[1]) {
            push(format!("PID {}", &c[1]));
        }
    }
    for m in num.find_iter(&scrubbed) {
        let digits: String = m.as_str().chars().filter(|c| c.is_ascii_digit()).collect();
        // Five or more digits always reads as data. A four-digit number counts
        // only when written with a thousands separator ("9 334", "4,412"):
        // that formatting marks a quantity - the shape of the fabricated
        // "+4 412 / +9 334 records" claims - while a bare 2026 or 3001 is far
        // more often a year or a port.
        let grouped = m.as_str().chars().any(|c| !c.is_ascii_digit());
        let looks_like_data = digits.len() >= 5 || (digits.len() == 4 && grouped);
        if looks_like_data && !known.contains(&digits) {
            push(m.as_str().to_string());
        }
    }
    flagged
}

/// Append a visible warning listing unsupported values, if any.
fn flag_ungrounded_facts(content: String, corpus: &str, user_msg: &str) -> String {
    if corpus.trim().is_empty() {
        // No tool ran this turn, so there is nothing to check against.
        return content;
    }
    let bad = ungrounded_facts(&content, corpus, user_msg);
    if bad.is_empty() {
        return content;
    }
    format!(
        "{}\n\n⚠ Unverified — not found in any tool output from this turn: {}. Treat these \
         values as unconfirmed.",
        content.trim_end(),
        bad.join(", ")
    )
}

/// Did the person ask for something to be CHANGED, rather than shown?
///
/// "List the files" is satisfied by listing them; "append the new hashes"
/// is not satisfied by listing anything. Only the second makes a completion
/// claim after a read-only turn a false one.
fn user_requests_change(msg: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(append|add|write|create|update|fix|edit|change|modify|delete|remove|build|rebuild|install|move|rename|copy|merge|run|re-?run|execute|roll ?back|revert|restore|undo|truncate|redo|patch|do it|again|start|stop|restart|deploy|commit|push|generate|convert|import|export|save|send|schedule|upload|download|scan|process|extract|replace|set up|setup|configure|implement|apply|insert)\b",
        )
        .unwrap()
    })
    .is_match(msg)
}

/// The model's reasoning for one call: the provider's separate reasoning
/// field when it has one, otherwise the text inside <think> tags (how
/// MiniMax and similar models deliver it).
fn model_reasoning(response: &LlmResponse) -> Option<String> {
    if let Some(rc) = response.reasoning_content.as_deref() {
        if !rc.trim().is_empty() {
            return Some(rc.trim().chars().take(8000).collect());
        }
    }
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?is)<(?:redacted_)?think(?:ing)?>(.*?)</(?:redacted_)?think(?:ing)?>").unwrap()
    });
    let text = response.content.as_deref()?;
    let joined: Vec<String> = re
        .captures_iter(text)
        .filter_map(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    if joined.is_empty() {
        None
    } else {
        Some(joined.join("\n\n").chars().take(8000).collect())
    }
}

/// A write_file / edit_file call that failed this turn.
#[derive(Debug, Clone, PartialEq)]
struct FailedChange {
    tool: String,
    /// The file it was meant to change.
    target: String,
    /// What the change would have put there; a later success with the same
    /// target and text is the same change, redone.
    payload: String,
    error: String,
}

/// Keep `failed` in step with one tool call: record a failed write/edit, and
/// clear it once the same change succeeds. Two different edits to one file
/// are told apart by the text they insert, so fixing edit 2 does not excuse
/// edit 1.
fn track_failed_change(
    failed: &mut Vec<FailedChange>,
    tool: &str,
    arguments: &str,
    result: &str,
    ok: bool,
) {
    if !matches!(tool, "write_file" | "edit_file") {
        return;
    }
    let params = crate::tools::base::parse_tool_params(arguments).unwrap_or_default();
    let target = crate::tools::base::optional_string(&params, "path").unwrap_or_else(|| "(no path given)".into());
    let payload_key = if tool == "edit_file" { "new_text" } else { "content" };
    let payload = crate::tools::base::optional_string(&params, payload_key).unwrap_or_default();
    let same = |f: &FailedChange| {
        f.tool == tool
            && (f.target.eq_ignore_ascii_case(&target) || f.target == "(no path given)")
            && (f.payload == payload || f.payload.is_empty() || tool == "write_file")
    };
    if ok {
        failed.retain(|f| !same(f));
    } else {
        failed.retain(|f| !same(f));
        failed.push(FailedChange {
            tool: tool.to_string(),
            target,
            payload,
            error: truncate_chars(result.lines().next().unwrap_or("failed").trim(), 160),
        });
    }
}

/// Does the reply stop to ask the person for a go-ahead ("Say \"do all 4
/// edits\"", "Shall I proceed?", "Want me to apply it?")? Only the end of the
/// reply counts: that is where a reply hands the turn back.
fn asks_permission_to_proceed(text: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(\b(say|type|reply( with)?)\s+(\*\*|_)?["“'`]|\bshall i\b|\bshould i (go ahead|proceed|start|apply|make|do|continue|implement|fix|edit)\b|\b(do you )?want me to (go ahead|proceed|start|apply|make|do|continue|implement|fix|edit|run)\b|\bwould you like me to\b|\bready (to (proceed|start|go)|when you are)\b|\b(give me|i need) (the |your )?(go-?ahead|green light|ok|okay|confirmation)\b|\b(let me know|tell me) (if|when|whether) (you want|i should|to (proceed|go ahead|start))\b|\bconfirm (and|to|so) (i|i'll)\b|\bwaiting for your (go|ok|confirmation|approval)\b)"#,
        )
        .unwrap()
    });
    let cleaned = strip_reasoning_tags(text);
    let tail: String = {
        let chars: Vec<char> = cleaned.trim_end().chars().collect();
        chars[chars.len().saturating_sub(400)..].iter().collect()
    };
    re.is_match(&tail)
}

/// Tools whose successful call changes something outside the conversation.
fn tool_changes_things(name: &str) -> bool {
    matches!(
        name,
        "write_file" | "edit_file" | "exec" | "message" | "save_skill" | "delegate"
            | "sharepoint_download" | "spawn"
    )
}

/// Does a reply claim the task is finished?
fn claims_completion(text: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(task (is )?(now )?(complete|completed|done|finished)|all done|completed successfully|finished successfully|successfully (completed|appended|updated|written|saved|created|merged)|has been (completed|appended|updated|written|saved|merged)|have been (appended|updated|written|saved|merged))\b|^\s*(done|completed)[.!]?\s*$|✅\s*(done|complete)",
        )
        .unwrap()
    });
    re.is_match(&strip_reasoning_tags(text))
}

/// Does a reply say work was done, run, read or checked IN THIS TURN?
///
/// Wider than `claims_completion`: "✅ Rollback done", "What just ran, with
/// real output", "Re-verified (proof)", "I re-read the file". A reply like
/// that, from a turn in which no tool ran at all, is false by construction -
/// the agent copied an earlier turn's output, or invented it. Negated phrases
/// ("I have not verified it") are honest and do not count.
fn claims_work(text: &str) -> bool {
    static NEG: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let neg = NEG.get_or_init(|| {
        Regex::new(r"(?i)\b(not|never|cannot|can't|didn't|haven't|hasn't|wasn't)\s+(yet\s+|been\s+|actually\s+)?[\w-]+").unwrap()
    });
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(what (just )?ran|just ran|re-?ran|with real output|real output|re-?verified|verified (just now|now|again)|(?:i|we) (?:have |just |also |then )?(ran|checked|re-?checked|re-?read|reviewed|inspected|looked at|verified|appended|truncated|patched|wrote|edited|executed|confirmed|rolled back|restored|tested|fixed|re-?ran)|(?:i|we)(?: have|'ve) read|(rollback|roll-back|append|truncat\w*|patch|fix|restore|update|verification|re-?run)\w* (is )?(now )?(done|complete|completed|confirmed|finished|successful)|rolled back|has been (rolled back|restored|truncated|patched|fixed|verified)|here('s| is) (the )?proof)\b|✅|^\W*(\d+\.\s*)?(re-?(read|ran|checked|verified)|verified)\b",
        )
        .unwrap()
    });
    let cleaned = strip_reasoning_tags(text);
    let cleaned = neg.replace_all(&cleaned, " ");
    cleaned.lines().any(|l| re.is_match(l)) || claims_completion(text)
}

/// A short reply that answers the agent's own offer ("1", "go", "yes, do it").
/// It carries the person's request for a change as much as "append the hashes".
fn is_go_ahead(msg: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let t = msg.trim();
    t.chars().count() <= 40
        && RE
            .get_or_init(|| {
                Regex::new(r"(?i)^\s*([1-9]|[a-d]|y|yes|ok|okay|go|go ahead|do it|proceed|confirm|sure|please do|yes please)\b").unwrap()
            })
            .is_match(t)
}

/// Neutralise lines in which the model imitates Metis's own record. Only
/// Metis writes "What actually happened"; the model once wrote that heading
/// itself above an invented account.
fn unforge_record_heading(text: &str) -> String {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?im)^([#>*\s]*)what actually happened\b(\s*\(recorded by metis[^)]*\))?").unwrap())
        .replace_all(text, "${1}The agent's own account")
        .into_owned()
}

/// The record for a turn in which no tool ran, shown only when the reply
/// claims work anyway.
fn no_tools_summary() -> String {
    "\n\n──────────\nWhat actually happened (recorded by Metis, not written by the agent):\n\
     • NO tool ran in this turn - nothing was read, run, checked or changed.\n\
     • Anything above described as done, run, read or verified in this turn did NOT happen in this turn."
        .to_string()
}

/// A short, factual account of what this turn did, built from the event log
/// - never from what the agent says about itself.
///
/// It exists because a reply can say anything ("Task completed.") while the
/// record says what happened (three folders listed, nothing changed). The
/// person sees both, side by side, under every reply where a tool ran.
fn actions_summary(events: &[metis_core::events::Event], turn: &str) -> Option<String> {
    use metis_core::events::{EventKind, ExecStatus, ToolOutcome};
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Tally {
        reads: usize,
        lists: usize,
        searches: usize,
        web: usize,
        images: usize,
        cmd_ok: usize,
        cmd_failed: usize,
        cmd_not_run: usize,
        wrote: Vec<String>,
        edited: Vec<String>,
        failed_tools: usize,
        /// "edit_file gui.py: Missing required parameter: path"
        failed_changes: Vec<String>,
        /// Rejected writes that a later call in the same turn made good.
        resent_changes: usize,
        sent: usize,
        handed: Vec<String>,
        other: usize,
    }
    let name_of = |args: &serde_json::Value| {
        ["path", "file_path", "filepath", "file", "filename"]
            .iter()
            .find_map(|k| args.get(*k))
            .and_then(|p| p.as_str())
            .map(|p| p.rsplit(['\\', '/']).next().unwrap_or(p).to_string())
            .unwrap_or_else(|| "?".to_string())
    };

    let turn_events: Vec<&metis_core::events::Event> = events.iter().filter(|e| e.turn == turn).collect();
    let mut calls: std::collections::HashMap<&str, &serde_json::Value> = Default::default();
    for e in &turn_events {
        if let EventKind::ToolCall { call_id, args, .. } = &e.event {
            calls.insert(call_id.as_str(), args);
        }
    }
    let mut by_agent: BTreeMap<String, Tally> = BTreeMap::new();
    let mut any = false;
    let path_of = |args: Option<&serde_json::Value>| {
        args.and_then(|a| {
            ["path", "file_path", "filepath", "file", "filename"]
                .iter()
                .find_map(|k| a.get(*k))
                .and_then(|p| p.as_str())
                .map(str::to_string)
        })
    };
    for (i, e) in turn_events.iter().enumerate() {
        match &e.event {
            EventKind::ToolResult { call_id, tool, outcome } => {
                any = true;
                let t = by_agent.entry(e.agent.clone()).or_default();
                let ok = outcome.succeeded();
                let args = calls.get(call_id.as_str()).copied();
                match (tool.as_str(), outcome) {
                    ("exec", ToolOutcome::Exec { status, .. }) => match status {
                        ExecStatus::Success => t.cmd_ok += 1,
                        ExecStatus::NotRun => t.cmd_not_run += 1,
                        _ => t.cmd_failed += 1,
                    },
                    ("write_file" | "edit_file", ToolOutcome::Failed { error }) => {
                        // A call the agent got wrong and then resent is not a
                        // failed change. Reporting it as one made a finished
                        // job look as if it had failed. A rejected call with
                        // no path can only be matched by tool.
                        let path = path_of(args);
                        let resent = turn_events[i + 1..].iter().any(|later| match &later.event {
                            EventKind::ToolResult { call_id: c2, tool: t2, outcome: o2 } => {
                                t2 == tool
                                    && o2.succeeded()
                                    && (path.is_none() || path_of(calls.get(c2.as_str()).copied()) == path)
                            }
                            _ => false,
                        });
                        if resent {
                            t.resent_changes += 1;
                        } else {
                            t.failed_changes.push(format!(
                                "{tool} {}: {}",
                                args.map(name_of).unwrap_or_default(),
                                truncate_chars(error.lines().next().unwrap_or("failed").trim(), 120)
                            ));
                        }
                    }
                    (_, _) if !ok => t.failed_tools += 1,
                    ("read_file" | "read_pdf", _) => t.reads += 1,
                    ("list_dir", _) => t.lists += 1,
                    ("search_files" | "web_search" | "sharepoint_search", _) => t.searches += 1,
                    ("web_fetch" | "browser", _) => t.web += 1,
                    ("analyze_image", _) => t.images += 1,
                    ("write_file", _) => t.wrote.push(args.map(name_of).unwrap_or_default()),
                    ("edit_file", _) => t.edited.push(args.map(name_of).unwrap_or_default()),
                    ("message", _) => t.sent += 1,
                    _ => t.other += 1,
                }
            }
            EventKind::Delegation { to_agent, .. } => {
                any = true;
                by_agent.entry(e.agent.clone()).or_default().handed.push(to_agent.clone());
            }
            _ => {}
        }
    }
    if !any {
        return None;
    }

    let plural = |n: usize, one: &str, many: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {many}") };
    let mut lines = Vec::new();
    let mut changed = false;
    for (agent, t) in &by_agent {
        let mut parts: Vec<String> = Vec::new();
        if t.reads > 0 { parts.push(format!("read {}", plural(t.reads, "file", "files"))); }
        if t.lists > 0 { parts.push(format!("listed {}", plural(t.lists, "folder", "folders"))); }
        if t.searches > 0 { parts.push(format!("ran {}", plural(t.searches, "search", "searches"))); }
        if t.web > 0 { parts.push(format!("opened {}", plural(t.web, "web page", "web pages"))); }
        if t.images > 0 { parts.push(format!("looked at {}", plural(t.images, "image", "images"))); }
        let cmds = t.cmd_ok + t.cmd_failed + t.cmd_not_run;
        if cmds > 0 {
            let mut detail = Vec::new();
            if t.cmd_ok > 0 { detail.push(format!("{} ran", t.cmd_ok)); }
            if t.cmd_failed > 0 { detail.push(format!("{} FAILED", t.cmd_failed)); }
            if t.cmd_not_run > 0 { detail.push(format!("{} NOT RUN", t.cmd_not_run)); }
            parts.push(format!("{}: {}", plural(cmds, "command", "commands"), detail.join(", ")));
            if t.cmd_ok > 0 { changed = true; }
        }
        if !t.wrote.is_empty() { parts.push(format!("wrote {}", t.wrote.join(", "))); changed = true; }
        if !t.edited.is_empty() { parts.push(format!("edited {}", t.edited.join(", "))); changed = true; }
        if t.sent > 0 { parts.push(format!("sent {}", plural(t.sent, "message", "messages"))); changed = true; }
        if !t.handed.is_empty() { parts.push(format!("handed work to {}", t.handed.join(", "))); }
        if t.failed_tools > 0 { parts.push(format!("{} FAILED", plural(t.failed_tools, "other step", "other steps"))); }
        for f in &t.failed_changes {
            parts.push(format!("FAILED, file NOT changed: {f}"));
        }
        if t.resent_changes > 0 {
            parts.push(format!("{} and resent correctly", plural(t.resent_changes, "bad call rejected", "bad calls rejected")));
        }
        if t.other > 0 { parts.push(format!("used {}", plural(t.other, "other tool", "other tools"))); }
        if !parts.is_empty() {
            lines.push(format!("• {agent}: {}", parts.join(" · ")));
        }
    }
    if !changed {
        lines.push("• nothing was changed - no file was written or edited and no command ran".to_string());
    }
    Some(format!(
        "\n\n──────────\nWhat actually happened (recorded by Metis, not written by the agent):\n{}",
        lines.join("\n")
    ))
}

/// The version of a reply that is safe to keep in session history.
///
/// Genuine exec reports are appended to the reply for the user's benefit,
/// but stored in history they appear as the ASSISTANT's own words - dozens of
/// examples of "itself" emitting that exact format. That is how the model
/// learned to write one when it had no real output. The ledger already
/// carries the real results, so history keeps only the prose.
fn history_safe(content: &str) -> String {
    let stripped = strip_all_exec_reports_from_text(content);
    let base = if stripped.trim().is_empty() {
        content.to_string()
    } else {
        stripped
    };
    withhold_unverified_lines(&base)
}

/// Marker the fact check prefixes its warning with.
const UNVERIFIED_MARKER: &str = "⚠ Unverified — not found in any tool output from this turn: ";
/// Marker the forgery check uses when it removes fake command output.
const FORGERY_MARKER: &str = "formatted as command output, but no command was run";

/// Remove from a reply, before it is stored as history, every line carrying
/// a value the fact check could not trace to any tool output.
///
/// The user still sees the reply with its warning. The MODEL must not: an
/// invented table kept in history is reread every turn and copied forward as
/// if it were established - which is how one fabricated "blf2.nam 3 284 028 B"
/// survived a month of corrections. Withholding just the unsupported lines
/// keeps the rest of the reply's content.
fn withhold_unverified_lines(content: &str) -> String {
    let Some(pos) = content.find(UNVERIFIED_MARKER) else {
        return content.to_string();
    };
    let list_text = &content[pos + UNVERIFIED_MARKER.len()..];
    let list_text = list_text.split(". Treat").next().unwrap_or(list_text);
    let bad: Vec<String> = list_text
        .split(", ")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();
    if bad.is_empty() {
        return content.to_string();
    }
    let mut removed = 0usize;
    let kept: Vec<&str> = content[..pos]
        .lines()
        .filter(|line| {
            let hit = bad.iter().any(|b| line.contains(b.as_str()));
            if hit {
                removed += 1;
            }
            !hit
        })
        .collect();
    // The note must NOT name the values: listing them here would put the very
    // numbers being withheld straight back into the model's history.
    format!(
        "{}\n\n[{removed} line(s) withheld from this history: they stated values that no tool \
         output confirmed. Do not reconstruct them - check with a tool instead.]",
        kept.join("\n").trim_end()
    )
}

/// Has this conversation been flagged so often that the model is now copying
/// its own unreliable answers? Counted over the session's recent replies.
fn session_contaminated(log: &metis_core::events::EventLog, session: &str) -> bool {
    use metis_core::events::EventKind;
    let flagged = log
        .read(session)
        .iter()
        .rev()
        .filter_map(|e| match &e.event {
            EventKind::AgentReply { text } => Some(text.clone()),
            _ => None,
        })
        .take(8)
        .filter(|t| t.contains(UNVERIFIED_MARKER) || t.contains(FORGERY_MARKER))
        .count();
    flagged >= 2
}

/// Marker that opens the internal tool ledger stored in session history.
const TOOL_LEDGER_MARKER: &str = "[Internal tool log";
/// Marker used by ledgers written before the rewording; old sessions still
/// contain it and models echo it, so it must keep being stripped.
const TOOL_LEDGER_MARKER_LEGACY: &str = "[Record of tools I actually ran";

/// Remove any internal tool-ledger block the model has echoed back into its
/// reply. The ledger is bookkeeping for the model, never for the user — it
/// was observed verbatim in a Telegram reply, so this strips it on the way
/// out regardless of why it got there.
pub fn strip_tool_ledger_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let find_marker = |t: &str| {
        let a = t.find(TOOL_LEDGER_MARKER);
        let b = t.find(TOOL_LEDGER_MARKER_LEGACY);
        match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        }
    };
    while let Some(start) = find_marker(rest) {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        match after.find(']') {
            Some(end) => rest = &after[end + 1..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// True when a reply only asserts that the work/answer already happened,
/// rather than containing the answer itself — e.g. "I already answered that
/// above", "no further action needed". Such a reply is worthless on its own
/// and must never be allowed to replace the substantive answer it followed.

/// Drop leading sentences that claim prior delivery ("I already did this —
/// the results are above. Here they are again:") from an otherwise real
/// answer. Such claims reference the model's own unsent draft, which the
/// user has never seen.
fn strip_leading_meta_claims(text: &str) -> String {
    let mut rest = text.trim_start();
    loop {
        let Some(line_end) = rest.find('\n') else { break };
        let first_line = &rest[..line_end];
        if first_line.chars().count() <= 200 && is_meta_non_answer(first_line) {
            rest = rest[line_end + 1..].trim_start();
        } else {
            break;
        }
    }
    if rest.trim().is_empty() {
        // Everything was meta: keep the original rather than sending nothing.
        text.to_string()
    } else {
        rest.to_string()
    }
}

fn is_meta_non_answer(content: &str) -> bool {
    let cleaned = strip_all_exec_reports_from_text(content);
    let trimmed = cleaned.trim();
    // A long reply is carrying real content even if it opens with "I already…".
    if trimmed.chars().count() > 400 {
        return false;
    }
    let lower = trimmed.to_lowercase();
    // Every phrasing here was observed being shown to a user as if it were
    // the answer, while the real answer sat in pre_nudge_answer.
    let claims_already_done = lower.contains("already answered")
        || lower.contains("already did")
        || lower.contains("already told you")
        || lower.contains("already provided")
        || lower.contains("already explained")
        || lower.contains("as stated above")
        || lower.contains("see above")
        || lower.contains("directly above")
        || lower.contains("i did answer")
        || lower.contains("i answered")
        || lower.contains("i explained")
        || lower.contains("no further action")
        || lower.contains("no further searching")
        || lower.contains("nothing further")
        || lower.contains("no tool call needed")
        || lower.contains("no tool was needed")
        || lower.contains("no tool call was needed")
        || lower.contains("not a task")
        || lower.contains("that's a question")
        || lower.contains("here they are again")
        || lower.contains("here it is again")
        || lower.contains("results are above")
        || lower.contains("already called")
        || lower.contains("i did call");
    claims_already_done
}

fn looks_like_powershell_cmdlet(token: &str) -> bool {
    let mut parts = token.splitn(2, '-');
    let Some(verb) = parts.next() else {
        return false;
    };
    let Some(noun) = parts.next() else {
        return false;
    };
    let valid = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphabetic());
    valid(verb) && valid(noun)
}

fn extract_probable_command_from_narration(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim().trim_matches('`').trim_matches('"').trim();
        if trimmed.is_empty() || trimmed.starts_with('<') || trimmed.starts_with("---") {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if lower.starts_with("running:")
            || lower.starts_with("executing:")
            || lower.starts_with("verifying:")
            || lower.starts_with("copy")
            || lower == "powershell"
            || lower.contains("reading now")
        {
            continue;
        }

        // Very permissive by design: this is a recovery path when model narrated
        // a command but omitted the actual tool call.
        if lower.contains(".exe ")
            || lower.starts_with("get-content ")
            || lower.starts_with("get-childitem ")
            || lower.starts_with("select-object ")
            || lower.starts_with("type ")
            || lower.starts_with("cat ")
            || lower.starts_with("dir ")
            || lower.starts_with("ls ")
            || lower.starts_with("git ")
            || lower.starts_with("cargo ")
            || lower.starts_with("npm ")
            || lower.starts_with("pnpm ")
            || lower.starts_with("python ")
            || lower.starts_with("node ")
            || lower.starts_with("powershell ")
            || lower.starts_with("cmd ")
            || lower
                .split_whitespace()
                .next()
                .is_some_and(looks_like_powershell_cmdlet)
        {
            return Some(trimmed.to_string());
        }
    }
    None
}

/// Configuration for the exec tool.
#[derive(Clone, Debug)]
pub struct ExecToolConfig {
    /// Timeout in seconds (default 60).
    pub timeout: u64,
    /// Shell backend ("powershell", "cmd", "sh").
    pub shell: String,
    /// Permission mode ("unsafe_only", "always", "poweruser").
    pub permission_mode: String,
}

impl Default for ExecToolConfig {
    fn default() -> Self {
        Self {
            timeout: 180,
            shell: if cfg!(target_os = "windows") {
                "powershell".to_string()
            } else {
                "sh".to_string()
            },
            permission_mode: "unsafe_only".to_string(),
        }
    }
}

// ─────────────────────────────────────────────
// Tool progress helpers (for live chat-app ticks)
// ─────────────────────────────────────────────

/// Build a short "starting" description for a tool call.
pub(crate) fn tool_progress_preview(tool_name: &str, arguments: &str) -> String {
    match tool_name {
        "exec" => {
            let cmd = serde_json::from_str::<serde_json::Value>(arguments)
                .ok()
                .and_then(|v| v.get("command").and_then(|c| c.as_str()).map(|s| s.to_string()))
                .unwrap_or_else(|| arguments.chars().take(80).collect());
            let preview: String = cmd.chars().take(80).collect();
            let ellipsis = if cmd.len() > 80 { "…" } else { "" };
            format!("Exec: `{preview}{ellipsis}`")
        }
        "read_file" => {
            let path = serde_json::from_str::<serde_json::Value>(arguments)
                .ok()
                .and_then(|v| v.get("path").and_then(|c| c.as_str()).map(|s| s.to_string()))
                .unwrap_or_default();
            format!("Reading `{path}`")
        }
        "write_file" | "edit_file" => {
            let path = serde_json::from_str::<serde_json::Value>(arguments)
                .ok()
                .and_then(|v| v.get("path").and_then(|c| c.as_str()).map(|s| s.to_string()))
                .unwrap_or_default();
            let verb = if tool_name == "write_file" { "Writing" } else { "Editing" };
            format!("{verb} `{path}`")
        }
        "list_dir" => {
            let path = serde_json::from_str::<serde_json::Value>(arguments)
                .ok()
                .and_then(|v| v.get("path").and_then(|c| c.as_str()).map(|s| s.to_string()))
                .unwrap_or_default();
            format!("Listing `{path}`")
        }
        "web_search" => {
            let q = serde_json::from_str::<serde_json::Value>(arguments)
                .ok()
                .and_then(|v| v.get("query").and_then(|c| c.as_str()).map(|s| s.to_string()))
                .unwrap_or_default();
            let preview: String = q.chars().take(60).collect();
            format!("Searching: {preview}")
        }
        other => {
            // Previously just the tool name, so two calls to analyze_image on
            // different files were indistinguishable in memory. Carry the
            // most identifying argument we can find.
            let key = serde_json::from_str::<serde_json::Value>(arguments)
                .ok()
                .and_then(|v| {
                    for k in [
                        "path", "url", "query", "item_id", "name", "question", "site", "chat_id",
                    ] {
                        if let Some(val) = v.get(k).and_then(|x| x.as_str()) {
                            if !val.trim().is_empty() {
                                return Some(format!("{k}={}", truncate_chars(val, 70)));
                            }
                        }
                    }
                    None
                });
            match key {
                Some(k) => format!("{other}({k})"),
                None => format!("{other}…"),
            }
        }
    }
}

/// Build a short "done" or "failed" outcome line after a tool call.
pub(crate) fn tool_outcome_preview(tool_name: &str, arguments: &str, result: &str) -> String {
    if tool_name == "exec" {
        let failed = exec_report_failed(result);
        let cmd = serde_json::from_str::<serde_json::Value>(arguments)
            .ok()
            .and_then(|v| v.get("command").and_then(|c| c.as_str()).map(|s| s.to_string()))
            .unwrap_or_default();
        let preview: String = cmd.chars().take(60).collect();
        let ellipsis = if cmd.len() > 60 { "…" } else { "" };
        if exec_result_needs_approval(result) {
            return format!(
                "⋯ `{preview}{ellipsis}` — safety check, retrying automatically"
            );
        }
        if failed {
            let err = first_failure_summary_line(result)
                .unwrap_or_else(|| "command failed".to_string());
            format!("✗ `{preview}{ellipsis}` — {err}")
        } else {
            format!("✓ `{preview}{ellipsis}`")
        }
    } else {
        let line = result.lines().next().unwrap_or("");
        let short: String = line.chars().take(60).collect();
        let ellipsis = if line.chars().count() > 60 { "…" } else { "" };
        if non_exec_tool_failed(result) {
            format!("✗ failed — {short}{ellipsis}")
        } else {
            format!("done — {short}{ellipsis}")
        }
    }
}

// ─────────────────────────────────────────────
// AgentLoop
// ─────────────────────────────────────────────

/// The main agent loop: polls the message bus, calls the LLM, dispatches tools.
pub struct AgentLoop {
    /// Message bus for inbound/outbound messages.
    bus: Arc<MessageBus>,
    /// LLM provider.
    provider: Arc<dyn LlmProvider>,
    /// Workspace root.
    _workspace: PathBuf,
    /// Model to use (overrides provider default if set).
    model: String,
    /// Max LLM ↔ tool iterations per message.
    max_iterations: usize,
    /// LLM request config (temperature, max_tokens).
    request_config: LlmRequestConfig,
    /// Tool registry.
    tools: ToolRegistry,
    /// Context builder.
    context: ContextBuilder,
    /// Session manager.
    sessions: SessionManager,
    /// Reference to the message tool (for set_context).
    message_tool: Arc<MessageTool>,
    /// Vision tool, kept so each turn can hand it the user's real question.
    vision_tool: Arc<crate::tools::vision::VisionTool>,
    /// Where this agent records what really happened. `None` in tests and
    /// anywhere a caller has not opted in.
    events: Option<Arc<metis_core::events::EventLog>>,
    /// This agent's name in the registry; `main` for the primary agent.
    agent_id: String,
    /// Hand-off to other agents, when this agent has a roster.
    delegate_tool: Option<Arc<crate::tools::delegate::DelegateTool>>,
    /// Where destructive changes are put to a person.
    approvals: Arc<crate::approval::ApprovalBroker>,
    /// Spawn tool reference (for set_context).
    spawn_tool: Arc<SpawnTool>,
    /// Subagent manager (also held by SpawnTool; kept for direct access).
    #[allow(dead_code)]
    subagent_manager: Arc<SubagentManager>,
    /// Outbound formatting (thinking logs, fenced-code stripping for chat apps).
    outbound: OutboundFormatting,
    /// Semantic memory index (None = disabled or failed to open).
    memory: Option<Arc<MemoryIndex>>,
    /// Compaction/recall parameters (only meaningful when `memory` is set).
    memory_settings: MemorySettings,
    /// Context window (num_ctx) requested from the local server in direct
    /// chat mode. Matching it to the server's own default avoids a model
    /// reload every time the user switches between Metis and another client.
    direct_chat_num_ctx: u32,
}

impl AgentLoop {
    /// Create a new agent loop.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        bus: Arc<MessageBus>,
        provider: Arc<dyn LlmProvider>,
        workspace: PathBuf,
        model: Option<String>,
        subagent_model: Option<String>,
        subagent_provider: Option<Arc<dyn LlmProvider>>,
        max_iterations: Option<usize>,
        request_config: Option<LlmRequestConfig>,
        brave_api_key: Option<String>,
        exec_config: Option<ExecToolConfig>,
        restrict_to_workspace: bool,
        session_manager: Option<SessionManager>,
        agent_name: Option<String>,
        outbound_formatting: Option<OutboundFormatting>,
    ) -> Self {
        let model = model.unwrap_or_else(|| provider.default_model().to_string());
        // Subagents fall back to the main model unless a non-empty override is provided.
        let subagent_model = subagent_model
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| model.clone());
        // Subagents reuse the main provider unless a dedicated one is supplied
        // (e.g. a local Ollama backend for cheap/offline delegation).
        let subagent_provider = subagent_provider.unwrap_or_else(|| provider.clone());
        let max_iterations = max_iterations.unwrap_or(DEFAULT_MAX_ITERATIONS);
        let request_config = request_config.unwrap_or_default();
        let exec_config = exec_config.unwrap_or_default();
        let agent_name = agent_name.unwrap_or_else(|| "Metis".into());
        let outbound = outbound_formatting.unwrap_or_default();
        let sessions =
            session_manager.unwrap_or_else(|| SessionManager::new(None).expect("failed to create session manager"));

        let context = ContextBuilder::new(&workspace, &agent_name).with_model(&model);

        // Build tool registry
        let mut tools = ToolRegistry::new();
        let allowed_dir = if restrict_to_workspace {
            Some(workspace.clone())
        } else {
            None
        };

        tools.register(Arc::new(ReadFileTool::new(allowed_dir.clone())));
        // One approval broker per agent: exec and write_file share it, so an
        // "allow for this session" answer covers both.
        let approvals = Arc::new(crate::approval::ApprovalBroker::new());
        tools.register(Arc::new(
            WriteFileTool::new(allowed_dir.clone()).with_approvals(approvals.clone()),
        ));
        tools.register(Arc::new(EditFileTool::new(allowed_dir.clone())));
        tools.register(Arc::new(ListDirTool::new(allowed_dir.clone())));
        tools.register(Arc::new(SearchFilesTool::new(allowed_dir)));
        tools.register(Arc::new(
            ExecTool::new(
                workspace.clone(),
                Some(exec_config.timeout),
                Some(exec_config.shell.clone()),
                Some(exec_config.permission_mode.clone()),
                restrict_to_workspace,
            )
            .with_approvals(approvals.clone()),
        ));
        if brave_api_key.is_some() {
            tools.register(Arc::new(WebSearchTool::new(brave_api_key.clone())));
        } else {
            info!("web_search tool disabled (no Brave API key configured)");
        }
        tools.register(Arc::new(WebFetchTool::new()));
        tools.register(Arc::new(BrowserTool::new(
            workspace.clone(),
            restrict_to_workspace,
        )));
        // Lets a text-only agent model still handle images (see vision.rs).
        let vision_tool = Arc::new(crate::tools::vision::VisionTool::new(workspace.clone()));
        tools.register(vision_tool.clone());
        // Exact text from PDFs (invoice amounts/dates) — see tools/pdf.rs.
        tools.register(Arc::new(crate::tools::pdf::ReadPdfTool::new(
            workspace.clone(),
        )));
        // Gives the "write down what worked" instruction an actual mechanism.
        tools.register(Arc::new(crate::tools::skill_writer::SaveSkillTool::new(
            workspace.clone(),
        )));

        let message_tool = Arc::new(MessageTool::new(None));
        tools.register(message_tool.clone());

        // Subagent manager + spawn tool
        let subagent_manager = Arc::new(SubagentManager::new(
            subagent_provider,
            workspace.clone(),
            bus.clone(),
            subagent_model.clone(),
            brave_api_key,
            exec_config,
            restrict_to_workspace,
            request_config.clone(),
        ));

        let spawn_tool = Arc::new(SpawnTool::new(subagent_manager.clone()));
        tools.register(spawn_tool.clone());

        info!(
            model = %model,
            subagent_model = %subagent_model,
            tools = tools.len(),
            max_iterations = max_iterations,
            "agent loop initialized"
        );

        Self {
            bus,
            provider,
            _workspace: workspace,
            model,
            max_iterations,
            request_config,
            tools,
            context,
            sessions,
            message_tool,
            vision_tool,
            events: None,
            agent_id: "main".to_string(),
            delegate_tool: None,
            approvals,
            spawn_tool,
            subagent_manager,
            outbound,
            memory: None,
            memory_settings: MemorySettings::default(),
            direct_chat_num_ctx: DIRECT_CHAT_NUM_CTX,
        }
    }

    /// Set the context window requested from the local server in direct chat
    /// mode (chat-only models). `0` keeps the built-in default.
    pub fn with_direct_chat_context(mut self, num_ctx: u32) -> Self {
        if num_ctx > 0 {
            self.direct_chat_num_ctx = num_ctx;
        }
        self
    }

    /// Attach the semantic memory system (SQLite store, recall, compaction)
    /// and register the `memory_save` / `memory_search` tools.
    ///
    /// Not attaching (or `enabled: false`) leaves memory off entirely — the
    /// agent then behaves exactly as before this feature existed.
    /// Make this agent a team member: a name, a job, and no tools that
    /// would let it reach the user or spawn work of its own.
    pub fn as_team_member(mut self, name: &str, job: &str, use_tools: bool) -> Self {
        self.agent_id = name.to_string();
        self.context.set_role(name, job);
        // A team member answers the delegating agent, never the user, and
        // must not start background work or further hand-offs of its own.
        for t in ["message", "spawn", "delegate"] {
            self.tools.unregister(t);
        }
        if !use_tools {
            // Text-only model: offering tools it cannot call just makes it
            // describe tool calls in prose instead of doing the job.
            for t in self.tools.tool_names() {
                self.tools.unregister(&t);
            }
        }
        self
    }

    /// The approval broker - connect a handler to it so a person can be asked.
    pub fn approvals(&self) -> Arc<crate::approval::ApprovalBroker> {
        self.approvals.clone()
    }

    /// Give this agent other agents to hand work to.
    pub fn with_roster(mut self, members: Vec<crate::tools::delegate::RosterMember>) -> Self {
        if members.is_empty() {
            return self;
        }
        // A team member asks the same person, and an "allow for this
        // session" answer covers the whole team.
        for m in &members {
            m.agent.approvals().forward_to(self.approvals.clone());
        }
        let tool = Arc::new(crate::tools::delegate::DelegateTool::new(
            &self.agent_id,
            members,
            self.events.clone(),
        ));
        self.tools.register(tool.clone());
        self.delegate_tool = Some(tool);
        self
    }

    /// Names of the agents this one can delegate to.
    pub fn roster_names(&self) -> Vec<String> {
        self.delegate_tool
            .as_ref()
            .map(|t| t.agent_names())
            .unwrap_or_default()
    }

    /// Run one delegated task in a fresh conversation, recording this agent's
    /// tool work in the delegator's session and turn.
    pub async fn run_delegated(
        &self,
        task: &str,
        parent_session: &str,
        parent_turn: &str,
        delegation_id: &str,
    ) -> Result<String> {
        let mut msg = InboundMessage::new("agent", "delegator", delegation_id, task);
        msg.metadata
            .insert("event_session".to_string(), parent_session.to_string());
        msg.metadata
            .insert("event_turn".to_string(), parent_turn.to_string());
        let response = self.process_message(&msg).await?;
        // The delegator cannot see this agent's tool log, so a lead-in like
        // "I already called the tool above" points at nothing it can read.
        Ok(strip_leading_meta_claims(&response.content))
    }

    /// Run a tool and record the call and its typed result.
    ///
    /// The main tool loop records as it goes, but the harness also runs
    /// tools on its own - keyword fast paths, recovery guards, the system
    /// message loop - and none of those were recorded. The event log is only
    /// worth trusting if it is complete, so every direct execution goes
    /// through here.
    async fn exec_recorded(
        &self,
        session: &str,
        turn: &str,
        name: &str,
        mut params: HashMap<String, serde_json::Value>,
    ) -> String {
        if matches!(name, "exec" | "write_file") {
            params.insert(
                "__event_session".to_string(),
                serde_json::Value::String(session.to_string()),
            );
        }
        static AUTO_CALL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let call_id = format!(
            "auto-{}",
            AUTO_CALL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let args = serde_json::to_value(&params).unwrap_or(serde_json::Value::Null);
        self.record(
            session,
            turn,
            metis_core::events::EventKind::ToolCall {
                call_id: call_id.clone(),
                tool: name.to_string(),
                args,
            },
        );
        let result = self.tools.execute(name, params).await;
        self.record(
            session,
            turn,
            metis_core::events::EventKind::ToolResult {
                call_id,
                tool: name.to_string(),
                outcome: tool_outcome_from_result(name, &result),
            },
        );
        result
    }

    /// Build an outbound reply and record it - for the early returns that
    /// skip the main path. A delegated run's answer is recorded by the
    /// delegate tool instead, so it is not doubled here.
    fn reply_recorded(
        &self,
        delegated: bool,
        session: &str,
        turn: &str,
        channel: &str,
        chat_id: &str,
        text: &str,
    ) -> OutboundMessage {
        let out = self.outbound_message(channel, chat_id, text);
        if !delegated {
            self.record(
                session,
                turn,
                metis_core::events::EventKind::AgentReply {
                    text: out.content.clone(),
                },
            );
        }
        out
    }

    /// Everything a reply's stated facts may be checked against.
    ///
    /// With an event log this is the REAL tool output recorded for the turn -
    /// including tools run by agents this one delegated to, which is how a
    /// fact relayed from another agent is traced back to the tool that
    /// produced it. If the turn ran no tool at all, the session's recent tool
    /// output is used instead: a reply that restates earlier results is fine,
    /// but one that restates a table no tool ever produced - what the desktop
    /// agent did - is not, and previously went unchecked because nothing ran
    /// that turn.
    fn grounding_evidence(&self, session: &str, turn: &str, in_turn: &str) -> String {
        use metis_core::events::EventKind;
        let Some(log) = &self.events else {
            return in_turn.to_string();
        };
        let events = log.read(session);
        let evidence = |pred: &dyn Fn(&metis_core::events::Event) -> bool, limit: usize| {
            events
                .iter()
                .rev()
                .filter(|e| pred(e))
                .filter_map(|e| match &e.event {
                    EventKind::ToolResult { tool, outcome, .. } if tool != "delegate" => {
                        Some(outcome.evidence_text())
                    }
                    _ => None,
                })
                .take(limit)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let this_turn = evidence(&|e| e.turn == turn, usize::MAX);
        if !this_turn.trim().is_empty() {
            return format!("{in_turn}\n{this_turn}");
        }
        if !in_turn.trim().is_empty() {
            return in_turn.to_string();
        }
        evidence(&|_| true, 30)
    }

    /// Record every turn to an event log - the harness's own account of
    /// what ran and what it returned, independent of what the agent says.
    pub fn with_event_log(mut self, log: Arc<metis_core::events::EventLog>) -> Self {
        self.events = Some(log);
        self
    }

    /// Name this agent in the event log and registry. Defaults to `main`.
    pub fn with_agent_id(mut self, id: impl Into<String>) -> Self {
        self.agent_id = id.into();
        self
    }

    /// Append an event if logging is on. A failed write is logged, never
    /// fatal: losing the record must not also lose the user's reply.
    fn record(&self, session: &str, turn: &str, event: metis_core::events::EventKind) {
        if let Some(log) = &self.events {
            let ev = metis_core::events::Event::new(session, turn, &self.agent_id, event);
            if let Err(e) = log.append(&ev) {
                warn!(error = %e, "failed to write event log");
            }
        }
    }

    /// Let the `message` tool actually deliver, by publishing to the bus.
    ///
    /// Call this ONLY where something consumes outbound messages and routes
    /// them to channels - the gateway. Everywhere else the tool now refuses
    /// a send, which is honest; before, it was built with no callback in
    /// every mode, discarded every message, and still reported success.
    pub fn with_channel_delivery(self) -> Self {
        let bus = self.bus.clone();
        let cb: crate::tools::message::SendCallback = Arc::new(move |msg| {
            let bus = bus.clone();
            Box::pin(async move {
                bus.publish_outbound(msg)
                    .await
                    .map_err(|e| anyhow::anyhow!("outbound bus closed: {e}"))
            })
        });
        self.message_tool.set_send_callback(cb);
        self
    }

    /// Point the context builder at the skills bundled with Metis.
    ///
    /// Without this only `workspace/skills` is discovered, which is why
    /// shipped skills never reached the model.
    pub fn with_builtin_skills(mut self, dir: Option<PathBuf>) -> Self {
        if let Some(dir) = dir {
            info!(dir = %dir.display(), "loading built-in skills");
            self.context.set_builtin_skills(dir);
        }
        self
    }

    /// Register the SharePoint tools, if configured.
    ///
    /// Opt-in on purpose: the underlying Graph permission is site-scoped, and
    /// an agent that cannot reach SharePoint at all is the right default for
    /// anyone who has not deliberately granted a site.
    pub fn with_sharepoint(
        mut self,
        settings: crate::tools::sharepoint::SharePointSettings,
        workspace: PathBuf,
    ) -> Self {
        use crate::tools::sharepoint::{
            GraphSites, SharePointDownloadTool, SharePointSearchTool,
        };
        if !settings.is_usable() {
            if settings.enabled {
                info!(
                    "sharepoint tools disabled: needs at least one site plus tenant id, client \
                     id and client secret"
                );
            }
            return self;
        }
        let sites = settings.sites.join(", ");
        let graph = Arc::new(GraphSites::new(settings));
        self.tools
            .register(Arc::new(SharePointSearchTool::new(graph.clone())));
        self.tools
            .register(Arc::new(SharePointDownloadTool::new(graph, workspace)));
        info!(sites = %sites, "sharepoint tools enabled");
        self
    }

    pub fn with_memory(mut self, settings: MemorySettings) -> Self {
        if !settings.enabled {
            self.memory = None;
            self.memory_settings = settings;
            return self;
        }

        let db_path = settings
            .db_path
            .clone()
            .unwrap_or_else(|| metis_core::utils::get_data_path().join("memory.db"));

        let db = match MemoryDb::open(&db_path) {
            Ok(db) => db,
            Err(e) => {
                error!(path = %db_path.display(), error = %e, "failed to open memory db; semantic memory disabled");
                self.memory = None;
                self.memory_settings = settings;
                return self;
            }
        };

        let index = Arc::new(MemoryIndex::new(
            db,
            settings.embed_provider.clone(),
            settings.embed_model.clone(),
        ));
        self.tools.register(Arc::new(MemorySaveTool::new(index.clone())));
        self.tools.register(Arc::new(MemorySearchTool::new(index.clone())));

        info!(
            path = %db_path.display(),
            entries = index.count(),
            vector_search = index.has_embedder(),
            compaction_threshold = settings.compaction_threshold,
            "semantic memory enabled"
        );

        self.memory = Some(index);
        self.memory_settings = settings;
        self
    }

    /// Compact the session if it has grown past the configured threshold:
    /// summarize the oldest messages (one LLM call), store the summary in the
    /// memory DB, and replace the old messages with the summary in-session.
    ///
    /// Deliberately lazy — this only ever runs piggy-backed on a real message,
    /// so it costs tokens only when a session actually grows, never on a
    /// schedule. On any failure the session is left untouched.
    ///
    /// Returns the usage of the summarization call when one was made, so the
    /// turn's token footer stays honest.
    async fn maybe_compact_session(&self, session_key: &str) -> Option<metis_core::types::UsageInfo> {
        let index = self.memory.as_ref()?;
        let threshold = self.memory_settings.compaction_threshold;
        if threshold == 0 {
            return None;
        }

        let session = self.sessions.get_or_create(session_key);
        let len = session.messages.len();
        if len <= threshold {
            return None;
        }

        let keep = self.memory_settings.keep_recent.min(len);
        let split = len - keep;
        if split == 0 {
            return None;
        }

        let transcript = render_compaction_transcript(&session.messages[..split]);
        if transcript.trim().is_empty() {
            return None;
        }

        // On chat-only local models (CPU-bound, e.g. Ollama gemma3), the
        // summarization is a *second* multi-minute LLM call piggy-backed on
        // this turn — doubling the reply latency the user already waits on.
        // Skip it: trim the session structurally so it stays bounded, and
        // keep the dropped span searchable by storing the raw transcript
        // (no LLM, and no embedding cost when no embedder is configured).
        let supports_tools = self.provider.supports_tools(&self.model).await;
        if !supports_tools {
            self.compact_session_without_llm(session_key, index, &session.messages, split, keep)
                .await;
            return None;
        }

        info!(session = session_key, messages = split, "compacting session history");
        let prompt = vec![
            Message::system(COMPACTION_PROMPT),
            Message::user(&transcript),
        ];
        // Chat-only local models need the same runtime options here as in the
        // main loop — the transcript being summarized is exactly the kind of
        // prompt that overflows Ollama's default context window.
        let request_config = if self.provider.supports_tools(&self.model).await {
            self.request_config.clone()
        } else {
            self.direct_chat_request_config()
        };
        let response = self
            .provider
            .chat(&prompt, None, &self.model, &request_config)
            .await;
        let spent = response.usage.clone();

        if llm_response_is_api_error(&response) {
            error!(session = session_key, "compaction summarization failed; keeping full history");
            return spent;
        }
        let Some(summary) = response.content.filter(|s| !s.trim().is_empty()) else {
            error!(session = session_key, "compaction produced empty summary; keeping full history");
            return spent;
        };
        let summary = summary.trim().to_string();

        // Persist to searchable memory FIRST — only rewrite the session once
        // the summary is safely stored.
        if let Err(e) = index
            .save(
                &format!("Conversation summary ({session_key}):\n{summary}"),
                "compaction",
                session_key,
            )
            .await
        {
            error!(session = session_key, error = %e, "failed to store compaction summary; keeping full history");
            return spent;
        }

        let mut new_messages = Vec::with_capacity(keep + 1);
        new_messages.push(Message::user(format!(
            "[Archived background context from earlier in this conversation — NOT a new message from the \
             user, and nothing here needs a reply. It may mention things that were left unresolved at the \
             time; only act on them if they are still relevant to the user's ACTUAL latest message below. \
             Always address that latest message first.]\n{summary}"
        )));
        new_messages.extend_from_slice(&session.messages[split..]);
        self.sessions.replace_messages(session_key, new_messages);
        info!(
            session = session_key,
            compacted = split,
            kept = keep,
            "session compacted into memory"
        );
        spent
    }

    /// Cheap compaction for chat-only local models: bound the session without
    /// the extra summarization LLM call. The dropped messages are stored
    /// verbatim as a searchable memory (truncated to a sane size) so recall
    /// still works, and the session keeps a short marker plus the recent tail.
    ///
    /// Best-effort: a memory-store failure leaves the session untouched rather
    /// than dropping messages that were never persisted anywhere.
    async fn compact_session_without_llm(
        &self,
        session_key: &str,
        index: &MemoryIndex,
        messages: &[Message],
        split: usize,
        keep: usize,
    ) {
        // Cap what we store: a long transcript embedded on every recall would
        // reintroduce the cost we are trying to avoid. Keep the tail, which is
        // the most recent (and usually most relevant) of the dropped span.
        const MAX_STORED_CHARS: usize = 4000;
        let mut transcript = render_compaction_transcript(&messages[..split]);
        if transcript.chars().count() > MAX_STORED_CHARS {
            let start = transcript
                .char_indices()
                .rev()
                .nth(MAX_STORED_CHARS - 1)
                .map_or(0, |(i, _)| i);
            transcript = format!("…{}", &transcript[start..]);
        }

        if let Err(e) = index
            .save(
                &format!("Earlier conversation ({session_key}):\n{transcript}"),
                "compaction-raw",
                session_key,
            )
            .await
        {
            error!(session = session_key, error = %e, "cheap compaction: memory store failed; keeping full history");
            return;
        }

        let mut new_messages = Vec::with_capacity(keep + 1);
        new_messages.push(Message::user(
            "[Earlier messages were moved to long-term memory to keep replies fast. \
             Use memory_search if you need them.]",
        ));
        new_messages.extend_from_slice(&messages[split..]);
        self.sessions.replace_messages(session_key, new_messages);
        info!(
            session = session_key,
            compacted = split,
            kept = keep,
            "session compacted without LLM (chat-only model)"
        );
    }

    /// Turn a recovered tool output into a direct answer to the user's
    /// question, with one LLM call (no tools).
    ///
    /// Used when the model narrated a command instead of calling the tool: the
    /// recovery guard runs the command deterministically, but the raw output
    /// is not an answer. Reasoning models (e.g. MiniMax) hit this often, and
    /// without this the user just sees "✓ Ran … SUCCESS" and no result.
    ///
    /// Records its own token usage so the footer stays honest. Returns `None`
    /// on API error or empty output, so the caller can fall back to the raw
    /// text rather than dropping the recovery result entirely.
    async fn answer_from_tool_output(
        &self,
        question: &str,
        tool_output: &str,
        request_config: &LlmRequestConfig,
        turn_usage: &mut TurnUsage,
    ) -> Option<String> {
        let prompt = vec![
            Message::system(
                "Answer the user's question directly using the tool output below. \
                 Be concise and helpful. Do not show the raw command or the raw output \
                 unless the user asked to see it.",
            ),
            Message::user(format!(
                "User's question:\n{question}\n\nTool output:\n{tool_output}"
            )),
        ];
        let response = self
            .provider
            .chat(&prompt, None, &self.model, request_config)
            .await;
        turn_usage.record(response.usage.as_ref());
        if llm_response_is_api_error(&response) {
            warn!("synthesis-from-tool-output call failed; using raw output");
            return None;
        }
        response.content.filter(|s| !s.trim().is_empty())
    }

    /// Token-usage footer for outbound replies, or `None` when disabled or
    /// when the provider reported no usage numbers.
    fn token_usage_footer(&self, usage: &TurnUsage) -> Option<String> {
        if !self.outbound.show_token_usage || !usage.has_tokens() {
            return None;
        }
        let calls = if usage.llm_calls == 1 {
            "1 LLM call".to_string()
        } else {
            format!("{} LLM calls", usage.llm_calls)
        };
        Some(format!(
            "\n\n📊 {} in / {} out tokens · {calls}",
            format_token_count(usage.prompt_tokens),
            format_token_count(usage.completion_tokens),
        ))
    }

    /// Request config for direct chat mode: chat-sized response cap plus
    /// Ollama runtime options (context window, keep-alive) so the local
    /// server's prefix cache keeps hitting as the conversation grows.
    fn direct_chat_request_config(&self) -> LlmRequestConfig {
        LlmRequestConfig {
            max_tokens: self.request_config.max_tokens.min(DIRECT_CHAT_MAX_TOKENS),
            num_ctx: Some(self.direct_chat_num_ctx),
            keep_alive: Some(DIRECT_CHAT_KEEP_ALIVE.to_string()),
            ..self.request_config.clone()
        }
    }

    /// Retrieve memories relevant to the incoming message, formatted for the
    /// system prompt. `None` when memory is disabled or nothing relevant.
    ///
    /// `max_hits` / `snippet_chars` bound the injected block: recall runs on
    /// every message, and on a CPU-bound local model every injected token
    /// costs tens of milliseconds of prompt evaluation per turn.
    ///
    /// Memories whose snippet is already visible in the session window are
    /// skipped: recall runs on every message, and (in direct chat mode) the
    /// injected block is persisted with it — re-injecting the same memory
    /// each turn would pile duplicate text into every prompt.
    async fn recall_memories(
        &self,
        query: &str,
        history: &[Message],
        max_hits: usize,
        snippet_chars: usize,
    ) -> Option<String> {
        let index = self.memory.as_ref()?;
        let top_k = self.memory_settings.top_k.min(max_hits);
        if top_k == 0 || query.trim().len() < 4 {
            return None;
        }
        let hits = index.search(query, top_k).await;
        let window_text: String = history
            .iter()
            .filter_map(|m| match m {
                Message::User {
                    content: MessageContent::Text(t),
                } => Some(t.as_str()),
                Message::Assistant {
                    content: Some(c), ..
                } => Some(c.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let fresh: Vec<_> = hits
            .into_iter()
            .filter(|h| {
                !window_text
                    .contains(&crate::memory_index::recall_snippet(&h.text, snippet_chars))
            })
            .collect();
        MemoryIndex::format_recall_block_capped(&fresh, snippet_chars)
    }

    fn log_llm_thinking_json(
        &self,
        channel: &str,
        chat_id: &str,
        session_key: &str,
        iteration: usize,
        response: &LlmResponse,
    ) {
        if !self.outbound.log_thinking_json {
            return;
        }
        let Some(ref rc) = response.reasoning_content else {
            return;
        };
        let t = rc.trim();
        if t.is_empty() {
            return;
        }
        let line = json!({
            "channel": channel,
            "chatId": chat_id,
            "session": session_key,
            "iteration": iteration,
            "reasoning": t,
        });
        tracing::debug!(target: THINKING_LOG_TARGET, "{}", line);
    }

    /// Body as sent on the wire to `channel` (may compact exec output and strip fenced code).
    fn outbound_text_for_channel(&self, channel: &str, stored: &str) -> String {
        let mut text = strip_reasoning_tags(stored);
        if !is_chat_app_channel(channel) {
            return text;
        }
        if !self.outbound.include_exec_output_in_chat_apps {
            text = compact_exec_output_for_chat(&text);
        }
        if !self.outbound.include_fenced_code_in_chat_apps {
            text = strip_markdown_fenced_code_blocks(&text);
        }
        text
    }

    fn outbound_message(&self, channel: &str, chat_id: &str, stored: &str) -> OutboundMessage {
        OutboundMessage::new(channel, chat_id, &self.outbound_text_for_channel(channel, stored))
    }

    /// Run the event loop: poll inbound messages and process them.
    ///
    /// This runs indefinitely until the inbound channel is closed.
    pub async fn run(&self) {
        info!("agent loop started, waiting for messages");
        loop {
            match self.bus.consume_inbound().await {
                Some(msg) => {
                    let session_key = msg.session_key();
                    debug!(session_key = %session_key, "received message");

                    // Route system messages (from subagents) vs regular messages
                    let result = if msg.channel == "system" && msg.sender_id == "subagent" {
                        self.process_system_message(&msg).await
                    } else {
                        self.process_message(&msg).await
                    };

                    match result {
                        Ok(response) => {
                            if let Err(e) = self.bus.publish_outbound(response).await {
                                error!(error = %e, "failed to publish outbound message");
                            }
                        }
                        Err(e) => {
                            error!(error = %e, session_key = %session_key, "message processing error");
                            let err_msg = self.outbound_message(
                                &msg.channel,
                                &msg.chat_id,
                                &format!("I encountered an error: {e}"),
                            );
                            let _ = self.bus.publish_outbound(err_msg).await;
                        }
                    }
                }
                None => {
                    info!("inbound channel closed, agent loop exiting");
                    break;
                }
            }
        }
    }

    /// Process a single inbound message → outbound response.
    ///
    /// This is the core agent logic:
    /// 1. Get/create session, load history
    /// 2. Build context messages
    /// 3. LLM ↔ tool loop
    /// 4. Save session, return response
    pub async fn process_message(&self, msg: &InboundMessage) -> Result<OutboundMessage> {
        let session_key = msg.session_key();
        // A delegated run records into the delegator's session and turn, so
        // the hand-off and the work it caused read as one conversation.
        let delegated = msg.metadata.contains_key("event_session");
        let event_session = msg
            .metadata
            .get("event_session")
            .cloned()
            .unwrap_or_else(|| session_key.clone());
        // One id per inbound message, grouping everything it caused.
        let turn_id = if let Some(t) = msg.metadata.get("event_turn") {
            t.clone()
        } else {
            static TURN_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = TURN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            format!("{:x}-{n:x}", chrono::Utc::now().timestamp_millis())
        };
        if !delegated {
            self.record(
                &event_session,
                &turn_id,
                metis_core::events::EventKind::UserMessage {
                    text: msg.content.clone(),
                },
            );
        }
        if let Some(d) = &self.delegate_tool {
            d.set_context(&event_session, &turn_id).await;
        }

        // Set message tool context for this conversation. A scheduled run
        // has no live chat of its own; when the scheduler knows where the
        // result should go it passes that as metadata, so a model that
        // insists on using the message tool still reaches the user instead
        // of publishing into the unrouted "cron" channel.
        let reply_channel = msg
            .metadata
            .get("reply_channel")
            .cloned()
            .unwrap_or_else(|| msg.channel.clone());
        let reply_chat_id = msg
            .metadata
            .get("reply_chat_id")
            .cloned()
            .unwrap_or_else(|| msg.chat_id.clone());
        self.message_tool
            .set_context(&reply_channel, &reply_chat_id)
            .await;

        // Hand the vision tool what the user actually asked. Without it the
        // tool falls back to "Describe this image", so "list me the names"
        // came back as an ANALYSIS of a screenshot rather than the list of
        // names that was in it.
        self.vision_tool.set_question_context(&msg.content).await;

        // Set spawn tool context for this conversation
        self.spawn_tool
            .set_context(&reply_channel, &reply_chat_id)
            .await;

        // Every "fast path" below is a keyword heuristic that bypasses the
        // LLM entirely and answers from one hardcoded tool call. They all
        // read ONLY `msg.content` — but a channel appends an attachment
        // marker to that same text (Telegram: "[image: C:\…\photo.jpg]"),
        // so an image whose caption merely contains "show"/"read"/"output"
        // was being routed into `read_file` against the JPG itself, which
        // returns binary garbage the model then has to explain away. An
        // attachment means the request is about the attachment: never let a
        // text-keyword guess hijack it — send it to the model instead.
        let has_media = !msg.media.is_empty();

        // These shortcuts exist for models that cannot call tools themselves.
        // For a model that CAN, they only ever guess - and guess badly: the
        // word "--output" inside a command made `is_read_file_request` fire,
        // so "run this script" was answered by printing the script, without
        // the model ever being asked. A tool-capable model decides for itself.
        let keyword_shortcuts = !self.provider.supports_tools(&self.model).await;

        // Fast path for explicit requests to output the long-term memory file.
        if keyword_shortcuts && !has_media && is_memory_file_request(&msg.content) {
            let mut params: HashMap<String, serde_json::Value> = HashMap::new();
            let memory_path = self._workspace.join("memory").join("MEMORY.md");
            params.insert(
                "path".to_string(),
                serde_json::Value::String(memory_path.to_string_lossy().to_string()),
            );
            let content = self.exec_recorded(&event_session, &turn_id, "read_file", params).await;
            self.sessions
                .add_message(&session_key, Message::user(&msg.content));
            self.sessions
                .add_message(&session_key, Message::assistant(&history_safe(&content)));
            return Ok(self.reply_recorded(delegated, &event_session, &turn_id, &msg.channel, &msg.chat_id, &content));
        }

        // Fast path for natural-language read-file requests with explicit path.
        if keyword_shortcuts && !has_media && is_read_file_request(&msg.content) {
            if let Some(path) = extract_probable_file_path(&msg.content) {
                let mut params: HashMap<String, serde_json::Value> = HashMap::new();
                params.insert("path".to_string(), serde_json::Value::String(path));
                let content = self.exec_recorded(&event_session, &turn_id, "read_file", params).await;
                // Only short-circuit on success. This path bypasses the model
                // entirely, so returning a failure here strands the request:
                // asking to "read" a PDF hit read_file, which correctly
                // refused and named `read_pdf`, but the user just got the
                // error because the model never got a turn to act on it.
                // Falling through lets it pick the right tool.
                if !content.starts_with("Error") {
                    self.sessions
                        .add_message(&session_key, Message::user(&msg.content));
                    self.sessions
                        .add_message(&session_key, Message::assistant(&history_safe(&content)));
                    return Ok(self.reply_recorded(delegated, &event_session, &turn_id, &msg.channel, &msg.chat_id, &content));
                }
            }
        }

        // Fast path for direct shell commands.
        // This ensures command-style messages produce deterministic exec output
        // (including EXIT_CODE), instead of relying on LLM tool selection.
        if keyword_shortcuts && !has_media && looks_like_direct_shell_command(&msg.content) {
            let mut params: HashMap<String, serde_json::Value> = HashMap::new();
            params.insert(
                "command".to_string(),
                serde_json::Value::String(msg.content.trim().to_string()),
            );
            let content = self.exec_recorded(&event_session, &turn_id, "exec", params).await;
            self.sessions
                .add_message(&session_key, Message::user(&msg.content));
            self.sessions
                .add_message(&session_key, Message::assistant(&history_safe(&content)));
            return Ok(self.reply_recorded(delegated, &event_session, &turn_id, &msg.channel, &msg.chat_id, &content));
        }

        // Script-file mode for explicit "run this PowerShell script" requests.
        // We write one .ps1 and execute exactly one command (`powershell -File ...`).
        if !has_media && should_use_script_file_mode(&msg.content) {
            if let Some(script_body) = extract_powershell_code_block(&msg.content) {
                let script_path = self._workspace.join("agent_script_run.ps1");
                if let Err(e) = std::fs::write(&script_path, script_body.as_bytes()) {
                    let err = format!("Failed to write script file '{}': {e}", script_path.display());
                    self.sessions
                        .add_message(&session_key, Message::user(&msg.content));
                    self.sessions
                        .add_message(&session_key, Message::assistant(&err));
                    return Ok(self.reply_recorded(delegated, &event_session, &turn_id, &msg.channel, &msg.chat_id, &err));
                }
                let exec_cmd = format!(
                    "powershell -NoProfile -ExecutionPolicy Bypass -File \"{}\"",
                    script_path.display()
                );
                let mut params: HashMap<String, serde_json::Value> = HashMap::new();
                params.insert("command".to_string(), serde_json::Value::String(exec_cmd));
                let content = self.exec_recorded(&event_session, &turn_id, "exec", params).await;
                self.sessions
                    .add_message(&session_key, Message::user(&msg.content));
                self.sessions
                    .add_message(&session_key, Message::assistant(&history_safe(&content)));
                return Ok(self.reply_recorded(delegated, &event_session, &turn_id, &msg.channel, &msg.chat_id, &content));
            }
        }

        // Deterministic Windows fast path: install whisper.cpp + model via one script execution.
        // This avoids narration-only "installed ✅" replies for this common workflow.
        if keyword_shortcuts && !has_media && cfg!(target_os = "windows") && is_whisper_cpp_install_request(&msg.content) {
            let script = r#"$ErrorActionPreference = "Stop"
$root = "C:\whisper-cpp"
$bin = Join-Path $root "bin"
$mdl = Join-Path $root "models"
New-Item -ItemType Directory -Force -Path $root | Out-Null
New-Item -ItemType Directory -Force -Path $bin | Out-Null
New-Item -ItemType Directory -Force -Path $mdl | Out-Null

$zipPath = Join-Path $env:TEMP "whisper.zip"
$releaseUrls = @(
  "https://github.com/ggerganov/whisper.cpp/releases/download/v1.7.1/whisper-bin-win64-x64.zip",
  "https://github.com/ggerganov/whisper.cpp/releases/latest/download/whisper-bin-x64.zip"
)
$downloaded = $false
foreach ($u in $releaseUrls) {
  try {
    Invoke-WebRequest -Uri $u -OutFile $zipPath
    $downloaded = $true
    break
  } catch {
    # try next release URL
  }
}
if (-not $downloaded) { throw "Failed to download whisper.cpp release zip from known URLs." }
Expand-Archive -Path $zipPath -DestinationPath $root -Force

# Common executable names by build/release package.
$candidateExe = @(
  (Join-Path $root "whisper-cli.exe"),
  (Join-Path $root "main.exe"),
  (Join-Path $root "bin\whisper-cli.exe"),
  (Join-Path $root "bin\main.exe")
)
$exePath = $candidateExe | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if (-not $exePath) { throw "Could not find whisper executable after extraction." }

$modelPath = Join-Path $mdl "ggml-base.bin"
Invoke-WebRequest -Uri "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin" -OutFile $modelPath
if (!(Test-Path -LiteralPath $modelPath)) { throw "Model download failed: $modelPath" }

$cfgPath = "$HOME\.metis\config.json"
if (!(Test-Path -LiteralPath $cfgPath)) { throw "Missing Metis config: $cfgPath" }
$cfg = Get-Content $cfgPath -Raw | ConvertFrom-Json
if (-not $cfg.transcription) { $cfg | Add-Member -NotePropertyName transcription -NotePropertyValue (@{}) }
$cfg.transcription.enabled = $true
$cfg.transcription.provider = "whisper_cpp"
if (-not $cfg.transcription.whisperCpp) { $cfg.transcription | Add-Member -NotePropertyName whisperCpp -NotePropertyValue (@{}) }
$cfg.transcription.whisperCpp.exePath = $exePath
$cfg.transcription.whisperCpp.modelPath = $modelPath
if (-not $cfg.transcription.whisperCpp.extraArgs) { $cfg.transcription.whisperCpp.extraArgs = @() }
$cfg | ConvertTo-Json -Depth 20 | Set-Content $cfgPath -Encoding UTF8

Write-Host "WHISPER_CPP_EXE=$exePath"
Write-Host "WHISPER_CPP_MODEL=$modelPath"
Write-Host "CONFIG_UPDATED=$cfgPath"
"#;
            let script_path = self._workspace.join("install_whisper_cpp.ps1");
            if let Err(e) = std::fs::write(&script_path, script.as_bytes()) {
                let err = format!(
                    "Failed to write whisper.cpp installer script '{}': {e}",
                    script_path.display()
                );
                self.sessions
                    .add_message(&session_key, Message::user(&msg.content));
                self.sessions
                    .add_message(&session_key, Message::assistant(&err));
                return Ok(self.reply_recorded(delegated, &event_session, &turn_id, &msg.channel, &msg.chat_id, &err));
            }

            let exec_cmd = format!(
                "powershell -NoProfile -ExecutionPolicy Bypass -File \"{}\"",
                script_path.display()
            );
            let mut params: HashMap<String, serde_json::Value> = HashMap::new();
            params.insert("command".to_string(), serde_json::Value::String(exec_cmd));
            let content = self.exec_recorded(&event_session, &turn_id, "exec", params).await;
            self.sessions
                .add_message(&session_key, Message::user(&msg.content));
            self.sessions
                .add_message(&session_key, Message::assistant(&history_safe(&content)));
            return Ok(self.reply_recorded(delegated, &event_session, &turn_id, &msg.channel, &msg.chat_id, &content));
        }

        // Per-turn token accounting (main loop + compaction call).
        let mut turn_usage = TurnUsage::default();

        // Compact oversized session history into long-term memory before loading it.
        if let Some(u) = self.maybe_compact_session(&session_key).await {
            turn_usage.record(Some(&u));
        }

        // Chat-only models (no tool support) get DIRECT CHAT MODE: a ~200-token
        // lite prompt and trimmed history instead of the full agent briefing.
        // On CPU-bound local models this is the difference between seconds and
        // minutes of prompt evaluation per message.
        let supports_tools = self.provider.supports_tools(&self.model).await;

        // Get session history. In direct chat mode the window must be
        // append-only for the local server's prefix cache to hit — a sliding
        // window changes the sequence start every turn and forces a full
        // re-evaluation. Compaction already bounds session growth, so take
        // everything up to the compaction ceiling; without compaction, fall
        // back to a small window (slow but bounded).
        let history_limit = if supports_tools {
            50
        } else if self.memory.is_some() && self.memory_settings.compaction_threshold > 0 {
            self.memory_settings.compaction_threshold + self.memory_settings.keep_recent
        } else {
            12
        };
        // A background check-in starts clean: carrying every earlier round as
        // history made each heartbeat resend all the previous ones.
        let history = if msg.metadata.contains_key(META_FRESH_HISTORY) {
            Vec::new()
        } else {
            self.sessions.get_history(&session_key, history_limit)
        };
        // A caller may cap this run below the configured step limit.
        let max_iterations = msg
            .metadata
            .get(META_MAX_STEPS)
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .map_or(self.max_iterations, |n| n.min(self.max_iterations));

        // Recall relevant long-term memories for this message. Direct chat
        // (CPU-bound local models) gets a lean recall; tool-capable models
        // get the full configured budget.
        let recalled = if supports_tools {
            self.recall_memories(
                &msg.content,
                &history,
                self.memory_settings.top_k,
                crate::memory_index::RECALL_SNIPPET_MAX_CHARS,
            )
            .await
        } else {
            self.recall_memories(
                &msg.content,
                &history,
                DIRECT_CHAT_RECALL_HITS,
                DIRECT_CHAT_RECALL_SNIPPET_CHARS,
            )
            .await
        };

        // Build LLM messages
        let media_paths: Vec<String> = msg.media.iter().map(|m| m.path.clone()).collect();
        // No per-message instruction injection: the general operating principles live in the
        // system prompt (build_identity). Task-specific overrides here previously hijacked
        // questions into "start the server / fix it" behavior.
        // Direct chat gets its own request config: a response cap suited to
        // chat (not agent work), plus Ollama runtime options so the model is
        // loaded with a context window the conversation actually fits in.
        let mut request_config = if supports_tools {
            self.request_config.clone()
        } else {
            self.direct_chat_request_config()
        };
        // Raised once if the model is cut off while still reasoning.
        let configured_max_tokens = request_config.max_tokens;

        let user_text = msg.content.clone();
        let mut messages = if supports_tools {
            self.context.build_messages_with_memories(
                &history,
                &user_text,
                &media_paths,
                &msg.channel,
                &msg.chat_id,
                recalled.as_deref(),
            )
        } else {
            info!(model = %self.model, "direct chat mode (model has no tool support)");
            self.context.build_messages_lite(
                &history,
                &user_text,
                &media_paths,
                &msg.channel,
                &msg.chat_id,
                recalled.as_deref(),
                request_config.num_ctx,
                request_config.max_tokens,
            )
        };

        // Get tool definitions (none in direct chat mode)
        let tool_defs = if supports_tools {
            self.tools.get_definitions()
        } else {
            Vec::new()
        };

        // Agent loop: LLM ↔ tool calling
        let mut final_content: Option<String> = None;
        let mut exec_tool_outputs: Vec<String> = Vec::new();
        // Durable record of every action taken this turn (the "checking" log).
        let mut task_steps: Vec<TaskStep> = Vec::new();
        // Did any tool in this turn change something (write, edit, a command
        // that ran, a message sent, a hand-off)? Reads and listings do not.
        let mut changed_something = false;
        // Full text of every tool result this turn - the evidence a reply's
        // stated facts are checked against before it is sent.
        let mut grounding_corpus = String::new();
        let max_exec_calls = max_exec_calls_for_message(&msg.content);
        let mut exec_calls_executed: usize = 0;
        let mut wrapup_injected = false;
        // Best substantive answer seen before any nudge was injected. The
        // nudge heuristics sometimes fire on a reply that was already a
        // perfectly good answer; the model then responds to the nudge with a
        // meta-reply ("I already answered that above") which would otherwise
        // become the final answer and throw the real one away. A nudge must
        // be able to improve the reply, never destroy it.
        let mut pre_nudge_answer: Option<String> = None;
        // Bounds the single retry when the model claims it already answered
        // but there is nothing it could have been referring to.
        let mut meta_answer_retries = 0usize;
        // Bounds the correction for "Task completed" after a read-only turn.
        let mut completion_nudges = 0usize;
        let mut no_tool_claim_nudges = 0usize;
        // write_file / edit_file calls that failed and have not since been
        // redone successfully. While any remain, the reply is not accepted:
        // a failed edit followed by "I added the button" is the lie the
        // person can least detect.
        let mut failed_changes: Vec<FailedChange> = Vec::new();
        let mut failed_change_nudges = 0usize;
        // Bounds the "you asked permission for work you were asked to do" nudge.
        let mut permission_nudges = 0usize;
        // Bounds the retry for a response that was only reasoning.
        let mut empty_reply_retries = 0usize;

        // For any non-trivial request, post a visible "goal" line up-front so the user can see
        // what the agent set out to do (helps when work takes a while). Marked intermediate so
        // the typing indicator keeps running afterwards. Length-based (general), not keyword-based.
        if is_chat_app_channel(&msg.channel) && msg.content.trim().chars().count() > 40 {
            let goal = truncate_chars(msg.content.trim(), 160);
            let mut goal_msg = OutboundMessage::new(
                &msg.channel,
                &msg.chat_id,
                format!("🎯 Working on: {goal}"),
            );
            goal_msg.metadata.insert("intermediate".into(), "true".into());
            let _ = self.bus.publish_outbound(goal_msg).await;
        }

        for iteration in 0..max_iterations {
            debug!(iteration = iteration, "LLM call");

            // On the final allowed iteration, force a clean wrap-up: disable tools and ask
            // the model to write a structured answer that addresses the original question.
            // The model has full context (everything it read/ran), so it can answer properly
            // instead of us synthesising a hardcoded summary.
            let is_last_iteration = iteration + 1 >= max_iterations;
            if is_last_iteration && !task_steps.is_empty() && !wrapup_injected {
                messages.push(Message::user(WRAPUP_INSTRUCTION));
                wrapup_injected = true;
            }
            let tools_for_call = if !supports_tools
                || (is_last_iteration && wrapup_injected)
                || msg.metadata.contains_key(META_NO_TOOLS)
            {
                None
            } else {
                Some(tool_defs.as_slice())
            };

            let mut response = self
                .provider
                .chat(
                    &messages,
                    tools_for_call,
                    &self.model,
                    &request_config,
                )
                .await;
            turn_usage.record(response.usage.as_ref());

            self.log_llm_thinking_json(&msg.channel, &msg.chat_id, &session_key, iteration, &response);
            if let Some(thought) = model_reasoning(&response) {
                self.record(
                    &event_session,
                    &turn_id,
                    metis_core::events::EventKind::Thinking { text: thought },
                );
            }

            // Some models (MiniMax-M2.7 observed live) intermittently write a
            // tool call as text instead of invoking it for real — sometimes
            // their own documented native format, sometimes a free-hand
            // invention matching no format at all. Try to recover the
            // intended call and actually run it before falling back to a
            // "that wasn't real, try again" nudge (below) — turns a dead end
            // into the action actually getting done.
            if tools_for_call.is_some() && !response.has_tool_calls() {
                if let Some(content) = response.content.as_deref() {
                    if looks_like_fake_tool_call_syntax(content) {
                        if let Some(recovered) = try_recover_fake_tool_call(content) {
                            info!(
                                tool = %recovered.function.name,
                                iteration = iteration,
                                "recovered a tool call the model wrote as text instead of invoking for real"
                            );
                            response.tool_calls = vec![recovered];
                        }
                    }
                }
            }

            if llm_response_is_api_error(&response) {
                final_content = response.content;
                break;
            }

            if response.has_tool_calls() {
                // Progress was made: a later reasoning-only response deserves
                // its own retries. Counting them per turn left none for the
                // end of a long task, where the answer is written - and the
                // person got raw command output instead of a reply.
                empty_reply_retries = 0;
                // Add assistant message with tool calls (sanitize invalid JSON for next API round-trip)
                let tool_calls = sanitize_tool_calls_for_history(response.tool_calls.clone());
                // Publish any narration text the model sent alongside the tool calls.
                if is_chat_app_channel(&msg.channel) {
                    if let Some(ref text) = response.content {
                        let stripped = strip_reasoning_tags(text);
                        let cleaned = fenced_code_block_re().replace_all(&stripped, "").trim().to_string();
                        if !cleaned.is_empty() {
                            let mut narr = OutboundMessage::new(&msg.channel, &msg.chat_id, cleaned);
                            narr.metadata.insert("intermediate".into(), "true".into());
                            let _ = self.bus.publish_outbound(narr).await;
                        }
                    }
                }
                ContextBuilder::add_assistant_message(
                    &mut messages,
                    response.content.clone(),
                    tool_calls.clone(),
                );

                // Execute each tool call
                for tc in &tool_calls {
                    if tc.function.name == "exec" && exec_calls_executed >= max_exec_calls {
                        let result = format!(
                            "Exec limit reached ({max_exec_calls} commands per request). \
Run the next command in a follow-up message, or combine steps into one script."
                        );
                        ContextBuilder::add_tool_result(&mut messages, &tc.id, &result);
                        continue;
                    }

                    // Publish a "starting" progress tick for chat channels.
                    if is_chat_app_channel(&msg.channel) {
                        let preview = tool_progress_preview(&tc.function.name, &tc.function.arguments);
                        let mut tick = OutboundMessage::new(
                            &msg.channel,
                            &msg.chat_id,
                            format!("🛠️ {preview}"),
                        );
                        tick.metadata.insert("intermediate".into(), "true".into());
                        let _ = self.bus.publish_outbound(tick).await;
                    }

                    let result = match parse_tool_params(&tc.function.arguments) {
                        Ok(mut params) => {
                            // Intercept blocking server commands and rewrite to Start-Process.
                            // Models routinely ignore prompt instructions about this; enforce deterministically.
                            if tc.function.name == "exec" {
                                if let Some(serde_json::Value::String(cmd)) = params.get("command") {
                                    if let Some(wrapped) = wrap_blocking_server_command_windows(cmd) {
                                        info!(original = %cmd, "rewrote blocking server cmd to Start-Process");
                                        params.insert(
                                            "command".to_string(),
                                            serde_json::Value::String(wrapped),
                                        );
                                    } else if let Some(stripped) = rewrite_file_grep_command(cmd) {
                                        // Both `Get-Content | Select-String` and `Select-String -Path`
                                        // are wrong for reading source files. Rewrite to plain Get-Content.
                                        info!(original = %cmd, "rewrote file-grep command to plain Get-Content");
                                        params.insert(
                                            "command".to_string(),
                                            serde_json::Value::String(stripped),
                                        );
                                    }
                                }
                            }
                            // Delegation is told which conversation it belongs to on
                            // the call itself. Shared per-turn state would race when two
                            // conversations run at once - a cron job during a chat -
                            // and record one agent's work in the other's timeline.
                            // Approvals are remembered per conversation, so the write
                            // tools need to know which one they are acting in.
                            if matches!(tc.function.name.as_str(), "exec" | "write_file") {
                                params.insert(
                                    "__event_session".to_string(),
                                    serde_json::Value::String(event_session.clone()),
                                );
                            }
                            if tc.function.name == "delegate" {
                                params.insert(
                                    "__event_session".to_string(),
                                    serde_json::Value::String(event_session.clone()),
                                );
                                params.insert(
                                    "__event_turn".to_string(),
                                    serde_json::Value::String(turn_id.clone()),
                                );
                            }
                            info!(
                                tool = %tc.function.name,
                                iteration = iteration,
                                "executing tool call"
                            );
                            self.tools.execute(&tc.function.name, params).await
                        }
                        Err(e) => format!("Tool argument error for `{}`: {e}", tc.function.name),
                    };

                    // Publish a "completed / failed" progress tick for chat channels.
                    if is_chat_app_channel(&msg.channel) {
                        let outcome = tool_outcome_preview(&tc.function.name, &tc.function.arguments, &result);
                        let mut tick = OutboundMessage::new(
                            &msg.channel,
                            &msg.chat_id,
                            format!("  ↳ {outcome}"),
                        );
                        tick.metadata.insert("intermediate".into(), "true".into());
                        let _ = self.bus.publish_outbound(tick).await;
                    }

                    if tc.function.name == "exec" {
                        exec_calls_executed += 1;
                        exec_tool_outputs.push(result.clone());
                    }

                    // Another agent's answer is prose, not evidence; the tool output
                    // behind it is read from the event log when the reply is checked.
                    if tc.function.name != "delegate" {
                        grounding_corpus.push_str(&result);
                        grounding_corpus.push('\n');
                    }

                    // The call and what it really returned, typed. A delegation is
                    // recorded by the delegate tool itself as a hand-off and an
                    // answer, so it is not duplicated here as a tool call.
                    if tc.function.name != "delegate" {
                    self.record(
                        &event_session,
                        &turn_id,
                        metis_core::events::EventKind::ToolCall {
                            call_id: tc.id.clone(),
                            tool: tc.function.name.clone(),
                            args: serde_json::from_str(&tc.function.arguments)
                                .unwrap_or_else(|_| {
                                    serde_json::Value::String(tc.function.arguments.clone())
                                }),
                        },
                    );
                    self.record(
                        &event_session,
                        &turn_id,
                        metis_core::events::EventKind::ToolResult {
                            call_id: tc.id.clone(),
                            tool: tc.function.name.clone(),
                            outcome: tool_outcome_from_result(&tc.function.name, &result),
                        },
                    );
                    }

                    let call_ok = tool_outcome_from_result(&tc.function.name, &result).succeeded();
                    if tool_changes_things(&tc.function.name) && call_ok {
                        changed_something = true;
                    }
                    track_failed_change(
                        &mut failed_changes,
                        &tc.function.name,
                        &tc.function.arguments,
                        &result,
                        call_ok,
                    );

                    // Record the step in the durable task ledger.
                    task_steps.push(TaskStep::from_tool_call(
                        &tc.function.name,
                        &tc.function.arguments,
                        &result,
                    ));

                    debug!(
                        tool = %tc.function.name,
                        result_len = result.len(),
                        "tool result"
                    );

                    // Annotate exec results with a short actionable hint when a known failure
                    // pattern is detected (the hint guides the model — it is not an action).
                    let annotated_result = if tc.function.name == "exec" {
                        annotate_exec_result_with_hint(&result)
                    } else {
                        result.clone()
                    };
                    ContextBuilder::add_tool_result(&mut messages, &tc.id, &annotated_result);
                }
            } else {
                let content_text = response.content.as_deref().unwrap_or("");

                // Nothing the person can read: the model spent its whole
                // output on reasoning (often cut off mid-sentence at the
                // output limit) and wrote no answer and called no tool. Sent
                // on, that was an empty reply carrying only a warning.
                if visible_reply_text(content_text).is_empty() && empty_reply_retries < 2 {
                    empty_reply_retries += 1;
                    // Cut off at the output limit while still reasoning (seen
                    // mid-word, at exactly 8192 tokens): asking again with the
                    // same limit just repeats it. Give the rest of the turn
                    // twice the room - once, and never past 32k.
                    if supports_tools
                        && response.finish_reason.as_deref() == Some("length")
                        && request_config.max_tokens == configured_max_tokens
                    {
                        request_config.max_tokens =
                            configured_max_tokens.saturating_mul(2).min(REASONING_CUTOFF_MAX_TOKENS);
                        info!(
                            max_tokens = request_config.max_tokens,
                            "response was cut off while reasoning; raising the output limit"
                        );
                    }
                    if !content_text.trim().is_empty() {
                        ContextBuilder::add_assistant_message(&mut messages, response.content.clone(), vec![]);
                    }
                    messages.push(Message::user(
                        "[Metis automatic check - the user did NOT send this. Do not apologise or \
                         reply to it as if they had.]\n\
                         Your last response was only internal reasoning - the user saw nothing. \
                         Do not reason at length again. Either call the tool you need now, or \
                         write your answer to the user directly: what you did, what you found, \
                         and what you are going to do next."
                            .to_string(),
                    ));
                    continue;
                }
                let remaining_exec_budget = exec_calls_executed < max_exec_calls;

                // Universal persistence signal: a tool call FAILED and we still have budget.
                // This is task-agnostic (no server/keyword gating) and never fires on a pure
                // question, because a question has no failed tool call.
                let still_failing = remaining_exec_budget
                    && has_unresolved_exec_failures(&exec_tool_outputs);

                // The same signal for NON-exec tools: if the last tool call
                // this turn failed (a rejected edit_file, an unreadable
                // image, …) and the model stopped anyway, it is about to
                // report success for work that did not happen — the "the
                // edit failed but I still said Done" case. Only the LAST
                // step counts, so an earlier failure that was subsequently
                // fixed does not re-trigger.
                let last_tool_failed = iteration < 3
                    && task_steps.last().is_some_and(|s| !s.ok);

                // Behavioural signal: the model SAID it would act ("let me…", "I'll fix…",
                // "I see the problem…") on an early iteration but called no tool. Nudge it to
                // actually act. This keys off the model's own stated intent, not task keywords,
                // so it does not force tool calls when the model simply answered a question.
                // Both of the "you narrated instead of acting" nudges are
                // suppressed when the user only asked a question. There is
                // nothing to act on, so the nudge can only damage the answer.
                // Nudges that reflect a REAL failure (a tool that errored, an
                // approval still pending, faked tool-call syntax) are not
                // gated on this — those are true regardless of what was asked.
                let user_wants_action = user_message_requests_action(&msg.content);
                let said_will_act_but_didnt = exec_calls_executed == 0
                    && iteration < 3
                    && user_wants_action
                    && (response_is_plan_without_tools(content_text)
                        || response_identified_problem_without_fix(content_text));

                // Reasoning models (e.g. MiniMax) sometimes write the command
                // as prose instead of emitting a structured tool call. Catch
                // that in-loop and nudge for a real call, so the normal
                // execute→synthesize flow runs — rather than breaking out to
                // the post-loop recovery, which can only bolt an answer on.
                let narrated_command_without_tool = exec_calls_executed == 0
                    && iteration < 3
                    && user_wants_action
                    && (looks_like_unexecuted_exec_narration(content_text)
                        || looks_like_unexecuted_read_narration(content_text));

                // Not gated on exec_calls_executed==0 like the narration
                // check above — a faked tool call can be for any tool, not
                // just exec, and can plausibly follow a real tool call in
                // the same turn. Still bounded by iteration to avoid an
                // infinite nudge loop if the model can't self-correct.
                let faked_tool_call_syntax =
                    iteration < 3 && looks_like_fake_tool_call_syntax(content_text);

                // An approval prompt is not a result — the command never ran.
                // Models routinely treat it as a dead end and hand the token
                // to the user ("run this in your terminal"), stranding the
                // task. Push them to complete the round trip themselves.
                let awaiting_approval_retry = exec_tool_outputs
                    .last()
                    .is_some_and(|o| exec_result_needs_approval(o));

                // In direct chat mode there are no tools to nudge toward —
                // nudging would only burn slow local-model iterations.
                if supports_tools
                    && (still_failing
                        || last_tool_failed
                        || said_will_act_but_didnt
                        || narrated_command_without_tool
                        || faked_tool_call_syntax
                        || awaiting_approval_retry)
                {
                    ContextBuilder::add_assistant_message(&mut messages, response.content.clone(), vec![]);
                    let nudge = if last_tool_failed && !still_failing {
                        let step = task_steps.last().expect("last_tool_failed implies a step");
                        let detail = step.detail.clone().unwrap_or_else(|| "it failed".to_string());
                        format!(
                            "Your last tool call did NOT succeed: {} — {detail}. \
Do not tell the user it is done. Fix the cause and retry (for a failed edit_file, re-read the file \
first to get the exact current text). If it genuinely cannot be done, say plainly what failed and why.",
                            step.label
                        )
                    } else if awaiting_approval_retry {
                        let token = exec_tool_outputs
                            .last()
                            .and_then(|o| extract_approval_token(o))
                            .unwrap_or_default();
                        format!(
                            "That command has NOT run yet — it returned an approval prompt, not a result. \
Call the `exec` tool again right now with the exact same `command` and the argument \
`approve_token`: \"{token}\". Do not paste the token into chat and do not ask the user to run \
anything themselves."
                        )
                    } else if still_failing {
                        let hint = last_exec_failure_hint(&exec_tool_outputs);
                        format!(
                            "A step did not succeed yet — {hint}. \
Continue: call the next tool to fix it. If you are genuinely blocked, stop and explain exactly \
what is blocking and the next step — do not stop silently."
                        )
                    } else if faked_tool_call_syntax {
                        "Your last reply contained text written to look like a tool call \
(e.g. \"[TOOL_CALL]\", \"<invoke>\") instead of an actual one. That is never executed — it's just \
text the user would see as-is. Call the tool for real using the actual tool-calling mechanism, \
not as text in your reply."
                            .to_string()
                    } else {
                        "You said what you would do but did not call a tool. \
Call the tool now to actually do it (or, if this was only a question, just answer it directly)."
                            .to_string()
                    };
                    // Keep the answer we are nudging away from, in case the
                    // nudge was a false positive and the next reply adds
                    // nothing.
                    if pre_nudge_answer.is_none() {
                        if let Some(prev) = response.content.as_deref() {
                            let cleaned = strip_all_exec_reports_from_text(prev);
                            // Any real content is worth keeping. The old floor
                            // of 80 characters threw away exactly the replies
                            // most worth restoring — short clarifying
                            // questions ("which auth method do you have?") —
                            // leaving nothing to fall back to when the model
                            // then answered the nudge instead of the user.
                            if !cleaned.trim().is_empty() {
                                pre_nudge_answer = Some(prev.to_string());
                            }
                        }
                    }

                    // Marked as machine-generated. These nudges are injected
                    // with the `user` role (providers reject a bare system
                    // turn mid-conversation), so without a marker the model
                    // reads them as the user scolding it and replies "You're
                    // right — I didn't do that…", which then leaks into the
                    // chat as a reply to something the user never said.
                    messages.push(Message::user(format!(
                        "[Metis automatic check — the user did NOT send this. Do not apologise or \
                         reply to it as if they had; just do the action.]\n{nudge}"
                    )));
                    continue;
                }
                // A change that failed and was never redone. Not limited to
                // early iterations or to the LAST step like the check above:
                // the edit that failed on step 2 of 6 is just as unmade.
                if supports_tools && !failed_changes.is_empty() && failed_change_nudges < 2 {
                    failed_change_nudges += 1;
                    let list = failed_changes
                        .iter()
                        .map(|f| format!("  ✗ {} {} - {}", f.tool, f.target, f.error))
                        .collect::<Vec<_>>()
                        .join("\n");
                    ContextBuilder::add_assistant_message(&mut messages, response.content.clone(), vec![]);
                    messages.push(Message::user(format!(
                        "[Metis automatic check - the user did NOT send this. Do not apologise or \
                         reply to it as if they had.]\n\
                         These changes FAILED and are NOT in the files:\n{list}\n\
                         Make them now: fix the cause (edit_file needs `path`, `old_text`, \
                         `new_text`; re-read the file first if old_text did not match) and call \
                         the tool again. Do not ask the user for permission to retry. If one truly \
                         cannot be made, say so plainly and never describe it as done."
                    )));
                    continue;
                }
                // "Say 'go' and I'll start": the person asked for the change
                // already. Asking again for each edit made them type "go"
                // over and over. Destructive steps are put to the person by
                // Metis itself, so the model never needs to ask first.
                if supports_tools
                    && permission_nudges == 0
                    && iteration < 8
                    && (user_requests_change(&msg.content)
                        || user_message_requests_action(&msg.content)
                        || is_go_ahead(&msg.content))
                    && asks_permission_to_proceed(content_text)
                {
                    permission_nudges += 1;
                    if pre_nudge_answer.is_none() && !content_text.trim().is_empty() {
                        pre_nudge_answer = Some(content_text.to_string());
                    }
                    ContextBuilder::add_assistant_message(&mut messages, response.content.clone(), vec![]);
                    messages.push(Message::user(
                        "[Metis automatic check - the user did NOT send this. Do not apologise or \
                         reply to it as if they had.]\n\
                         The user already asked for this work - do not ask them to confirm it. \
                         Make ALL the changes now, in this turn, with your tools; Metis itself \
                         asks the user before anything that overwrites or deletes data, so you \
                         never need to ask first. Afterwards, report what you changed, based only \
                         on tool results. Ask a question only if a genuine choice that only the \
                         user can make blocks you - then ask that one question."
                            .to_string(),
                    ));
                    continue;
                }
                // "✅ Rollback done - what just ran, with real output" from a
                // turn in which NO tool ran. The model copied an earlier
                // turn's output or made it up; either way it did not happen
                // now. Send it back once.
                if task_steps.is_empty()
                    && no_tool_claim_nudges == 0
                    && iteration < 6
                    && response.content.as_deref().is_some_and(claims_work)
                {
                    no_tool_claim_nudges += 1;
                    ContextBuilder::add_assistant_message(&mut messages, response.content.clone(), vec![]);
                    messages.push(Message::user(
                        "[Metis automatic check - the user did NOT send this. Do not apologise or \
                         reply to it as if they had.]\n\
                         No tool has run in this turn, yet your reply describes work done, run, \
                         read or verified now. That did not happen. Output from earlier turns is \
                         not the current state of anything - files may have changed since. Do the \
                         work now with your tools (read the code before you rely on it; check \
                         the result afterwards), or say plainly that you have not done it."
                            .to_string(),
                    ));
                    continue;
                }
                // "Task completed." after a turn that only read and listed
                // files is the claim the person can least afford to believe.
                // Send it back once, saying what actually ran.
                if (user_requests_change(&msg.content) || is_go_ahead(&msg.content))
                    && !changed_something
                    && completion_nudges == 0
                    && iteration < 6
                    && response.content.as_deref().is_some_and(claims_completion)
                {
                    completion_nudges += 1;
                    let ran = if task_steps.is_empty() {
                        "no tool at all".to_string()
                    } else {
                        task_steps
                            .iter()
                            .map(|t| t.label.clone())
                            .collect::<Vec<_>>()
                            .join("; ")
                    };
                    ContextBuilder::add_assistant_message(&mut messages, response.content.clone(), vec![]);
                    messages.push(Message::user(format!(
                        "[Metis automatic check - the user did NOT send this. Do not apologise or \
                         reply to it as if they had.]\n\
                         Your reply says the task is complete, but nothing in this turn changed \
                         anything. What ran: {ran}. Reading and listing files does not do the \
                         task. Do the work now with your tools - and read the code you are about \
                         to run first, rather than guessing what it does. If something genuinely \
                         blocks you, say exactly what. Never report work as done that did not \
                         happen."
                    )));
                    continue;
                }

                // No tool calls and nothing pending → final answer. If a
                // nudge fired earlier and this reply is just an
                // acknowledgement ("I already answered that"), keep the
                // substantive answer it replaced.
                let latest = response.content;
                let earlier = pre_nudge_answer.take();

                // A reply that says "I already answered" when there is no
                // earlier answer to point at must never be sent. The user
                // sees only an accusation that they missed something that was
                // never there. Worse, once such a reply is in the session
                // history the model copies the pattern from itself, so it
                // spreads: this is why the behaviour got steadily worse
                // rather than staying an occasional glitch.
                // The restored answer is only useful if it is an ANSWER. When a
                // nudge fired and the pre-nudge reply was itself "Already
                // done - no further action needed", restoring it shipped the
                // very text this guard exists to suppress. Treat a meta
                // `earlier` as if there were nothing to restore.
                let earlier = earlier.filter(|e| !is_meta_non_answer(e));
                if earlier.is_none() && meta_answer_retries == 0 {
                    if latest.as_deref().is_some_and(is_meta_non_answer) {
                        meta_answer_retries += 1;
                        ContextBuilder::add_assistant_message(
                            &mut messages,
                            latest.clone(),
                            vec![],
                        );
                        messages.push(Message::user(
                            "[Metis automatic check — the user did NOT send this. Do not \
                             apologise or reply to it as if they had.]\n\
                             Your reply said the question was already answered, but there is no \
                             earlier answer the user can see. Answer it now, in full, as if for \
                             the first time. Do not refer to anything \"above\", do not explain \
                             whether a tool was needed, and do not comment on the question.",
                        ));
                        continue;
                    }
                }

                final_content = match (latest, earlier) {
                    (Some(latest), Some(earlier)) if is_meta_non_answer(&latest) => Some(earlier),
                    // The retry keeps the unsent draft in the model's context,
                    // so the retried reply often opens by pointing at it ("the
                    // results are above. Here they are again:") — a reference
                    // to something only the model can see. Keep the content,
                    // drop the frame.
                    (Some(latest), None) if meta_answer_retries > 0 => {
                        Some(strip_leading_meta_claims(&latest))
                    }
                    // Belt and braces: by whatever path we got here, a reply
                    // whose whole substance is "I already answered" is not an
                    // answer and must not reach the user intact.
                    (Some(latest), _) if is_meta_non_answer(&latest) => {
                        Some(strip_leading_meta_claims(&latest))
                    }
                    (latest, _) => latest,
                };
                break;
            }
        }

        // If we exhausted iterations without a final answer, build a summary from the task ledger.
        // This is question-anchored (Task → Steps → Outcome) so the reply stays on-topic instead
        // of dumping hardcoded server status.
        let compact_exec = is_chat_app_channel(&msg.channel);
        // A "final" response that is only reasoning is no answer. Treat it as
        // none, so the person gets the account of what ran, not a dump of
        // raw command output presented as the reply.
        let ended_mid_reasoning =
            final_content.as_deref().is_some_and(|c| visible_reply_text(c).is_empty());
        if ended_mid_reasoning {
            final_content = None;
        }
        let used_autonomous_summary = final_content.is_none() && !task_steps.is_empty();
        let fallback = if used_autonomous_summary {
            build_task_summary(&msg.content, &task_steps, compact_exec)
        } else if final_content.is_none() && !exec_tool_outputs.is_empty() {
            build_autonomous_summary(&exec_tool_outputs, compact_exec)
        } else {
            "I've completed processing but have no response to give.".into()
        };
        // Skip the reconcile banner when we already built a structured summary.
        let mut content = if used_autonomous_summary {
            if ended_mid_reasoning {
                format!(
                    "⚠ The model stopped while still thinking and wrote no answer. This is what \
                     actually ran - open \"Thinking\" to see where it got to, or say \"continue\".\n\n{fallback}"
                )
            } else {
                fallback
            }
        } else {
            reconcile_exec_with_reply(
                final_content.unwrap_or(fallback),
                &exec_tool_outputs,
                compact_exec,
            )
        };
        // Still nothing readable after the retries: say so plainly, rather
        // than delivering an empty reply (or one holding only a warning).
        if visible_reply_text(&content).is_empty() {
            content = if task_steps.is_empty() {
                "(No answer: the model returned only its reasoning - nothing was run, checked or \
                 changed in this turn. Open \"Thinking\" to see where it got to, or ask again.)"
                    .to_string()
            } else {
                build_task_summary(&msg.content, &task_steps, compact_exec)
            };
        }
        let evidence = self.grounding_evidence(&event_session, &turn_id, &grounding_corpus);
        content = flag_ungrounded_facts(content, &evidence, &msg.content);

        // If this reply was flagged and so were others recently, the history
        // is now feeding the model its own unreliable answers. Say so - a
        // fresh conversation is the fix, and no amount of apologising in this
        // one changes that.
        if !delegated
            && (content.contains(UNVERIFIED_MARKER) || content.contains(FORGERY_MARKER))
        {
            if let Some(log) = &self.events {
                if session_contaminated(log, &event_session) {
                    content.push_str(
                        "\n\n⚠ This conversation has produced several unverified or forged \
                         results in a row, and the model is now copying them from its own \
                         history. Start a NEW conversation for this task - the work on disk is \
                         unaffected, and `metis events` shows what really ran.",
                    );
                }
            }
        }

        // Recovery guard: if the model narrated a file-read command (e.g. "Verifying: Get-Content ...")
        // but never executed a tool call, force a deterministic read_file response.
        if exec_tool_outputs.is_empty() && looks_like_unexecuted_read_narration(&content) {
            if let Some(path) = extract_probable_file_path(&content) {
                let mut params: HashMap<String, serde_json::Value> = HashMap::new();
                params.insert("path".to_string(), serde_json::Value::String(path));
                let recovered = self.exec_recorded(&event_session, &turn_id, "read_file", params).await;
                // Synthesize an answer from the file we just read, instead of
                // dumping raw file contents with no reply.
                content = match self
                    .answer_from_tool_output(&msg.content, &recovered, &request_config, &mut turn_usage)
                    .await
                {
                    Some(answer) => answer,
                    None => format!("{content}\n\n---\n\n{recovered}"),
                };
            }
        }
        if exec_tool_outputs.is_empty() && looks_like_unexecuted_exec_narration(&content) {
            if let Some(command) = extract_probable_command_from_narration(&content) {
                let mut params: HashMap<String, serde_json::Value> = HashMap::new();
                params.insert("command".to_string(), serde_json::Value::String(command));
                let recovered = self.exec_recorded(&event_session, &turn_id, "exec", params).await;
                // The model narrated a command instead of calling the tool. We
                // ran it; now turn the result into an actual answer rather than
                // leaving the user with just "✓ Ran … SUCCESS".
                exec_tool_outputs.push(recovered.clone());
                content = match self
                    .answer_from_tool_output(&msg.content, &recovered, &request_config, &mut turn_usage)
                    .await
                {
                    Some(answer) => answer,
                    None => format!("{content}\n\n---\n\n{recovered}"),
                };
            }
        }
        // User challenged a false "running" claim — prefer real exec failure output over guardrail noise.
        if is_user_challenging_agent_claims(&msg.content) {
            if exec_tool_outputs.iter().any(|o| exec_report_failed(o)) {
                let block = if compact_exec {
                    exec_tool_outputs
                        .iter()
                        .map(|o| summarize_exec_block(o))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    exec_tool_outputs.join("\n\n")
                };
                content = format!(
                    "You're right — the check failed; I should not claim the server is running.\n\n{block}"
                );
            }
        }

        // Guardrail: if the model pasted an `EXEC_RESULT` block without any real exec tool call,
        // treat it as untrusted and force deterministic path verification.
        let user_requested_execution = is_execution_or_install_request(&msg.content);
        let should_apply_exec_guardrail = !is_user_challenging_agent_claims(&msg.content)
            && user_requested_execution
            && (has_untrusted_exec_block(&content, &exec_tool_outputs)
                || (exec_tool_outputs.is_empty() && looks_like_unverified_success_claim(&content)));
        if should_apply_exec_guardrail {
            let mut hardened = "⚠ I cannot confirm this operation.\nNo real `exec` tool result was produced in this turn, so install/success claims are considered unverified.".to_string();
            let paths = extract_probable_paths(&content);
            if let Some(cmd) = build_test_path_command(&paths) {
                let mut params: HashMap<String, serde_json::Value> = HashMap::new();
                params.insert("command".to_string(), serde_json::Value::String(cmd));
                let recovered = self.exec_recorded(&event_session, &turn_id, "exec", params).await;
                let all_exist = !recovered.contains("EXISTS=False");
                if all_exist && !paths.is_empty() {
                    hardened = "✅ Verification passed via actual path checks.\nThe operation appears completed on disk, even though this turn had no direct exec run.".to_string();
                }
                hardened.push_str("\n\nPath verification (actual tool output):\n\n");
                hardened.push_str(&recovered);
            }
            if paths.is_empty() {
                hardened.push_str("\n\nNo reliable paths were found to verify from the response text.");
            }
            content = hardened;
        }

        content = enforce_truthful_status_reply(content, &exec_tool_outputs, compact_exec);
        // Internal bookkeeping must never surface in the user's reply.
        content = strip_tool_ledger_blocks(&content);
        content = unforge_record_heading(&content);

        // Save conversation to session. In direct chat mode the user message
        // is stored exactly as it was sent (recall block included): the next
        // turn re-sends it as history, and the local server's prefix cache
        // only hits on byte-identical prompts.
        let stored_user_text = if supports_tools {
            msg.content.clone()
        } else {
            crate::context::lite_user_text(&msg.content, recalled.as_deref())
        };
        self.sessions
            .add_message(&session_key, Message::user(&stored_user_text));

        // Persist a compact record of the tools that actually ran this turn.
        //
        // Only the user message and the final answer used to be saved — the
        // whole tool round trip was discarded when the turn ended. On the
        // NEXT turn the model therefore had no evidence it had ever run
        // anything, which is why it would: deny its own tool use ("I didn't
        // use a tool, I made it up") right after a successful call; re-create
        // a cron job it had already created; and lose a pending approval
        // token between messages. Full tool_call/tool_result message pairs
        // are deliberately NOT stored — providers reject an assistant
        // tool_calls message that isn't followed by exactly matching tool
        // results, and old tool payloads (page trees, exec dumps) are huge.
        // A short factual ledger gives the model continuity at ~1 line each.
        if !task_steps.is_empty() {
            let mut record =
                String::from("[Internal tool log for the message above:\n");
            // Bound the whole log. Newest steps keep their output; older ones
            // degrade to just the label, so a long turn cannot crowd out the
            // conversation itself.
            const LEDGER_BUDGET: usize = 3000;
            let mut rendered: Vec<String> =
                task_steps.iter().map(|s| s.render()).collect();
            let mut total: usize = rendered.iter().map(|r| r.chars().count()).sum();
            for (i, step) in task_steps.iter().enumerate() {
                if total <= LEDGER_BUDGET {
                    break;
                }
                if step.outcome.is_some() {
                    let bare = TaskStep {
                        label: step.label.clone(),
                        ok: step.ok,
                        detail: step.detail.clone(),
                        outcome: None,
                    }
                    .render();
                    total -= rendered[i].chars().count() - bare.chars().count();
                    rendered[i] = bare;
                }
            }
            for line in rendered {
                record.push_str(&line);
                record.push('\n');
            }
            if let Some(token) = exec_tool_outputs.last().and_then(|o| extract_approval_token(o)) {
                record.push_str(&format!(
                    "  ⚠ A command is still awaiting approval. To run it, call `exec` again with \
                     the same command plus approve_token: \"{token}\".\n"
                ));
            }
            record.push_str(
                "The → lines are the REAL output of those calls, shortened. Use them as your \
                 source of fact and quote from them rather than recalling. IF A FACT YOU WANT TO \
                 STATE IS NOT IN THIS LOG, YOU DO NOT KNOW IT — call the tool again instead of \
                 giving a value from memory. That applies to process ids, file and folder names, \
                 sizes, timestamps, counts and command output; and if the log records an image or \
                 document, describe THAT one, never an earlier one. These calls really happened, \
                 so do not deny using a tool you used. But the user has seen NONE of this: tool \
                 output is invisible to them, and this note is not a reply. Never say a task was \
                 \"already done\", never refer to results \"above\", and never re-announce old \
                 results — if the newest message asks for something these calls produced, present \
                 the actual content again as if for the first time. Never quote or mention this \
                 note itself.]",
            );
            // Stored as a `system` message, not `assistant`. As an assistant
            // message the model read it as its own prior speech to the user,
            // so it both echoed the raw block into chat and concluded the
            // work was already reported ("Already completed. No further
            // action needed") for unrelated later questions.
            self.sessions
                .add_message(&session_key, Message::system(record));
        }

        self.sessions
            .add_message(&session_key, Message::assistant(&history_safe(&content)));

        // Token footer goes on the wire only — session history stays clean so
        // the model never sees (or pays for) old usage footers.
        let mut outbound = self.outbound_message(&msg.channel, &msg.chat_id, &content);

        // The factual account of the turn goes on the wire and into the event
        // log, never into session history - so the model cannot learn to
        // write one itself.
        if !delegated {
            if let Some(log) = &self.events {
                match actions_summary(&log.read(&event_session), &turn_id) {
                    Some(summary) => outbound.content.push_str(&summary),
                    // Nothing ran. Say so whenever the reply claims otherwise -
                    // this is exactly the turn where a claim is least true.
                    None if claims_work(&content) => outbound.content.push_str(&no_tools_summary()),
                    None => {}
                }
            }
        }

        // Record what the person actually RECEIVED - after channel formatting
        // removed reasoning tags and the like - not the raw model text.
        if !delegated {
            self.record(
                &event_session,
                &turn_id,
                metis_core::events::EventKind::AgentReply {
                    text: outbound.content.clone(),
                },
            );
        }
        if let Some(footer) = self.token_usage_footer(&turn_usage) {
            outbound.content.push_str(&footer);
        }
        Ok(outbound)
    }

    /// Process a system message (from a subagent or cron).
    ///
    /// Parses the original `channel:chat_id` from `msg.chat_id`,
    /// loads the original session, runs a full LLM call to summarize
    /// the result, and routes the response back to the correct channel.
    async fn process_system_message(&self, msg: &InboundMessage) -> Result<OutboundMessage> {
        info!(
            sender = %msg.sender_id,
            chat_id = %msg.chat_id,
            "processing system message"
        );

        // Parse origin from chat_id format "channel:chat_id"
        let (origin_channel, origin_chat_id) = match msg.chat_id.split_once(':') {
            Some((ch, cid)) => (ch.to_string(), cid.to_string()),
            None => {
                return Err(anyhow::anyhow!(
                    "Invalid system message chat_id format: {}",
                    msg.chat_id
                ));
            }
        };

        let session_key = format!("{origin_channel}:{origin_chat_id}");
        // A system message (a background subagent's result, for instance) is
        // its own turn in the origin conversation's record.
        let sys_turn = format!("sys-{:x}", chrono::Utc::now().timestamp_millis());

        // Set tools context to the original channel/chat
        self.message_tool
            .set_context(&origin_channel, &origin_chat_id)
            .await;
        self.spawn_tool
            .set_context(&origin_channel, &origin_chat_id)
            .await;

        // Per-turn token accounting (main loop + compaction call).
        let mut turn_usage = TurnUsage::default();

        // Compact oversized session history into long-term memory before loading it.
        if let Some(u) = self.maybe_compact_session(&session_key).await {
            turn_usage.record(Some(&u));
        }

        // Load the original session
        let history = self.sessions.get_history(&session_key, 50);

        // Build messages with the subagent result as the "user" message
        let mut messages =
            self.context
                .build_messages(&history, &msg.content, &[], &origin_channel, &origin_chat_id);

        let tool_defs = self.tools.get_definitions();
        let mut final_content: Option<String> = None;
        let mut exec_tool_outputs: Vec<String> = Vec::new();

        for iteration in 0..self.max_iterations {
            debug!(iteration = iteration, "system message LLM call");

            let response = self
                .provider
                .chat(&messages, Some(&tool_defs), &self.model, &self.request_config)
                .await;
            turn_usage.record(response.usage.as_ref());

            self.log_llm_thinking_json(
                &origin_channel,
                &origin_chat_id,
                &session_key,
                iteration,
                &response,
            );

            if llm_response_is_api_error(&response) {
                final_content = response.content;
                break;
            }

            if response.has_tool_calls() {
                let tool_calls = sanitize_tool_calls_for_history(response.tool_calls.clone());
                ContextBuilder::add_assistant_message(
                    &mut messages,
                    response.content.clone(),
                    tool_calls.clone(),
                );

                for tc in &tool_calls {
                    let result = match parse_tool_params(&tc.function.arguments) {
                        Ok(params) => {
                            self.exec_recorded(&session_key, &sys_turn, &tc.function.name, params)
                                .await
                        }
                        Err(e) => format!("Tool argument error for `{}`: {e}", tc.function.name),
                    };
                    if tc.function.name == "exec" {
                        exec_tool_outputs.push(result.clone());
                    }
                    ContextBuilder::add_tool_result(&mut messages, &tc.id, &result);
                }
            } else {
                final_content = response.content;
                break;
            }
        }

        let compact_exec = is_chat_app_channel(&origin_channel);
        let content = reconcile_exec_with_reply(
            final_content
                .unwrap_or_else(|| "I've completed processing but have no response to give.".into()),
            &exec_tool_outputs,
            compact_exec,
        );

        // Save to the original session
        self.sessions
            .add_message(&session_key, Message::user(&msg.content));
        self.sessions
            .add_message(&session_key, Message::assistant(&history_safe(&content)));

        // Route response to the original channel/chat (usage footer on the wire only)
        let mut outbound = self.outbound_message(&origin_channel, &origin_chat_id, &content);
        if let Some(footer) = self.token_usage_footer(&turn_usage) {
            outbound.content.push_str(&footer);
        }
        Ok(outbound)
    }

    /// Direct processing mode (CLI entry point).
    ///
    /// Wraps text into an `InboundMessage` on the "cli" channel and processes.
    pub async fn process_direct(&self, text: &str) -> Result<String> {
        let msg = InboundMessage::new("cli", "user", "direct", text);
        let response = self.process_message(&msg).await?;
        Ok(response.content)
    }

    /// Like [`process_direct`](Self::process_direct), but uses an explicit `(channel, chat_id)` pair
    /// so session history stays isolated — required for cron jobs (`channel = "cron"`,
    /// `chat_id = job id` → session key `cron:<id>`).
    ///
    /// Sender is `scheduler` so transcripts do not resemble a user's chat handle.
    pub async fn process_direct_session(
        &self,
        channel: &str,
        chat_id: &str,
        text: &str,
    ) -> Result<String> {
        let msg = InboundMessage::new(channel, "scheduler", chat_id, text);
        let response = self.process_message(&msg).await?;
        Ok(response.content)
    }

    /// Like [`process_direct_session`], for a background run: at most
    /// `max_steps` tool steps and no earlier conversation as history.
    pub async fn process_direct_session_bounded(
        &self,
        channel: &str,
        chat_id: &str,
        text: &str,
        max_steps: usize,
    ) -> Result<String> {
        let mut msg = InboundMessage::new(channel, "scheduler", chat_id, text);
        msg.metadata.insert(META_MAX_STEPS.to_string(), max_steps.to_string());
        msg.metadata.insert(META_FRESH_HISTORY.to_string(), "1".to_string());
        let response = self.process_message(&msg).await?;
        Ok(response.content)
    }

    /// Like [`process_direct_session`], with image files attached. Only images
    /// belong in `image_paths` (they are sent to the model as image parts);
    /// other files should be referenced in `text` so the agent reads them
    /// with its file tools.
    pub async fn process_direct_session_with_media(
        &self,
        channel: &str,
        chat_id: &str,
        text: &str,
        image_paths: &[String],
    ) -> Result<String> {
        let mut msg = InboundMessage::new(channel, "scheduler", chat_id, text);
        for path in image_paths {
            msg.media.push(metis_core::types::MediaAttachment {
                path: path.clone(),
                mime_type: "application/octet-stream".into(),
                filename: None,
                size: None,
            });
        }
        let response = self.process_message(&msg).await?;
        Ok(response.content)
    }

    /// Like [`process_direct_session`], but with a live delivery target: the
    /// message tool is pointed at `reply_channel`/`reply_chat_id` instead of
    /// the unrouted scheduler channel.
    pub async fn process_direct_session_with_reply(
        &self,
        channel: &str,
        chat_id: &str,
        text: &str,
        reply_channel: &str,
        reply_chat_id: &str,
    ) -> Result<String> {
        let mut msg = InboundMessage::new(channel, "scheduler", chat_id, text);
        msg.metadata
            .insert("reply_channel".to_string(), reply_channel.to_string());
        msg.metadata
            .insert("reply_chat_id".to_string(), reply_chat_id.to_string());
        let response = self.process_message(&msg).await?;
        Ok(response.content)
    }

    /// A scheduled (cron) run: no earlier conversation as history, at most
    /// `max_steps` model calls, and - with `allow_tools` false - no tools at
    /// all, for a job whose input was already gathered by a command.
    /// `reply_to` (channel, chat id) is where the result will be delivered.
    pub async fn process_scheduled(
        &self,
        chat_id: &str,
        text: &str,
        max_steps: usize,
        allow_tools: bool,
        reply_to: Option<(&str, &str)>,
    ) -> Result<String> {
        let mut msg = InboundMessage::new("cron", "scheduler", chat_id, text);
        msg.metadata.insert(META_MAX_STEPS.to_string(), max_steps.max(1).to_string());
        msg.metadata.insert(META_FRESH_HISTORY.to_string(), "1".to_string());
        if !allow_tools {
            msg.metadata.insert(META_NO_TOOLS.to_string(), "1".to_string());
        }
        if let Some((channel, to)) = reply_to {
            msg.metadata.insert("reply_channel".to_string(), channel.to_string());
            msg.metadata.insert("reply_chat_id".to_string(), to.to_string());
        }
        let response = self.process_message(&msg).await?;
        Ok(response.content)
    }

    /// The prompt builder, for inspecting what every model call carries.
    pub fn context(&self) -> &ContextBuilder {
        &self.context
    }

    /// Get a reference to the tool registry (for testing/extension).
    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    /// Get the model name.
    pub fn model(&self) -> &str {
        &self.model
    }
}

// ─────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use metis_core::types::{LlmResponse, ToolCall, ToolDefinition};

    #[test]
    fn test_tool_outcome_preview_marks_non_exec_error_as_failed() {
        // Regression: `ToolRegistry::execute`'s error wrapper is
        // "Error executing {name}: {e}" — it must be recognized as a
        // failure, not shown as "done — Error executing …" (looks like a
        // success line even though the tool errored).
        let result = "Error executing browser: navigation failed: Unable to make method call: connection closed";
        let outcome = tool_outcome_preview("browser", "{}", result);
        assert!(outcome.starts_with('✗'), "outcome: {outcome}");
    }

    #[test]
    fn test_tool_outcome_preview_adds_ellipsis_when_truncated() {
        let result = "Error executing browser: navigation failed: Unable to make method call: connection closed";
        let outcome = tool_outcome_preview("browser", "{}", result);
        assert!(outcome.ends_with('…'), "outcome: {outcome}");
    }

    #[test]
    fn test_tool_outcome_preview_no_ellipsis_when_short() {
        let outcome = tool_outcome_preview("browser", "{}", "opened page");
        assert_eq!(outcome, "done — opened page");
    }

    /// A mock LLM provider that returns canned responses.
    struct MockProvider {
        /// Responses to return in sequence.
        responses: std::sync::Mutex<Vec<LlmResponse>>,
        /// When true, `supports_tools()` reports false (chat-only model).
        no_tools: bool,
        /// System prompt of the most recent chat call.
        last_system: std::sync::Mutex<String>,
        /// Whether the most recent chat call included tool definitions.
        last_had_tools: std::sync::Mutex<Option<bool>>,
    }

    impl MockProvider {
        fn new(responses: Vec<LlmResponse>) -> Self {
            Self {
                responses: std::sync::Mutex::new(responses),
                no_tools: false,
                last_system: std::sync::Mutex::new(String::new()),
                last_had_tools: std::sync::Mutex::new(None),
            }
        }

        fn simple(text: &str) -> Self {
            Self::new(vec![LlmResponse {
                content: Some(text.into()),
                ..Default::default()
            }])
        }

        /// A provider whose model does not support tools.
        fn chat_only(text: &str) -> Self {
            let mut p = Self::simple(text);
            p.no_tools = true;
            p
        }
    }

    #[async_trait]
    impl LlmProvider for MockProvider {
        async fn chat(
            &self,
            messages: &[Message],
            tools: Option<&[ToolDefinition]>,
            _model: &str,
            _config: &LlmRequestConfig,
        ) -> LlmResponse {
            if let Some(Message::System { content }) = messages.first() {
                *self.last_system.lock().unwrap() = content.clone();
            }
            *self.last_had_tools.lock().unwrap() = Some(tools.is_some());

            let mut responses = self.responses.lock().unwrap();
            if responses.is_empty() {
                LlmResponse {
                    content: Some("(no more responses)".into()),
                    ..Default::default()
                }
            } else {
                responses.remove(0)
            }
        }

        async fn supports_tools(&self, _model: &str) -> bool {
            !self.no_tools
        }

        fn default_model(&self) -> &str {
            "mock-model"
        }

        fn display_name(&self) -> &str {
            "MockProvider"
        }
    }

    fn create_test_loop(provider: Arc<dyn LlmProvider>) -> AgentLoop {
        let bus = Arc::new(MessageBus::new(32));
        let workspace = std::env::temp_dir().join("METIS_test_agent");
        let _ = std::fs::create_dir_all(&workspace);

        AgentLoop::new(
            bus,
            provider,
            workspace,
            None,
            None,
            None,
            Some(5),
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
    }

    #[tokio::test]
    async fn test_narrated_command_yields_real_answer_not_raw_dump() {
        // A tool-capable model that NARRATES a command (no structured tool
        // call) — the exact MiniMax-M3 failure that produced "✓ Ran … SUCCESS"
        // with no answer. Whether resolved by the in-loop nudge (model then
        // answers) or the post-loop recovery + synthesis, the user must get a
        // real answer, never a bare command dump.
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("note.txt"), "the secret is 42").unwrap();

        let provider = Arc::new(MockProvider::new(vec![
            // Narration: progress word + a runnable command line, no tool call.
            LlmResponse {
                content: Some("Running: the command below.\ncat note.txt".into()),
                ..Default::default()
            },
            // The follow-up: a real answer (as the model gives once nudged, or
            // as synthesized from the recovered tool output).
            LlmResponse {
                content: Some("The note says the secret is 42.".into()),
                ..Default::default()
            },
        ]));

        let bus = Arc::new(MessageBus::new(32));
        let agent = AgentLoop::new(
            bus, provider, ws, None, None, None, Some(5), None, None, None, false, None, None, None,
        );

        let reply = agent.process_direct("what is in note.txt?").await.unwrap();
        assert!(
            reply.contains("42"),
            "expected a real answer, got: {reply}"
        );
        // Never a raw command dump.
        assert!(!reply.contains("<<<EXEC_RESULT>>>"), "raw exec block leaked: {reply}");
        assert!(!reply.contains("✓ Ran"), "bare command summary leaked: {reply}");
    }

    #[tokio::test]
    async fn test_agent_simple_response() {
        let provider = Arc::new(MockProvider::simple("Hello from Metis!"));
        let agent = create_test_loop(provider);

        let result = agent.process_direct("Hi").await.unwrap();
        assert_eq!(result, "Hello from Metis!");
    }

    fn usage_response(text: &str, prompt: u32, completion: u32) -> LlmResponse {
        LlmResponse {
            content: Some(text.into()),
            usage: Some(metis_core::types::UsageInfo {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: prompt + completion,
            }),
            ..Default::default()
        }
    }

    fn create_isolated_loop(
        provider: Arc<dyn LlmProvider>,
        dir: &std::path::Path,
        outbound: Option<OutboundFormatting>,
    ) -> AgentLoop {
        let sessions = SessionManager::new(Some(dir.join("sessions"))).unwrap();
        let bus = Arc::new(MessageBus::new(32));
        let workspace = dir.join("ws");
        let _ = std::fs::create_dir_all(&workspace);
        AgentLoop::new(
            bus,
            provider,
            workspace,
            None,
            None,
            None,
            Some(5),
            None,
            None,
            None,
            false,
            Some(sessions),
            None,
            outbound,
        )
    }

    #[tokio::test]
    async fn test_direct_chat_mode_for_chat_only_model() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(MockProvider::chat_only("Hola!"));
        let agent = create_isolated_loop(provider.clone(), dir.path(), None);

        let result = agent.process_direct("hi").await.unwrap();
        assert!(result.starts_with("Hola!"), "reply: {result}");

        // No tool definitions were sent…
        assert_eq!(*provider.last_had_tools.lock().unwrap(), Some(false));
        // …and the lite prompt replaced the full agent briefing.
        let system = provider.last_system.lock().unwrap().clone();
        assert!(system.contains("DIRECT CHAT MODE"), "system: {system}");
        assert!(
            !system.contains("## Operating principles"),
            "full briefing should be absent"
        );
        assert!(
            !system.contains("# Skills"),
            "skills catalog should be absent"
        );
    }

    #[tokio::test]
    async fn test_tool_capable_model_gets_full_briefing() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(MockProvider::simple("Hi!"));
        let agent = create_isolated_loop(provider.clone(), dir.path(), None);

        let _ = agent.process_direct("hi").await.unwrap();
        assert_eq!(*provider.last_had_tools.lock().unwrap(), Some(true));
        let system = provider.last_system.lock().unwrap().clone();
        assert!(system.contains("## Operating principles"));
        assert!(!system.contains("DIRECT CHAT MODE"));
    }

    #[tokio::test]
    async fn test_token_usage_footer_appended() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(MockProvider::new(vec![usage_response("Answer.", 1200, 45)]));
        let agent = create_isolated_loop(provider, dir.path(), None);

        let result = agent.process_direct("what is up?").await.unwrap();
        assert!(result.starts_with("Answer."), "reply first: {result}");
        assert!(result.contains("📊 1200 in / 45 out tokens · 1 LLM call"), "footer: {result}");

        // Footer must NOT be persisted in session history.
        let history = agent.sessions.get_history("cli:direct", 10);
        match history.last().unwrap() {
            Message::Assistant { content: Some(t), .. } => assert!(!t.contains("📊")),
            other => panic!("expected assistant message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_token_usage_footer_multiple_calls_and_compact_format() {
        let dir = tempfile::tempdir().unwrap();
        // Two LLM calls: first requests a tool, second answers.
        let tc = ToolCall::new("call_1", "list_dir", r#"{"path":"."}"#);
        let provider = Arc::new(MockProvider::new(vec![
            LlmResponse {
                tool_calls: vec![tc],
                usage: Some(metis_core::types::UsageInfo {
                    prompt_tokens: 9_000,
                    completion_tokens: 30,
                    total_tokens: 9_030,
                }),
                ..Default::default()
            },
            usage_response("Done.", 11_500, 70),
        ]));
        let agent = create_isolated_loop(provider, dir.path(), None);

        let result = agent.process_direct("list stuff").await.unwrap();
        // 9000 + 11500 = 20500 → "20.5k"; 30 + 70 = 100; 2 calls
        assert!(result.contains("📊 20.5k in / 100 out tokens · 2 LLM calls"), "footer: {result}");
    }

    #[tokio::test]
    async fn test_token_usage_footer_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(MockProvider::new(vec![usage_response("Answer.", 100, 10)]));
        let agent = create_isolated_loop(
            provider,
            dir.path(),
            Some(OutboundFormatting {
                show_token_usage: false,
                ..Default::default()
            }),
        );

        let result = agent.process_direct("hi there").await.unwrap();
        assert!(!result.contains("📊"), "no footer expected: {result}");
    }

    #[tokio::test]
    async fn test_token_usage_footer_absent_without_usage_data() {
        let dir = tempfile::tempdir().unwrap();
        // Provider reports no usage (e.g. some local servers) → no footer noise.
        let provider = Arc::new(MockProvider::simple("Plain answer."));
        let agent = create_isolated_loop(provider, dir.path(), None);
        let result = agent.process_direct("hi there").await.unwrap();
        assert_eq!(result, "Plain answer.");
    }

    #[test]
    fn test_format_token_count() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(9_999), "9999");
        assert_eq!(format_token_count(10_000), "10.0k");
        assert_eq!(format_token_count(20_500), "20.5k");
    }

    /// Build a fully isolated loop (temp sessions dir + temp memory db).
    fn create_memory_test_loop(
        provider: Arc<dyn LlmProvider>,
        dir: &std::path::Path,
        sessions: SessionManager,
        compaction_threshold: usize,
        keep_recent: usize,
    ) -> AgentLoop {
        let bus = Arc::new(MessageBus::new(32));
        let workspace = dir.join("ws");
        let _ = std::fs::create_dir_all(&workspace);
        AgentLoop::new(
            bus,
            provider,
            workspace,
            None,
            None,
            None,
            Some(5),
            None,
            None,
            None,
            false,
            Some(sessions),
            None,
            None,
        )
        .with_memory(MemorySettings {
            enabled: true,
            db_path: Some(dir.join("memory.db")),
            embed_provider: None,
            embed_model: String::new(),
            compaction_threshold,
            keep_recent,
            top_k: 5,
        })
    }

    #[tokio::test]
    async fn test_with_memory_registers_tools() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(Some(dir.path().join("sessions"))).unwrap();
        let provider = Arc::new(MockProvider::simple("ok"));
        let agent = create_memory_test_loop(provider, dir.path(), sessions, 40, 20);
        assert!(agent.tools().has("memory_save"));
        assert!(agent.tools().has("memory_search"));
    }

    #[tokio::test]
    async fn test_memory_disabled_no_tools() {
        let provider = Arc::new(MockProvider::simple("ok"));
        let agent = create_test_loop(provider).with_memory(MemorySettings {
            enabled: false,
            ..Default::default()
        });
        assert!(!agent.tools().has("memory_save"));
        assert!(!agent.tools().has("memory_search"));
    }

    #[tokio::test]
    async fn test_session_compaction_into_memory() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(Some(dir.path().join("sessions"))).unwrap();
        // Pre-fill session past the threshold (24 messages > 10).
        for i in 0..12 {
            sessions.add_message(
                "cli:direct",
                Message::user(format!("note {i} about project phoenix")),
            );
            sessions.add_message("cli:direct", Message::assistant(format!("ack {i}")));
        }
        // 1st canned response = compaction summary, 2nd = the actual reply.
        let provider = Arc::new(MockProvider::new(vec![
            LlmResponse {
                content: Some("- project phoenix listens on port 9999".into()),
                ..Default::default()
            },
            LlmResponse {
                content: Some("final reply".into()),
                ..Default::default()
            },
        ]));
        let agent = create_memory_test_loop(provider, dir.path(), sessions, 10, 4);

        let reply = agent.process_direct("hello again").await.unwrap();
        assert_eq!(reply, "final reply");

        // Session rewritten: 1 summary + 4 kept + 2 from this turn.
        let history = agent.sessions.get_history("cli:direct", 100);
        assert_eq!(history.len(), 7);
        match &history[0] {
            Message::User { content: MessageContent::Text(t) } => {
                assert!(t.contains("Archived background context"));
                assert!(t.contains("port 9999"));
            }
            other => panic!("expected summary user message, got {other:?}"),
        }

        // The summary is searchable in the memory DB.
        let hits = agent
            .memory
            .as_ref()
            .unwrap()
            .search("project phoenix port", 5)
            .await;
        assert!(!hits.is_empty());
        assert_eq!(hits[0].source, "compaction");
        assert!(hits[0].text.contains("9999"));
    }

    #[tokio::test]
    async fn test_compaction_skipped_on_llm_error() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(Some(dir.path().join("sessions"))).unwrap();
        for i in 0..12 {
            sessions.add_message("cli:direct", Message::user(format!("msg {i}")));
        }
        // Summarization call errors → session must stay intact (plus this turn's 2 messages).
        let provider = Arc::new(MockProvider::new(vec![
            LlmResponse::error("Error calling LLM: 500"),
            LlmResponse {
                content: Some("reply".into()),
                ..Default::default()
            },
        ]));
        let agent = create_memory_test_loop(provider, dir.path(), sessions, 10, 4);

        let _ = agent.process_direct("hi").await.unwrap();
        let history = agent.sessions.get_history("cli:direct", 100);
        assert_eq!(history.len(), 14); // 12 originals + user + assistant, nothing dropped
    }

    #[tokio::test]
    async fn test_chat_only_compaction_skips_llm_call() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(Some(dir.path().join("sessions"))).unwrap();
        for i in 0..12 {
            sessions.add_message("cli:direct", Message::user(format!("older msg {i}")));
        }
        // A chat-only model provides exactly ONE response: the reply. If
        // compaction tried to summarize via the LLM, the loop would consume a
        // second response and this single-response provider would misbehave.
        let provider = Arc::new(MockProvider::chat_only("reply"));
        let agent = create_memory_test_loop(provider, dir.path(), sessions, 10, 4);

        let _ = agent.process_direct("hi").await.unwrap();

        // Session was bounded structurally: marker + keep_recent(4) + this
        // turn's user & assistant = 7. The old span did not survive verbatim.
        let history = agent.sessions.get_history("cli:direct", 100);
        assert_eq!(history.len(), 7);
        assert!(matches!(&history[0], Message::User { .. }));

        // The dropped span was preserved as a searchable memory, no LLM used.
        let hits = agent.memory.as_ref().unwrap().search("older msg", 5).await;
        assert!(
            hits.iter().any(|h| h.source == "compaction-raw"),
            "expected a raw-compaction memory entry"
        );
    }

    #[tokio::test]
    async fn test_recall_memories_block() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = SessionManager::new(Some(dir.path().join("sessions"))).unwrap();
        let provider = Arc::new(MockProvider::simple("ok"));
        let agent = create_memory_test_loop(provider, dir.path(), sessions, 40, 20);

        let index = agent.memory.as_ref().unwrap();
        index
            .save("User's cat is named Miso.", "manual", "")
            .await
            .unwrap();

        let snip = crate::memory_index::RECALL_SNIPPET_MAX_CHARS;
        let block = agent
            .recall_memories("what is my cat called?", &[], 5, snip)
            .await
            .unwrap();
        assert!(block.contains("Miso"));
        assert!(block.contains("Recalled Memories"));

        // Irrelevant queries and too-short queries recall nothing.
        assert!(agent
            .recall_memories("kubernetes cluster scaling", &[], 5, snip)
            .await
            .is_none());
        assert!(agent.recall_memories("hi", &[], 5, snip).await.is_none());

        // A memory whose snippet is already visible in the session window is
        // not re-injected.
        let window = vec![Message::user(
            "# Recalled Memories\n- [2026-07-06] User's cat is named Miso.\n---\nearlier question",
        )];
        assert!(agent
            .recall_memories("what is my cat called?", &window, 5, snip)
            .await
            .is_none());
    }

    #[test]
    fn test_strip_markdown_fenced_code_blocks() {
        // A multi-line block is removed, but NOT silently.
        //
        // This test previously asserted the opposite — "no placeholder noise".
        // In use that was worse: a reply reading "To verify without disturbing
        // it:" followed by a removed block left the reader staring at blank
        // space, with no way to tell whether the agent had failed to write
        // anything or the transport had eaten it. Saying something was removed
        // is less noise than an unexplained gap.
        let s = "Hello\n```rust\nfn main() {}\nprintln!(\"hi\");\n```\nBye";
        let out = super::strip_markdown_fenced_code_blocks(s);
        assert!(out.contains("Hello"), "should keep surrounding text: {out}");
        assert!(out.contains("Bye"), "should keep surrounding text: {out}");
        assert!(!out.contains("fn main"), "code should be stripped: {out}");
        assert!(out.contains("omitted"), "the gap must be explained: {out}");
    }

    #[test]
    fn a_dropped_block_never_leaves_a_dangling_lead_in() {
        // Verbatim shape from a user transcript: the sentence introducing the
        // block survived, the block did not, and the result read as broken.
        let s = "To verify without disturbing it:\n\n\
                 ```powershell\nGet-Process -Id 12968\nGet-Content log.txt -Tail 5\n```\n\n\
                 To stop it later:\n\n```\nStop-Process -Id 12968 -Force\n```";
        let out = super::strip_markdown_fenced_code_blocks(s);
        assert!(out.contains("To verify without disturbing it:"), "{out}");
        // The multi-line block goes, but leaves a trace.
        assert!(!out.contains("Get-Content log.txt"), "{out}");
        assert!(out.contains("omitted"), "{out}");
        // A single-line command is still short enough to keep.
        assert!(out.contains("Stop-Process -Id 12968 -Force"), "{out}");
    }

    #[test]
    fn test_strip_fenced_only_placeholder_line() {
        // Multi-line block → silently removed (empty result is OK).
        let out = super::strip_markdown_fenced_code_blocks("```\nline one\nline two\n```");
        assert!(!out.contains("line one"), "code should be stripped: {out}");
    }

    #[test]
    fn test_looks_like_direct_shell_command() {
        assert!(looks_like_direct_shell_command("type C:\\foo\\bar.txt"));
        assert!(looks_like_direct_shell_command("dir"));
        assert!(looks_like_direct_shell_command("git status"));
        assert!(!looks_like_direct_shell_command("Can you run type C:\\foo\\bar.txt"));
        assert!(!looks_like_direct_shell_command("please run git status"));
        assert!(!looks_like_direct_shell_command("what is git status"));
        assert!(!looks_like_direct_shell_command(""));
    }

    #[test]
    fn test_is_memory_file_request() {
        assert!(is_memory_file_request("can you output the memory file ?"));
        assert!(is_memory_file_request("show MEMORY.md"));
        assert!(is_memory_file_request("read memory.md file"));
        assert!(!is_memory_file_request("what is memory?"));
        assert!(!is_memory_file_request("show the daily note"));
    }

    #[test]
    fn test_read_file_request_with_path_extraction() {
        assert!(is_read_file_request("can you read this file C:\\tmp\\x.md"));
        assert!(!is_read_file_request("save this file C:\\tmp\\x.md"));
        assert_eq!(
            extract_probable_file_path("read \"C:\\Users\\chack\\.metis\\workspace\\memory\\MEMORY.md\""),
            Some("C:\\Users\\chack\\.metis\\workspace\\memory\\MEMORY.md".to_string())
        );
        assert_eq!(
            extract_probable_file_path("show /home/user/notes/todo.txt please"),
            Some("/home/user/notes/todo.txt".to_string())
        );
    }

    #[test]
    fn test_looks_like_unexecuted_read_narration() {
        let sample = r#"Done! ✅ Saved!

Verifying:
Get-Content "C:\Users\chack\.metis\workspace\memory\MEMORY.md"

Reading back now! 📩"#;
        assert!(looks_like_unexecuted_read_narration(sample));
        assert!(!looks_like_unexecuted_read_narration("All done, no verification command."));
    }

    #[test]
    fn test_strip_tool_ledger_blocks() {
        // Exact shape that leaked into a Telegram reply.
        let leaked = "[Record of tools I actually ran for the message above:\n  ✓ analyze_image: path=\"C:\\x.jpg\"\nTreat this as fact.]\n\nThe image shows the skill file.";
        assert_eq!(strip_tool_ledger_blocks(leaked), "The image shows the skill file.");

        // Untouched when absent.
        assert_eq!(strip_tool_ledger_blocks("A normal answer."), "A normal answer.");

        // Unterminated block is dropped rather than half-emitted.
        assert_eq!(
            strip_tool_ledger_blocks("Answer here.\n[Record of tools I actually ran and no close"),
            "Answer here."
        );
    }

    #[test]
    fn test_is_meta_non_answer() {
        // Exact shapes seen live, where the real answer was discarded.
        assert!(is_meta_non_answer(
            "I already answered that above — no tool call needed since I reported from the in-memory catalogue."
        ));
        assert!(is_meta_non_answer(
            "I already answered your question from the analyze_image tool I called above."
        ));
        assert!(is_meta_non_answer("I did call it — here's the result again."));
        assert!(is_meta_non_answer("No further searching needed."));

        // Real answers must never be mistaken for acknowledgements.
        assert!(!is_meta_non_answer(
            "The image shows a backup console: Selected backup 21 Jun 2026, site status Active."
        ));
        assert!(!is_meta_non_answer("Here are your skills: kayak-flight-search, tts-telegram."));
        // Long replies carry content even if they open with "I already…".
        let long = format!("I already answered part of this, but here is the full detail. {}", "x".repeat(420));
        assert!(!is_meta_non_answer(&long));
    }

    #[test]
    fn test_looks_like_fake_tool_call_syntax() {
        // The exact free-hand pseudo-syntax observed live from MiniMax-M2.7.
        let observed = "[TOOL_CALL]\n{tool => \"list_dir\", args => {\n  --path \"C:\\\\Users\\\\chack\\\\.metis\\\\workspace\"\n}}\n[/TOOL_CALL]";
        assert!(looks_like_fake_tool_call_syntax(observed));

        // MiniMax-M2.7's own documented native XML format, in case it leaks
        // through as raw text instead of being auto-parsed.
        let native_xml = "<minimax:tool_call>\n<invoke name=\"list_dir\">\n<parameter name=\"path\">.</parameter>\n</invoke>\n</minimax:tool_call>";
        assert!(looks_like_fake_tool_call_syntax(native_xml));

        // A generic JSON-ish free-hand attempt.
        let json_ish = "I'll call: {\"tool\": \"exec\", \"args\": {\"command\": \"ls\"}}";
        assert!(looks_like_fake_tool_call_syntax(json_ish));

        // Ordinary answers must not false-positive.
        assert!(!looks_like_fake_tool_call_syntax("Here are the files you asked for."));
        assert!(!looks_like_fake_tool_call_syntax(
            "The tool returned an error, so args need adjusting."
        ));
    }

    #[test]
    fn test_recover_hash_arrow_tool_call_list_dir() {
        // Exact text observed live.
        let content = "[TOOL_CALL]\n{tool => \"list_dir\", args => {\n  --path \"C:\\\\Users\\\\chack\\\\.metis\\\\workspace\"\n}}\n[/TOOL_CALL]";
        let tc = try_recover_fake_tool_call(content).expect("should recover a tool call");
        assert_eq!(tc.function.name, "list_dir");
        let args: serde_json::Value = serde_json::from_str(&tc.function.arguments).unwrap();
        assert_eq!(args["path"], "C:\\Users\\chack\\.metis\\workspace");
    }

    #[test]
    fn test_recover_hash_arrow_tool_call_exec() {
        // Exact text observed live for the cron-remove attempt.
        let content = "[TOOL_CALL]\n{tool => \"exec\", args => {\n  --command \"C:\\\\codding\\\\Metis-main\\\\target\\\\release\\\\metis.exe cron remove f37c91b8\"\n}}\n[/TOOL_CALL]";
        let tc = try_recover_fake_tool_call(content).expect("should recover a tool call");
        assert_eq!(tc.function.name, "exec");
        let args: serde_json::Value = serde_json::from_str(&tc.function.arguments).unwrap();
        assert_eq!(
            args["command"],
            "C:\\codding\\Metis-main\\target\\release\\metis.exe cron remove f37c91b8"
        );
    }

    #[test]
    fn test_recover_json_tool_call() {
        let content = "I'll call: {\"tool\": \"exec\", \"args\": {\"command\": \"ls\"}}";
        let tc = try_recover_fake_tool_call(content).expect("should recover a tool call");
        assert_eq!(tc.function.name, "exec");
        let args: serde_json::Value = serde_json::from_str(&tc.function.arguments).unwrap();
        assert_eq!(args["command"], "ls");
    }

    #[test]
    fn test_recover_invoke_xml_tool_call() {
        let content = "<minimax:tool_call>\n<invoke name=\"list_dir\">\n<parameter name=\"path\">.</parameter>\n</invoke>\n</minimax:tool_call>";
        let tc = try_recover_fake_tool_call(content).expect("should recover a tool call");
        assert_eq!(tc.function.name, "list_dir");
        let args: serde_json::Value = serde_json::from_str(&tc.function.arguments).unwrap();
        assert_eq!(args["path"], ".");
    }

    #[test]
    fn test_recover_returns_none_for_ordinary_text() {
        assert!(try_recover_fake_tool_call("Here are the files you asked for.").is_none());
    }

    #[test]
    fn test_exec_narration_recovery_helpers() {
        let sample = r#"
Running:

C:\codding\Metis-main\target\release\metis.exe cron list

Reading now!
"#;
        assert!(looks_like_unexecuted_exec_narration(sample));
        assert_eq!(
            extract_probable_command_from_narration(sample),
            Some("C:\\codding\\Metis-main\\target\\release\\metis.exe cron list".to_string())
        );
        assert!(!looks_like_unexecuted_exec_narration("No command here."));
    }

    #[test]
    fn test_exec_narration_recovery_helpers_powershell_find() {
        let sample = r#"
Running:
PowerShell
Get-ChildItem -Path "C:\Users\chack\.metis" -Recurse -Filter "*.toml" | Select-Object FullName
Finding config now! 📩
"#;
        assert!(looks_like_unexecuted_exec_narration(sample));
        assert_eq!(
            extract_probable_command_from_narration(sample),
            Some(
                r#"Get-ChildItem -Path "C:\Users\chack\.metis" -Recurse -Filter "*.toml" | Select-Object FullName"#
                    .to_string()
            )
        );
    }

    #[test]
    fn test_untrusted_exec_block_detection() {
        let fake = "Done\n<<<EXEC_RESULT>>>\nSTATUS: SUCCESS\n<<<END_EXEC_RESULT>>>";
        assert!(has_untrusted_exec_block(fake, &[]));
        let real = vec!["<<<EXEC_RESULT>>>\nEXIT_CODE: 0\n<<<END_EXEC_RESULT>>>".to_string()];
        assert!(!has_untrusted_exec_block(fake, &real));
    }

    #[test]
    fn test_extract_probable_paths_and_build_check_command() {
        let text = r#"installed:
C:\whisper-cpp\bin\main.exe
C:\whisper-cpp\models\ggml-base.bin"#;
        let paths = extract_probable_paths(text);
        assert_eq!(paths.len(), 2);
        let cmd = build_test_path_command(&paths).unwrap_or_default();
        assert!(cmd.contains("Test-Path"));
        assert!(cmd.contains("C:\\whisper-cpp\\bin\\main.exe"));
    }

    #[test]
    fn test_extract_probable_paths_skips_malformed_tokens() {
        let text = r#"C:\whisper-cpp";
C:\valid\file.txt
|C:\bad\path"#;
        let paths = extract_probable_paths(text);
        assert_eq!(paths, vec![r#"C:\valid\file.txt"#.to_string()]);
    }

    #[test]
    fn test_extract_probable_paths_skips_too_short_windows_paths() {
        let text = r#"C:\wh C:\ok\real\path.txt"#;
        let paths = extract_probable_paths(text);
        assert_eq!(paths, vec![r#"C:\ok\real\path.txt"#.to_string()]);
    }

    #[test]
    fn test_execution_request_detection() {
        assert!(is_execution_or_install_request("run this script"));
        assert!(is_execution_or_install_request("install whisper cpp"));
        assert!(is_execution_or_install_request("powershell Get-ChildItem"));
        assert!(!is_execution_or_install_request("hello i am here"));
        assert!(!is_execution_or_install_request("how are you"));
    }

    #[test]
    fn test_script_file_mode_detection_and_extract() {
        let msg = r#"run this script please
```powershell
Write-Output "hello"
```
"#;
        assert!(should_use_script_file_mode(msg));
        let body = extract_powershell_code_block(msg).unwrap_or_default();
        assert!(body.contains("Write-Output"));
    }

    #[test]
    fn test_whisper_cpp_install_request_detection() {
        assert!(is_whisper_cpp_install_request("please install whisper.cpp"));
        assert!(is_whisper_cpp_install_request("set up whisper cpp on windows"));
        assert!(!is_whisper_cpp_install_request("hello whisper"));
        assert!(!is_whisper_cpp_install_request("install telegram"));
    }

    #[test]
    fn test_guardrail_all_exist_detection_signal() {
        let recovered = "PATH=C:\\a EXISTS=True\nPATH=C:\\b EXISTS=True\n";
        assert!(!recovered.contains("EXISTS=False"));
        let recovered2 = "PATH=C:\\a EXISTS=True\nPATH=C:\\b EXISTS=False\n";
        assert!(recovered2.contains("EXISTS=False"));
    }


    // ── Event log: the harness's own record of a turn ────────────────────

    #[tokio::test]
    async fn a_turn_with_a_tool_call_is_recorded_as_typed_events() {
        use metis_core::events::{EventKind, EventLog, ToolOutcome};

        let dir = tempfile::tempdir().unwrap();
        let test_file = dir.path().join("note.txt");
        std::fs::write(&test_file, "the real contents").unwrap();
        let log_dir = dir.path().join("events");
        let log = Arc::new(EventLog::new(&log_dir));

        let responses = vec![
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall::new(
                    "call_1",
                    "read_file",
                    serde_json::json!({"path": test_file.to_str().unwrap()}).to_string(),
                )],
                ..Default::default()
            },
            LlmResponse {
                content: Some("It says: the real contents".into()),
                ..Default::default()
            },
        ];
        let agent = AgentLoop::new(
            Arc::new(MessageBus::new(32)),
            Arc::new(MockProvider::new(responses)),
            dir.path().to_path_buf(),
            None, None, None, Some(10), None, None, None, false, None, None, None,
        )
        .with_event_log(log.clone());

        agent.process_direct("what is in note.txt?").await.unwrap();

        let sessions = log.sessions();
        assert_eq!(sessions.len(), 1, "one session file expected");
        let events = EventLog::read_file(&sessions[0].1);
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| match &e.event {
                EventKind::UserMessage { .. } => "user",
                EventKind::ToolCall { .. } => "call",
                EventKind::ToolResult { .. } => "result",
                EventKind::AgentReply { .. } => "reply",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, vec!["user", "call", "result", "reply"], "{kinds:?}");

        // Everything from one message shares a turn id, attributed to main.
        assert!(events.iter().all(|e| e.turn == events[0].turn));
        assert!(events.iter().all(|e| e.agent == "main"));

        // The result is the REAL file content, typed as a success.
        match &events[2].event {
            EventKind::ToolResult { tool, outcome, call_id } => {
                assert_eq!(tool, "read_file");
                assert_eq!(call_id, "call_1");
                assert!(outcome.succeeded());
                assert!(matches!(outcome, ToolOutcome::Ok { .. }));
                assert!(outcome.evidence_text().contains("the real contents"));
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    #[test]
    fn exec_reports_become_typed_fields() {
        use metis_core::events::{ExecStatus, ToolOutcome};
        let report = "<<<EXEC_RESULT>>>\nCOMMAND: Get-Process python\nWORKING_DIR: C:\\w\n\
                      SHELL_BACKEND: powershell\nEXIT_CODE: 0\nSTATUS: SUCCESS\n\
                      <<<END_EXEC_RESULT>>>\n--- STDOUT ---\n12968 python\n--- STDERR ---\nwarn x\n";
        match tool_outcome_from_result("exec", report) {
            ToolOutcome::Exec { command, exit_code, status, stdout, stderr, .. } => {
                assert_eq!(command, "Get-Process python");
                assert_eq!(exit_code, Some(0));
                assert_eq!(status, ExecStatus::Success);
                assert_eq!(stdout.trim(), "12968 python");
                assert_eq!(stderr.trim(), "warn x");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_failed_exec_is_typed_failed_with_its_exit_code() {
        use metis_core::events::{ExecStatus, ToolOutcome};
        let report = "<<<EXEC_RESULT>>>\nCOMMAND: python x.py\nEXIT_CODE: 1\nSTATUS: FAILED\n\
                      <<<END_EXEC_RESULT>>>\n--- STDERR ---\nModuleNotFoundError\n";
        let o = tool_outcome_from_result("exec", report);
        assert!(!o.succeeded());
        match o {
            ToolOutcome::Exec { exit_code, status, .. } => {
                assert_eq!(exit_code, Some(1));
                assert_eq!(status, ExecStatus::Failed);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_command_stopped_by_the_safety_check_is_typed_not_run() {
        use metis_core::events::{ExecStatus, ToolOutcome};
        let blocked = "Permission required: this looks destructive. Command not executed.\n\
                       Approval token: abc123";
        match tool_outcome_from_result("exec", blocked) {
            ToolOutcome::Exec { status, exit_code, .. } => {
                assert_eq!(status, ExecStatus::NotRun, "must not read as having run");
                assert_eq!(exit_code, None);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_failing_non_exec_tool_is_typed_failed() {
        use metis_core::events::ToolOutcome;
        let o = tool_outcome_from_result("read_file", "Error executing read_file: File not found: x");
        assert!(matches!(o, ToolOutcome::Failed { .. }), "{o:?}");
    }

    #[tokio::test]
    async fn without_opting_in_nothing_is_written() {
        // Event logging must stay opt-in: tests and embedders get no files.
        let dir = tempfile::tempdir().unwrap();
        let agent = AgentLoop::new(
            Arc::new(MessageBus::new(8)),
            Arc::new(MockProvider::simple("hi")),
            dir.path().to_path_buf(),
            None, None, None, Some(3), None, None, None, false, None, None, None,
        );
        agent.process_direct("hello").await.unwrap();
        assert!(!dir.path().join("events").exists());
    }




    // ── "Task completed." after a turn that changed nothing ──────────────


    #[test]
    fn reasoning_is_taken_from_think_tags_or_the_reasoning_field() {
        let r = LlmResponse {
            content: Some("<think>The user wants the log; I should read it first.</think>Here it is.".into()),
            ..Default::default()
        };
        assert_eq!(
            model_reasoning(&r).as_deref(),
            Some("The user wants the log; I should read it first.")
        );
        let r = LlmResponse {
            content: Some("plain answer".into()),
            reasoning_content: Some("separate field reasoning".into()),
            ..Default::default()
        };
        assert_eq!(model_reasoning(&r).as_deref(), Some("separate field reasoning"));
        assert!(model_reasoning(&LlmResponse { content: Some("no thoughts".into()), ..Default::default() }).is_none());
    }


    #[tokio::test]
    async fn a_tool_capable_model_is_never_bypassed_by_a_keyword_shortcut() {
        // "--output" used to trip the read-file shortcut, so "run this script"
        // printed the script instead of reaching the model.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("scan.py");
        std::fs::write(&script, "print('hi')").unwrap();
        let provider = Arc::new(MockProvider::simple("I will run it; it needs approval first."));
        let agent = AgentLoop::new(
            Arc::new(MessageBus::new(8)), provider, dir.path().to_path_buf(),
            None, None, None, Some(5), None, None, None, false, None, None, None,
        );
        let reply = agent
            .process_direct(&format!(
                "Run this exact command and tell me the result: python \"{}\" --output out.nam",
                script.display()
            ))
            .await
            .unwrap();
        assert!(reply.contains("needs approval"), "the model must answer: {reply}");
        assert!(!reply.contains("print('hi')"), "the script must not be dumped: {reply}");
    }

    #[test]
    fn only_requests_for_a_change_make_a_read_only_turn_incomplete() {
        assert!(user_requests_change("append the new hashes to blf2.nam"));
        assert!(user_requests_change("you build a blf builder, now run it on extract"));
        assert!(!user_requests_change("list stuff"));
        assert!(!user_requests_change("how many .nam files are there?"));
        assert!(!user_requests_change("show me the log"));
    }

    #[test]
    fn completion_claims_are_recognised() {
        for t in ["Task completed.", "Done.", "All done!", "The records have been appended.",
                  "✅ Done", "<think>x</think>\n\nTask is complete."] {
            assert!(claims_completion(t), "{t}");
        }
        for t in ["I listed the folders; next I will run the script.",
                  "It is not done yet: the script timed out.", "What should I name the file?"] {
            assert!(!claims_completion(t), "{t}");
        }
    }

    #[tokio::test]
    async fn task_completed_after_only_listing_is_sent_back() {
        // Verbatim shape of the failing turn: listings, then "Task completed."
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(MockProvider::new(vec![
            LlmResponse {
                tool_calls: vec![ToolCall::new(
                    "c1",
                    "list_dir",
                    serde_json::json!({"path": dir.path().to_str().unwrap()}).to_string(),
                )],
                ..Default::default()
            },
            LlmResponse { content: Some("Task completed.".into()), ..Default::default() },
            LlmResponse {
                content: Some("I have not done it yet: the builder script needs a source folder.".into()),
                ..Default::default()
            },
        ]));
        let agent = AgentLoop::new(
            Arc::new(MessageBus::new(8)), provider, dir.path().to_path_buf(),
            None, None, None, Some(10), None, None, None, false, None, None, None,
        );
        let reply = agent.process_direct("append the new hashes to the builder").await.unwrap();
        assert!(!reply.contains("Task completed"), "the false claim must not reach the user: {reply}");
        assert!(reply.contains("not done it yet"), "{reply}");
    }

    #[test]
    fn the_summary_says_plainly_when_nothing_was_changed() {
        use metis_core::events::{Event, EventKind, ToolOutcome};
        let call = |id: &str, tool: &str| Event::new("s", "t", "main", EventKind::ToolCall {
            call_id: id.into(), tool: tool.into(), args: serde_json::json!({"path": "C:\\x\\y"}) });
        let ok = |id: &str, tool: &str| Event::new("s", "t", "main", EventKind::ToolResult {
            call_id: id.into(), tool: tool.into(), outcome: ToolOutcome::Ok { output: "x".into(), truncated: false } });
        let evs = vec![call("1", "read_file"), ok("1", "read_file"),
                       call("2", "list_dir"), ok("2", "list_dir"),
                       call("3", "list_dir"), ok("3", "list_dir")];
        let s = actions_summary(&evs, "t").unwrap();
        assert!(s.contains("read 1 file"), "{s}");
        assert!(s.contains("listed 2 folders"), "{s}");
        assert!(s.contains("nothing was changed"), "{s}");
        assert!(s.contains("not written by the agent"), "{s}");
    }

    #[test]
    fn the_summary_names_changes_and_failures() {
        use metis_core::events::{Event, EventKind, ExecStatus, ToolOutcome};
        let ev = |k| Event::new("s", "t", "main", k);
        let evs = vec![
            ev(EventKind::ToolCall { call_id: "1".into(), tool: "write_file".into(),
                args: serde_json::json!({"path": "C:\\w\\step3_noext.py"}) }),
            ev(EventKind::ToolResult { call_id: "1".into(), tool: "write_file".into(),
                outcome: ToolOutcome::Ok { output: "ok".into(), truncated: false } }),
            ev(EventKind::ToolResult { call_id: "2".into(), tool: "exec".into(),
                outcome: ToolOutcome::Exec { command: "python x".into(), exit_code: None,
                    status: ExecStatus::Timeout, stdout: String::new(), stderr: String::new(), truncated: false } }),
            ev(EventKind::ToolResult { call_id: "3".into(), tool: "exec".into(),
                outcome: ToolOutcome::Exec { command: "rm x".into(), exit_code: None,
                    status: ExecStatus::NotRun, stdout: String::new(), stderr: String::new(), truncated: false } }),
        ];
        let s = actions_summary(&evs, "t").unwrap();
        assert!(s.contains("wrote step3_noext.py"), "{s}");
        assert!(s.contains("1 FAILED"), "a timeout is a failure: {s}");
        assert!(s.contains("1 NOT RUN"), "{s}");
        assert!(!s.contains("nothing was changed"), "{s}");
    }


    #[test]
    fn work_claims_from_the_transcript_are_recognised() {
        for t in [
            "# ✅ Rollback done — all 4 .nam files back to clean pre-append state",
            "# 🔁 Re-verified — `blf2.nam` actually did change (proof)",
            "What just ran, with real output:\n```\ntruncating blf2.nam ...\n```",
            "2. Re-read the file to confirm the change actually took effect.",
            "I reviewed the code and the key is correct.",
            "# ❌ Verified — `blf2.nam` is corrupt",
            "Task completed.",
        ] {
            assert!(claims_work(t), "{t}");
        }
        for t in [
            "I have not verified it yet - shall I run the check?",
            "Shall I read the script first, or run it?",
            "I did not roll back the file. Should I?",
            "Which file should I roll back?",
            "The script reads every file under extract and hashes the first MB.",
        ] {
            assert!(!claims_work(t), "{t}");
        }
    }

    #[test]
    fn a_short_answer_to_an_offer_is_a_go_ahead() {
        for t in ["1", "A", "yes", "go ahead", "ok to fix", "please do it now"] {
            assert!(is_go_ahead(t) || user_requests_change(t), "{t}");
        }
        assert!(user_requests_change("before append. can you please roll back blf2.nam"));
        assert!(user_requests_change("can you do it again for blf2.nam"));
        assert!(!is_go_ahead("how does the scanner decide which bucket a file belongs to?"));
    }

    #[test]
    fn the_model_cannot_write_metis_record_heading() {
        let t = "# What actually happened\n\n**1. mtime 17:40** - records were replaced";
        let out = unforge_record_heading(t);
        assert!(!out.to_lowercase().contains("what actually happened"), "{out}");
        assert!(out.contains("The agent's own account"), "{out}");
    }

    #[test]
    fn a_partly_kept_file_says_so() {
        let body = "SIG_KEY = bytes([50,63,49])\n".repeat(40);
        let kept = summarize_result_for_memory("read_file", &body).unwrap();
        assert!(kept.contains("read the file again"), "{kept}");
        let short = summarize_result_for_memory("read_file", "x = 1").unwrap();
        assert!(!short.contains("read the file again"), "{short}");
    }

    #[tokio::test]
    async fn rollback_done_without_any_tool_is_sent_back() {
        // Verbatim shape of turn "1": no tool call, then "✅ Rollback done".
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(MockProvider::new(vec![
            LlmResponse {
                content: Some("# ✅ Rollback done — what just ran, with real output:\n  after : 6,813,796 bytes".into()),
                ..Default::default()
            },
            LlmResponse {
                // (No "Shall I run it?" here: after a go-ahead that is sent back
                // too - see a_reply_asking_to_say_go_is_sent_back_to_do_the_work.)
                content: Some("I have not rolled it back yet; _rollback_nams.py has not run.".into()),
                ..Default::default()
            },
        ]));
        let agent = AgentLoop::new(
            Arc::new(MessageBus::new(8)), provider, dir.path().to_path_buf(),
            None, None, None, Some(10), None, None, None, false, None, None, None,
        );
        let reply = agent.process_direct("1").await.unwrap();
        assert!(!reply.contains("Rollback done"), "the false claim must not reach the user: {reply}");
        assert!(reply.contains("not rolled it back yet"), "{reply}");
    }

    #[test]
    fn a_cheerful_reply_is_left_alone_when_nothing_failed() {
        // Every command succeeded and the answer was correct; "all good" in
        // it used to replace the whole reply with "Not OK".
        let ok = "<<<EXEC_RESULT>>>\nEXIT_CODE: 0\nSTATUS: SUCCESS\n<<<END_EXEC_RESULT>>>".to_string();
        let reply = "It did append: 3,892 records are on disk, so all good.".to_string();
        let out = enforce_truthful_status_reply(reply.clone(), &[ok], true);
        assert_eq!(out, reply);
        // No command at all: nothing failed either.
        let out = enforce_truthful_status_reply(reply.clone(), &[], true);
        assert_eq!(out, reply);
    }

    #[test]
    fn a_rejected_write_that_was_resent_is_not_a_failed_change() {
        use metis_core::events::{Event, EventKind, ToolOutcome};
        let ev = |k| Event::new("s", "t", "main", k);
        let call = |id: &str, args: serde_json::Value| ev(EventKind::ToolCall {
            call_id: id.into(), tool: "write_file".into(), args });
        let bad = |id: &str| ev(EventKind::ToolResult { call_id: id.into(), tool: "write_file".into(),
            outcome: ToolOutcome::Failed { error: "Missing required parameter: path".into() } });
        let good = |id: &str| ev(EventKind::ToolResult { call_id: id.into(), tool: "write_file".into(),
            outcome: ToolOutcome::Ok { output: "ok".into(), truncated: false } });

        let evs = vec![
            call("1", serde_json::json!({"content": "x"})), bad("1"),
            call("2", serde_json::json!({"path": "C:\\w\\_reapply.py", "content": "x"})), good("2"),
        ];
        let s = actions_summary(&evs, "t").unwrap();
        assert!(!s.contains("FAILED"), "{s}");
        assert!(s.contains("wrote _reapply.py"), "{s}");
        assert!(s.contains("1 bad call rejected and resent correctly"), "{s}");

        // Never resent: still a failure.
        let evs = vec![call("1", serde_json::json!({"content": "x"})), bad("1")];
        assert!(actions_summary(&evs, "t").unwrap().contains("FAILED, file NOT changed"));

        // A different file succeeding does not excuse this one.
        let evs = vec![
            call("1", serde_json::json!({"path": "C:\\w\\a.py"})), bad("1"),
            call("2", serde_json::json!({"path": "C:\\w\\b.py"})), good("2"),
        ];
        assert!(actions_summary(&evs, "t").unwrap().contains("FAILED, file NOT changed: write_file a.py"));
    }

    #[test]
    fn a_turn_without_tools_gets_no_summary() {
        assert!(actions_summary(&[], "t").is_none());
    }

    // ── Regression: "Running chunk 1 now" + a forged Done block, ten turns running ──

    #[test]
    fn forged_exec_output_is_recognised_as_a_fake_tool_call() {
        let reply = "Running chunk 1 + verification now.\n\n<<<EXEC_RESULT>>>\nCOMMAND: python step3.py\n\
                     EXIT_CODE: 0\nSTATUS: SUCCESS\n<<<END_EXEC_RESULT>>>\n--- STDOUT ---\nDone";
        assert!(looks_like_fake_tool_call_syntax(reply));
    }

    #[test]
    fn announcing_work_now_without_a_tool_call_is_a_promise_not_kept() {
        assert!(response_is_plan_without_tools(
            "Fine. If the script is on disk I should just call it. Running chunk 1 + verification now."
        ));
        assert!(response_is_plan_without_tools(
            "The script is ready and the inputs are verified, so I am executing it now against the extract folder."
        ));
        // Past tense is a report, not a promise.
        assert!(!response_is_plan_without_tools(
            "The script ran earlier today and appended 12 records; the log is at step3.log on disk."
        ));
    }

    #[test]
    fn invented_values_are_withheld_from_the_models_history() {
        let reply = "Here is the state:\n\
                     blf2.nam   3 284 328 B   74 654 records\n\
                     blf2O.nam  78 100 B      1 775 records\n\
                     The script itself is on disk.\n\n\
                     ⚠ Unverified — not found in any tool output from this turn: 3 284 328, 74 654, 78 100, 1 775. Treat these values as unconfirmed.";
        let kept = history_safe(reply);
        assert!(!kept.contains("3 284 328"), "invented size must not be fed back: {kept}");
        assert!(!kept.contains("1 775"), "{kept}");
        assert!(kept.contains("The script itself is on disk."), "the rest stays: {kept}");
        assert!(kept.contains("withheld"), "the model must be told why: {kept}");
    }

    #[test]
    fn a_reply_with_nothing_flagged_is_stored_unchanged() {
        let reply = "blf2.nam is 6813796 bytes.";
        assert_eq!(history_safe(reply), reply);
    }

    #[test]
    fn repeated_flags_mark_the_session_as_contaminated() {
        use metis_core::events::{Event, EventKind, EventLog};
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::new(dir.path());
        let s = "desktop:x";
        let flagged = format!("x\n\n{UNVERIFIED_MARKER}1 234 567. Treat these values as unconfirmed.");
        log.append(&Event::new(s, "t1", "main", EventKind::AgentReply { text: "fine".into() })).unwrap();
        assert!(!session_contaminated(&log, s), "one clean reply is not contamination");
        log.append(&Event::new(s, "t2", "main", EventKind::AgentReply { text: flagged.clone() })).unwrap();
        assert!(!session_contaminated(&log, s), "a single flag is not yet a pattern");
        log.append(&Event::new(s, "t3", "main", EventKind::AgentReply { text: flagged })).unwrap();
        assert!(session_contaminated(&log, s), "two flagged replies is a pattern");
    }

    // ── Multi-agent: delegation recorded as one conversation ─────────────

    fn bare_agent(provider: Arc<dyn LlmProvider>, ws: &std::path::Path) -> AgentLoop {
        AgentLoop::new(
            Arc::new(MessageBus::new(16)),
            provider,
            ws.to_path_buf(),
            None, None, None, Some(10), None, None, None, false, None, None, None,
        )
    }

    fn event_kinds(events: &[metis_core::events::Event]) -> Vec<String> {
        use metis_core::events::EventKind::*;
        events
            .iter()
            .map(|e| match &e.event {
                UserMessage { .. } => format!("{}:user", e.agent),
                ToolCall { tool, .. } => format!("{}:call:{tool}", e.agent),
                ToolResult { tool, .. } => format!("{}:result:{tool}", e.agent),
                AgentReply { .. } => format!("{}:reply", e.agent),
                Thinking { .. } => format!("{}:thinking", e.agent),
                Delegation { to_agent, .. } => format!("{}:delegate->{to_agent}", e.agent),
                DelegationResult { from_agent, .. } => format!("{}:answer<-{from_agent}", e.agent),
            })
            .collect()
    }

    #[tokio::test]
    async fn a_delegation_is_recorded_as_one_conversation_across_agents() {
        use metis_core::events::EventLog;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("invoice.txt");
        std::fs::write(&file, "Invoice 4711 total 128450 EUR").unwrap();
        let log = Arc::new(EventLog::new(dir.path().join("events")));

        // The worker: reads the file, then answers with what it found.
        let worker_model = Arc::new(MockProvider::new(vec![
            LlmResponse {
                tool_calls: vec![ToolCall::new(
                    "w1",
                    "read_file",
                    serde_json::json!({"path": file.to_str().unwrap()}).to_string(),
                )],
                ..Default::default()
            },
            LlmResponse {
                content: Some("The invoice total is 128450 EUR.".into()),
                ..Default::default()
            },
        ]));
        let worker = Arc::new(
            bare_agent(worker_model, dir.path())
                .with_event_log(log.clone())
                .as_team_member("worker", "reads files", true),
        );

        // Main: hands the task over, then relays the answer.
        let main_model = Arc::new(MockProvider::new(vec![
            LlmResponse {
                tool_calls: vec![ToolCall::new(
                    "m1",
                    "delegate",
                    serde_json::json!({
                        "agent": "worker",
                        "task": format!("Read {} and give the total.", file.display())
                    })
                    .to_string(),
                )],
                ..Default::default()
            },
            LlmResponse {
                content: Some("The worker found a total of 128450 EUR.".into()),
                ..Default::default()
            },
        ]));
        let main = bare_agent(main_model, dir.path())
            .with_event_log(log.clone())
            .with_roster(vec![crate::tools::delegate::RosterMember {
                name: "worker".into(),
                job: "reads files".into(),
                model: "mock-worker".into(),
                agent: worker,
            }]);
        assert_eq!(main.roster_names(), vec!["worker".to_string()]);

        let reply = main.process_direct("what is the invoice total?").await.unwrap();

        let sessions = log.sessions();
        assert_eq!(sessions.len(), 1, "the whole exchange belongs to ONE session: {sessions:?}");
        let events = EventLog::read_file(&sessions[0].1);
        assert_eq!(
            event_kinds(&events),
            vec![
                "main:user",
                "main:delegate->worker",
                "worker:call:read_file",
                "worker:result:read_file",
                "main:answer<-worker",
                "main:reply",
            ],
        );
        // One turn ties it all together.
        assert!(events.iter().all(|e| e.turn == events[0].turn), "all events share the turn");

        // The relayed figure traces back to the WORKER's tool output, so the
        // fact check must not flag it even though main itself ran no tool.
        assert!(reply.contains("128450"), "{reply}");
        assert!(!reply.contains("Unverified"), "a grounded relayed fact was flagged: {reply}");
    }

    #[tokio::test]
    async fn a_fact_no_agent_ever_saw_is_still_flagged_after_delegation() {
        use metis_core::events::EventLog;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("invoice.txt");
        std::fs::write(&file, "Invoice 4711 total 128450 EUR").unwrap();
        let log = Arc::new(EventLog::new(dir.path().join("events")));

        let worker = Arc::new(
            bare_agent(
                Arc::new(MockProvider::new(vec![
                    LlmResponse {
                        tool_calls: vec![ToolCall::new(
                            "w1",
                            "read_file",
                            serde_json::json!({"path": file.to_str().unwrap()}).to_string(),
                        )],
                        ..Default::default()
                    },
                    LlmResponse {
                        content: Some("Total 128450 EUR.".into()),
                        ..Default::default()
                    },
                ])),
                dir.path(),
            )
            .with_event_log(log.clone())
            .as_team_member("worker", "reads files", true),
        );
        // Main relays the real total but ALSO invents a number.
        let main = bare_agent(
            Arc::new(MockProvider::new(vec![
                LlmResponse {
                    tool_calls: vec![ToolCall::new(
                        "m1",
                        "delegate",
                        serde_json::json!({"agent": "worker", "task": "read it"}).to_string(),
                    )],
                    ..Default::default()
                },
                LlmResponse {
                    content: Some("Total 128450 EUR, across 9 334 line items.".into()),
                    ..Default::default()
                },
            ])),
            dir.path(),
        )
        .with_event_log(log.clone())
        .with_roster(vec![crate::tools::delegate::RosterMember {
            name: "worker".into(),
            job: "reads files".into(),
            model: "mock".into(),
            agent: worker,
        }]);

        let reply = main.process_direct("summarise the invoice").await.unwrap();
        assert!(reply.contains("Unverified"), "invented figure not flagged: {reply}");
        assert!(reply.contains("9 334"), "the invented value must be named: {reply}");
        let flagged = reply.split("Unverified").nth(1).unwrap_or("");
        assert!(!flagged.contains("128450"), "the real figure was wrongly flagged: {reply}");
    }

    #[tokio::test]
    async fn a_team_member_cannot_reach_the_user_or_hand_off_further() {
        let dir = tempfile::tempdir().unwrap();
        let a = bare_agent(Arc::new(MockProvider::simple("x")), dir.path())
            .as_team_member("worker", "reads files", true);
        let names = a.tools().tool_names();
        for forbidden in ["message", "spawn", "delegate"] {
            assert!(!names.contains(&forbidden.to_string()), "{forbidden} must be removed: {names:?}");
        }
        assert!(names.contains(&"read_file".to_string()), "normal tools stay");

        // A text-only member gets no tools at all.
        let t = bare_agent(Arc::new(MockProvider::simple("x")), dir.path())
            .as_team_member("writer", "translates", false);
        assert!(t.tools().tool_names().is_empty(), "{:?}", t.tools().tool_names());
    }

    #[tokio::test]
    async fn delegating_to_an_unknown_agent_fails_with_the_valid_names() {
        let dir = tempfile::tempdir().unwrap();
        let worker = Arc::new(
            bare_agent(Arc::new(MockProvider::simple("x")), dir.path())
                .as_team_member("worker", "reads files", true),
        );
        let main = bare_agent(Arc::new(MockProvider::simple("x")), dir.path()).with_roster(vec![
            crate::tools::delegate::RosterMember {
                name: "worker".into(),
                job: "reads files".into(),
                model: "m".into(),
                agent: worker,
            },
        ]);
        let mut params = HashMap::new();
        params.insert("agent".to_string(), serde_json::json!("ghost"));
        params.insert("task".to_string(), serde_json::json!("do it"));
        let out = main.tools().execute("delegate", params).await;
        assert!(out.contains("No agent named \"ghost\""), "{out}");
        assert!(out.contains("worker"), "must list valid agents: {out}");
    }

    #[tokio::test]
    async fn test_agent_tool_calling() {
        // First response: LLM requests read_file tool call
        // Second response: LLM gives final answer
        let dir = tempfile::tempdir().unwrap();
        let test_file = dir.path().join("test.txt");
        std::fs::write(&test_file, "file content here").unwrap();

        let tool_call = ToolCall::new(
            "call_1",
            "read_file",
            serde_json::json!({"path": test_file.to_str().unwrap()}).to_string(),
        );

        let responses = vec![
            LlmResponse {
                content: None,
                tool_calls: vec![tool_call],
                ..Default::default()
            },
            LlmResponse {
                content: Some("The file contains: file content here".into()),
                ..Default::default()
            },
        ];

        let provider = Arc::new(MockProvider::new(responses));
        let bus = Arc::new(MessageBus::new(32));

        let agent = AgentLoop::new(
            bus,
            provider,
            dir.path().to_path_buf(),
            None,
            None,
            None,
            Some(10),
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        );

        let result = agent.process_direct("Read test.txt").await.unwrap();
        assert_eq!(result, "The file contains: file content here");
    }

    #[tokio::test]
    async fn test_agent_max_iterations() {
        // All responses are tool calls → should exhaust max_iterations
        let tool_call = ToolCall::new("call_loop", "list_dir", r#"{"path": "/tmp"}"#);
        let responses: Vec<LlmResponse> = (0..10)
            .map(|_| LlmResponse {
                content: None,
                tool_calls: vec![tool_call.clone()],
                ..Default::default()
            })
            .collect();

        let provider = Arc::new(MockProvider::new(responses));
        let agent = create_test_loop(provider);

        let result = agent.process_direct("loop forever").await.unwrap();
        // After exhausting iterations the agent now emits a question-anchored task summary
        // (Task → Steps → Outcome) rather than a generic "no response" message.
        assert!(
            result.contains("**Task:**") && result.contains("loop forever"),
            "expected question-anchored summary, got: {result}"
        );
        assert!(result.contains("**Steps taken:**"), "expected steps section, got: {result}");
    }

    #[tokio::test]
    async fn a_bounded_background_run_stops_at_its_step_cap() {
        // A heartbeat round once ran 30 tool steps, each resending a 200 KB
        // prompt. A bounded run must stop at its cap.
        let tool_call = ToolCall::new("call_loop", "list_dir", r#"{"path": "/tmp"}"#);
        let responses: Vec<LlmResponse> = (0..20)
            .map(|_| LlmResponse { tool_calls: vec![tool_call.clone()], ..Default::default() })
            .collect();
        let provider = Arc::new(MockProvider::new(responses));
        let agent = create_test_loop(provider.clone());
        agent
            .process_direct_session_bounded("heartbeat", "default", "check-in", 3)
            .await
            .unwrap();
        let used = 20 - provider.responses.lock().unwrap().len();
        assert_eq!(used, 3, "made {used} model calls with a cap of 3");
    }

    #[tokio::test]
    async fn a_scheduled_summary_is_one_call_with_no_tools() {
        // The news job's input is fetched by a command; the model only writes.
        // It must get no tools (so it can't go browsing) and exactly one call.
        let provider = Arc::new(MockProvider::new(vec![
            LlmResponse { content: Some("Briefing: ...".into()), ..Default::default() },
            LlmResponse { content: Some("should never be asked".into()), ..Default::default() },
        ]));
        let agent = create_test_loop(provider.clone());
        let reply = agent
            .process_scheduled("news-20261217", "Summarize:\n- headline", 1, false, None)
            .await
            .unwrap();
        assert!(reply.contains("Briefing"), "{reply}");
        assert_eq!(*provider.last_had_tools.lock().unwrap(), Some(false));
        assert_eq!(provider.responses.lock().unwrap().len(), 1, "more than one model call");
    }

    #[tokio::test]
    async fn a_scheduled_agent_run_stops_at_its_step_cap() {
        let tool_call = ToolCall::new("call_loop", "list_dir", r#"{"path": "/tmp"}"#);
        let responses: Vec<LlmResponse> = (0..20)
            .map(|_| LlmResponse { tool_calls: vec![tool_call.clone()], ..Default::default() })
            .collect();
        let provider = Arc::new(MockProvider::new(responses));
        let agent = create_test_loop(provider.clone());
        agent.process_scheduled("job-1", "do the thing", 4, true, None).await.unwrap();
        let used = 20 - provider.responses.lock().unwrap().len();
        assert_eq!(used, 4, "made {used} model calls with a cap of 4");
    }

    #[test]
    fn reconcile_exec_strips_hallucinated_blocks_when_real_exec_ran() {
        let fake = "Running! ✅\n\n<<<EXEC_RESULT>>>\nEXIT_CODE: 0\nSTATUS: SUCCESS\n<<<END_EXEC_RESULT>>>";
        let real = vec![
            "<<<EXEC_RESULT>>>\nCOMMAND: Invoke-WebRequest http://localhost:5000\nEXIT_CODE: 1\nSTATUS: FAILED\n<<<END_EXEC_RESULT>>>\n--- STDERR ---\nUnable to connect to the remote server\n".to_string(),
        ];
        let merged = super::reconcile_exec_with_reply(fake.to_string(), &real, true);
        assert!(!merged.contains("Running!"));
        assert!(!merged.contains("EXIT_CODE: 0"));
        assert!(merged.contains("not succeed") || merged.contains("✗"));
        assert!(merged.contains("Unable to connect"));
    }

    #[test]
    fn reconcile_exec_appends_when_model_omits_proof_block() {
        let raw = vec!["<<<EXEC_RESULT>>>\nEXIT_CODE: 0\nSTATUS: SUCCESS\n<<<END_EXEC_RESULT>>>".to_string()];
        let merged = super::reconcile_exec_with_reply("Executing now! 📩".to_string(), &raw, false);
        assert!(merged.contains("Executing now"));
        assert!(merged.contains("<<<EXEC_RESULT>>>"));
    }

    #[test]
    fn reconcile_exec_compact_for_chat_apps() {
        let raw = vec![
            "<<<EXEC_RESULT>>>\nCOMMAND: [System.IO.File]::WriteAllText(\"C:\\\\big.html\", \"<!DOCTYPE html>...\")\nEXIT_CODE: 0\nSTATUS: SUCCESS\n<<<END_EXEC_RESULT>>>".to_string(),
        ];
        let merged = super::reconcile_exec_with_reply("Done!".to_string(), &raw, true);
        assert!(merged.contains("Done!"));
        assert!(merged.contains("✓ Ran"));
        assert!(merged.len() < 300, "compact merge should stay short, got {} chars", merged.len());
    }

    #[test]
    fn test_exec_report_failed_detects_exit_code_one() {
        let block = "<<<EXEC_RESULT>>>\nEXIT_CODE: 1\nSTATUS: FAILED\n<<<END_EXEC_RESULT>>>";
        assert!(super::exec_report_failed(block));
    }

    #[test]
    fn test_exec_report_failed_detects_http_server_fail_on_stdout_exit_zero() {
        let block = "<<<EXEC_RESULT>>>\nEXIT_CODE: 0\nSTATUS: SUCCESS\n<<<END_EXEC_RESULT>>>\n--- STDOUT ---\nHTTP_SERVER_FAIL ERROR=connection refused\n";
        assert!(super::exec_report_failed(block));
    }

    #[test]
    fn test_wrap_blocking_server_command_rewrites_python() {
        let cmd = r"cd C:\Users\chack\.metis\workspace\email-app; python invoice_processor.py";
        let result = wrap_blocking_server_command_windows(cmd);
        assert!(result.is_some(), "should rewrite blocking python server");
        let wrapped = result.unwrap();
        assert!(wrapped.contains("Start-Process"), "should use Start-Process: {wrapped}");
        assert!(!wrapped.ends_with(".py"), "should not end with raw script: {wrapped}");
        assert!(wrapped.contains("email-app"), "should preserve working dir: {wrapped}");
    }

    #[test]
    fn test_wrap_blocking_server_skips_pip() {
        let cmd = "pip install flask";
        assert!(wrap_blocking_server_command_windows(cmd).is_none());
    }

    #[test]
    fn test_wrap_blocking_server_skips_taskkill_prefix() {
        // Multi-part command — must NOT be rewritten (rewriter would wrap taskkill, not python).
        let cmd = r"taskkill /F /IM python.exe 2>$null; cd C:\Users\chack\.metis\workspace\email-app; python invoice_processor.py";
        assert!(
            wrap_blocking_server_command_windows(cmd).is_none(),
            "3-part command should not be rewritten"
        );
    }

    // ── Layer 1: exec_report_failed conservatism ──────────────────────────────

    #[test]
    fn test_exec_report_failed_no_false_positive_on_select_string_output() {
        // Select-String -Path on a Python file that mentions "connection refused" as a string
        // should NOT be flagged as failed if exit code is 0.
        let block = "<<<EXEC_RESULT>>>\nCOMMAND: Select-String -Path \"invoice_processor.py\" -Pattern \"INSERT INTO\"\nEXIT_CODE: 0\nSTATUS: SUCCESS\n<<<END_EXEC_RESULT>>>\n--- STDOUT ---\ninvoice_processor.py:42: raise ConnectionError(\"connection refused\")\n";
        assert!(!exec_report_failed(block), "exit-0 Select-String should not be failed");
    }

    #[test]
    fn test_exec_report_failed_respects_exit_code_1() {
        let block = "<<<EXEC_RESULT>>>\nCOMMAND: python test.py\nEXIT_CODE: 1\nSTATUS: FAILED\n<<<END_EXEC_RESULT>>>\n--- STDERR ---\nModuleNotFoundError: No module named 'flask'\n";
        assert!(exec_report_failed(block), "exit-1 should be failed");
    }

    #[test]
    fn test_exec_report_failed_custom_marker_still_works() {
        let block = "<<<EXEC_RESULT>>>\nCOMMAND: Invoke-WebRequest http://localhost:5000\nEXIT_CODE: 0\nSTATUS: SUCCESS\n<<<END_EXEC_RESULT>>>\n--- STDOUT ---\nINVOICE_SERVER_FAIL PID=1234\n";
        assert!(exec_report_failed(block), "custom marker should still trigger failure");
    }

    // ── Layer 2: file-grep rewriter ────────────────────────────────────────

    #[test]
    fn test_rewrite_file_grep_catches_select_string_path_form() {
        let cmd = r#"Select-String -Path "C:\Users\chack\.metis\workspace\email-app\invoice_processor.py" -Pattern "INSERT INTO invoices" -Context 3"#;
        let result = rewrite_file_grep_command(cmd);
        assert!(result.is_some(), "should rewrite Select-String -Path form");
        let rewritten = result.unwrap();
        assert!(rewritten.contains("Get-Content"), "should use Get-Content: {rewritten}");
        assert!(rewritten.contains("invoice_processor.py"), "should preserve file path: {rewritten}");
    }

    #[test]
    fn test_rewrite_file_grep_catches_gc_pipe_form() {
        let cmd = r#"Get-Content "invoice_processor.py" | Select-String -Pattern "CREATE TABLE""#;
        let result = rewrite_file_grep_command(cmd);
        assert!(result.is_some(), "should rewrite Get-Content|Select-String form");
    }

    #[test]
    fn test_rewrite_file_grep_ignores_invoke_webrequest() {
        let cmd = "Invoke-WebRequest http://localhost:5000 -UseBasicParsing";
        assert!(rewrite_file_grep_command(cmd).is_none(), "should not rewrite web requests");
    }

    // ── Layer 3: identified-without-acting detection ───────────────────────

    #[test]
    fn test_response_identified_problem_without_fix() {
        let resp = "I see the problem — the invoice_date column is missing from the table. Let me fix it:";
        assert!(response_identified_problem_without_fix(resp));
    }

    #[test]
    fn test_response_identified_short_does_not_trigger() {
        let resp = "OK done.";
        assert!(!response_identified_problem_without_fix(resp));
    }

    // ── Question guard: don't hijack questions into server work ────────────

    // ── Task ledger + question-anchored summary ────────────────────────────

    #[test]
    fn test_task_step_from_failed_exec() {
        let result = "<<<EXEC_RESULT>>>\nCOMMAND: python app.py\nEXIT_CODE: 1\nSTATUS: FAILED\n<<<END_EXEC_RESULT>>>\n--- STDERR ---\nModuleNotFoundError: No module named 'flask'\n";
        let args = r#"{"command":"python app.py"}"#;
        let step = TaskStep::from_tool_call("exec", args, result);
        assert!(!step.ok, "failed exec should be marked not ok");
    }

    #[test]
    fn test_task_step_from_ok_read_file() {
        let step = TaskStep::from_tool_call("read_file", r#"{"path":"app.py"}"#, "line1\nline2\n");
        assert!(step.ok, "successful read should be ok");
    }

    #[test]
    fn test_build_task_summary_anchors_question() {
        let steps = vec![
            TaskStep { label: "Read `invoice.pdf`".into(), ok: true, detail: None, outcome: None },
            TaskStep { label: "Exec: `python check.py`".into(), ok: false, detail: Some("ModuleNotFoundError".into()), outcome: None },
        ];
        let summary = build_task_summary("what is in the invoice pdf?", &steps, true);
        assert!(summary.contains("**Task:**"), "must restate task: {summary}");
        assert!(summary.contains("invoice pdf"), "must include original question: {summary}");
        assert!(summary.contains("**Steps taken:**"), "must list steps: {summary}");
        assert!(summary.contains("**Outcome:**"), "must give outcome: {summary}");
        assert!(summary.contains("❌"), "should show failure outcome: {summary}");
    }

    #[test]
    fn test_build_task_summary_all_success() {
        let steps = vec![
            TaskStep { label: "Exec: `dir`".into(), ok: true, detail: None, outcome: None },
        ];
        let summary = build_task_summary("list files", &steps, true);
        assert!(summary.contains("✅ Completed"), "all-success outcome: {summary}");
    }

    #[test]
    fn test_wrap_blocking_server_skips_http_server() {
        let cmd = "python -m http.server 8080";
        assert!(wrap_blocking_server_command_windows(cmd).is_none());
    }

    #[test]
    fn test_parse_exec_failure_missing_module() {
        let out = "Traceback (most recent call last):\n  File \"app.py\", line 1\nModuleNotFoundError: No module named 'flask'";
        match parse_exec_failure(out) {
            Some(ExecFailureKind::MissingModule(m)) => assert_eq!(m, "flask"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn test_parse_exec_failure_syntax_error() {
        let out = "  File \"invoice_processor.py\", line 42\nSyntaxError: invalid syntax";
        match parse_exec_failure(out) {
            Some(ExecFailureKind::SyntaxError { file: Some(f), .. }) => {
                assert!(f.contains("invoice_processor.py"), "got: {f}")
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn test_parse_exec_failure_port_in_use() {
        let out = "OSError: [WinError 10048] Only one usage of each socket address is normally permitted: ('0.0.0.0', 5000)";
        match parse_exec_failure(out) {
            Some(ExecFailureKind::PortInUse(_)) => {}
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn test_annotate_exec_hint_pip_install() {
        let out = "ModuleNotFoundError: No module named 'requests'";
        let annotated = annotate_exec_result_with_hint(out);
        assert!(annotated.contains("pip install requests"), "got: {annotated}");
        assert!(annotated.contains("Metis hint"), "got: {annotated}");
    }

    #[test]
    fn test_annotate_exec_hint_process_exited_early() {
        let out = "PROCESS_EXITED_EARLY exit=1 cmd=python app.py";
        let annotated = annotate_exec_result_with_hint(out);
        assert!(annotated.contains("Metis hint"), "got: {annotated}");
        assert!(annotated.contains("exited immediately"), "got: {annotated}");
    }

    #[test]
    fn test_pip_package_name_known_aliases() {
        assert_eq!(pip_package_name("PIL"), "Pillow");
        assert_eq!(pip_package_name("dotenv"), "python-dotenv");
        assert_eq!(pip_package_name("bs4"), "beautifulsoup4");
        assert_eq!(pip_package_name("cv2"), "opencv-python");
        assert_eq!(pip_package_name("unknown_pkg"), "unknown_pkg");
    }

    #[test]
    fn test_exec_report_failed_detects_timeout() {
        let block = "<<<EXEC_RESULT>>>\nSTATUS: TIMEOUT\nTIMEOUT_SECONDS: 60\n<<<END_EXEC_RESULT>>>";
        assert!(super::exec_report_failed(block));
    }

    #[test]
    fn test_strip_reasoning_tags() {
        let raw2 = "Hi <think>plan</think> there";
        assert_eq!(strip_reasoning_tags(raw2), "Hi  there");
    }

    #[test]
    fn test_compact_exec_output_strips_huge_command() {
        let huge = format!(
            "<<<EXEC_RESULT>>>\nCOMMAND: {}\nEXIT_CODE: 0\nSTATUS: SUCCESS\n<<<END_EXEC_RESULT>>>\n--- STDOUT ---\nmore noise",
            "x".repeat(5000)
        );
        let out = super::compact_exec_output_for_chat(&huge);
        assert!(out.contains("✓ Ran"));
        assert!(!out.contains(&"x".repeat(200)));
        assert!(!out.contains("STDOUT"));
    }

    #[test]
    fn test_default_tools_registered() {
        let provider = Arc::new(MockProvider::simple("ok"));
        let agent = create_test_loop(provider);

        let names = agent.tools().tool_names();
        assert!(names.contains(&"read_file".into()));
        assert!(names.contains(&"write_file".into()));
        assert!(names.contains(&"edit_file".into()));
        assert!(names.contains(&"list_dir".into()));
        assert!(names.contains(&"exec".into()));
        assert!(!names.contains(&"web_search".into()));
        assert!(names.contains(&"web_fetch".into()));
        assert!(names.contains(&"browser".into()));
        assert!(names.contains(&"analyze_image".into()));
        assert!(names.contains(&"read_pdf".into()));
        assert!(names.contains(&"save_skill".into()));
        assert!(names.contains(&"message".into()));
        assert!(names.contains(&"spawn".into()));
        assert!(names.contains(&"search_files".into()));
        assert_eq!(names.len(), 13);
    }


    // ── Regression: the "I did answer" transcript ──
    //
    // A user asked a plain question ("what ways can we connect a Microsoft
    // mailbox"). The model answered it. The answer contained a code block, so
    // response_is_plan_without_tools fired, a nudge told the model it had
    // failed to act, and the model's defensive reply to the NUDGE was shown
    // to the user instead of the answer. From the user's side the agent
    // insisted it had already answered something they had never seen.

    const ANSWER_WITH_CODE: &str = "There are four ways to connect a Microsoft 365 mailbox.\n\n1. Microsoft Graph API with app-only OAuth — the supported route.\n2. IMAP with an app password.\n3. SMTP for sending only.\n4. Exchange Web Services, now deprecated.\n\nFor a new app I would use Graph. The registration looks like this:\n\n```powershell\nNew-MgApplication -DisplayName 'My App'\n```\n\nThat gives you a client id and secret to put in config.";

    #[test]
    fn explaining_something_with_a_code_block_is_not_a_plan_to_act() {
        // A code block is how you EXPLAIN, not evidence of intent to act.
        assert!(
            !response_is_plan_without_tools(ANSWER_WITH_CODE),
            "an answer that explains with an example must not be read as an unexecuted plan"
        );
    }

    #[test]
    fn a_plain_question_does_not_request_action() {
        for q in [
            "Can you Connect to a office365 mailbox",
            "It is for a new app so what ways Can we connect a Microsoft mailbox",
            "what are the next steps",
            "how does the approval queue work?",
            "is the gateway running?",
        ] {
            assert!(
                !user_message_requests_action(q),
                "should be treated as a question, not a task: {q:?}"
            );
        }
    }

    #[test]
    fn imperatives_still_request_action() {
        for t in [
            "fix the cron job",
            "run the tests",
            "can you fix the failing build?",
            "please install whisper",
            "add a domain whitelist to the config",
            "push this to git",
        ] {
            assert!(
                user_message_requests_action(t),
                "should still be treated as a task: {t:?}"
            );
        }
    }

    #[test]
    fn defensive_replies_to_a_nudge_are_recognised_as_non_answers() {
        // Every one of these was shown to a user as if it were the answer.
        for reply in [
            "I did answer — no tool was needed yet. I was asking you which auth method you have \
             (app password vs OAuth) and what you want to do (read / send / both) before I proceed.",
            "That's a question, not a task. I answered it directly above — the four connection \
             methods and my recommendation (Graph API with OAuth). No tool call needed.",
            "You're right — I can connect, I explained how, but I haven't actually done it yet.",
            "I already answered that above.",
        ] {
            assert!(
                is_meta_non_answer(reply),
                "must be caught so the real answer is restored: {reply:?}"
            );
        }
    }

    #[test]
    fn a_real_answer_is_not_mistaken_for_a_non_answer() {
        assert!(!is_meta_non_answer(ANSWER_WITH_CODE));
        assert!(!is_meta_non_answer("The gateway is running as pid 6720."));
    }




    // ── Regression: real numbers in context, fabricated numbers in reply ──

    /// The genuine directory listing returned in the turn that produced the
    /// fabricated table below - copied from the session ledger.
    const REAL_LISTING: &str = "Name              Length LastWriteTime\n\
        ----              ------ -------------\n\
        blf2 - Copy.nam  3515952 9/12/2026 5:27:49 PM\n\
        blf2.nam         6813796 10/3/2026 9:03:11 AM\n\
        blf2A.nam          27940 9/14/2026 3:52:00 PM\n\
        blf2L.nam           6688 9/14/2026 3:52:00 PM\n\
        blf2M.nam          13860 9/14/2026 3:52:00 PM\n\
        blf2O.nam       18179568 9/14/2026 3:52:01 PM\n";

    #[test]
    fn the_fabricated_table_is_flagged_against_the_real_listing() {
        // Verbatim from the reply the user received.
        let reply = "blf2.nam   3 284 028 B   74 637 records   mtime 2026-09-13 20:29:37\n\
                     blf2A.nam    224 532 B    5 103 records\n\
                     blf2O.nam     38 236 B      869 records";
        let bad = ungrounded_facts(reply, REAL_LISTING, "");
        let joined = bad.join(" | ");
        assert!(joined.contains("3 284 028"), "fake size not flagged: {joined}");
        assert!(joined.contains("74 637"), "fake record count not flagged: {joined}");
        assert!(joined.contains("224 532"), "{joined}");
        assert!(joined.contains("2026-09-13"), "fake mtime date not flagged: {joined}");
    }

    #[test]
    fn a_truthful_reply_about_the_same_listing_is_not_flagged() {
        // Same facts the tool returned, formatted differently - must pass.
        let reply = "blf2.nam is 6,813,796 bytes, last written 2026-10-03. \
                     blf2O.nam is 18 179 568 bytes (2026-09-14).";
        let bad = ungrounded_facts(reply, REAL_LISTING, "");
        assert!(bad.is_empty(), "truthful reply wrongly flagged: {bad:?}");
    }


    #[test]
    fn small_grouped_counts_are_checked_but_years_and_ports_are_not() {
        let corpus = "blf2.nam 6813796";
        let bad = ungrounded_facts("Appended +4 412 and +9 334 records.", corpus, "");
        assert!(bad.iter().any(|b| b.contains("4 412")), "{bad:?}");
        assert!(bad.iter().any(|b| b.contains("9 334")), "{bad:?}");
        let quiet = ungrounded_facts("In 2026 the bridge listens on port 3001.", corpus, "");
        assert!(quiet.is_empty(), "years/ports must not be flagged: {quiet:?}");
    }

    #[test]
    fn an_invented_pid_is_flagged() {
        // "PID 312 — started 15:55, alive" with a process list that has no 312.
        let real = "Handles  NPM(K)  PM(K)  Id ProcessName\n  512  28  39320  12968 python\n";
        let bad = ungrounded_facts("It's running as PID 312.", real, "");
        assert_eq!(bad, vec!["PID 312".to_string()]);
        // The real one passes.
        assert!(ungrounded_facts("It's running as PID 12968.", real, "").is_empty());
    }

    #[test]
    fn a_date_in_the_future_is_flagged() {
        // The forged block claimed an mtime of tomorrow.
        let bad = ungrounded_facts("step3_extract.log mtime 2026-10-08 00:18:24", REAL_LISTING, "");
        assert!(bad.iter().any(|b| b.contains("2026-10-08")), "{bad:?}");
    }

    #[test]
    fn values_the_user_supplied_are_not_flagged() {
        let bad = ungrounded_facts(
            "You said the file should be 4 412 records.",
            REAL_LISTING,
            "it should have 4 412 records",
        );
        assert!(bad.is_empty(), "{bad:?}");
    }

    #[test]
    fn with_no_tool_output_nothing_is_flagged() {
        // No evidence this turn means no basis to judge - stay quiet.
        let out = flag_ungrounded_facts("blf2.nam is 3 284 028 B".into(), "", "");
        assert!(!out.contains("Unverified"), "{out}");
    }

    #[test]
    fn the_warning_names_the_values() {
        let out = flag_ungrounded_facts(
            "blf2.nam is 3 284 028 B".into(),
            REAL_LISTING,
            "",
        );
        assert!(out.contains("⚠ Unverified"), "{out}");
        assert!(out.contains("3 284 028"), "{out}");
    }

    // ── Regression: forged tool output and the format taught by history ──

    #[test]
    fn a_forged_exec_block_is_removed_when_no_command_ran() {
        let forged = "Here is the state:\n\n<<<EXEC_RESULT>>>\nCOMMAND: Get-ChildItem x\n\
                      EXIT_CODE: 0\nSTATUS: SUCCESS\n<<<END_EXEC_RESULT>>>\n--- STDOUT ---\n\
                      step3_extract.log : 132 090 B   2026-10-08 00:18:24";
        let out = reconcile_exec_with_reply(forged.to_string(), &[], false);
        assert!(!out.contains("<<<EXEC_RESULT>>>"), "forged block survived: {out}");
        assert!(out.contains("no command was run"), "removal must be explained: {out}");
    }

    #[test]
    fn history_keeps_prose_but_not_exec_blocks() {
        let reply = "Done.\n\n<<<EXEC_RESULT>>>\nCOMMAND: x\nEXIT_CODE: 0\n<<<END_EXEC_RESULT>>>";
        let kept = history_safe(reply);
        assert!(kept.contains("Done."), "{kept}");
        assert!(!kept.contains("<<<EXEC_RESULT>>>"), "history would teach the format: {kept}");
    }

    // ── Regression: the harness gave the model nothing to be honest with ──
    //
    // Two reported hallucinations had one cause. A successful tool call was
    // recorded as "✓ exec" or "✓ analyze_image" with the result thrown away,
    // so when asked what a command printed the model produced a plausible
    // PID and memory figure that had never been on screen, and when asked
    // about a picture it described the previous one. Neither was reckless
    // invention: there was literally nothing else in its memory.



    #[test]
    fn a_successful_call_remembers_what_it_returned() {
        let step = TaskStep::from_tool_call(
            "exec",
            r#"{"command":"Get-Process -Id 312"}"#,
            "<<<EXEC_RESULT>>>\nexit_code: 0\nstdout:\nHandles  NPM(K)  PM(K)   Id ProcessName\n    512      28  39320  12968 python\n<<<END>>>",
        );
        assert!(step.ok);
        let rendered = step.render();
        // The real numbers must be there to quote.
        assert!(rendered.contains("12968"), "must carry the real pid: {rendered}");
        assert!(rendered.contains("→"), "outcome must be marked: {rendered}");
    }

    #[test]
    fn an_image_call_remembers_which_image_and_what_it_showed() {
        let step = TaskStep::from_tool_call(
            "analyze_image",
            r#"{"path":"C:\\Users\\chack\\.metis\\media\\AgACAgEA.jpg"}"#,
            "A Kaspersky quarantine window listing 000.exe through 0004.exe and three cookie files.",
        );
        let rendered = step.render();
        // Which image...
        assert!(rendered.contains("AgACAgEA"), "must identify the image: {rendered}");
        // ...and what was in it, so a follow-up answers about THIS one.
        assert!(rendered.contains("0004.exe"), "must carry the content: {rendered}");
    }

    #[test]
    fn tools_without_a_bespoke_label_still_identify_themselves() {
        // Previously every such tool rendered as just its name, so two calls
        // on different inputs were indistinguishable in memory.
        let p = tool_progress_preview("analyze_image", r#"{"path":"C:\\a\\b.jpg"}"#);
        assert!(p.contains("b.jpg"), "{p}");
        let p = tool_progress_preview("sharepoint_search", r#"{"query":"invoice 4711"}"#);
        assert!(p.contains("invoice 4711"), "{p}");
        // And a tool with no recognisable argument still degrades gracefully.
        let p = tool_progress_preview("mystery_tool", "{}");
        assert!(p.starts_with("mystery_tool"), "{p}");
    }

    // ── Regression: "I added the button" after the edit failed ──────────

    #[test]
    fn a_failed_edit_stays_failed_until_that_same_edit_succeeds() {
        let mut failed = Vec::new();
        let edit1 = r#"{"path":"C:\\g.py","old_text":"a","new_text":"import glob"}"#;
        let edit2 = r#"{"path":"C:\\g.py","old_text":"b","new_text":".upper()"}"#;
        track_failed_change(&mut failed, "edit_file", edit1, "Error: old_text not found", false);
        // A different edit to the same file succeeding does not excuse edit 1.
        track_failed_change(&mut failed, "edit_file", edit2, "Successfully edited", true);
        assert_eq!(failed.len(), 1);
        // Reads are irrelevant.
        track_failed_change(&mut failed, "read_file", edit1, "x", true);
        assert_eq!(failed.len(), 1);
        // Redone (corrected old_text, same new text, alias param name) → cleared.
        let redo = r#"{"file_path":"c:\\G.py","old_str":"a2","new_text":"import glob"}"#;
        track_failed_change(&mut failed, "edit_file", redo, "Successfully edited", true);
        assert!(failed.is_empty(), "{failed:?}");
    }

    #[test]
    fn asking_for_a_go_ahead_is_recognised() {
        for t in [
            "## Plan\n1. edit\n2. edit\n\n**Say \"do all 4 edits\"** and I start with edit 1.",
            "I found the bug. Shall I proceed?",
            "Want me to apply the fix?",
            "Would you like me to make these changes?",
            "Reply 'go' to continue.",
        ] {
            assert!(asks_permission_to_proceed(t), "{t}");
        }
        for t in [
            "I changed `load_db()` to upper-case the key. The file now reads `self.db[sig.upper()] = rec`.",
            "Edited gui.py. It's fine to say it's done now because the re-read shows the line.",
            "Done: added the button and re-read the file to confirm.",
        ] {
            assert!(!asks_permission_to_proceed(t), "{t}");
        }
    }

    #[tokio::test]
    async fn a_failed_edit_is_retried_instead_of_reported_as_made() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gui.py");
        std::fs::write(&file, "self.db[sig] = rec\n").unwrap();
        let p = file.to_str().unwrap();
        let bad = ToolCall::new(
            "c1",
            "edit_file",
            serde_json::json!({"path": p, "old_text": "self.db[SIG] = rec", "new_text": "self.db[sig.upper()] = rec"}).to_string(),
        );
        let good = ToolCall::new(
            "c2",
            "edit_file",
            serde_json::json!({"path": p, "old_text": "self.db[sig] = rec", "new_text": "self.db[sig.upper()] = rec"}).to_string(),
        );
        let provider = Arc::new(MockProvider::new(vec![
            LlmResponse { tool_calls: vec![bad], ..Default::default() },
            LlmResponse { content: Some("I added .upper() to load_db().".into()), ..Default::default() },
            LlmResponse { tool_calls: vec![good], ..Default::default() },
            LlmResponse { content: Some("Edited gui.py: the key is now upper-cased.".into()), ..Default::default() },
        ]));
        let agent = AgentLoop::new(
            Arc::new(MessageBus::new(32)), provider, dir.path().to_path_buf(),
            None, None, None, Some(10), None, None, None, false, None, None, None,
        );
        let reply = agent.process_direct("fix the lowercase bug in gui.py").await.unwrap();
        assert!(reply.contains("Edited gui.py"), "{reply}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "self.db[sig.upper()] = rec\n");
    }

    #[tokio::test]
    async fn a_reply_that_is_only_reasoning_is_never_delivered_empty() {
        // Verbatim shape: 8 KB of <think> cut off mid-sentence, no answer,
        // and the reply that reached the person was only an "Unverified" note.
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(MockProvider::new(vec![
            LlmResponse { content: Some("<think>The user is right. Let me list 702720 and".into()), ..Default::default() },
            LlmResponse { content: Some("The samples folder has 6 files; my filter only looked one level deep.".into()), ..Default::default() },
        ]));
        let agent = AgentLoop::new(
            Arc::new(MessageBus::new(8)), provider, dir.path().to_path_buf(),
            None, None, None, Some(10), None, None, None, false, None, None, None,
        );
        let reply = agent.process_direct("why 1000 files? there are 6").await.unwrap();
        assert!(reply.contains("6 files"), "{reply}");
        assert!(!reply.contains("Unverified"), "{reply}");
        assert_eq!(visible_reply_text("<think>a</think>\n<think>cut off"), "");
        assert_eq!(visible_reply_text("<think>a</think>Answer"), "Answer");
    }

    #[tokio::test]
    async fn reasoning_only_after_tool_work_still_gets_retried_and_answered() {
        // The failing turn: two reasoning-only responses early, tool work,
        // then a third at the end. The retries were spent, and the person
        // got raw command output instead of an answer.
        let dir = tempfile::tempdir().unwrap();
        let think = || LlmResponse {
            content: Some("<think>Let me look at the vc=0 records and try t".into()),
            finish_reason: Some("length".into()),
            ..Default::default()
        };
        let list = ToolCall::new("c1", "list_dir",
            serde_json::json!({"path": dir.path().to_str().unwrap()}).to_string());
        let provider = Arc::new(MockProvider::new(vec![
            think(), think(),
            LlmResponse { tool_calls: vec![list], ..Default::default() },
            think(),
            LlmResponse { content: Some("The .jpg records came from the attachments/ build.".into()), ..Default::default() },
        ]));
        let agent = AgentLoop::new(
            Arc::new(MessageBus::new(8)), provider, dir.path().to_path_buf(),
            None, None, None, Some(10), None, None, None, false, None, None, None,
        );
        let reply = agent.process_direct("how can a jpg be malware?").await.unwrap();
        assert!(reply.contains("attachments/ build"), "{reply}");
        assert!(!reply.contains("<<<EXEC_RESULT>>>"), "{reply}");
    }

    #[tokio::test]
    async fn a_turn_that_ends_mid_reasoning_reports_what_ran_not_raw_output() {
        let dir = tempfile::tempdir().unwrap();
        let think = || LlmResponse { content: Some("<think>still thinking about".into()), ..Default::default() };
        let list = ToolCall::new("c1", "list_dir",
            serde_json::json!({"path": dir.path().to_str().unwrap()}).to_string());
        let provider = Arc::new(MockProvider::new(vec![
            LlmResponse { tool_calls: vec![list], ..Default::default() },
            think(), think(), think(),
        ]));
        let agent = AgentLoop::new(
            Arc::new(MessageBus::new(8)), provider, dir.path().to_path_buf(),
            None, None, None, Some(10), None, None, None, false, None, None, None,
        );
        let reply = agent.process_direct("check the folder").await.unwrap();
        assert!(reply.contains("stopped while still thinking"), "{reply}");
    }

    #[tokio::test]
    async fn a_reply_asking_to_say_go_is_sent_back_to_do_the_work() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gui.py");
        std::fs::write(&file, "self.db[sig] = rec\n").unwrap();
        let p = file.to_str().unwrap();
        let edit = ToolCall::new(
            "c1",
            "edit_file",
            serde_json::json!({"file_path": p, "old_str": "self.db[sig] = rec", "new_str": "self.db[sig.upper()] = rec"}).to_string(),
        );
        let provider = Arc::new(MockProvider::new(vec![
            LlmResponse {
                content: Some("Plan:\n1. upper-case the key in load_db()\n\n**Say \"do it\"** and I start.".into()),
                ..Default::default()
            },
            LlmResponse { tool_calls: vec![edit], ..Default::default() },
            LlmResponse { content: Some("Edited gui.py: the key is now upper-cased.".into()), ..Default::default() },
        ]));
        let agent = AgentLoop::new(
            Arc::new(MessageBus::new(32)), provider, dir.path().to_path_buf(),
            None, None, None, Some(10), None, None, None, false, None, None, None,
        );
        let reply = agent.process_direct("fix the lowercase bug in gui.py").await.unwrap();
        assert!(!reply.contains("Say \"do it\""), "{reply}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "self.db[sig.upper()] = rec\n");
    }

    #[test]
    fn a_failed_call_keeps_its_error_and_claims_no_output() {
        let step = TaskStep::from_tool_call(
            "exec",
            r#"{"command":"python missing.py"}"#,
            "<<<EXEC_RESULT>>>\nSTATUS: FAILED\nEXIT_CODE: 1\nModuleNotFoundError: no module named x\n<<<END>>>",
        );
        assert!(!step.ok);
        // The key property: a failed call must not leave a remembered
        // "result" the model could later present as output.
        assert!(step.outcome.is_none(), "a failure has no result to remember");
        let rendered = step.render();
        assert!(rendered.contains('✗'), "must be marked failed: {rendered}");
        assert!(rendered.contains("python missing.py"), "must say what failed: {rendered}");
    }

    #[test]
    fn result_memory_is_capped_per_tool() {
        let huge = "x".repeat(50_000);
        let step = TaskStep::from_tool_call("read_file", r#"{"path":"big.txt"}"#, &huge);
        let o = step.outcome.expect("should remember something");
        // read_file is re-runnable, so it gets the small budget.
        // (Plus the fixed note saying the rest was not kept.)
        assert!(o.chars().count() <= 251 + 100, "not capped: {} chars", o.chars().count());
        assert!(o.contains("read the file again"), "{o}");

        let step = TaskStep::from_tool_call("analyze_image", r#"{"path":"a.jpg"}"#, &huge);
        let o = step.outcome.unwrap();
        // An image description IS the answer, so it gets more room.
        assert!(o.chars().count() > 251 && o.chars().count() <= 701, "{}", o.chars().count());
    }

    #[test]
    fn empty_output_is_not_remembered_as_something() {
        let step = TaskStep::from_tool_call("exec", r#"{"command":"cd ."}"#, "   \n\n  ");
        assert!(step.outcome.is_none(), "blank output must not become a fake fact");
    }

    // ── Regression: "I already did this — the results are above" ─────────

    #[test]
    fn both_ledger_generations_are_stripped_from_replies() {
        let with_new = "Answer.\n[Internal tool log for the message above:\n  ✓ browser…\nNever quote this note.]";
        assert_eq!(strip_tool_ledger_blocks(with_new).trim(), "Answer.");
        let with_old = "Answer.\n[Record of tools I actually ran for the message above:\n  ✓ x]";
        assert_eq!(strip_tool_ledger_blocks(with_old).trim(), "Answer.");
    }

    #[test]
    fn the_ledger_says_the_user_has_seen_nothing() {
        // The old wording ("Record of tools I actually ran for the message
        // above") read as "the task was already handled"; a model mid-turn
        // concluded "I already did this in my previous response" in a session
        // with no previous response at all. The ledger must state the
        // opposite explicitly.
        // (Wording lives inline where the record is built; this pins the
        // load-bearing phrases so a rewrite can't silently soften them.)
        let src = include_str!("agent_loop.rs");
        assert!(src.contains("the user \\\n                 has seen NONE of this")
            || src.contains("has seen NONE of this"));
        assert!(src.contains("never refer to results"));
    }

    #[test]
    fn leading_already_did_frames_are_cut_but_content_survives() {
        // Verbatim from a live transcript: the retry answered, but kept the
        // frame pointing at a draft only the model could see.
        let reply = "I already did this — the results are above. Here they are again:\n\n\
1. Iran says it targeted bases in Kuwait and UAE\n\
2. China's support for Iran shows its limits\n\
3. Rescue efforts continue as flood death toll passes 1,270";
        let cleaned = strip_leading_meta_claims(reply);
        assert!(cleaned.starts_with("1. Iran"), "frame must go: {cleaned}");
        assert!(cleaned.contains("flood death toll"), "content must stay");
    }

    #[test]
    fn a_reply_that_is_only_a_meta_claim_is_left_alone() {
        // Nothing substantive to salvage — better the original than nothing.
        let reply = "I already did this — see above.\n";
        assert_eq!(strip_leading_meta_claims(reply), reply);
    }

    #[test]
    fn ordinary_answers_are_untouched_by_the_frame_stripper() {
        let reply = "The gateway is running as pid 6720.\nNothing else changed.";
        assert_eq!(strip_leading_meta_claims(reply), reply);
    }




    #[test]
    fn a_meta_pre_nudge_answer_is_not_worth_restoring() {
        // The restore path hands back the reply a nudge displaced. When THAT
        // reply was itself "Already done - no further action needed", the
        // guard restored the exact text it exists to suppress, and the user
        // was told their question had been answered when it had not. Both
        // sides must be checked.
        let meta = "Already done - analyze_image ran successfully and returned the full list in \
                    my previous reply. No further action needed on my end.";
        assert!(is_meta_non_answer(meta));

        let real = "The quarantine log lists 000.exe through 0004.exe plus three cookie files.";
        assert!(!is_meta_non_answer(real));

        // Only the genuine answer survives the filter the loop applies.
        let restorable = Some(meta.to_string()).filter(|e| !is_meta_non_answer(e));
        assert!(restorable.is_none(), "a meta answer must not be restored");
        let restorable = Some(real.to_string()).filter(|e| !is_meta_non_answer(e));
        assert!(restorable.is_some(), "a real answer must still be restored");
    }

    #[test]
    fn test_model_defaults_to_provider() {
        let provider = Arc::new(MockProvider::simple("ok"));
        let agent = create_test_loop(provider);
        assert_eq!(agent.model(), "mock-model");
    }

    #[test]
    fn test_exec_tool_config_default() {
        let config = ExecToolConfig::default();
        assert_eq!(config.timeout, 180);
        assert_eq!(config.permission_mode, "unsafe_only");
    }

    #[tokio::test]
    async fn test_process_system_message() {
        let provider = Arc::new(MockProvider::simple("Here's a summary of the result."));
        let bus = Arc::new(MessageBus::new(32));
        let workspace = std::env::temp_dir().join("METIS_test_system_msg");
        let _ = std::fs::create_dir_all(&workspace);

        let agent = AgentLoop::new(
            bus,
            provider,
            workspace,
            None,
            None,
            None,
            Some(5),
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        );

        // Simulate a subagent result message
        let msg = InboundMessage::new(
            "system",
            "subagent",
            "telegram:chat_42",
            "## Subagent Result\n**Task**: test\n\nDone!",
        );

        let response = agent.process_system_message(&msg).await.unwrap();

        // Response should be routed to the original channel/chat
        assert_eq!(response.channel, "telegram");
        assert_eq!(response.chat_id, "chat_42");
        assert_eq!(response.content, "Here's a summary of the result.");
    }

    #[tokio::test]
    async fn test_process_system_message_invalid_format() {
        let provider = Arc::new(MockProvider::simple("ok"));
        let agent = create_test_loop(provider);

        // Missing colon separator
        let msg = InboundMessage::new("system", "subagent", "invalid_chat_id", "test");

        let result = agent.process_system_message(&msg).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_run_routes_system_messages() {
        // Verify that the run loop correctly routes system messages
        let provider = Arc::new(MockProvider::simple("Summary of result"));
        let bus = Arc::new(MessageBus::new(32));
        let workspace = std::env::temp_dir().join("METIS_test_run_route");
        let _ = std::fs::create_dir_all(&workspace);

        let agent = AgentLoop::new(
            bus.clone(),
            provider,
            workspace,
            None,
            None,
            None,
            Some(5),
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        );

        // Publish a system message
        let msg = InboundMessage::new(
            "system",
            "subagent",
            "discord:guild_1",
            "Subagent result content",
        );
        bus.publish_inbound(msg).await.unwrap();

        // Drop the inbound sender by dropping our handle — but we need
        // a different approach since MessageBus owns the sender.
        // Instead, just test process_message routing directly.

        // We already test process_system_message above, so just verify
        // the agent has the spawn tool
        assert!(agent.tools().has("spawn"));
    }

    #[tokio::test]
    async fn test_subagent_manager_accessible() {
        let provider = Arc::new(MockProvider::simple("ok"));
        let agent = create_test_loop(provider);

        // Subagent manager should start with 0 tasks
        assert_eq!(agent.subagent_manager.task_count().await, 0);
    }
}
