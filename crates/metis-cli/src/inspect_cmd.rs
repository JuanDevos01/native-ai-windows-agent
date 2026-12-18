//! `metis agents` and `metis events` — look at the system, not at what the
//! agent says about it.
//!
//! `metis events` prints the harness's own record of a session: what the
//! person said, which tools ran, what they really returned, and what was
//! sent back. When the agent's account of a turn and this record disagree,
//! this record is the truth.

use std::time::SystemTime;

use anyhow::Result;
use colored::Colorize;

use metis_core::config::loader::load_config;
use metis_core::events::{Event, EventKind, EventLog, ExecStatus, ToolOutcome};

// ─────────────────────────────────────────────
// metis agents
// ─────────────────────────────────────────────

/// `metis agents` — every agent, its model, and whether that model can be
/// reached with the current configuration.
pub fn agents() -> Result<()> {
    let config = load_config(None);
    let providers = config.providers.to_map();

    println!();
    println!("  {}", "Agents".bold());
    println!();
    println!(
        "  {:<12} {:<34} {:<26} {}",
        "NAME".bold(),
        "MODEL".bold(),
        "PROVIDER".bold(),
        "PURPOSE".bold()
    );
    println!("  {}", "─".repeat(100));

    for a in config.agents.all_agents() {
        let provider = match metis_providers::registry::match_provider(&a.model, &providers) {
            Some((_, spec)) if spec.is_local => format!("{} (local)", spec.display_name).green(),
            Some((_, spec)) => spec.display_name.to_string().green(),
            None => "NOT CONFIGURED — no API key".red(),
        };
        let model = if a.model.trim().is_empty() {
            "(none)".dimmed().to_string()
        } else {
            a.model.clone()
        };
        println!(
            "  {:<12} {:<34} {:<26} {}",
            a.name.cyan(),
            model,
            provider,
            a.description.dimmed()
        );
    }

    let problems = config.agents.roster_problems();
    if !problems.is_empty() {
        println!();
        for p in problems {
            println!("  {} {p}", "⚠".yellow());
        }
    }
    if config.agents.roster.is_empty() {
        println!();
        println!(
            "  {}",
            "Add agents under agents.roster in ~/.metis/config.json, e.g.:".dimmed()
        );
        println!(
            "  {}",
            r#"  "roster": { "worker": { "model": "ollama/qwen2.5-coder", "description": "local file work" } }"#
                .dimmed()
        );
    }
    println!();
    Ok(())
}

// ─────────────────────────────────────────────
// metis events
// ─────────────────────────────────────────────

/// `metis events [SESSION] [--turns N]`
///
/// Without a session: list recorded sessions. With one: print its last N
/// turns. A session can be named by its key (`telegram:8582973375`), its file
/// stem (`telegram_8582973375`), or any unique fragment of either.
pub fn events(session: Option<String>, turns: usize) -> Result<()> {
    let log = EventLog::new(EventLog::default_dir());
    let sessions = log.sessions();

    let Some(wanted) = session else {
        return list_sessions(&log, &sessions);
    };

    let needle = wanted.replace(':', "_").to_lowercase();
    let matches: Vec<_> = sessions
        .iter()
        .filter(|(stem, _, _)| stem.to_lowercase().contains(&needle))
        .collect();
    let (stem, path, _) = match matches.as_slice() {
        [] => anyhow::bail!(
            "No recorded session matches \"{wanted}\". Run `metis events` to list them."
        ),
        [one] => *one,
        many => {
            // An exact stem wins; otherwise refuse to guess.
            match many.iter().find(|(s, _, _)| s.to_lowercase() == needle) {
                Some(exact) => *exact,
                None => anyhow::bail!(
                    "\"{wanted}\" matches {} sessions: {}. Be more specific.",
                    many.len(),
                    many.iter().map(|(s, _, _)| s.as_str()).collect::<Vec<_>>().join(", ")
                ),
            }
        }
    };

    let all = EventLog::read_file(path);
    print_session(stem, &all, turns);
    Ok(())
}

fn list_sessions(
    log: &EventLog,
    sessions: &[(String, std::path::PathBuf, SystemTime)],
) -> Result<()> {
    println!();
    if sessions.is_empty() {
        println!(
            "  No events recorded yet in {}.\n  They appear once the gateway or desktop has handled a message.",
            log.dir().display()
        );
        println!();
        return Ok(());
    }
    println!("  {}  ({})", "Recorded sessions".bold(), log.dir().display());
    println!();
    println!("  {:<44} {:>7} {:>6}  {}", "SESSION".bold(), "EVENTS".bold(), "TURNS".bold(), "LAST ACTIVITY".bold());
    println!("  {}", "─".repeat(84));
    for (stem, path, mtime) in sessions {
        let events = EventLog::read_file(path);
        let mut turns: Vec<&str> = events.iter().map(|e| e.turn.as_str()).collect();
        turns.dedup();
        let when: chrono::DateTime<chrono::Local> = (*mtime).into();
        println!(
            "  {:<44} {:>7} {:>6}  {}",
            stem.cyan(),
            events.len(),
            turns.len(),
            when.format("%Y-%m-%d %H:%M")
        );
    }
    println!();
    println!("  {}", "Show one: metis events <session> [--turns N]".dimmed());
    println!();
    Ok(())
}

/// One-line summary of a tool outcome.
fn outcome_line(o: &ToolOutcome) -> String {
    match o {
        ToolOutcome::Exec { exit_code, status, stdout, stderr, truncated, .. } => {
            let mark = match status {
                ExecStatus::Success => "✓ ran".green(),
                ExecStatus::Failed => "✗ failed".red(),
                ExecStatus::Timeout => "✗ timed out".red(),
                ExecStatus::NotRun => "⋯ NOT RUN (safety check)".yellow(),
            };
            let code = exit_code.map(|c| format!(" · exit {c}")).unwrap_or_default();
            let lines = stdout.lines().count();
            let err = if stderr.trim().is_empty() { String::new() } else { " · stderr".to_string() };
            let cut = if *truncated { " · truncated" } else { "" };
            format!("{mark}{code} · {lines} line(s) stdout{err}{cut}")
        }
        ToolOutcome::Ok { output, truncated } => format!(
            "{} · {} chars{}",
            "✓ ok".green(),
            output.chars().count(),
            if *truncated { " · truncated" } else { "" }
        ),
        ToolOutcome::Failed { error } => format!("{} {}", "✗".red(), first_line(error, 120)),
    }
}

fn first_line(s: &str, max: usize) -> String {
    let line = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() > max {
        format!("{}…", line.chars().take(max).collect::<String>())
    } else {
        line.to_string()
    }
}

/// Indented preview of the first lines of some output.
fn preview(s: &str, lines: usize) -> String {
    s.lines()
        .filter(|l| !l.trim().is_empty())
        .take(lines)
        .map(|l| format!("              │ {}", first_line(l, 110)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn print_session(stem: &str, all: &[Event], turns: usize) {
    // Keep the last N distinct turns, in order.
    let mut order: Vec<&str> = Vec::new();
    for e in all {
        if order.last() != Some(&e.turn.as_str()) && !order.contains(&e.turn.as_str()) {
            order.push(&e.turn);
        }
    }
    let keep: Vec<&str> = order.iter().rev().take(turns.max(1)).rev().copied().collect();

    println!();
    println!(
        "  {}  — last {} of {} turn(s)",
        stem.cyan().bold(),
        keep.len(),
        order.len()
    );
    for turn in keep {
        println!();
        println!("  {}", format!("── turn {turn} ").dimmed());
        for e in all.iter().filter(|e| e.turn == turn) {
            let t: chrono::DateTime<chrono::Local> = e.ts.into();
            let ts = t.format("%H:%M:%S").to_string().dimmed();
            let who = e.agent.as_str();
            match &e.event {
                EventKind::UserMessage { text } => {
                    println!("  {ts}  {:<8} {}", "user".bold(), first_line(text, 110));
                }
                EventKind::ToolCall { tool, args, .. } => {
                    let a = args.to_string();
                    println!("  {ts}  {:<8} → {} {}", who, tool.yellow(), first_line(&a, 90).dimmed());
                }
                EventKind::ToolResult { tool, outcome, .. } => {
                    println!("  {ts}  {:<8} ← {} {}", who, tool, outcome_line(outcome));
                    let body = match outcome {
                        ToolOutcome::Exec { stdout, stderr, .. } => {
                            if stdout.trim().is_empty() { stderr.clone() } else { stdout.clone() }
                        }
                        ToolOutcome::Ok { output, .. } => output.clone(),
                        ToolOutcome::Failed { .. } => String::new(),
                    };
                    let p = preview(&body, 4);
                    if !p.is_empty() {
                        println!("{}", p.dimmed());
                    }
                }
                EventKind::Thinking { text } => {
                    println!("  {ts}  {:<8} {} {}", who, "thinks:".dimmed(), first_line(text, 100).dimmed());
                }
                EventKind::AgentReply { text } => {
                    println!("  {ts}  {:<8} {} {}", who, "reply:".bold(), first_line(text, 100));
                }
                EventKind::Delegation { to_agent, task } => {
                    println!("  {ts}  {:<8} ⇢ {} {}", who, to_agent.cyan(), first_line(task, 90));
                }
                EventKind::DelegationResult { from_agent, text } => {
                    println!("  {ts}  {:<8} ⇠ {} {}", who, from_agent.cyan(), first_line(text, 90));
                }
            }
        }
    }
    println!();
}

// ─────────────────────────────────────────────
// metis digest
// ─────────────────────────────────────────────

/// Upper bound on the digest, so the daily reflection reading it stays cheap.
const DIGEST_MAX_CHARS: usize = 8000;

/// `metis digest [--date YYYY-MM-DD]` — a compact, factual account of one
/// local day across every session: what ran, what failed, what the person
/// asked. Built from the event log by Metis, not by the model. Defaults to
/// yesterday.
pub fn digest(date: Option<String>) -> Result<()> {
    let day = match date {
        Some(d) => chrono::NaiveDate::parse_from_str(d.trim(), "%Y-%m-%d")
            .map_err(|_| anyhow::anyhow!("--date must look like 2026-11-25, got \"{d}\""))?,
        None => chrono::Local::now().date_naive() - chrono::Duration::days(1),
    };
    let jobs = metis_core::utils::get_data_path().join("cron").join("jobs.json");
    print!("{}", build_digest(&EventLog::new(EventLog::default_dir()), day, Some(&jobs)));
    Ok(())
}

fn build_digest(log: &EventLog, day: chrono::NaiveDate, jobs: Option<&std::path::Path>) -> String {
    use std::collections::BTreeMap;
    use std::fmt::Write;

    let on_day = |e: &Event| e.ts.with_timezone(&chrono::Local).date_naive() == day;
    let day_start: SystemTime = day
        .and_hms_opt(0, 0, 0)
        .and_then(|t| t.and_local_timezone(chrono::Local).earliest())
        .map(Into::into)
        .unwrap_or(SystemTime::UNIX_EPOCH);

    #[derive(Default)]
    struct S {
        turns: Vec<String>,
        calls: usize,
        failed: usize,
        asked: Vec<String>,
        last_reply: Option<String>,
    }
    let mut sessions: BTreeMap<String, S> = BTreeMap::new();
    let mut failures: Vec<String> = Vec::new();
    for (_, path, mtime) in log.sessions() {
        // A file last written before the day began holds nothing from it.
        if mtime < day_start {
            continue;
        }
        for e in EventLog::read_file(&path).into_iter().filter(|e| on_day(e)) {
            let s = sessions.entry(e.session.clone()).or_default();
            if !s.turns.contains(&e.turn) {
                s.turns.push(e.turn.clone());
            }
            let when = e.ts.with_timezone(&chrono::Local).format("%H:%M");
            match &e.event {
                EventKind::UserMessage { text } => {
                    let background = e.session.starts_with("cron:") || e.session.starts_with("heartbeat:");
                    if !background && s.asked.len() < 3 {
                        s.asked.push(first_line(text, 100));
                    }
                }
                EventKind::ToolCall { .. } => s.calls += 1,
                EventKind::ToolResult { tool, outcome, .. } => {
                    let why = match outcome {
                        ToolOutcome::Exec { status: ExecStatus::Success, .. } | ToolOutcome::Ok { .. } => None,
                        ToolOutcome::Exec { status, stderr, command, .. } => Some(format!(
                            "{} `{}`{}",
                            match status {
                                ExecStatus::Timeout => "timed out",
                                ExecStatus::NotRun => "not run",
                                _ => "failed",
                            },
                            first_line(command, 60),
                            if stderr.trim().is_empty() {
                                String::new()
                            } else {
                                format!(": {}", first_line(stderr, 100))
                            }
                        )),
                        ToolOutcome::Failed { error } => Some(format!("{tool}: {}", first_line(error, 100))),
                    };
                    if let Some(why) = why {
                        s.failed += 1;
                        if failures.len() < 15 {
                            failures.push(format!("{when} {} - {why}", e.session));
                        }
                    }
                }
                EventKind::AgentReply { text } => s.last_reply = Some(first_line(text, 100)),
                _ => {}
            }
        }
    }

    let mut out = String::new();
    let _ = writeln!(out, "Metis digest for {day} (local time) - recorded by Metis from the event log.\n");
    if sessions.is_empty() {
        let _ = writeln!(out, "No activity was recorded on this day.");
    }
    let _ = writeln!(out, "Sessions:");
    for (name, s) in &sessions {
        let _ = writeln!(
            out,
            "- {name}: {} turn(s), {} tool call(s), {} failed",
            s.turns.len(),
            s.calls,
            s.failed
        );
        for a in &s.asked {
            let _ = writeln!(out, "    asked: {a}");
        }
        if let Some(r) = &s.last_reply {
            let _ = writeln!(out, "    last reply: {r}");
        }
    }
    if !failures.is_empty() {
        let _ = writeln!(out, "\nFailures (first {}):", failures.len());
        for f in &failures {
            let _ = writeln!(out, "- {f}");
        }
    }
    if let Some(store) = jobs
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<metis_cron::types::CronStore>(&t).ok())
    {
        let _ = writeln!(out, "\nScheduled jobs (enabled):");
        for j in store.jobs.iter().filter(|j| j.enabled) {
            let status = match &j.state.last_status {
                Some(metis_cron::types::JobStatus::Error) => format!(
                    "last run FAILED: {}",
                    first_line(j.state.last_error.as_deref().unwrap_or("no error text"), 100)
                ),
                Some(s) => format!("last run {s:?}").to_lowercase(),
                None => "never run".to_string(),
            };
            let _ = writeln!(out, "- {} ({}): {status}", j.name, j.id);
        }
    }
    if out.chars().count() > DIGEST_MAX_CHARS {
        out = out.chars().take(DIGEST_MAX_CHARS).collect();
        out.push_str("\n… (digest cut at 8000 characters)\n");
    }
    out
}

#[cfg(test)]
mod digest_tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn a_digest_states_what_ran_and_what_failed_on_that_day_only() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::new(dir.path());
        let at = |d: u32| {
            chrono::Local
                .with_ymd_and_hms(2026, 11, d, 9, 0, 0)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        let ev = |d: u32, turn: &str, kind: EventKind| {
            let mut e = Event::new("telegram:1", turn, "main", kind);
            e.ts = at(d);
            e
        };
        let events = vec![
            ev(25, "t1", EventKind::UserMessage { text: "send me the news".into() }),
            ev(25, "t1", EventKind::ToolCall { call_id: "c".into(), tool: "exec".into(), args: serde_json::json!({}) }),
            ev(25, "t1", EventKind::ToolResult {
                call_id: "c".into(),
                tool: "exec".into(),
                outcome: ToolOutcome::Exec {
                    command: "python news.py".into(),
                    exit_code: Some(1),
                    status: ExecStatus::Failed,
                    stdout: String::new(),
                    stderr: "ModuleNotFoundError: feedparser".into(),
                    truncated: false,
                },
            }),
            ev(25, "t1", EventKind::AgentReply { text: "The news script failed.".into() }),
            ev(24, "t0", EventKind::UserMessage { text: "from the day before".into() }),
        ];
        let lines: Vec<String> = events.iter().map(|e| serde_json::to_string(e).unwrap()).collect();
        std::fs::write(dir.path().join("telegram_1.jsonl"), lines.join("\n") + "\n").unwrap();

        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 25).unwrap();
        let d = build_digest(&log, day, None);
        assert!(d.contains("telegram:1: 1 turn(s), 1 tool call(s), 1 failed"), "{d}");
        assert!(d.contains("asked: send me the news"), "{d}");
        assert!(d.contains("ModuleNotFoundError: feedparser"), "{d}");
        assert!(!d.contains("from the day before"), "{d}");
    }
}

/// What every model call starts with, part by part, with sizes.
///
/// The system prompt and the tool definitions are sent again on every single
/// call of every turn, so their size multiplies by the number of steps. This
/// builds them exactly the way the agent does, from the live workspace.
pub fn context(show: Option<String>) -> Result<()> {
    let config = load_config(None);
    let agent = crate::agent_builder::build_agent_loop(&config)?;
    let parts = agent.context().system_prompt_parts();
    let tools: Vec<(String, usize)> = agent
        .tools()
        .get_definitions()
        .iter()
        .map(|d| (d.function.name.clone(), serde_json::to_string(d).map(|s| s.len()).unwrap_or(0)))
        .collect();

    if let Some(what) = show {
        let what = what.to_lowercase();
        for (label, text) in &parts {
            if label.to_lowercase().contains(&what) {
                println!("{text}");
                return Ok(());
            }
        }
        if what.starts_with("tool") {
            for d in agent.tools().get_definitions() {
                println!("{}", serde_json::to_string_pretty(&d)?);
            }
            return Ok(());
        }
        anyhow::bail!("no part matches `{what}` - run `metis context` to see the part names");
    }

    // ~4 characters per token for English text and JSON; a guide, not a bill.
    let tok = |chars: usize| (chars + 3) / 4;
    println!();
    println!("  {}", "Sent with EVERY model call".bold());
    println!("  {:<44} {:>9} {:>9}", "part", "chars", "~tokens");
    let mut total = 0;
    for (label, text) in &parts {
        let n = text.chars().count();
        total += n;
        println!("  {:<44} {:>9} {:>9}", label, n, tok(n));
    }
    let tools_total: usize = tools.iter().map(|(_, n)| n).sum();
    total += tools_total;
    println!("  {:<44} {:>9} {:>9}", format!("tool definitions ({} tools)", tools.len()), tools_total, tok(tools_total));
    println!("  {:<44} {:>9} {:>9}", "TOTAL".bold(), total, tok(total));
    println!();
    println!("  Largest tool definitions:");
    let mut sorted = tools.clone();
    sorted.sort_by(|a, b| b.1.cmp(&a.1));
    for (name, n) in sorted.iter().take(12) {
        println!("    {:<30} {:>7} chars  ~{} tokens", name, n, tok(*n));
    }
    println!();
    println!("  Not counted: recalled memories (added per message), the conversation so far, and");
    println!("  tool results - all of which are also resent on every later call of the turn.");
    println!("  Show one part in full: metis context --show <part>   (e.g. --show skills, --show tools)");
    Ok(())
}
