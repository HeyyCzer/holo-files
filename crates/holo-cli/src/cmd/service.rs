//! `holo service`: run the daemon in the background.
//!
//! Not a real Windows service on purpose: the tokens are DPAPI-encrypted per user,
//! which LocalSystem/S4U can't decrypt. So, like OneDrive, it's a per-user scheduled
//! task without a console window (`conhost --headless`), restarted on failure, in one
//! of two modes:
//! - [`TaskMode::Logon`]: starts at logon in the user's session, ends with it.
//! - [`TaskMode::Always`]: also runs with nobody logged on: up within 5 minutes of
//!   boot (servers rebooted by Windows Update), and back if it dies. Task Scheduler stores the user's password to
//!   log on as them, which keeps DPAPI working; the daemon then runs in session 0.
//!
//! `stop` asks the daemon to shut down cleanly through a named event instead of
//! killing it.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};

use super::{Ctx, daemon_running};
use crate::ServiceAction;

pub const TASK_NAME: &str = "HoloFiles";
/// How long a daemon gets to finish what it is doing after being asked to stop.
pub(super) const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// Event name of daemons up to 0.1.5 (session-local, one per session).
const LEGACY_STOP_EVENT: &str = "Local\\holo-files-stop";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskMode {
    Logon,
    Always,
}

/// The registered task, as far as holo cares.
#[derive(Clone, Debug)]
pub struct TaskInfo {
    pub mode: TaskMode,
    /// The action's arguments (`--headless "<holo.exe>" run`).
    pub runs: String,
}

impl TaskInfo {
    pub fn runs_exe(&self, exe: &str) -> bool {
        self.runs.to_lowercase().contains(&exe.to_lowercase())
    }
}

pub async fn service(ctx: &Ctx, action: ServiceAction) -> anyhow::Result<()> {
    match action {
        ServiceAction::Install {
            no_start,
            always,
            logon,
        } => install(ctx, !no_start, always, logon).await,
        ServiceAction::Uninstall => uninstall(ctx).await,
        ServiceAction::Start { replace: false } => start(),
        ServiceAction::Start { replace: true } => replace(ctx).await,
        ServiceAction::Stop => stop(ctx).await,
        ServiceAction::Status { check: true } => {
            std::process::exit(if daemon_running(ctx) { 0 } else { 1 })
        }
        ServiceAction::Status { check: false } => status(ctx),
    }
}

async fn install(ctx: &Ctx, start_now: bool, always: bool, logon: bool) -> anyhow::Result<()> {
    if ctx.state.roots()?.is_empty() {
        bail!("no sync roots; add one with `holo add-root` first");
    }
    let exe = std::env::current_exe()
        .context("locating holo.exe")?
        .canonicalize()?;
    let exe = strip_verbatim(&exe);
    let lower = exe.to_lowercase();
    if lower.contains("\\target\\debug\\") || lower.contains("\\target\\release\\") {
        println!(
            "! the task will run {exe}\n  `cargo build` can't overwrite it while the daemon runs; consider copying holo.exe somewhere stable and installing from there."
        );
    }
    let user = current_user()?;
    let current = task_info();

    let mode = if always {
        TaskMode::Always
    } else if logon {
        TaskMode::Logon
    } else {
        match &current {
            // An --always task can't be re-registered without the password: keep it
            // when it already runs this exe (upgrades install to the same place).
            Some(t) if t.mode == TaskMode::Always && t.runs_exe(&exe) => {
                println!("Task '{TASK_NAME}' already runs {exe} logged on or not; kept as is.");
                return maybe_start(ctx, start_now);
            }
            Some(t) if t.mode == TaskMode::Always => bail!(
                "task '{TASK_NAME}' runs logged on or not but points at another holo.exe ({}); re-run with --always (asks for the password) or --logon",
                t.runs
            ),
            _ => TaskMode::Logon,
        }
    };

    match mode {
        TaskMode::Logon => register_task(&exe, TaskMode::Logon, None)?,
        TaskMode::Always => {
            let password = read_password(&format!("Windows password for {user}: "))?;
            register_task(&exe, TaskMode::Always, Some(&password))?;
        }
    }

    match mode {
        TaskMode::Logon => {
            println!("Installed task '{TASK_NAME}': runs `holo run` at logon for {user}.")
        }
        TaskMode::Always => println!(
            "Installed task '{TASK_NAME}': runs `holo run` as {user}, logged on or not
   (within 5 minutes of boot, and again if it stops).\n   If the Windows password changes, run this again."
        ),
    }
    println!("   exe  : {exe}");
    println!("   logs : {}", ctx.paths.logs().display());
    maybe_start(ctx, start_now)
}

fn maybe_start(ctx: &Ctx, start_now: bool) -> anyhow::Result<()> {
    if start_now {
        if daemon_running(ctx) {
            println!("A daemon is already running; the task takes over from the next start.");
        } else {
            start()?;
        }
    }
    Ok(())
}

async fn uninstall(ctx: &Ctx) -> anyhow::Result<()> {
    if !task_installed() {
        println!("Task '{TASK_NAME}' is not installed.");
        return Ok(());
    }
    // Remove the task even if the daemon can't be stopped, but still report that.
    let stopped = stop(ctx).await;
    delete_task()?;
    println!("Removed task '{TASK_NAME}'.");
    stopped
}

fn start() -> anyhow::Result<()> {
    run_task()?;
    println!("Started. Follow it with `holo status --stream`.");
    Ok(())
}

/// Start a daemon through the task that takes over from the running one.
async fn replace(ctx: &Ctx) -> anyhow::Result<()> {
    if !daemon_running(ctx) {
        return start();
    }
    let request = ctx.paths.takeover();
    std::fs::write(&request, "").context("requesting the takeover")?;
    if let Err(e) = run_task() {
        let _ = std::fs::remove_file(&request);
        return Err(e);
    }
    // The new daemon removes the request once it holds the lock.
    let deadline = Instant::now() + STOP_TIMEOUT + Duration::from_secs(15);
    while request.exists() {
        if Instant::now() >= deadline {
            let _ = std::fs::remove_file(&request);
            bail!("the running daemon wasn't replaced; end holo.exe as administrator or reboot");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    println!("Replaced the running daemon.");
    Ok(())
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

/// Fails unless the daemon is really gone: the installer relies on it.
async fn stop(ctx: &Ctx) -> anyhow::Result<()> {
    if !daemon_running(ctx) {
        println!("holo is not running.");
        return Ok(());
    }
    let signal = signal_stop()?;
    match signal {
        Signal::Sent => {
            if wait_stopped(ctx, STOP_TIMEOUT).await {
                println!("Stopped.");
                return Ok(());
            }
            println!("! daemon didn't stop within {} s", STOP_TIMEOUT.as_secs());
        }
        Signal::Denied => println!("! access denied to the daemon's stop event"),
        Signal::NoListener => {}
    }
    if task_installed() {
        println!("Ending the task forcibly.");
        schtasks(&["/End", "/TN", TASK_NAME]).context("ending the scheduled task")?;
        // Succeeds even when Task Scheduler lost track of the process, so check.
        if wait_stopped(ctx, Duration::from_secs(5)).await {
            println!("Stopped.");
            return Ok(());
        }
    }
    if signal == Signal::Denied {
        bail!(
            "couldn't stop the running daemon: access denied. Try `holo service start --replace`, or end holo.exe as administrator"
        );
    }
    bail!("couldn't stop the running daemon (started by hand? use Ctrl+C in its console)")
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

// ------------------------------------------------------------------ task API
// Used by the CLI above and by holo-ui (in-process, so a password never ends up on a
// command line).

pub fn task_installed() -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", TASK_NAME])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// The registered task's mode and command, `None` if not installed (or unreadable).
pub fn task_info() -> Option<TaskInfo> {
    let xml = sched::task_xml(TASK_NAME)?;
    let tag = |name: &str| {
        let open = format!("<{name}>");
        let start = xml.find(&open)? + open.len();
        let end = xml[start..].find(&format!("</{name}>"))? + start;
        Some(xml[start..end].to_string())
    };
    let mode = match tag("LogonType").as_deref() {
        Some("Password") => TaskMode::Always,
        _ => TaskMode::Logon,
    };
    let runs = tag("Arguments").unwrap_or_default().replace("&quot;", "\"");
    Some(TaskInfo { mode, runs })
}

/// Create or replace the task running `exe` (a `holo.exe`). `password` is required
/// for [`TaskMode::Always`]; Task Scheduler checks it and fails on a wrong one.
pub fn register_task(exe: &str, mode: TaskMode, password: Option<&str>) -> anyhow::Result<()> {
    let user = current_user()?;
    let xml = task_xml(&user, exe, mode);
    let password = match mode {
        TaskMode::Logon => None,
        TaskMode::Always => Some(password.context("a password is required")?),
    };
    sched::register(TASK_NAME, &xml, &user, password).context("registering the scheduled task")
}

pub fn delete_task() -> anyhow::Result<()> {
    schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]).context("deleting the scheduled task")
}

pub fn run_task() -> anyhow::Result<()> {
    if !task_installed() {
        bail!("task '{TASK_NAME}' is not installed; run `holo service install`");
    }
    schtasks(&["/Run", "/TN", TASK_NAME]).context("starting the scheduled task")
}

fn schtasks(args: &[&str]) -> anyhow::Result<()> {
    let out = Command::new("schtasks")
        .args(args)
        .output()
        .context("running schtasks.exe")?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        let msg = if msg.trim().is_empty() {
            String::from_utf8_lossy(&out.stdout)
        } else {
            msg
        };
        bail!("schtasks failed: {}", msg.trim());
    }
    Ok(())
}

fn current_user() -> anyhow::Result<String> {
    let user = std::env::var("USERNAME").context("USERNAME not set")?;
    Ok(match std::env::var("USERDOMAIN") {
        Ok(d) if !d.is_empty() => format!("{d}\\{user}"),
        _ => user,
    })
}

fn strip_verbatim(p: &Path) -> String {
    let s = p.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn task_xml(user: &str, exe: &str, mode: TaskMode) -> String {
    let user = xml_escape(user);
    let conhost = std::env::var("SystemRoot")
        .map(|r| format!("{r}\\System32\\conhost.exe"))
        .unwrap_or_else(|_| r"C:\Windows\System32\conhost.exe".into());
    let conhost = xml_escape(&conhost);
    let args = xml_escape(&format!("--headless \"{exe}\" run"));
    let (boot, logon_type) = match mode {
        TaskMode::Logon => ("", "InteractiveToken"),
        // A boot trigger needs an elevated admin to register, so instead the task fires
        // every 5 minutes (IgnoreNew: a no-op while the daemon runs). The daemon is up
        // within 5 minutes of boot, and back within 5 minutes if it ever dies.
        TaskMode::Always => (
            "\n    <TimeTrigger>\n      <Enabled>true</Enabled>\n      <StartBoundary>2000-01-01T00:00:00</StartBoundary>\n      <Repetition>\n        <Interval>PT5M</Interval>\n        <StopAtDurationEnd>false</StopAtDurationEnd>\n      </Repetition>\n    </TimeTrigger>",
            "Password",
        ),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>holo-files: OneDrive Files On-Demand sync engine (holo run).</Description>
  </RegistrationInfo>
  <Triggers>{boot}
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
      <Delay>PT15S</Delay>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>{logon_type}</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>999</Count>
    </RestartOnFailure>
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
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{conhost}</Command>
      <Arguments>{args}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

#[cfg(windows)]
mod sched {
    use anyhow::Context as _;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::TaskScheduler::{
        ITaskFolder, ITaskService, TASK_CREATE_OR_UPDATE, TASK_LOGON_INTERACTIVE_TOKEN,
        TASK_LOGON_PASSWORD, TaskScheduler,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::core::BSTR;

    /// COM for this thread while alive (a thread already in another apartment keeps it).
    struct Com(bool);

    impl Com {
        fn init() -> Self {
            // SAFETY: balanced by CoUninitialize in Drop when it succeeded.
            Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
        }
    }

    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: matches the successful CoInitializeEx in `init`.
                unsafe { CoUninitialize() }
            }
        }
    }

    fn root() -> windows::core::Result<ITaskFolder> {
        // SAFETY: plain COM calls on interfaces we own.
        unsafe {
            let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            let none = VARIANT::default();
            svc.Connect(&none, &none, &none, &none)?;
            svc.GetFolder(&BSTR::from("\\"))
        }
    }

    pub fn task_xml(name: &str) -> Option<String> {
        let _com = Com::init();
        let folder = root().ok()?;
        // SAFETY: plain COM calls on interfaces we own.
        let xml = unsafe { folder.GetTask(&BSTR::from(name)).ok()?.Xml().ok()? };
        Some(xml.to_string())
    }

    pub fn register(
        name: &str,
        xml: &str,
        user: &str,
        password: Option<&str>,
    ) -> anyhow::Result<()> {
        let _com = Com::init();
        let folder = root().context("connecting to Task Scheduler")?;
        let (password, logon) = match password {
            Some(p) => (VARIANT::from(p), TASK_LOGON_PASSWORD),
            None => (VARIANT::default(), TASK_LOGON_INTERACTIVE_TOKEN),
        };
        // SAFETY: plain COM call; every argument outlives it.
        let r = unsafe {
            folder.RegisterTask(
                &BSTR::from(name),
                &BSTR::from(xml),
                TASK_CREATE_OR_UPDATE.0,
                &VARIANT::from(user),
                &password,
                logon,
                &VARIANT::default(),
            )
        };
        r.map(drop).map_err(|e| match e.code().0 as u32 {
            0x8007_052E => anyhow::anyhow!("wrong user name or password"),
            0x8007_0005 => anyhow::anyhow!(
                "access denied by Task Scheduler (is the existing '{name}' task owned by another user, or registered from an elevated prompt?)"
            ),
            0x8007_0569 => anyhow::anyhow!(
                "this user lacks the \"Log on as a batch job\" right (Local Security Policy > User Rights Assignment)"
            ),
            _ => e.into(),
        })
    }
}

#[cfg(not(windows))]
mod sched {
    pub fn task_xml(_name: &str) -> Option<String> {
        None
    }

    pub fn register(_: &str, _: &str, _: &str, _: Option<&str>) -> anyhow::Result<()> {
        anyhow::bail!("scheduled tasks are Windows-only")
    }
}

/// Prompt on the console and read a line without echoing it.
fn read_password(prompt: &str) -> anyhow::Result<String> {
    use std::io::Write as _;
    print!("{prompt}");
    std::io::stdout().flush()?;
    #[cfg(windows)]
    let restore = {
        use windows::Win32::System::Console::{
            CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
            SetConsoleMode,
        };
        // SAFETY: console mode get/set on our own stdin handle.
        unsafe {
            let h = GetStdHandle(STD_INPUT_HANDLE)?;
            let mut mode = CONSOLE_MODE::default();
            if GetConsoleMode(h, &mut mode).is_ok() {
                let _ = SetConsoleMode(h, mode & !ENABLE_ECHO_INPUT);
                Some((h, mode))
            } else {
                None
            }
        }
    };
    let mut line = String::new();
    let r = std::io::stdin().read_line(&mut line);
    #[cfg(windows)]
    if let Some((h, mode)) = restore {
        // SAFETY: restores the mode read above.
        unsafe {
            let _ = windows::Win32::System::Console::SetConsoleMode(h, mode);
        }
    }
    println!();
    r.context("reading the password")?;
    let password = line.trim_end_matches(['\r', '\n']).to_string();
    anyhow::ensure!(!password.is_empty(), "no password given");
    Ok(password)
}

// ------------------------------------------------------------------ stop event

/// Per user: under an --always task the daemon runs in session 0, where `Local\` is
/// the global namespace shared by every user's daemon.
fn stop_event_name() -> String {
    let user = current_user().unwrap_or_default().replace('\\', "-");
    format!("holo-files-stop-{user}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Signal {
    Sent,
    /// A daemon is listening, but this process may not signal it.
    Denied,
    NoListener,
}

/// Set the stop event of a running daemon.
#[cfg(windows)]
pub(super) fn signal_stop() -> anyhow::Result<Signal> {
    let name = stop_event_name();
    // Our session, then session 0 (an --always daemon), then a pre-0.1.6 daemon.
    signal_first(&[
        format!("Local\\{name}"),
        format!("Global\\{name}"),
        LEGACY_STOP_EVENT.to_string(),
    ])
}

#[cfg(windows)]
fn signal_first(names: &[String]) -> anyhow::Result<Signal> {
    use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED};
    use windows::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
    use windows::core::HSTRING;
    let mut result = Signal::NoListener;
    for n in names {
        // SAFETY: plain Win32 calls; the handle is closed before returning.
        unsafe {
            let h = match OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(n)) {
                Ok(h) => h,
                Err(e) => {
                    if e.code() == E_ACCESSDENIED {
                        result = Signal::Denied;
                    }
                    continue;
                }
            };
            let r = SetEvent(h);
            let _ = CloseHandle(h);
            r.context("signalling the daemon")?;
        }
        return Ok(Signal::Sent);
    }
    Ok(result)
}

#[cfg(not(windows))]
pub(super) fn signal_stop() -> anyhow::Result<Signal> {
    Ok(Signal::NoListener)
}

/// The event `holo service stop` signals. Holds the raw handle, which stays open for
/// the life of the process; `None` if it couldn't be created (Ctrl+C still works).
pub(super) struct StopEvent(Option<usize>);

impl StopEvent {
    #[cfg(windows)]
    pub fn create() -> Self {
        match create_event(&format!("Local\\{}", stop_event_name())) {
            Ok(h) => Self(Some(h.0 as usize)),
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "no stop event; `holo service stop` won't work");
                Self(None)
            }
        }
    }

    #[cfg(not(windows))]
    pub fn create() -> Self {
        Self(None)
    }

    /// Resolves when the event is signalled.
    pub async fn requested(self) {
        #[cfg(windows)]
        if let Some(raw) = self.0 {
            use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
            use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
            let signalled = tokio::task::spawn_blocking(move || {
                // SAFETY: the handle is never closed.
                unsafe { WaitForSingleObject(HANDLE(raw as *mut _), INFINITE) == WAIT_OBJECT_0 }
            })
            .await
            .unwrap_or(false);
            if signalled {
                return;
            }
        }
        std::future::pending::<()>().await
    }
}

/// Manual-reset, unset event that any process of this user can signal. The default
/// security of an --always daemon (batch logon, session 0) shuts out the user's own
/// session, so `stop` got "access denied" and upgrades couldn't replace holo.exe.
#[cfg(windows)]
fn create_event(name: &str) -> anyhow::Result<windows::Win32::Foundation::HANDLE> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::System::Threading::{CreateEventW, ResetEvent};
    use windows::core::HSTRING;
    // Full access for SYSTEM, administrators and the user; medium integrity label, so a
    // daemon with an elevated token can be signalled from a normal process.
    let sddl = format!(
        "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{})S:(ML;;NW;;;ME)",
        user_sid()?
    );
    // SAFETY: the descriptor outlives CreateEventW and is freed once.
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .context("building the stop event's security")?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let event = CreateEventW(Some(&attrs), true, false, &HSTRING::from(name));
        LocalFree(Some(HLOCAL(sd.0)));
        let event = event.context("creating the stop event")?;
        // Still set if it belongs to a predecessor that is just exiting.
        ResetEvent(event).context("resetting the stop event")?;
        Ok(event)
    }
}

/// This process's user, as `S-1-5-...`.
#[cfg(windows)]
fn user_sid() -> anyhow::Result<String> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::PWSTR;
    // SAFETY: `buf` is aligned for TOKEN_USER and outlives the SID pointer inside it;
    // the token and the string are released once.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .context("opening the process token")?;
        // TOKEN_USER plus the largest SID (68 bytes) fits easily.
        let mut buf = [0u64; 32];
        let mut len = 0;
        let r = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        r.context("reading the token's user")?;
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text).context("formatting the user's SID")?;
        let sid = text.to_string();
        LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(sid?)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn unique(what: &str) -> String {
        format!("Local\\holo-test-{what}-{}", uuid::Uuid::new_v4())
    }

    #[tokio::test]
    async fn stop_event_is_signalled_by_name() {
        let name = unique("stop");
        let event = StopEvent(Some(create_event(&name).unwrap().0 as usize));
        assert_eq!(signal_first(&[name]).unwrap(), Signal::Sent);
        tokio::time::timeout(Duration::from_secs(5), event.requested())
            .await
            .expect("the event was signalled");
    }

    #[test]
    fn signal_tells_denied_from_missing() {
        use windows::Win32::Foundation::HLOCAL;
        use windows::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
        use windows::Win32::System::Threading::CreateEventW;
        use windows::core::{HSTRING, w};

        assert_eq!(
            signal_first(&[unique("missing")]).unwrap(),
            Signal::NoListener
        );

        // Like an old --always daemon's event: SYSTEM only.
        let name = unique("denied");
        // SAFETY: the descriptor outlives CreateEventW; the event lives for the test.
        unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:(A;;GA;;;SY)"),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .unwrap();
            let attrs = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            CreateEventW(Some(&attrs), true, false, &HSTRING::from(&name)).unwrap();
            windows::Win32::Foundation::LocalFree(Some(HLOCAL(sd.0)));
        }
        assert_eq!(signal_first(&[name]).unwrap(), Signal::Denied);
    }
}
