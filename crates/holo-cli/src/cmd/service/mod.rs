//! `holo service`: run the daemon in the background, started by the system: a scheduled
//! task on Windows, a launchd agent on macOS, a systemd user unit on Linux.

use std::time::{Duration, Instant};

use anyhow::bail;

use super::{Ctx, daemon_running};
use crate::ServiceAction;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
use unix as system;
#[cfg(windows)]
use windows as system;

// Used by the CLI here and by holo-ui (in-process, so a password never ends up on a
// command line).
pub(super) use system::{StopEvent, signal_stop};
pub use system::{delete_task, register_task, run_task, task_info, task_installed};

#[cfg(target_os = "macos")]
pub const TASK_NAME: &str = "io.github.heyyczer.holo-files";
#[cfg(all(unix, not(target_os = "macos")))]
pub const TASK_NAME: &str = "holo-files.service";
#[cfg(windows)]
pub const TASK_NAME: &str = "HoloFiles";

/// How long a daemon gets to finish what it is doing after being asked to stop.
pub(super) const STOP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskMode {
    /// While the user is logged on.
    Logon,
    /// From boot on, logged on or not.
    Always,
}

/// The registered task, as far as holo cares.
#[derive(Clone, Debug)]
pub struct TaskInfo {
    pub mode: TaskMode,
    /// The command line, or the part of it that names the executable.
    pub runs: String,
}

impl TaskInfo {
    pub fn runs_exe(&self, exe: &str) -> bool {
        self.runs.to_lowercase().contains(&exe.to_lowercase())
    }
}

/// What came of asking the running daemon to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Signal {
    Sent,
    /// A daemon is listening, but this process may not signal it.
    #[cfg_attr(unix, expect(dead_code, reason = "kill() reports it as an error"))]
    Denied,
    NoListener,
}

pub async fn service(ctx: &Ctx, action: ServiceAction) -> anyhow::Result<()> {
    match action {
        ServiceAction::Install {
            no_start,
            always,
            logon,
        } => {
            if ctx.state.roots()?.is_empty() {
                bail!("no sync roots; add one with `holo add-root` first");
            }
            system::install(ctx, !no_start, always, logon).await
        }
        ServiceAction::Uninstall => system::uninstall(ctx).await,
        ServiceAction::Start { replace: false } => maybe_start(ctx),
        ServiceAction::Start { replace: true } => system::replace(ctx).await,
        ServiceAction::Stop => system::stop(ctx).await,
        ServiceAction::Status { check: true } => {
            std::process::exit(if daemon_running(ctx) { 0 } else { 1 })
        }
        ServiceAction::Status { check: false } => status(ctx),
    }
}

fn start() -> anyhow::Result<()> {
    run_task()?;
    println!("Started. Follow it with `holo status --stream`.");
    Ok(())
}

/// A second daemon would only give up, or take over once the user stops the first.
fn maybe_start(ctx: &Ctx) -> anyhow::Result<()> {
    if daemon_running(ctx) {
        println!("holo is already running.");
        return Ok(());
    }
    start()
}

fn after_install(ctx: &Ctx, start_now: bool) -> anyhow::Result<()> {
    if start_now && daemon_running(ctx) {
        println!("A daemon is already running; the task takes over from the next start.");
        return Ok(());
    }
    if start_now { start() } else { Ok(()) }
}

async fn wait_stopped(ctx: &Ctx, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while daemon_running(ctx) {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    true
}

fn status(ctx: &Ctx) -> anyhow::Result<()> {
    println!(
        "task   : {}",
        match task_info().map(|t| t.mode) {
            Some(TaskMode::Logon) => "installed (starts at logon)",
            Some(TaskMode::Always) => "installed (runs logged on or not)",
            None if task_installed() => "installed",
            None => "not installed",
        }
    );
    println!(
        "daemon : {}",
        if daemon_running(ctx) {
            "running"
        } else {
            "stopped"
        }
    );
    println!("logs   : {}", ctx.paths.logs().display());
    Ok(())
}
