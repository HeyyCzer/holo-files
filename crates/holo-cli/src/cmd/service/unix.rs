//! A launchd agent (macOS) or a systemd user unit (Linux) running `holo run`.
//!
//! Both restart the daemon when it dies but not after a clean exit, so `stop` just sends
//! it SIGTERM.

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context as _, bail};
use rustix::process::{Pid, kill_process, test_kill_process};

use super::{
    STOP_TIMEOUT, Signal, TASK_NAME, TaskInfo, TaskMode, after_install, start, wait_stopped,
};
use crate::{
    cmd::{Ctx, daemon_running},
    lock,
};

pub async fn install(ctx: &Ctx, start_now: bool, always: bool, logon: bool) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("locating the holo executable")?;
    let exe = exe.to_str().context("the path to holo isn't UTF-8")?;
    if exe.contains("/target/debug/") || exe.contains("/target/release/") {
        println!(
            "! the service will run {exe}\n  consider copying holo somewhere stable (e.g. ~/.local/bin) and installing from there."
        );
    }
    // Like on Windows, installing again doesn't undo --always.
    let mode = match task_info() {
        _ if always => TaskMode::Always,
        Some(t) if !logon => t.mode,
        _ => TaskMode::Logon,
    };
    register_task(exe, mode, None)?;
    println!("Installed {}", system::file()?.display());
    println!(
        "   runs : {exe} run, {}",
        match mode {
            TaskMode::Logon => "while you're logged in",
            TaskMode::Always => "from boot on",
        }
    );
    println!("   logs : {}", ctx.paths.logs().display());
    if logon {
        system::explain_logon();
    }
    if cfg!(target_os = "macos") && start_now {
        // Replacing the agent ended the daemon it ran, but not one started by hand.
        wait_stopped(ctx, Duration::from_secs(5)).await;
    }
    after_install(ctx, start_now)
}

pub async fn uninstall(ctx: &Ctx) -> anyhow::Result<()> {
    if !task_installed() {
        println!("The service is not installed.");
        return Ok(());
    }
    // Remove it even if the daemon can't be stopped, but still report that.
    let stopped = stop(ctx).await;
    delete_task()?;
    println!("Removed the service.");
    stopped
}

pub async fn replace(ctx: &Ctx) -> anyhow::Result<()> {
    if daemon_running(ctx) {
        stop(ctx).await?;
    }
    start()
}

/// Fails unless the daemon is really gone.
pub async fn stop(ctx: &Ctx) -> anyhow::Result<()> {
    if !daemon_running(ctx) {
        println!("holo is not running.");
        return Ok(());
    }
    let pid = daemon_pid(ctx);
    if signal_stop(ctx)? == Signal::NoListener {
        bail!(
            "a daemon is running, but {} doesn't say which process it is",
            ctx.paths.lock().display()
        );
    }
    if !wait_stopped(ctx, STOP_TIMEOUT).await {
        bail!("the daemon didn't stop within {} s", STOP_TIMEOUT.as_secs());
    }
    // It lets go of the lock just before it ends. Until launchd or systemd has noticed
    // that, starting the service again does nothing.
    if let Some(pid) = pid {
        for _ in 0..50 {
            if test_kill_process(pid).is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    println!("Stopped.");
    Ok(())
}

/// The process that holds the lock.
fn daemon_pid(ctx: &Ctx) -> Option<Pid> {
    lock::owner(&ctx.paths.lock()).and_then(Pid::from_raw)
}

/// Ask the daemon that holds the lock to finish.
pub fn signal_stop(ctx: &Ctx) -> anyhow::Result<Signal> {
    let Some(pid) = daemon_pid(ctx) else {
        return Ok(Signal::NoListener);
    };
    kill_process(pid, rustix::process::Signal::TERM)
        .with_context(|| format!("stopping process {}", pid.as_raw_nonzero()))?;
    Ok(Signal::Sent)
}

/// SIGTERM: from `holo service stop`, launchd, systemd or a shutdown.
pub struct StopEvent(Option<tokio::signal::unix::Signal>);

impl StopEvent {
    pub fn create() -> Self {
        let term = tokio::signal::unix::SignalKind::terminate();
        Self(tokio::signal::unix::signal(term).ok())
    }

    pub async fn requested(mut self) {
        if let Some(s) = &mut self.0
            && s.recv().await.is_some()
        {
            return;
        }
        std::future::pending::<()>().await
    }
}

// ------------------------------------------------------------------ task API

pub fn task_installed() -> bool {
    system::file().is_ok_and(|f| f.exists())
}

pub fn task_info() -> Option<TaskInfo> {
    Some(TaskInfo {
        runs: std::fs::read_to_string(system::file().ok()?).ok()?,
        mode: system::mode(),
    })
}

/// Create or replace the service running `exe`. There is no use for a password here.
pub fn register_task(exe: &str, mode: TaskMode, _password: Option<&str>) -> anyhow::Result<()> {
    system::allow(mode)?;
    let file = system::file()?;
    std::fs::create_dir_all(file.parent().unwrap_or(Path::new("/")))?;
    std::fs::write(&file, system::definition(exe))
        .with_context(|| format!("writing {}", file.display()))?;
    system::registered()
}

pub fn delete_task() -> anyhow::Result<()> {
    system::unregister();
    let file = system::file()?;
    std::fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
    system::unregistered()
}

pub fn run_task() -> anyhow::Result<()> {
    if !task_installed() {
        bail!("the service is not installed; run `holo service install`");
    }
    system::run()
}

fn command(program: &str, args: &[&str]) -> anyhow::Result<()> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("running {program}"))?;
    if !out.status.success() {
        bail!(
            "`{program} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
use launchd as system;
#[cfg(not(target_os = "macos"))]
use systemd as system;

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod launchd {
    use super::*;

    fn domain() -> String {
        format!("gui/{}", rustix::process::getuid().as_raw())
    }

    pub fn file() -> anyhow::Result<PathBuf> {
        let dirs = directories::BaseDirs::new().context("no home folder")?;
        Ok(dirs
            .home_dir()
            .join("Library/LaunchAgents")
            .join(format!("{TASK_NAME}.plist")))
    }

    pub fn definition(exe: &str) -> String {
        let exe = exe
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{TASK_NAME}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>run</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>30</integer>
</dict>
</plist>
"#
        )
    }

    pub fn mode() -> TaskMode {
        TaskMode::Logon
    }

    pub fn allow(mode: TaskMode) -> anyhow::Result<()> {
        if mode == TaskMode::Always {
            bail!("on macOS holo runs while you're logged in; --always isn't supported");
        }
        Ok(())
    }

    pub fn explain_logon() {}

    /// launchd reads the folder at login. Loading it now would also start it, so that is
    /// left to [`run`]; one loaded earlier is dropped, or it would keep the old settings.
    pub fn registered() -> anyhow::Result<()> {
        unregister();
        Ok(())
    }

    pub fn unregister() {
        let target = format!("{}/{TASK_NAME}", domain());
        if let Err(e) = command("launchctl", &["bootout", &target]) {
            tracing::debug!(error = %e, "launchd agent wasn't loaded");
        }
    }

    pub fn unregistered() -> anyhow::Result<()> {
        Ok(())
    }

    pub fn run() -> anyhow::Result<()> {
        let (domain, file) = (domain(), file()?);
        let target = format!("{domain}/{TASK_NAME}");
        if command("launchctl", &["print", &target]).is_ok() {
            return command("launchctl", &["kickstart", &target]);
        }
        command(
            "launchctl",
            &["bootstrap", &domain, &file.to_string_lossy()],
        )
    }
}

#[cfg(any(not(target_os = "macos"), test))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod systemd {
    use super::*;

    pub fn file() -> anyhow::Result<PathBuf> {
        let dirs = directories::BaseDirs::new().context("no home folder")?;
        Ok(dirs.config_dir().join("systemd/user").join(TASK_NAME))
    }

    /// `text` as one word, `%` included. A `$` means nothing in the path of a program or
    /// in `Environment=`.
    fn quoted(text: &str) -> String {
        let escaped = text
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%");
        format!("\"{escaped}\"")
    }

    /// Where holo's files are may be set in the shell's startup files, which systemd
    /// doesn't read.
    pub fn definition(exe: &str) -> String {
        let places: Vec<(&str, String)> = ["XDG_CONFIG_HOME", "XDG_DATA_HOME"]
            .into_iter()
            .filter_map(|name| Some((name, std::env::var(name).ok()?)))
            // Others are ignored, by holo as well.
            .filter(|(_, dir)| Path::new(dir).is_absolute())
            .collect();
        unit(exe, &places)
    }

    pub fn unit(exe: &str, env: &[(&str, String)]) -> String {
        let env: String = env
            .iter()
            .map(|(name, value)| format!("Environment={}\n", quoted(&format!("{name}={value}"))))
            .collect();
        format!(
            "[Unit]\n\
             Description=holo-files sync engine\n\
             StartLimitIntervalSec=0\n\
             \n\
             [Service]\n\
             {env}ExecStart={} run\n\
             Restart=on-failure\n\
             RestartSec=30\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n",
            quoted(exe)
        )
    }

    fn user() -> Option<String> {
        std::env::var("USER").ok().filter(|u| !u.is_empty())
    }

    /// With "lingering", the user's services run from boot on.
    pub fn mode() -> TaskMode {
        match user() {
            Some(u) if Path::new("/var/lib/systemd/linger").join(&u).exists() => TaskMode::Always,
            _ => TaskMode::Logon,
        }
    }

    pub fn allow(mode: TaskMode) -> anyhow::Result<()> {
        if mode == TaskMode::Always && self::mode() != TaskMode::Always {
            command("loginctl", &["enable-linger"])
                .context("letting your services run while you're logged out")?;
        }
        Ok(())
    }

    pub fn explain_logon() {
        if mode() == TaskMode::Always {
            println!(
                "Lingering is enabled for your user, so it still starts at boot. That affects all your services; to turn it off: loginctl disable-linger"
            );
        }
    }

    pub fn registered() -> anyhow::Result<()> {
        // An earlier one may have been elsewhere.
        unregister();
        command("systemctl", &["--user", "daemon-reload"])?;
        // By path: with XDG_CONFIG_HOME set only in the shell, systemd wouldn't find it.
        let file = file()?;
        command("systemctl", &["--user", "enable", &file.to_string_lossy()])
    }

    pub fn unregister() {
        if let Err(e) = command("systemctl", &["--user", "disable", TASK_NAME]) {
            tracing::debug!(error = %e, "systemd unit wasn't enabled");
        }
    }

    pub fn unregistered() -> anyhow::Result<()> {
        command("systemctl", &["--user", "daemon-reload"])
    }

    pub fn run() -> anyhow::Result<()> {
        command("systemctl", &["--user", "start", TASK_NAME])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_escapes_the_path() {
        let xml = launchd::definition("/Users/a&b/<holo>");
        assert!(xml.contains("<string>/Users/a&amp;b/&lt;holo&gt;</string>"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn plist_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.plist");
        std::fs::write(&file, launchd::definition("/Users/a b/&/holo")).unwrap();
        command("plutil", &["-lint", file.to_str().unwrap()]).unwrap();
    }

    #[test]
    fn unit_quotes_the_path() {
        let unit = systemd::unit("/home/a b/100%/$x/\"holo\"", &[]);
        assert!(
            unit.contains("[Service]\nExecStart=\"/home/a b/100%%/$x/\\\"holo\\\"\" run\n"),
            "{unit}"
        );
        assert!(unit.contains("\n[Install]\nWantedBy=default.target\n"));
    }

    #[test]
    fn unit_says_where_the_data_is() {
        let unit = systemd::unit("/holo", &[("XDG_DATA_HOME", "/home/a b/$x".into())]);
        assert!(
            unit.contains("Environment=\"XDG_DATA_HOME=/home/a b/$x\"\nExecStart="),
            "{unit}"
        );
    }
}
