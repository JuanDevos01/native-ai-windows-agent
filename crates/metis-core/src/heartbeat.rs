//! Heartbeat service — a cheap periodic check-in.
//!
//! Originally a port of nanobot's `heartbeat/service.py`, which sent the
//! whole of `HEARTBEAT.md` to the model every 30 minutes and asked it to
//! "reflect on recent issues". Nothing ever finished: the agent appended its
//! notes to the file it read next time, the file reached 200 KB, and the
//! heartbeat alone used most of a token plan. It now works like this:
//!
//! 1. **Metis decides whether there is anything to do - not the model.** The
//!    only work items are open tasks in `HEARTBEAT.md` (`- [ ] …` lines) and
//!    problems Metis itself detected (e.g. a cron job that failed), each
//!    reported once. No items: no model call, no tokens.
//! 2. **Only the items are sent**, bounded in size, never the whole file.
//! 3. **An unchanged list is not retried every tick.** If the same open tasks
//!    were already worked on and nothing new came up, the next attempt waits
//!    [`UNCHANGED_RETRY_AFTER_S`] - a task blocked on the user cannot burn a
//!    round every 30 minutes.
//! 4. **Results go to a dated log** (`memory/heartbeat/YYYY-MM-DD.md`), not
//!    into `HEARTBEAT.md`. A task the agent marks `- [x]` is moved there by
//!    Metis, so the file only ever holds open tasks.
//!
//! Reflection - summarising the day and suggesting work - is a separate,
//! once-a-day job (the `daily-reflection` skill run by cron), not this.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;
use tracing::{debug, error, info, warn};

use crate::bus::queue::MessageBus;

// ─────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────

/// Default interval: 30 minutes.
pub const DEFAULT_HEARTBEAT_INTERVAL_S: u64 = 30 * 60;

/// At most this many tool steps per check-in.
pub const HEARTBEAT_MAX_STEPS: usize = 8;

/// How long an unchanged task list waits before it is worked on again.
pub const UNCHANGED_RETRY_AFTER_S: u64 = 4 * 60 * 60;

/// Upper bound on the task text sent to the model.
const MAX_ITEMS_CHARS: usize = 4000;

/// Upper bound on one reply stored in the log.
const MAX_LOGGED_REPLY_CHARS: usize = 3000;

/// Legacy static prompt (prefer [`build_heartbeat_prompt`]).
pub const HEARTBEAT_PROMPT: &str = r#"Read HEARTBEAT.md in your workspace (if it exists).
Follow any instructions or tasks listed there.
If nothing needs attention, reply with just: HEARTBEAT_OK"#;

/// Token that indicates "nothing to do".
const HEARTBEAT_OK_TOKEN: &str = "HEARTBEAT_OK";

// ─────────────────────────────────────────────
// Callback types
// ─────────────────────────────────────────────

/// Callback invoked on each heartbeat tick that has work.
///
/// Receives the heartbeat prompt and returns the agent's response. The
/// caller should cap the run at [`HEARTBEAT_MAX_STEPS`] tool steps and not
/// carry conversation history between ticks.
pub type OnHeartbeatFn = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send>>
        + Send
        + Sync,
>;

/// Problems Metis found itself, as `(key, description)`. The key identifies
/// one occurrence (e.g. job id + run time); each is reported once.
pub type AttentionFn = Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>;

// ─────────────────────────────────────────────
// Task list
// ─────────────────────────────────────────────

/// The open tasks in `HEARTBEAT.md`: `- [ ] text` / `* [ ] text` lines.
/// Everything else in the file - notes, headings, "waiting for" lists - is
/// not work for the heartbeat.
pub fn open_tasks(md: &str) -> Vec<String> {
    md.lines()
        .filter_map(|l| {
            let t = l.trim();
            let rest = t.strip_prefix("- [ ]").or_else(|| t.strip_prefix("* [ ]"))?;
            let rest = rest.trim();
            (!rest.is_empty()).then(|| rest.to_string())
        })
        .collect()
}

/// Remove done tasks (`- [x] …` plus their indented lines) from the file
/// text. Returns the new text and the removed blocks.
pub fn take_done_tasks(md: &str) -> (String, Vec<String>) {
    let mut kept = Vec::new();
    let mut done: Vec<String> = Vec::new();
    let mut in_done = false;
    for line in md.lines() {
        let t = line.trim_start();
        let is_done = ["- [x]", "- [X]", "* [x]", "* [X]"]
            .iter()
            .any(|p| t.starts_with(p) && !t[p.len()..].trim().is_empty());
        if is_done {
            in_done = true;
            done.push(line.trim_end().to_string());
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if in_done && indented && !line.trim().is_empty() {
            if let Some(last) = done.last_mut() {
                last.push('\n');
                last.push_str(line.trim_end());
            }
            continue;
        }
        in_done = false;
        kept.push(line);
    }
    let mut text = kept.join("\n");
    if md.ends_with('\n') {
        text.push('\n');
    }
    (text, done)
}

// ─────────────────────────────────────────────
// Prompt builder
// ─────────────────────────────────────────────

/// Build the prompt for one check-in from the items that need attention.
pub fn build_heartbeat_prompt(tasks: &[String], alerts: &[String]) -> String {
    let mut items = String::new();
    if !tasks.is_empty() {
        items.push_str("## Open tasks (from HEARTBEAT.md)\n");
        for t in tasks {
            items.push_str(&format!("- [ ] {t}\n"));
        }
    }
    if !alerts.is_empty() {
        items.push_str("\n## Problems Metis detected since the last check-in\n");
        for a in alerts {
            items.push_str(&format!("- {a}\n"));
        }
    }
    let items = if items.chars().count() > MAX_ITEMS_CHARS {
        format!(
            "{}\n… (list cut at {MAX_ITEMS_CHARS} characters - HEARTBEAT.md has more open tasks)\n",
            items.chars().take(MAX_ITEMS_CHARS).collect::<String>()
        )
    } else {
        items
    };
    format!(
        "You are running a heartbeat check-in (background work, not a live chat). Metis \
         found these items that need attention:\n\n{items}\n\
         Rules:\n\
         - Work only on the items above. You have at most {HEARTBEAT_MAX_STEPS} tool steps.\n\
         - When a task is finished AND you checked the result, mark it done in HEARTBEAT.md \
           by changing its `- [ ]` to `- [x]` with edit_file. Metis then moves it to the log.\n\
         - Do NOT write notes, status or history into HEARTBEAT.md. Your reply is saved to \
           the heartbeat log automatically.\n\
         - If an item needs the user's decision or approval, do not retry it - say so in one \
           line and leave it open.\n\
         - Reply in a few lines: per item, what you did and the actual result. If nothing \
           needed doing, reply exactly: {HEARTBEAT_OK_TOKEN}\n"
    )
}

// ─────────────────────────────────────────────
// HeartbeatService
// ─────────────────────────────────────────────

#[derive(Default)]
struct RunState {
    /// Problem keys already reported.
    seen_alerts: HashSet<String>,
    /// The task list worked on last time, and when.
    last_tasks: Option<(Vec<String>, std::time::Instant)>,
}

/// Periodic heartbeat check-in.
pub struct HeartbeatService {
    /// Workspace root (where `HEARTBEAT.md` lives).
    workspace: PathBuf,
    /// Optional bus — kept for callers; queue depth is no longer a work item.
    #[allow(dead_code)]
    bus: Option<Arc<MessageBus>>,
    /// Callback to invoke (typically a bounded `agent.process_direct_session()`).
    on_heartbeat: Option<OnHeartbeatFn>,
    /// Source of problems Metis detected itself.
    attention: Option<AttentionFn>,
    /// Interval in seconds between heartbeats.
    interval_s: u64,
    /// Whether the service is enabled.
    enabled: bool,
    /// Shutdown signal.
    shutdown: Arc<Notify>,
    state: Mutex<RunState>,
}

impl HeartbeatService {
    /// Create a new heartbeat service.
    pub fn new(
        workspace: PathBuf,
        bus: Option<Arc<MessageBus>>,
        on_heartbeat: Option<OnHeartbeatFn>,
        interval_s: Option<u64>,
        enabled: bool,
    ) -> Self {
        Self {
            workspace,
            bus,
            on_heartbeat,
            attention: None,
            interval_s: interval_s.unwrap_or(DEFAULT_HEARTBEAT_INTERVAL_S),
            enabled,
            shutdown: Arc::new(Notify::new()),
            state: Mutex::new(RunState::default()),
        }
    }

    /// Set the heartbeat callback.
    pub fn set_on_heartbeat(&mut self, callback: OnHeartbeatFn) {
        self.on_heartbeat = Some(callback);
    }

    /// Add a source of problems Metis detects itself (failed cron jobs, …).
    pub fn with_attention(mut self, attention: AttentionFn) -> Self {
        self.attention = Some(attention);
        self
    }

    /// Path to `HEARTBEAT.md`.
    pub fn heartbeat_file(&self) -> PathBuf {
        self.workspace.join("HEARTBEAT.md")
    }

    /// Where check-in results and finished tasks are logged, per day.
    pub fn log_dir(&self) -> PathBuf {
        self.workspace.join("memory").join("heartbeat")
    }

    /// Read `HEARTBEAT.md` content, returning `None` if it doesn't exist.
    pub fn read_heartbeat_file(&self) -> Option<String> {
        std::fs::read_to_string(self.heartbeat_file()).ok()
    }

    /// True when `HEARTBEAT.md` has no open tasks.
    pub fn is_file_empty(&self) -> bool {
        Self::is_heartbeat_empty(self.read_heartbeat_file().as_deref())
    }

    /// True when the content has no open `- [ ]` task.
    pub fn is_heartbeat_empty(content: Option<&str>) -> bool {
        content.map(|c| open_tasks(c).is_empty()).unwrap_or(true)
    }

    /// Start the heartbeat service (blocking async loop).
    ///
    /// Returns when `stop()` is called.
    pub async fn start(&self) -> anyhow::Result<()> {
        if !self.enabled {
            info!("heartbeat disabled");
            self.shutdown.notified().await;
            return Ok(());
        }

        info!(interval_s = self.interval_s, "heartbeat service started");

        // Run once soon after startup (do not wait a full interval first).
        self.tick().await;

        loop {
            let sleep_duration = std::time::Duration::from_secs(self.interval_s);

            tokio::select! {
                _ = tokio::time::sleep(sleep_duration) => {
                    self.tick().await;
                }
                _ = self.shutdown.notified() => {
                    info!("heartbeat service shutting down");
                    return Ok(());
                }
            }
        }
    }

    /// Stop the heartbeat service.
    pub fn stop(&self) {
        info!("stopping heartbeat service");
        self.shutdown.notify_waiters();
    }

    /// The work for this tick, or `None` when there is nothing to do.
    /// `force` ignores the wait for an unchanged task list.
    fn collect_work(&self, force: bool) -> Option<(Vec<String>, Vec<(String, String)>)> {
        let tasks = self
            .read_heartbeat_file()
            .map(|c| open_tasks(&c))
            .unwrap_or_default();
        let found = self.attention.as_ref().map(|a| a()).unwrap_or_default();

        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let alerts: Vec<(String, String)> = found
            .into_iter()
            .filter(|(k, _)| !state.seen_alerts.contains(k))
            .collect();
        if tasks.is_empty() && alerts.is_empty() {
            return None;
        }
        if alerts.is_empty() && !force {
            if let Some((last, when)) = &state.last_tasks {
                if *last == tasks && when.elapsed().as_secs() < UNCHANGED_RETRY_AFTER_S {
                    return None;
                }
            }
        }
        Some((tasks, alerts))
    }

    /// Execute a single heartbeat tick.
    pub async fn tick(&self) {
        let Some((tasks, alerts)) = self.collect_work(false) else {
            debug!("heartbeat: nothing needs attention - no model call");
            return;
        };
        if let Err(e) = self.run(tasks, alerts).await {
            error!(error = %e, "heartbeat execution failed");
        }
    }

    async fn run(
        &self,
        tasks: Vec<String>,
        alerts: Vec<(String, String)>,
    ) -> anyhow::Result<String> {
        let Some(ref callback) = self.on_heartbeat else {
            anyhow::bail!("heartbeat callback not configured");
        };
        info!(tasks = tasks.len(), alerts = alerts.len(), "heartbeat: working on items");
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            for (k, _) in &alerts {
                state.seen_alerts.insert(k.clone());
            }
            state.last_tasks = Some((tasks.clone(), std::time::Instant::now()));
        }
        let alert_text: Vec<String> = alerts.iter().map(|(_, d)| d.clone()).collect();
        let prompt = build_heartbeat_prompt(&tasks, &alert_text);
        let result = callback(prompt).await;

        let reply = match &result {
            Ok(r) => r.clone(),
            Err(e) => format!("(heartbeat run failed: {e})"),
        };
        let quiet = reply.to_uppercase().replace('_', "").contains(&HEARTBEAT_OK_TOKEN.replace('_', ""));
        if quiet {
            info!("heartbeat: OK (no action needed)");
        } else {
            info!(preview = %truncate_for_log(&reply, 200), "heartbeat: completed");
        }
        let done = self.move_done_tasks();
        if let Err(e) = self.append_log(&tasks, &alert_text, &reply, &done) {
            warn!(error = %e, "heartbeat: could not write the log");
        }
        result
    }

    /// Move `- [x]` tasks out of `HEARTBEAT.md`. Returns what was moved.
    fn move_done_tasks(&self) -> Vec<String> {
        let path = self.heartbeat_file();
        let Some(text) = self.read_heartbeat_file() else {
            return Vec::new();
        };
        let (kept, done) = take_done_tasks(&text);
        if done.is_empty() {
            return done;
        }
        if let Err(e) = write_atomic(&path, &kept) {
            warn!(error = %e, "heartbeat: could not remove done tasks from HEARTBEAT.md");
            return Vec::new();
        }
        done
    }

    fn append_log(
        &self,
        tasks: &[String],
        alerts: &[String],
        reply: &str,
        done: &[String],
    ) -> std::io::Result<()> {
        use std::io::Write;
        let now = chrono::Local::now();
        let dir = self.log_dir();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.md", now.format("%Y-%m-%d")));
        let mut entry = format!("\n## {}\n\n", now.format("%H:%M"));
        entry.push_str(&format!("Items: {} open task(s), {} new problem(s)\n", tasks.len(), alerts.len()));
        for t in tasks {
            entry.push_str(&format!("- [ ] {t}\n"));
        }
        for a in alerts {
            entry.push_str(&format!("- ⚠ {a}\n"));
        }
        entry.push_str("\nReply:\n\n");
        entry.push_str(&truncate_for_log(reply.trim(), MAX_LOGGED_REPLY_CHARS));
        entry.push('\n');
        if !done.is_empty() {
            entry.push_str("\nDone (moved out of HEARTBEAT.md):\n");
            for d in done {
                entry.push_str(d);
                entry.push('\n');
            }
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        f.write_all(entry.as_bytes())
    }

    /// Manually trigger a check-in (CLI or testing). `force` runs even when
    /// the task list is unchanged since the last run. With no open task and no
    /// problem there is nothing to send, so nothing is sent.
    pub async fn trigger_now(&self, force: bool) -> Option<anyhow::Result<String>> {
        let Some((tasks, alerts)) = self.collect_work(force) else {
            return Some(Ok(
                "HEARTBEAT_SKIPPED (no open `- [ ]` tasks in HEARTBEAT.md and no new problems)"
                    .to_string(),
            ));
        };
        self.on_heartbeat.as_ref()?;
        Some(self.run(tasks, alerts).await)
    }
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("md.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

fn truncate_for_log(s: &str, max_chars: usize) -> String {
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

// ─────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn only_open_checkbox_lines_are_work() {
        let md = "# Heartbeat\n\n## Open tasks\n- [ ] Restart TTS on 5003\n* [ ] Rotate logs\n- [ ]\n\
                  - [x] Install TTS\n\n## Notes\n- 2026-11-03 — Task COMPLETE\nCheck the deployments\n";
        assert_eq!(open_tasks(md), vec!["Restart TTS on 5003", "Rotate logs"]);
        assert!(HeartbeatService::is_heartbeat_empty(Some("# Tasks\n\nCheck the deployments\n- [x] done\n")));
        assert!(HeartbeatService::is_heartbeat_empty(None));
        assert!(!HeartbeatService::is_heartbeat_empty(Some("- [ ] Deploy v2.0\n")));
    }

    #[test]
    fn the_prompt_holds_the_items_not_the_file() {
        let notes = "x".repeat(200_000);
        let md = format!("- [ ] Fix port 5000\n\n## Notes\n{notes}\n");
        let p = build_heartbeat_prompt(&open_tasks(&md), &["cron job news failed".into()]);
        assert!(p.contains("Fix port 5000"));
        assert!(p.contains("cron job news failed"));
        assert!(p.len() < 3000, "the notes must not be sent: {} chars", p.len());
        assert!(p.contains(&HEARTBEAT_MAX_STEPS.to_string()));
    }

    #[test]
    fn a_huge_task_list_is_bounded() {
        let tasks: Vec<String> = (0..500).map(|i| format!("task number {i} with some words")).collect();
        let p = build_heartbeat_prompt(&tasks, &[]);
        assert!(p.chars().count() < MAX_ITEMS_CHARS + 2000, "{}", p.len());
        assert!(p.contains("list cut"));
    }

    #[test]
    fn done_tasks_are_taken_out_with_their_details() {
        let md = "# H\n- [x] Install TTS\n  verified 185,964 bytes\n- [ ] Rotate logs\n## Waiting\n- decide on gc\n";
        let (kept, done) = take_done_tasks(md);
        assert_eq!(kept, "# H\n- [ ] Rotate logs\n## Waiting\n- decide on gc\n");
        assert_eq!(done, vec!["- [x] Install TTS\n  verified 185,964 bytes"]);
    }

    fn counting_callback(n: Arc<AtomicUsize>, reply: &'static str) -> OnHeartbeatFn {
        Arc::new(move |_prompt| {
            n.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(reply.to_string()) })
        })
    }

    #[tokio::test]
    async fn nothing_to_do_means_no_model_call() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("HEARTBEAT.md"), "# H\n\n## Notes\nlots of old notes\n").unwrap();
        let n = Arc::new(AtomicUsize::new(0));
        let svc = HeartbeatService::new(dir.path().into(), None, Some(counting_callback(n.clone(), "x")), Some(60), true);
        svc.tick().await;
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_unchanged_task_list_is_not_retried_every_tick() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("HEARTBEAT.md"), "- [ ] needs Patrick's approval\n").unwrap();
        let n = Arc::new(AtomicUsize::new(0));
        let svc = HeartbeatService::new(dir.path().into(), None, Some(counting_callback(n.clone(), "Needs approval.")), Some(60), true);
        svc.tick().await;
        svc.tick().await;
        svc.tick().await;
        assert_eq!(n.load(Ordering::SeqCst), 1, "a blocked task must not run every tick");
        // A new task changes the list: worked on at once.
        std::fs::write(dir.path().join("HEARTBEAT.md"), "- [ ] needs Patrick's approval\n- [ ] rotate logs\n").unwrap();
        svc.tick().await;
        assert_eq!(n.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_detected_problem_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let n = Arc::new(AtomicUsize::new(0));
        let attention: AttentionFn = Arc::new(|| vec![("job1:100".into(), "cron job news failed".into())]);
        let svc = HeartbeatService::new(dir.path().into(), None, Some(counting_callback(n.clone(), "Looked at it.")), Some(60), true)
            .with_attention(attention);
        svc.tick().await;
        svc.tick().await;
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn results_go_to_the_log_and_done_tasks_leave_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let hb = dir.path().join("HEARTBEAT.md");
        std::fs::write(&hb, "# H\n- [ ] rotate logs\n").unwrap();
        // The "agent" ticks the task, as the prompt tells it to.
        let path = hb.clone();
        let callback: OnHeartbeatFn = Arc::new(move |_| {
            let path = path.clone();
            Box::pin(async move {
                std::fs::write(&path, "# H\n- [x] rotate logs\n").unwrap();
                Ok("Rotated logs: 3 files archived.".to_string())
            })
        });
        let svc = HeartbeatService::new(dir.path().into(), None, Some(callback), Some(60), true);
        svc.tick().await;
        assert_eq!(std::fs::read_to_string(&hb).unwrap(), "# H\n");
        let log = std::fs::read_dir(svc.log_dir()).unwrap().next().unwrap().unwrap().path();
        let log = std::fs::read_to_string(log).unwrap();
        assert!(log.contains("Rotated logs: 3 files archived."), "{log}");
        assert!(log.contains("- [x] rotate logs"), "{log}");
    }

    #[tokio::test]
    async fn test_trigger_now_no_callback() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("HEARTBEAT.md"), "- [ ] a\n").unwrap();
        let service = HeartbeatService::new(dir.path().into(), None, None, Some(60), true);
        assert!(service.trigger_now(true).await.is_none());
    }

    #[tokio::test]
    async fn test_trigger_now_with_callback() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("HEARTBEAT.md"), "- [ ] a\n").unwrap();
        let n = Arc::new(AtomicUsize::new(0));
        let service = HeartbeatService::new(dir.path().into(), None, Some(counting_callback(n, "HEARTBEAT_OK")), Some(60), true);
        let result = service.trigger_now(true).await;
        assert_eq!(result.unwrap().unwrap(), "HEARTBEAT_OK");
    }

    #[tokio::test]
    async fn test_stop_exits_loop() {
        let dir = tempfile::tempdir().unwrap();
        let service = Arc::new(HeartbeatService::new(dir.path().into(), None, None, Some(1), true));
        let svc = service.clone();
        let handle = tokio::spawn(async move { svc.start().await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        service.stop();
        assert!(handle.await.unwrap().is_ok());
    }
}
