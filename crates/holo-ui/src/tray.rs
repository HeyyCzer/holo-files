//! Tray icon process: always running, tiny. Polls the state store, keeps the icon,
//! tooltip and menu current, and opens the status window as a separate process.

use std::{
    path::{Path, PathBuf},
    process::Child,
    sync::mpsc,
    time::{Duration, Instant, SystemTime},
};

use holo_cli::{
    cmd::Ctx,
    config::{Config, Paths, UpdateChannel, UpdateConfig, UpdateMode},
};
use tray_icon::{
    MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
};

use crate::{
    actions, icon,
    snapshot::{Snapshot, Status},
    update::{self, Found, Version},
};

const REFRESH: Duration = Duration::from_millis(1500);
/// First automatic update check after startup (leaves the logon burst alone).
const FIRST_CHECK: Duration = Duration::from_secs(60);

struct Items {
    open: MenuItem,
    pause: MenuItem,
    daemon: MenuItem,
    folders: Submenu,
    logs: MenuItem,
    update: MenuItem,
    quit: MenuItem,
}

pub fn run(ctx: Ctx) -> anyhow::Result<()> {
    let items = Items {
        open: MenuItem::new("Abrir holo", true, None),
        pause: MenuItem::new("Pausar sincronização", true, None),
        daemon: MenuItem::new("Parar daemon", true, None),
        folders: Submenu::new("Abrir pasta", true),
        logs: MenuItem::new("Abrir logs", true, None),
        update: MenuItem::new(CHECK_TEXT, true, None),
        quit: MenuItem::new("Sair do ícone", true, None),
    };
    let menu = Menu::new();
    menu.append_items(&[
        &items.open,
        &PredefinedMenuItem::separator(),
        &items.folders,
        &items.pause,
        &items.daemon,
        &items.logs,
        &PredefinedMenuItem::separator(),
        &items.update,
        &items.quit,
    ])?;

    let mut status = Status::Stopped;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("holo")
        .with_icon(icon::tray(status))
        .build()?;

    let mut window: Option<Child> = None;
    let mut folders: Vec<(MenuItem, PathBuf)> = Vec::new();
    let mut tooltip = String::new();
    let mut last = Instant::now() - REFRESH;
    let mut snap: Option<Snapshot> = None;
    // Results of start/stop, which run in the background.
    let (done_tx, done_rx) = mpsc::channel::<String>();
    let mut busy = false;
    // Updates: checked in the background; `found` is the last result.
    let mut settings = Settings::new(&ctx);
    let mut schedule = Schedule::new(&settings.update, Instant::now());
    let (update_tx, update_rx) = mpsc::channel::<Checked>();
    let mut checking = false;
    let mut found: Option<Found> = None;
    let attempt = ctx.paths.data.join("update-attempt");
    let logs = ctx.paths.logs();
    // A version that failed to install is only tried again from the menu.
    let mut failed = update::failed_attempt(&attempt, &update::current());
    let mut installing: Option<(Child, Version)> = None;
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "tray started");
    if let Some(v) = &failed {
        tracing::error!(version = %update::display(v), logs = %logs.display(), "the last update didn't install");
        items.update.set_text(failed_text(v));
    }

    loop {
        pump_messages();

        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            match ev {
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => open_window(&mut window),
                _ => {}
            }
        }

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            let id = ev.id();
            if id == items.open.id() {
                open_window(&mut window);
            } else if id == items.pause.id() {
                if let Some(s) = &snap {
                    let _ = actions::set_paused(&ctx, !s.paused);
                    last = Instant::now() - REFRESH;
                }
            } else if id == items.daemon.id() && !busy {
                let running = snap.as_ref().is_some_and(|s| s.daemon);
                busy = true;
                items.daemon.set_enabled(false);
                let tx = done_tx.clone();
                actions::background(
                    move || {
                        if running {
                            actions::stop_daemon()
                        } else {
                            actions::start_daemon()
                        }
                    },
                    move |m| {
                        let _ = tx.send(m);
                    },
                );
            } else if id == items.logs.id() {
                actions::open(&ctx.paths.logs());
            } else if id == items.update.id() {
                match &found {
                    _ if installing.is_some() => {}
                    Some(Found::Ready { installer, version }) => {
                        installing = install(installer, version, &attempt, &logs, &items.update);
                        found = None;
                    }
                    Some(Found::Manual { page, .. }) => actions::open(Path::new(page)),
                    _ if !checking => {
                        checking = true;
                        start_check(settings.update.channel(), &items.update, &update_tx);
                    }
                    _ => {}
                }
            } else if id == items.quit.id() {
                tracing::info!("quit from the menu");
                if let Some(mut c) = window.take() {
                    let _ = c.kill();
                }
                return Ok(());
            } else if let Some((_, path)) = folders.iter().find(|(i, _)| i.id() == id) {
                actions::open(path);
            }
        }

        if done_rx.try_recv().is_ok() {
            busy = false;
            items.daemon.set_enabled(true);
            last = Instant::now() - REFRESH;
        }

        // On every turn, so that nothing is installed against settings just saved.
        if let Some(old) = settings.reload(&ctx.paths) {
            schedule.changed(&old, &settings.update, Instant::now());
            if old.channel() != settings.update.channel() {
                found = None;
                if !checking && installing.is_none() {
                    items.update.set_text(CHECK_TEXT);
                }
            }
        }
        if !checking && installing.is_none() && schedule.due(Instant::now()) {
            schedule.checked(&settings.update, Instant::now());
            checking = true;
            start_check(settings.update.channel(), &items.update, &update_tx);
        }
        if let Ok((channel, result)) = update_rx.try_recv() {
            checking = false;
            items.update.set_enabled(true);
            match result {
                // Switched meanwhile.
                _ if channel != settings.update.channel() => items.update.set_text(CHECK_TEXT),
                Ok(f) => {
                    items.update.set_text(match &f {
                        Found::Ready { version, .. } if failed.as_ref() == Some(version) => {
                            failed_text(version)
                        }
                        f => update_text(f),
                    });
                    found = Some(f);
                }
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "update check failed");
                    items.update.set_text("Verificar atualizações (falhou)");
                }
            }
        }
        // `auto`: install once nothing is in flight.
        if settings.update.mode == UpdateMode::Auto
            && status != Status::Syncing
            && installing.is_none()
            && let Some(Found::Ready { installer, version }) = &found
            && failed.as_ref() != Some(version)
        {
            installing = install(installer, version, &attempt, &logs, &items.update);
            if installing.is_none() {
                failed = Some(version.clone());
            }
            found = None;
        }
        // A successful install ends this process, so an installer that ended first failed.
        if let Some((child, version)) = &mut installing
            && let Ok(Some(exit)) = child.try_wait()
        {
            tracing::error!(version = %update::display(version), %exit, logs = %logs.display(), "the installer failed");
            items.update.set_enabled(true);
            items.update.set_text(failed_text(version));
            failed = Some(version.clone());
            installing = None;
        }

        if last.elapsed() >= REFRESH {
            last = Instant::now();
            if let Ok(s) = Snapshot::load(&ctx) {
                let now = s.status();
                if now != status {
                    status = now;
                    let _ = tray.set_icon(Some(icon::tray(status)));
                }
                let tip = s.tooltip();
                if tip != tooltip {
                    let _ = tray.set_tooltip(Some(&tip));
                    tooltip = tip;
                }
                items.pause.set_text(if s.paused {
                    "Retomar sincronização"
                } else {
                    "Pausar sincronização"
                });
                if !busy {
                    items.daemon.set_text(if s.daemon {
                        "Parar daemon"
                    } else {
                        "Iniciar daemon"
                    });
                }
                let paths: Vec<PathBuf> = s
                    .roots
                    .iter()
                    .map(|r| PathBuf::from(&r.root.local_path))
                    .collect();
                if paths.iter().ne(folders.iter().map(|(_, p)| p)) {
                    for (i, _) in folders.drain(..) {
                        let _ = items.folders.remove(&i);
                    }
                    for p in paths {
                        let i = MenuItem::new(p.display().to_string(), true, None);
                        let _ = items.folders.append(&i);
                        folders.push((i, p));
                    }
                }
                items.folders.set_enabled(!folders.is_empty());
                snap = Some(s);
            }
        }

        wait_for_input(Duration::from_millis(250));
    }
}

/// The `[update]` settings, which take effect as soon as the window saves them.
struct Settings {
    update: UpdateConfig,
    /// When the file they came from was written.
    written: Option<SystemTime>,
}

impl Settings {
    fn new(ctx: &Ctx) -> Self {
        Self {
            update: ctx.cfg.update.clone(),
            // Not known: it may have changed since `ctx` was loaded.
            written: None,
        }
    }

    /// Read them again if the file changed. Returns the old ones if they are different.
    fn reload(&mut self, paths: &Paths) -> Option<UpdateConfig> {
        let written = std::fs::metadata(&paths.config_file)
            .and_then(|m| m.modified())
            .ok()?;
        if self.written.replace(written) == Some(written) {
            return None;
        }
        match Config::load(paths) {
            Ok(cfg) if cfg.update != self.update => {
                Some(std::mem::replace(&mut self.update, cfg.update))
            }
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "keeping the previous update settings");
                None
            }
        }
    }
}

/// When to look for updates without being asked.
struct Schedule {
    next: Option<Instant>,
    last: Option<Instant>,
}

impl Schedule {
    fn new(cfg: &UpdateConfig, now: Instant) -> Self {
        Self {
            next: (cfg.mode != UpdateMode::Off).then(|| now + FIRST_CHECK),
            last: None,
        }
    }

    fn every(cfg: &UpdateConfig) -> Duration {
        Duration::from_secs(cfg.check_interval_hours.max(1).saturating_mul(3600))
    }

    fn due(&self, now: Instant) -> bool {
        self.next.is_some_and(|t| now >= t)
    }

    fn checked(&mut self, cfg: &UpdateConfig, now: Instant) {
        self.last = Some(now);
        self.next = now.checked_add(Self::every(cfg));
    }

    /// The settings changed from `old` to `new`.
    fn changed(&mut self, old: &UpdateConfig, new: &UpdateConfig, now: Instant) {
        self.next = if new.mode == UpdateMode::Off {
            None
        } else if old.mode == UpdateMode::Off || old.channel() != new.channel() {
            Some(now)
        } else if self.due(now) {
            // Still waiting for the check in flight, perhaps of another channel.
            self.next
        } else if let Some(last) = self.last {
            last.checked_add(Self::every(new))
        } else {
            self.next
        };
    }
}

const CHECK_TEXT: &str = "Verificar atualizações";

fn update_text(found: &Found) -> String {
    match found {
        Found::UpToDate => format!(
            "holo está atualizado ({})",
            update::display(&update::current())
        ),
        Found::Ready { version, .. } => {
            format!("Instalar atualização {}", update::display(version))
        }
        Found::Manual { version, .. } => {
            format!("Baixar {} (abre o GitHub)", update::display(version))
        }
    }
}

/// What a check found, and the channel it looked at.
type Checked = (UpdateChannel, anyhow::Result<Found>);

/// Check for updates on a background thread; the result arrives on `tx`.
fn start_check(channel: UpdateChannel, item: &MenuItem, tx: &mpsc::Sender<Checked>) {
    item.set_enabled(false);
    item.set_text("Procurando atualizações…");
    let tx = tx.clone();
    std::thread::spawn(move || {
        let _ = tx.send((channel, update::check(channel)));
    });
}

fn failed_text(version: &Version) -> String {
    format!(
        "Atualização {} falhou (ver logs); tentar de novo",
        update::display(version)
    )
}

/// Start the installer. It closes the tray and the window itself once it is ready to
/// replace them, so until then (or if it fails) both stay up.
fn install(
    installer: &Path,
    version: &Version,
    attempt: &Path,
    logs: &Path,
    item: &MenuItem,
) -> Option<(Child, Version)> {
    match update::install(installer, version, attempt, logs) {
        Ok(child) => {
            tracing::info!(version = %update::display(version), "installing update; the installer will close holo-ui");
            item.set_enabled(false);
            item.set_text(format!("Instalando {}…", update::display(version)));
            Some((child, version.clone()))
        }
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "couldn't start the installer");
            item.set_text("Falha ao iniciar o instalador");
            None
        }
    }
}

/// Start the window process. If one is already open, the new one just brings it to
/// the front and exits (see `window::single_instance`).
fn open_window(window: &mut Option<Child>) {
    let spawned = std::env::current_exe()
        .ok()
        .and_then(|exe| std::process::Command::new(exe).arg("--window").spawn().ok());
    let alive = window
        .as_mut()
        .is_some_and(|c| matches!(c.try_wait(), Ok(None)));
    if !alive {
        *window = spawned;
    }
}

/// Dispatch pending window messages (the tray icon's hidden window lives on this thread).
fn pump_messages() {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
        };
        let mut msg = MSG::default();
        // SAFETY: standard message pump on the thread that owns the tray window.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

/// Sleep until a window message arrives or `timeout` passes.
fn wait_for_input(timeout: Duration) {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{MsgWaitForMultipleObjects, QS_ALLINPUT};
        // SAFETY: no handles; only waits on this thread's message queue.
        unsafe {
            MsgWaitForMultipleObjects(None, false, timeout.as_millis() as u32, QS_ALLINPUT);
        }
    }
    #[cfg(not(windows))]
    std::thread::sleep(timeout);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(mode: UpdateMode, channel: UpdateChannel, hours: u64) -> UpdateConfig {
        UpdateConfig {
            mode,
            channel: Some(channel),
            check_interval_hours: hours,
        }
    }

    #[test]
    fn changed_settings_reschedule_the_check() {
        use UpdateChannel::{Beta, Stable};
        let hour = Duration::from_secs(3600);
        let start = Instant::now();
        let stable = cfg(UpdateMode::Auto, Stable, 24);
        let mut s = Schedule::new(&stable, start);
        assert!(!s.due(start) && s.due(start + FIRST_CHECK));
        s.checked(&stable, start);
        assert!(!s.due(start + 23 * hour) && s.due(start + 24 * hour));

        // More often, counted from the last check.
        let often = cfg(UpdateMode::Notify, Stable, 2);
        s.changed(&stable, &often, start + hour);
        assert!(!s.due(start + hour) && s.due(start + 2 * hour));
        // Another channel: right away.
        let beta = cfg(UpdateMode::Notify, Beta, 2);
        s.changed(&often, &beta, start + hour);
        assert!(s.due(start + hour));
        // Still right away if something else changes before that check can start.
        let auto = cfg(UpdateMode::Auto, Beta, 24);
        s.changed(&beta, &auto, start + hour);
        assert!(s.due(start + hour));
        s.checked(&beta, start + hour);
        // Off, and on again.
        let off = cfg(UpdateMode::Off, Beta, 2);
        s.changed(&beta, &off, start + hour);
        assert!(!s.due(start + 100 * hour));
        s.changed(&off, &beta, start + 2 * hour);
        assert!(s.due(start + 2 * hour));
        // Never checked by itself when off, whatever the channel.
        s.changed(&beta, &cfg(UpdateMode::Off, Stable, 2), start + 2 * hour);
        assert!(!s.due(start + 100 * hour));
    }

    #[test]
    fn settings_are_read_again_when_the_file_changes() {
        let dir = std::env::temp_dir().join(format!("holo-tray-{}", std::process::id()));
        let paths = Paths {
            config_file: dir.join("config.toml"),
            data: dir.clone(),
        };
        let mut config = Config::load(&paths).unwrap();
        let mut s = Settings {
            update: config.update.clone(),
            written: None,
        };
        assert_eq!(s.reload(&paths), None);
        let rewrite = |text: Option<&str>, config: &Config, age: u64| {
            match text {
                Some(t) => std::fs::write(&paths.config_file, t).unwrap(),
                None => config.save(&paths).unwrap(),
            }
            // Filesystems may be too coarse to tell two quick writes apart.
            let f = std::fs::File::options()
                .write(true)
                .open(&paths.config_file)
                .unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
        };
        let before = config.update.clone();
        config.update.channel = Some(UpdateChannel::Beta);
        rewrite(None, &config, 50);
        assert_eq!(s.reload(&paths), Some(before));
        assert_eq!(s.update.channel(), UpdateChannel::Beta);
        assert_eq!(s.reload(&paths), None);
        // Being edited by hand: the last good settings stay.
        rewrite(Some("[update\nchannel ="), &config, 40);
        assert_eq!(s.reload(&paths), None);
        assert_eq!(s.update.channel(), UpdateChannel::Beta);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
