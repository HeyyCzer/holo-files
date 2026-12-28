//! Log files shared by the daemon and `holo-ui`.

use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

use crate::config::Paths;

/// `level` for holo's own crates, warnings from the others.
pub fn filter(level: &str) -> String {
    let mut out = String::from("warn");
    for name in [
        "cli", "engine", "http", "onedrive", "gdrive", "cfapi", "mirror", "auth",
    ] {
        out.push_str(&format!(",holo_{name}={level}"));
    }
    out
}

/// Daily `<prefix>.YYYY-MM-DD.log` (the date before the extension, so it opens in an editor).
pub fn appender(paths: &Paths, prefix: &str) -> anyhow::Result<RollingFileAppender> {
    Ok(RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(prefix)
        .filename_suffix("log")
        .build(paths.logs())?)
}

/// Log `holo-ui` to `holo-ui.YYYY-MM-DD.log`. Written synchronously: it logs little, and
/// nothing may be lost when the process dies.
pub fn init_ui(paths: &Paths) -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_env("HOLO_LOG")
        .unwrap_or_else(|_| EnvFilter::new("warn,holo_ui=info,holo_cli=info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(
            fmt::layer()
                .with_ansi(false)
                .json()
                .with_writer(appender(paths, "holo-ui")?),
        )
        .try_init()?;
    log_panics();
    Ok(())
}

/// Send panics to the log too: background processes have no visible stderr.
pub fn log_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".into());
        tracing::error!(
            location = %info.location().map(|l| l.to_string()).unwrap_or_default(),
            thread = std::thread::current().name().unwrap_or("?"),
            backtrace = %std::backtrace::Backtrace::force_capture(),
            "panic: {message}"
        );
        default(info);
    }));
}
