//! How a scheduled job runs - shared by the gateway and `metis cron run`.
//!
//! Every model call resends everything gathered so far, so the cost of a run
//! grows with the square of its steps. A news job once made 11 calls and sent
//! 363k tokens to write one briefing. So:
//!
//! - **command jobs** (`payload.command`): Metis runs the command itself.
//!   Without a `message` no model is involved at all. With a `message`, the
//!   output goes to the model in ONE call with no tools - it writes, it can't
//!   go browsing.
//! - **agent jobs**: fresh history every run and a step cap
//!   (`payload.maxSteps`, default [`DEFAULT_MAX_STEPS`]).

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use metis_agent::agent_loop::AgentLoop;
use metis_cron::CronJob;

/// Model calls an agent job may make when it does not set `maxSteps`.
pub const DEFAULT_MAX_STEPS: usize = 12;
/// Seconds a command may run when the job does not set `timeoutSecs`.
const DEFAULT_TIMEOUT_SECS: u64 = 600;
/// Most command output handed to the model (characters).
const MAX_OUTPUT_FOR_MODEL: usize = 40_000;
/// Most command output kept as the result of a command-only job.
const MAX_OUTPUT_AS_RESULT: usize = 3_500;

pub struct CommandRun {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub took: Duration,
}

impl CommandRun {
    pub fn ok(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }

    fn failure(&self, command: &str) -> String {
        let why = if self.timed_out {
            format!("stopped after {} s (timeout)", self.took.as_secs())
        } else {
            match self.exit_code {
                Some(c) => format!("exit code {c}"),
                None => "killed".into(),
            }
        };
        let detail = last_lines(if self.stderr.trim().is_empty() { &self.stdout } else { &self.stderr }, 8);
        format!("command `{command}` failed ({why})\n{detail}")
    }
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Keep the first `max` characters, saying how much was cut.
fn clip(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}\n[... {} more characters not shown]", total - max)
}

/// Run `command` through the system shell in `cwd`, stopping it after `timeout`.
pub async fn run_command(command: &str, cwd: &Path, timeout: Duration) -> Result<CommandRun> {
    #[cfg(windows)]
    let mut std_cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("cmd");
        // /S + one pair of outer quotes: cmd takes the rest literally, so the
        // job's own quoting ("C:\path with spaces\x.py") survives as written.
        c.raw_arg(format!("/S /C \"{command}\""));
        c.creation_flags(0x0800_0000); // no console window
        c
    };
    #[cfg(not(windows))]
    let mut std_cmd = {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", command]);
        c
    };
    std_cmd
        .current_dir(cwd)
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut cmd = tokio::process::Command::from(std_cmd);
    cmd.kill_on_drop(true);

    let started = Instant::now();
    let child = cmd.spawn().map_err(|e| anyhow::anyhow!("cannot start `{command}`: {e}"))?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(out) => {
            let out = out?;
            Ok(CommandRun {
                exit_code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                timed_out: false,
                took: started.elapsed(),
            })
        }
        Err(_) => Ok(CommandRun {
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: true,
            took: started.elapsed(),
        }),
    }
}

/// The scheduler's delivery contract, added to the prompt when the reply goes
/// to a chat: without it the model narrates ("Done! Sent the headlines")
/// instead of writing the content.
pub fn delivery_prompt(message: &str) -> String {
    format!(
        "{message}\n\n[Metis scheduler note — not from the user: your final reply is \
         delivered to the user's chat EXACTLY as you write it. Write ONLY the content \
         itself. Do not send it with the message tool, do not describe what you did, do \
         not announce that something was sent, and do not add a greeting about this being \
         a scheduled task.]"
    )
}

/// The prompt for the one model call of a command job.
fn summary_prompt(message: &str, command: &str, output: &str) -> String {
    format!(
        "{message}\n\n[Metis ran `{command}` for this job just now (exit code 0). Its output is \
         below - it is everything you have; you have no tools in this run. Use only facts \
         from it, and if something asked for is not in it, say so instead of filling it in.]\n\
         ```\n{output}\n```"
    )
}

/// Run one scheduled job. `Err` marks the run as failed (and, for a job that
/// delivers, sends a failure notice instead of going quiet).
pub async fn run_job(agent: &AgentLoop, job: &CronJob, workspace: &Path) -> Result<String> {
    let p = &job.payload;
    // One session per job per day keeps `metis events` readable; the history
    // in it is NOT sent to the model (each run starts fresh).
    let session = format!("{}-{}", job.id, chrono::Utc::now().format("%Y%m%d"));
    let reply_to = match (p.deliver, p.to.as_deref()) {
        (true, Some(to)) => Some((p.channel.as_deref().unwrap_or("telegram"), to)),
        _ => None,
    };

    if let Some(command) = p.command.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        let timeout = Duration::from_secs(p.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS));
        let run = run_command(command, workspace, timeout).await?;
        tracing::info!(
            job = %job.name,
            exit_code = ?run.exit_code,
            timed_out = run.timed_out,
            took_ms = run.took.as_millis() as u64,
            "cron command finished"
        );
        if !run.ok() {
            bail!(run.failure(command));
        }
        if p.message.trim().is_empty() {
            let out = last_lines(&run.stdout, 40);
            return Ok(if out.is_empty() {
                format!("✓ `{command}` finished in {} s (no output)", run.took.as_secs())
            } else {
                clip(&out, MAX_OUTPUT_AS_RESULT)
            });
        }
        let mut prompt = summary_prompt(&p.message, command, &clip(&run.stdout, MAX_OUTPUT_FOR_MODEL));
        if reply_to.is_some() {
            prompt = delivery_prompt(&prompt);
        }
        return agent.process_scheduled(&session, &prompt, 1, false, reply_to).await;
    }

    let steps = p.max_steps.unwrap_or(DEFAULT_MAX_STEPS);
    let prompt = if reply_to.is_some() { delivery_prompt(&p.message) } else { p.message.clone() };
    agent.process_scheduled(&session, &prompt, steps, true, reply_to).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_command_runs_with_its_quoting_intact_and_reports_its_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let ok = run_command("echo \"two words\"", dir.path(), Duration::from_secs(20)).await.unwrap();
        assert!(ok.ok());
        assert!(ok.stdout.contains("two words"), "{}", ok.stdout);

        let bad = run_command("exit 3", dir.path(), Duration::from_secs(20)).await.unwrap();
        assert!(!bad.ok());
        assert_eq!(bad.exit_code, Some(3));
        assert!(bad.failure("exit 3").contains("exit code 3"));
    }

    #[tokio::test]
    async fn a_command_that_hangs_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let hang = "ping -n 30 127.0.0.1 >NUL";
        #[cfg(not(windows))]
        let hang = "sleep 30";
        let run = run_command(hang, dir.path(), Duration::from_millis(500)).await.unwrap();
        assert!(run.timed_out && !run.ok());
        assert!(run.failure(hang).contains("timeout"));
    }

    #[test]
    fn long_output_is_cut_and_says_so() {
        let text = "x".repeat(50);
        let out = clip(&text, 10);
        assert!(out.starts_with("xxxxxxxxxx\n"));
        assert!(out.contains("40 more characters"));
        assert_eq!(clip("short", 10), "short");
    }

    #[test]
    fn the_summary_prompt_says_the_output_is_all_there_is() {
        let p = summary_prompt("Summarize the news.", "python fetch.py", "BBC: headline");
        assert!(p.starts_with("Summarize the news."));
        assert!(p.contains("no tools") && p.contains("BBC: headline"));
    }
}
