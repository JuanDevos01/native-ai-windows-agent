//! Keep the gateway running: start it at logon, restart it when it stops, and
//! swap in a new build without leaving Metis down if the new build is broken.
//!
//! Everything lives under `~/.metis`:
//!
//! | path                       | what                                                     |
//! |----------------------------|----------------------------------------------------------|
//! | `bin/metis.exe`            | the copy the gateway runs from - `cargo build` never     |
//! |                            | hits a locked `target\release\metis.exe` again           |
//! | `bin/metis-watchdog.exe`   | the copy the watchdog runs from - an update never        |
//! |                            | touches the running watchdog                             |
//! | `bin/metis.old.exe`        | the build before the last update (`metis update --rollback`) |
//! | `watchdog/watchdog.pid`    | the running watchdog                                     |
//! | `watchdog/hold`            | present while an update swaps files: don't start         |
//! | `watchdog/workdir`         | where the build came from; the gateway runs there so it  |
//! |                            | finds the shipped skills and the WhatsApp bridge         |
//! | `logs/watchdog.log`        | every start, stop and restart, with the reason           |
//! | `logs/gateway.log`         | the gateway's own output                                 |
//!
//! The supervising loop and `metis update` are plain Rust and work on any OS;
//! only `install` (Task Scheduler) is Windows-specific.

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::gateway;

/// Name of the Task Scheduler entry.
pub const TASK_NAME: &str = "Metis Watchdog";
/// How often the watchdog looks at the gateway.
const POLL: Duration = Duration::from_secs(2);
/// A gateway that ran at least this long before stopping was healthy; the
/// next failure starts the backoff from the beginning again.
const STABLE_AFTER: Duration = Duration::from_secs(120);
/// Longest wait between restarts of a gateway that keeps crashing.
const MAX_BACKOFF_S: u64 = 300;
/// An update that died mid-way must not keep the gateway down forever.
const HOLD_EXPIRES: Duration = Duration::from_secs(15 * 60);
/// `Command` flag: don't open a console window for the child.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Subcommand)]
pub enum WatchdogCommands {
    /// Copy this build to ~/.metis/bin, start the watchdog at every logon, and start it now
    Install {
        /// Register only; don't start the watchdog now
        #[arg(long, default_value_t = false)]
        no_start: bool,
    },
    /// Remove the logon task and stop the watchdog and the gateway it runs
    Uninstall,
    /// Start the installed watchdog now
    Start,
    /// Stop the watchdog and its gateway (the logon task stays installed)
    Stop,
    /// Show whether the watchdog and the gateway are running
    Status,
    /// Run the watchdog in this window (this is what the logon task runs)
    Run,
}

pub async fn dispatch(action: WatchdogCommands) -> Result<()> {
    match action {
        WatchdogCommands::Install { no_start } => install(no_start),
        WatchdogCommands::Uninstall => uninstall(),
        WatchdogCommands::Start => start_installed(),
        WatchdogCommands::Stop => stop(),
        WatchdogCommands::Status => status(),
        WatchdogCommands::Run => run_loop().await,
    }
}

// ─────────────────────────────────────────────
// Paths
// ─────────────────────────────────────────────

fn data() -> PathBuf {
    metis_core::utils::get_data_path()
}
fn bin_dir() -> PathBuf {
    data().join("bin")
}
fn bin_exe(stem: &str) -> PathBuf {
    bin_dir().join(format!("{stem}{}", std::env::consts::EXE_SUFFIX))
}
fn gateway_exe() -> PathBuf {
    bin_exe("metis")
}
fn watchdog_exe() -> PathBuf {
    bin_exe("metis-watchdog")
}
fn backup_exe() -> PathBuf {
    bin_exe("metis.old")
}
fn state_dir() -> PathBuf {
    data().join("watchdog")
}
fn watchdog_pid_path() -> PathBuf {
    state_dir().join("watchdog.pid")
}
fn hold_path() -> PathBuf {
    state_dir().join("hold")
}
fn workdir_path() -> PathBuf {
    state_dir().join("workdir")
}
fn logs_dir() -> PathBuf {
    data().join("logs")
}
fn watchdog_log() -> PathBuf {
    logs_dir().join("watchdog.log")
}
fn gateway_log() -> PathBuf {
    logs_dir().join("gateway.log")
}

/// Where a build should run from so it finds what ships beside it (skills,
/// bridge): the repo root for `<root>/target/<profile>/metis.exe`, otherwise
/// the folder the exe is in.
fn workdir_for(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let profile_dir = dir.parent();
    if profile_dir.and_then(|p| p.file_name()).map(|n| n == "target").unwrap_or(false) {
        return profile_dir.and_then(|p| p.parent()).map(Path::to_path_buf);
    }
    Some(dir.to_path_buf())
}

fn remember_workdir(source_exe: &Path) {
    // An update from bin/metis.old.exe (a rollback) keeps the folder we had.
    if source_exe.starts_with(bin_dir()) {
        return;
    }
    if let Some(dir) = workdir_for(source_exe) {
        let _ = fs::create_dir_all(state_dir());
        let _ = fs::write(workdir_path(), dir.to_string_lossy().as_bytes());
    }
}

fn gateway_workdir() -> PathBuf {
    fs::read_to_string(workdir_path())
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| p.is_dir())
        .unwrap_or_else(data)
}

// ─────────────────────────────────────────────
// Logging
// ─────────────────────────────────────────────

/// Move `path` aside once it grows past `max` bytes (one old copy is kept).
fn rotate(path: &Path, max: u64) {
    if fs::metadata(path).map(|m| m.len() > max).unwrap_or(false) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = fs::rename(path, PathBuf::from(old));
    }
}

fn log(msg: &str) {
    let line = format!("{} {msg}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    let path = watchdog_log();
    let _ = fs::create_dir_all(logs_dir());
    rotate(&path, 1_000_000);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
    eprint!("{line}");
}

fn tail(path: &Path, lines: usize) -> Vec<String> {
    let text = fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let all: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    all[all.len().saturating_sub(lines)..].iter().map(|s| s.to_string()).collect()
}

fn human(d: Duration) -> String {
    let s = d.as_secs();
    if s < 120 {
        format!("{s}s")
    } else if s < 7200 {
        format!("{}m", s / 60)
    } else {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    }
}

/// Wait before restarting after the n-th quick failure in a row: 5 s, 10 s,
/// 20 s ... capped at 5 minutes. Even the first restart waits a little, so
/// `metis gateway --restart` (stop, pause, start) is not raced into running
/// two gateways.
fn backoff(quick_failures: u32) -> Duration {
    let secs = 5u64.saturating_mul(1u64 << quick_failures.min(10));
    Duration::from_secs(secs.min(MAX_BACKOFF_S))
}

// ─────────────────────────────────────────────
// Processes
// ─────────────────────────────────────────────

fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// When `pid` started, if it is running. `UNIX_EPOCH` means "running, start
/// time unknown" (another user's elevated process, or a non-Windows system).
#[cfg(windows)]
fn process_started(pid: u32) -> Option<SystemTime> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, FILETIME, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return (GetLastError() == ERROR_ACCESS_DENIED).then_some(SystemTime::UNIX_EPOCH);
        }
        let mut code: u32 = 0;
        let running = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE as u32;
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        let got_times = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        CloseHandle(h);
        if !running {
            return None;
        }
        if !got_times {
            return Some(SystemTime::UNIX_EPOCH);
        }
        // FILETIME counts 100 ns ticks since 1601-01-01.
        let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
        let unix_ticks = ticks.saturating_sub(116_444_736_000_000_000);
        Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(unix_ticks.saturating_mul(100)))
    }
}

#[cfg(not(windows))]
fn process_started(pid: u32) -> Option<SystemTime> {
    let alive = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    alive.then_some(SystemTime::UNIX_EPOCH)
}

/// The pid in a pid file, if that process is still the one that wrote it.
///
/// A pid file outlives a crash, and Windows hands the number to the next new
/// process - a running process that started *after* the file was written is
/// someone else, not our gateway.
fn live_pid_in(path: &Path) -> Option<u32> {
    let pid = read_pid(path)?;
    let started = process_started(pid)?;
    if let Ok(written) = fs::metadata(path).and_then(|m| m.modified()) {
        if started > written + Duration::from_secs(5) {
            return None;
        }
    }
    Some(pid)
}

fn gateway_pid() -> Option<u32> {
    live_pid_in(&gateway::gateway_pid_path())
}

fn watchdog_pid() -> Option<u32> {
    live_pid_in(&watchdog_pid_path()).filter(|p| *p != std::process::id())
}

fn no_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Start `<bin>/metis.exe gateway` in the background with its output in
/// logs/gateway.log. Falls back to this exe if nothing is installed yet.
fn start_gateway() -> Result<Child> {
    fs::create_dir_all(logs_dir())?;
    rotate(&gateway_log(), 5_000_000);
    let out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(gateway_log())
        .context("failed to open logs/gateway.log")?;
    let err = out.try_clone()?;
    let program = if gateway_exe().exists() {
        gateway_exe()
    } else {
        std::env::current_exe().context("cannot find the metis executable")?
    };
    let mut cmd = Command::new(&program);
    cmd.arg("gateway")
        .current_dir(gateway_workdir())
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    no_window(&mut cmd)
        .spawn()
        .with_context(|| format!("failed to start {}", program.display()))
}

/// Run `exe --version` and return what it prints. A build that can't even do
/// that is not put in place.
fn verify_exe(exe: &Path) -> Result<String> {
    let mut cmd = Command::new(exe);
    cmd.arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = no_window(&mut cmd)
        .spawn()
        .with_context(|| format!("{} does not start", exe.display()))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait()?.is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            bail!("{} --version did not finish within 20 s", exe.display());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = child.wait_with_output()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || !text.to_lowercase().contains("metis") {
        bail!(
            "{} --version failed ({}): {}{}",
            exe.display(),
            out.status,
            text,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(text.lines().next().unwrap_or_default().to_string())
}

/// Stop a process tree by pid (the watchdog and the gateway it started).
fn kill_tree(pid: u32) -> Result<()> {
    #[cfg(windows)]
    let out = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).output()?;
    // SIGINT: the watchdog's Ctrl+C handler also stops its gateway.
    #[cfg(not(windows))]
    let out = Command::new("kill").args(["-INT", &pid.to_string()]).output()?;
    if !out.status.success() && process_started(pid).is_some() {
        bail!("could not stop pid {pid}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

async fn wait_until_gone(pid: u32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while process_started(pid).is_some() {
        if Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    true
}

// ─────────────────────────────────────────────
// The hold file (an update is swapping files)
// ─────────────────────────────────────────────

fn hold_active() -> bool {
    let Ok(meta) = fs::metadata(hold_path()) else { return false };
    let age = meta.modified().ok().and_then(|m| m.elapsed().ok()).unwrap_or_default();
    if age > HOLD_EXPIRES {
        let _ = fs::remove_file(hold_path());
        log("an update left its hold file behind for over 15 minutes - removed it, starting the gateway again");
        return false;
    }
    true
}

/// Keeps the watchdog from starting the gateway while it exists.
struct Hold;
impl Hold {
    fn take() -> Result<Self> {
        fs::create_dir_all(state_dir())?;
        fs::write(hold_path(), std::process::id().to_string()).context("failed to write the hold file")?;
        Ok(Hold)
    }
}
impl Drop for Hold {
    fn drop(&mut self) {
        let _ = fs::remove_file(hold_path());
    }
}

// ─────────────────────────────────────────────
// The watchdog loop
// ─────────────────────────────────────────────

async fn run_loop() -> Result<()> {
    fs::create_dir_all(state_dir())?;
    if let Some(pid) = watchdog_pid() {
        bail!("a watchdog is already running (pid {pid}) - `metis watchdog status` shows it");
    }
    fs::write(watchdog_pid_path(), std::process::id().to_string())?;
    log(&format!(
        "watchdog started (pid {}); gateway: {} in {}",
        std::process::id(),
        gateway_exe().display(),
        gateway_workdir().display()
    ));

    let mut child: Option<(Child, Instant)> = None;
    let mut quick_failures: u32 = 0;
    let mut next_start = Instant::now();
    let mut outside_reported: Option<u32> = None;

    loop {
        if let Some((proc_, started)) = child.as_mut() {
            match proc_.try_wait() {
                Ok(Some(status)) => {
                    let up = started.elapsed();
                    let how = status.code().map(|c| format!("exit code {c}")).unwrap_or_else(|| "killed".into());
                    let pid = proc_.id();
                    child = None;
                    if hold_active() {
                        log(&format!("gateway (pid {pid}) stopped for an update ({how}, ran {})", human(up)));
                        quick_failures = 0;
                        next_start = Instant::now();
                    } else {
                        quick_failures = if up < STABLE_AFTER { quick_failures + 1 } else { 0 };
                        let wait = backoff(quick_failures);
                        log(&format!(
                            "gateway (pid {pid}) STOPPED: {how} after {} - restarting in {}{}",
                            human(up),
                            human(wait),
                            if quick_failures > 1 {
                                format!(" ({} quick failures in a row; see logs/gateway.log)", quick_failures)
                            } else {
                                String::new()
                            }
                        ));
                        next_start = Instant::now() + wait;
                    }
                }
                Ok(None) => {}
                Err(e) => log(&format!("cannot check the gateway: {e}")),
            }
        }

        if child.is_none() && Instant::now() >= next_start && !hold_active() {
            match gateway_pid() {
                // Someone ran `metis gateway` themselves. Never start a second
                // one (two gateways answer every message twice) and never
                // kill theirs - take over once it stops.
                Some(pid) => {
                    if outside_reported != Some(pid) {
                        log(&format!(
                            "a gateway started outside the watchdog is running (pid {pid}) - \
                             leaving it alone, will start one when it stops"
                        ));
                        outside_reported = Some(pid);
                    }
                }
                None => {
                    outside_reported = None;
                    match start_gateway() {
                        Ok(c) => {
                            log(&format!("gateway started (pid {})", c.id()));
                            child = Some((c, Instant::now()));
                        }
                        Err(e) => {
                            quick_failures += 1;
                            let wait = backoff(quick_failures);
                            log(&format!("could not start the gateway: {e:#} - trying again in {}", human(wait)));
                            next_start = Instant::now() + wait;
                        }
                    }
                }
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(POLL) => {}
            _ = tokio::signal::ctrl_c() => {
                log("watchdog stopping (Ctrl+C) - stopping its gateway too");
                if let Some((mut c, _)) = child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                break;
            }
        }
    }
    let _ = fs::remove_file(watchdog_pid_path());
    Ok(())
}

// ─────────────────────────────────────────────
// Update: stop -> swap -> verify -> start, roll back on failure
// ─────────────────────────────────────────────

/// Replace the gateway's exe with `from` (default: the exe running this
/// command, i.e. run `target\release\metis.exe update` after a build).
pub async fn update(from: Option<PathBuf>, rollback: bool, verify_secs: u64) -> Result<()> {
    let source = match (rollback, from) {
        (true, _) => {
            if !backup_exe().exists() {
                bail!("there is no previous build to roll back to ({} is missing)", backup_exe().display());
            }
            backup_exe()
        }
        (false, Some(p)) => p,
        (false, None) => std::env::current_exe().context("cannot find this executable")?,
    };
    if !source.is_file() {
        bail!("{} does not exist", source.display());
    }
    if same_file(&source, &gateway_exe()) {
        bail!(
            "{} is already the installed build. Run update from the new build instead, e.g.\n  \
             target\\release\\metis.exe update",
            source.display()
        );
    }
    fs::create_dir_all(bin_dir())?;

    // 1. Check the new build before touching anything.
    let staged = bin_exe("metis.new");
    fs::copy(&source, &staged).with_context(|| format!("failed to copy {}", source.display()))?;
    let new_version = match verify_exe(&staged) {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_file(&staged);
            return Err(e.context("the new build failed its check - nothing was changed"));
        }
    };
    let old_version = verify_exe(&gateway_exe()).unwrap_or_else(|_| "(none installed)".into());
    println!("  installed: {old_version}");
    println!("  new:       {new_version}");

    // 2. Stop the gateway; the hold keeps the watchdog from restarting it.
    let hold = Hold::take()?;
    stop_gateway().await?;

    // 3. Swap. Renaming works even if something still has the exe open.
    if gateway_exe().exists() {
        // A rollback parks the current build first, then makes it the backup.
        let aside = if rollback { bin_exe("metis.swap") } else { backup_exe() };
        if aside.exists() {
            fs::remove_file(&aside).with_context(|| format!("cannot remove {}", aside.display()))?;
        }
        fs::rename(gateway_exe(), &aside).context("cannot move the installed metis aside")?;
        fs::rename(&staged, gateway_exe()).context("cannot put the new metis in place")?;
        if rollback {
            fs::remove_file(backup_exe())?;
            fs::rename(&aside, backup_exe())?;
        }
    } else {
        fs::rename(&staged, gateway_exe()).context("cannot put the new metis in place")?;
    }
    remember_workdir(&source);

    // 4. Start it and watch that it stays up.
    let since = SystemTime::now();
    drop(hold);
    let launched_by = launch_gateway()?;
    println!("  started by {launched_by}; checking it stays up for {verify_secs} s ...");
    match wait_healthy(since, verify_secs).await {
        Ok(pid) => {
            println!("  ✓ updated - gateway running (pid {pid})");
            if backup_exe().exists() {
                println!("  previous build kept; `metis update --rollback` puts it back");
            }
            log(&format!("updated: {old_version} -> {new_version} (gateway pid {pid})"));
            Ok(())
        }
        Err(why) => {
            log(&format!("update to {new_version} FAILED: {why:#} - rolling back"));
            println!("  ✗ {why:#}");
            println!("  last lines of {}:", gateway_log().display());
            for l in tail(&gateway_log(), 15) {
                println!("    {l}");
            }
            if !backup_exe().exists() {
                bail!("the new build does not stay up and there is no previous build to go back to");
            }
            let hold = Hold::take()?;
            stop_gateway().await?;
            let failed = bin_exe("metis.failed");
            let _ = fs::remove_file(&failed);
            fs::rename(gateway_exe(), &failed)?;
            fs::rename(backup_exe(), gateway_exe())?;
            let since = SystemTime::now();
            drop(hold);
            launch_gateway()?;
            match wait_healthy(since, verify_secs.min(10)).await {
                Ok(pid) => bail!(
                    "update rolled back: the previous build ({old_version}) is running again (pid {pid}); \
                     the failed build is at {}",
                    failed.display()
                ),
                Err(e) => bail!("update rolled back, but the previous build does not stay up either: {e:#}"),
            }
        }
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Stop the running gateway (whoever started it) and wait until it is gone.
async fn stop_gateway() -> Result<()> {
    let Some(pid) = gateway_pid() else { return Ok(()) };
    println!("  stopping the gateway (pid {pid}) ...");
    gateway::stop_existing_gateway_process()?;
    if !wait_until_gone(pid, Duration::from_secs(15)).await {
        bail!("the gateway (pid {pid}) did not stop within 15 s");
    }
    Ok(())
}

/// Get a gateway going after an update: the watchdog does it if it runs;
/// otherwise start the watchdog task if installed, else the gateway directly.
fn launch_gateway() -> Result<&'static str> {
    if watchdog_pid().is_some() {
        return Ok("the watchdog");
    }
    if cfg!(windows) && task_installed() {
        run_task()?;
        return Ok("the watchdog (started it)");
    }
    start_gateway()?;
    Ok("this command (no watchdog running)")
}

async fn wait_healthy(since: SystemTime, stay_up_secs: u64) -> Result<u32> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let pid = loop {
        let fresh = fs::metadata(gateway::gateway_pid_path())
            .and_then(|m| m.modified())
            .map(|m| m >= since)
            .unwrap_or(false);
        if let (true, Some(pid)) = (fresh, gateway_pid()) {
            break pid;
        }
        if Instant::now() > deadline {
            bail!("the gateway did not start within 60 s");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let until = Instant::now() + Duration::from_secs(stay_up_secs);
    while Instant::now() < until {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if gateway_pid() != Some(pid) {
            bail!("the gateway (pid {pid}) stopped within {stay_up_secs} s of starting");
        }
    }
    Ok(pid)
}

// ─────────────────────────────────────────────
// Install / uninstall / start / stop / status
// ─────────────────────────────────────────────

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Task Scheduler definition. Written as XML because `schtasks /Create` on
/// its own would stop the task after 3 days and never start it on battery.
fn task_xml(user: &str, watchdog: &Path) -> String {
    let conhost = std::env::var("SystemRoot")
        .map(|r| format!(r"{r}\System32\conhost.exe"))
        .unwrap_or_else(|_| r"C:\Windows\System32\conhost.exe".into());
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Starts the Metis gateway at logon and restarts it if it stops. Remove with: metis watchdog uninstall</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{conhost}</Command>
      <Arguments>--headless "{exe}" watchdog run</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        user = xml_escape(user),
        conhost = xml_escape(&conhost),
        exe = xml_escape(&watchdog.to_string_lossy()),
    )
}

fn schtasks(args: &[&str]) -> Result<std::process::Output> {
    Command::new("schtasks").args(args).output().context("failed to run schtasks")
}

fn task_installed() -> bool {
    cfg!(windows) && schtasks(&["/Query", "/TN", TASK_NAME]).map(|o| o.status.success()).unwrap_or(false)
}

fn run_task() -> Result<()> {
    let out = schtasks(&["/Run", "/TN", TASK_NAME])?;
    if !out.status.success() {
        bail!("could not start the task: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Copy `src` over `dst`, moving a locked `dst` aside first.
fn put_file(src: &Path, dst: &Path) -> Result<()> {
    if dst.exists() && !same_file(src, dst) {
        let mut aside = dst.as_os_str().to_owned();
        aside.push(".prev");
        let aside = PathBuf::from(aside);
        let _ = fs::remove_file(&aside);
        fs::rename(dst, &aside).with_context(|| format!("cannot replace {}", dst.display()))?;
    }
    if !same_file(src, dst) {
        fs::copy(src, dst).with_context(|| format!("cannot copy to {}", dst.display()))?;
    }
    Ok(())
}

fn install(no_start: bool) -> Result<()> {
    if !cfg!(windows) {
        bail!(
            "`metis watchdog install` is Windows-only for now. Elsewhere, have systemd or launchd run \
             `metis watchdog run` at login; `metis update` works as is."
        );
    }
    let me = std::env::current_exe().context("cannot find this executable")?;
    fs::create_dir_all(bin_dir())?;

    if let Some(pid) = watchdog_pid() {
        println!("  stopping the running watchdog (pid {pid}) and its gateway to replace it ...");
        kill_tree(pid)?;
        let _ = fs::remove_file(watchdog_pid_path());
    }
    put_file(&me, &watchdog_exe())?;
    put_file(&me, &gateway_exe())?;
    remember_workdir(&me);
    let version = verify_exe(&watchdog_exe())?;

    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) => format!("{d}\\{u}"),
        (_, Ok(u)) => u,
        _ => bail!("cannot tell which Windows user this is (USERNAME is not set)"),
    };
    let xml_path = state_dir().join("task.xml");
    fs::create_dir_all(state_dir())?;
    let mut bytes = vec![0xFF, 0xFE]; // UTF-16LE BOM - what schtasks expects
    for unit in task_xml(&user, &watchdog_exe()).encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    fs::write(&xml_path, bytes)?;
    let out = schtasks(&["/Create", "/TN", TASK_NAME, "/XML", &xml_path.to_string_lossy(), "/F"])?;
    let _ = fs::remove_file(&xml_path);
    if !out.status.success() {
        bail!(
            "could not register the logon task: {}{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    println!("  ✓ installed {version}");
    println!("    watchdog: {}", watchdog_exe().display());
    println!("    gateway:  {} (runs in {})", gateway_exe().display(), gateway_workdir().display());
    println!("    starts at every logon of {user} (Task Scheduler: \"{TASK_NAME}\")");
    if let Some(pid) = gateway_pid() {
        println!(
            "  note: a gateway you started yourself is running (pid {pid}). The watchdog leaves it \
             alone and takes over when it stops - or run `metis update` to switch now."
        );
    }
    if !no_start {
        run_task()?;
        println!("  ✓ watchdog started - `metis watchdog status` to check, log: {}", watchdog_log().display());
    }
    Ok(())
}

fn stop() -> Result<()> {
    if cfg!(windows) && task_installed() {
        let _ = schtasks(&["/End", "/TN", TASK_NAME]);
    }
    match watchdog_pid() {
        Some(pid) => {
            kill_tree(pid)?;
            let _ = fs::remove_file(watchdog_pid_path());
            log(&format!("watchdog (pid {pid}) stopped by `metis watchdog stop`"));
            println!("  ✓ watchdog (pid {pid}) and its gateway stopped");
        }
        None => println!("  the watchdog is not running"),
    }
    Ok(())
}

fn uninstall() -> Result<()> {
    stop()?;
    if task_installed() {
        let out = schtasks(&["/Delete", "/TN", TASK_NAME, "/F"])?;
        if !out.status.success() {
            bail!("could not remove the task: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        println!("  ✓ logon task removed");
    } else {
        println!("  no logon task was installed");
    }
    println!("  (the copies in {} are left in place)", bin_dir().display());
    Ok(())
}

fn start_installed() -> Result<()> {
    if let Some(pid) = watchdog_pid() {
        println!("  the watchdog is already running (pid {pid})");
        return Ok(());
    }
    if !task_installed() {
        bail!("the watchdog is not installed - run `metis watchdog install` (or `metis watchdog run` in a window)");
    }
    run_task()?;
    println!("  ✓ watchdog started");
    Ok(())
}

fn status() -> Result<()> {
    if cfg!(windows) {
        println!(
            "  logon task: {}",
            if task_installed() { "installed" } else { "not installed (`metis watchdog install`)" }
        );
    }
    match watchdog_pid() {
        Some(pid) => println!("  watchdog:   running (pid {pid})"),
        None => println!("  watchdog:   not running"),
    }
    match gateway_pid() {
        Some(pid) => println!("  gateway:    running (pid {pid})"),
        None => println!("  gateway:    not running"),
    }
    match verify_exe(&gateway_exe()) {
        Ok(v) => println!("  build:      {v}  ({})", gateway_exe().display()),
        Err(_) => println!("  build:      nothing installed in {}", bin_dir().display()),
    }
    if hold_path().exists() {
        println!("  an update is in progress (hold file present)");
    }
    let lines = tail(&watchdog_log(), 8);
    if !lines.is_empty() {
        println!("  recent ({}):", watchdog_log().display());
        for l in lines {
            println!("    {l}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restarts_back_off_and_cap() {
        assert_eq!(backoff(0), Duration::from_secs(5));
        assert_eq!(backoff(1), Duration::from_secs(10));
        assert_eq!(backoff(3), Duration::from_secs(40));
        assert_eq!(backoff(7), Duration::from_secs(MAX_BACKOFF_S));
        assert_eq!(backoff(u32::MAX), Duration::from_secs(MAX_BACKOFF_S));
    }

    #[test]
    fn the_task_never_times_out_and_escapes_paths() {
        let xml = task_xml(r"PC\me", Path::new(r"C:\a&b\metis-watchdog.exe"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains(r"<UserId>PC\me</UserId>"));
        assert!(xml.contains(r#"--headless "C:\a&amp;b\metis-watchdog.exe" watchdog run"#));
        assert!(!xml.contains("a&b"));
    }

    #[test]
    fn a_dev_build_runs_from_the_repo_root() {
        let root = Path::new(r"C:\code\Metis-main");
        assert_eq!(
            workdir_for(&root.join("target").join("release").join("metis.exe")).as_deref(),
            Some(root)
        );
        let shipped = Path::new(r"D:\apps\metis");
        assert_eq!(workdir_for(&shipped.join("metis.exe")).as_deref(), Some(shipped));
    }

    #[test]
    fn this_process_is_alive_and_a_reused_pid_is_not_ours() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("x.pid");
        fs::write(&pid_file, std::process::id().to_string()).unwrap();
        // written after this process started -> it is ours
        assert_eq!(live_pid_in(&pid_file), Some(std::process::id()));
        // a pid nobody uses
        fs::write(&pid_file, "4294967290").unwrap();
        assert_eq!(live_pid_in(&pid_file), None);
        fs::write(&pid_file, "garbage").unwrap();
        assert_eq!(live_pid_in(&pid_file), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_pid_file_older_than_its_process_names_someone_else() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("x.pid");
        fs::write(&pid_file, std::process::id().to_string()).unwrap();
        // pretend the file was written a day before this process existed
        let f = OpenOptions::new().write(true).open(&pid_file).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(86_400)).unwrap();
        drop(f);
        assert_eq!(live_pid_in(&pid_file), None);
    }

    #[test]
    fn durations_read_like_a_person_would_write_them() {
        assert_eq!(human(Duration::from_secs(42)), "42s");
        assert_eq!(human(Duration::from_secs(600)), "10m");
        assert_eq!(human(Duration::from_secs(3 * 3600 + 5 * 60)), "3h 5m");
    }
}

/// Registers a throwaway task to prove Task Scheduler accepts the XML, then
/// deletes it. Touches the real scheduler, so only on request:
/// `cargo test -p metis-cli -- --ignored task_scheduler`
#[cfg(all(test, windows))]
mod scheduler_tests {
    use super::*;

    #[test]
    #[ignore]
    fn task_scheduler_accepts_the_definition() {
        let name = "Metis Watchdog (test - safe to delete)";
        let user = format!(r"{}\{}", std::env::var("USERDOMAIN").unwrap(), std::env::var("USERNAME").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let xml_path = dir.path().join("t.xml");
        let mut bytes = vec![0xFF, 0xFE];
        for u in task_xml(&user, Path::new(r"C:\nowhere\metis-watchdog.exe")).encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        fs::write(&xml_path, bytes).unwrap();
        let out = schtasks(&["/Create", "/TN", name, "/XML", &xml_path.to_string_lossy(), "/F"]).unwrap();
        let created = out.status.success();
        let query = schtasks(&["/Query", "/TN", name, "/XML"]).unwrap();
        let _ = schtasks(&["/Delete", "/TN", name, "/F"]);
        assert!(created, "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let back = String::from_utf8_lossy(&query.stdout);
        assert!(back.contains("PT0S") && back.contains("--headless"), "{back}");
    }
}
